use super::*;
use tokio::io::AsyncBufReadExt;

/// Handles a fleet worker connection after its `worker_hello` handshake line has been parsed.
pub async fn handle_worker<R, W>(
    reader: R,
    writer: W,
    peer: SocketAddr,
    state: Arc<FleetState>,
    hello: WorkerHello,
) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    handle_worker_with_tls(reader, writer, peer, state, hello, false).await
}

/// Handles a fleet worker connection with explicit knowledge of whether TLS is active on the transport.
pub async fn handle_worker_with_tls<R, W>(
    reader: R,
    mut writer: W,
    peer: SocketAddr,
    state: Arc<FleetState>,
    mut hello: WorkerHello,
    tls_active: bool,
) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut buf_reader = BufReader::new(reader);

    if hello.proto != FLEET_PROTO_VERSION {
        write_welcome_err(
            &mut writer,
            None,
            "proto_unsupported",
            &format!("unsupported protocol version {}", hello.proto),
        )
        .await;
        return Ok(());
    }

    let (principal_token_id, principal_token_name) = match hello.auth_mode.as_deref() {
        Some(WORKER_AUTH_ACTIVATE) => {
            // G10: per-IP rate limit on activation attempts. Already-approved workers
            // reconnecting must not burn or hit the enrollment budget (neon review).
            if !state.inventory.is_approved(&hello.id) && !state.check_enroll_rate(peer.ip()) {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "activate" }),
                    "enroll_rate_limited",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "rate_limited",
                    "too many activation attempts from this address; retry later",
                )
                .await;
                return Ok(());
            }
            let Some(secret) = hello
                .token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "activate", "token_presented": false }),
                    "missing_token",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "activation token is required",
                )
                .await;
                return Ok(());
            };
            let Some(pubkey) = hello
                .pubkey
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "activate" }),
                    "missing_pubkey",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "worker Ed25519 public key is required",
                )
                .await;
                return Ok(());
            };
            if identity::validate_pubkey_b64(pubkey).is_err() {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "activate" }),
                    "invalid_pubkey",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "invalid worker Ed25519 public key",
                )
                .await;
                return Ok(());
            }

            let act_info = match state.tokens.verify_activation_token(secret) {
                Ok(info) => info,
                Err(err) => {
                    let (err_code, audit_reason, msg) = map_activation_error(err);
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker").peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": "activate", "token_presented": true }),
                        audit_reason,
                    );
                    write_welcome_err(&mut writer, None, err_code, msg).await;
                    return Ok(());
                }
            };

            let challenge = random_hex_secure(32)?;
            write_json_line(
                &mut writer,
                &AuthChallenge {
                    msg_type: "auth_challenge".to_string(),
                    challenge: challenge.clone(),
                },
            )
            .await?;

            let resp_line = match tokio::time::timeout(
                Duration::from_secs(10),
                read_line_capped(&mut buf_reader, 16 * 1024),
            )
            .await
            {
                Ok(Ok(Some(line))) => line,
                _ => {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker")
                            .token(act_info.token_id.clone(), act_info.token_name.clone())
                            .peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": "activate" }),
                        "invalid_signature",
                    );
                    write_welcome_err(
                        &mut writer,
                        None,
                        "unauthorized",
                        "worker authentication challenge failed",
                    )
                    .await;
                    return Ok(());
                }
            };

            let sig_ok = serde_json::from_str::<AuthResponse>(resp_line.trim())
                .ok()
                .filter(|r| r.msg_type == "auth_response")
                .is_some_and(|r| {
                    identity::verify_auth_signature(
                        pubkey,
                        "__activate__",
                        &challenge,
                        &hello.nonce,
                        None,
                        &r.signature,
                    )
                    .is_ok()
                });
            if !sig_ok {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker")
                        .token(act_info.token_id.clone(), act_info.token_name.clone())
                        .peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "activate" }),
                    "invalid_signature",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "worker authentication failed",
                )
                .await;
                return Ok(());
            }

            // G10 (neon review): refuse *before* redeeming the single-use activation
            // token when the inventory/pending queue is full, so a capacity error does
            // not burn a token use. The authoritative check re-runs under the lock.
            let needs_approval_guess = state
                .settings
                .worker_approval_required(act_info.require_approval);
            if let Err(err) = state
                .inventory
                .ensure_activation_capacity(needs_approval_guess)
            {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker")
                        .token(act_info.token_id.clone(), act_info.token_name.clone())
                        .peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "activate", "error": format!("{err:#}") }),
                    "inventory_full",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "capacity",
                    &format!("worker registration refused: {err:#}"),
                )
                .await;
                return Ok(());
            }

            let redeemed = match state.tokens.redeem_activation(&act_info.token_id, peer) {
                Ok(info) => info,
                Err(err) => {
                    let (err_code, audit_reason, msg) = map_activation_error(err);
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker")
                            .token(act_info.token_id.clone(), act_info.token_name.clone())
                            .peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": "activate" }),
                        audit_reason,
                    );
                    write_welcome_err(&mut writer, None, err_code, msg).await;
                    return Ok(());
                }
            };

            let (assigned_id, approved) = if let Some(ref target_id) = redeemed.reactivate_worker_id
            {
                let Some(rec) = state.inventory.reactivate_worker_identity(
                    target_id,
                    pubkey,
                    &redeemed.token_id,
                    &redeemed.token_name,
                    now_unix_secs(),
                )?
                else {
                    write_welcome_err(&mut writer, None, "unauthorized", "target worker not found")
                        .await;
                    return Ok(());
                };
                state.audit.ok(
                    "worker.reactivated",
                    AuditActor::new("worker")
                        .token(redeemed.token_id.clone(), redeemed.token_name.clone())
                        .peer(peer),
                    Some(target_id.clone()),
                    json!({
                        "worker": target_id,
                        "token_id": redeemed.token_id,
                        "token_name": redeemed.token_name,
                    }),
                );
                state
                    .registry
                    .notify_token_changed(&redeemed.token_id, "reactivated");
                (target_id.clone(), rec.approved)
            } else {
                let requested_name = hello
                    .worker_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or(Some(redeemed.token_name.as_str()));
                let needs_approval = state
                    .settings
                    .worker_approval_required(redeemed.require_approval);
                let approved_tags = if !redeemed.allowed_tags.is_empty() {
                    redeemed.allowed_tags.clone()
                } else if needs_approval {
                    Vec::new()
                } else {
                    normalize_tags(&hello.tags).unwrap_or_default()
                };
                let rec = match state.inventory.register_activated_worker(
                    requested_name,
                    &hello.hostname,
                    &hello.os,
                    &hello.arch,
                    &hello.version,
                    &peer.to_string(),
                    pubkey,
                    &redeemed.token_id,
                    &redeemed.token_name,
                    approved_tags,
                    hello.tags.clone(),
                    !needs_approval,
                    now_unix_secs(),
                ) {
                    Ok(rec) => rec,
                    // G10: enrollment refused when the inventory / pending queue is full.
                    Err(err) => {
                        state.audit.denied_coalesced(
                            "auth.worker",
                            AuditActor::new("worker")
                                .token(redeemed.token_id.clone(), redeemed.token_name.clone())
                                .peer(peer),
                            peer.ip(),
                            json!({ "auth_mode": "activate", "error": format!("{err:#}") }),
                            "inventory_full",
                        );
                        write_welcome_err(
                            &mut writer,
                            None,
                            "capacity",
                            &format!("worker registration refused: {err:#}"),
                        )
                        .await;
                        return Ok(());
                    }
                };
                let assigned_id = rec.id.clone();
                state.audit.ok(
                    "worker.activated",
                    AuditActor::new("worker")
                        .token(redeemed.token_id.clone(), redeemed.token_name.clone())
                        .peer(peer),
                    Some(assigned_id.clone()),
                    json!({
                        "worker": assigned_id,
                        "token_id": redeemed.token_id,
                        "token_name": redeemed.token_name,
                        "remaining_uses": redeemed.remaining_uses,
                        "debug_unlimited": redeemed.debug_unlimited,
                        "pending_approval": needs_approval,
                    }),
                );
                state
                    .registry
                    .notify_token_changed(&redeemed.token_id, "activated");
                (assigned_id, rec.approved)
            };
            state
                .provision
                .bind(&state.admin_core(), &redeemed.token_id, &assigned_id);

            if !approved {
                state.emit_fleet_event(FleetEvent::EnrollmentPending {
                    worker_id: assigned_id.clone(),
                    hostname: hello.hostname.clone(),
                    os: hello.os.clone(),
                    arch: hello.arch.clone(),
                    peer: peer.to_string(),
                    tags: hello.tags.clone(),
                    ts_ms: now_ms(),
                });
                write_welcome_err(
                    &mut writer,
                    Some(assigned_id),
                    "pending_approval",
                    "worker activated; waiting for admin approval",
                )
                .await;
                return Ok(());
            }

            hello.id = assigned_id.clone();
            (
                format!("wid:{assigned_id}"),
                format!("Ed25519 ({assigned_id})"),
            )
        }
        Some(mode @ (WORKER_AUTH_ED25519 | WORKER_AUTH_ROTATE)) => {
            let is_rotate = mode == WORKER_AUTH_ROTATE;
            if let Err(err) = validate_worker_id(&hello.id) {
                write_welcome_err(&mut writer, None, "invalid hello", &err.to_string()).await;
                return Ok(());
            }
            let Some(hello_pk) = hello
                .pubkey
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": mode, "worker": hello.id }),
                    "invalid_pubkey",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "worker Ed25519 public key is required",
                )
                .await;
                return Ok(());
            };
            if identity::validate_pubkey_b64(hello_pk).is_err() {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": mode, "worker": hello.id }),
                    "invalid_pubkey",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "invalid worker Ed25519 public key",
                )
                .await;
                return Ok(());
            }

            let new_pk_opt = if is_rotate {
                let Some(npk) = hello
                    .new_pubkey
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker").peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": mode, "worker": hello.id }),
                        "invalid_new_pubkey",
                    );
                    write_welcome_err(
                        &mut writer,
                        None,
                        "unauthorized",
                        "new_pubkey is required for key rotation",
                    )
                    .await;
                    return Ok(());
                };
                if identity::validate_pubkey_b64(npk).is_err() {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker").peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": mode, "worker": hello.id }),
                        "invalid_new_pubkey",
                    );
                    write_welcome_err(
                        &mut writer,
                        None,
                        "unauthorized",
                        "invalid new_pubkey for key rotation",
                    )
                    .await;
                    return Ok(());
                }
                Some(npk.to_string())
            } else {
                None
            };

            let rec = state.inventory.get(&hello.id);
            let stored_pk = rec
                .as_ref()
                .and_then(|r| r.identity_pubkey.as_deref())
                .map(ToString::to_string);
            let Some((rec, stored_pk)) = rec.zip(stored_pk) else {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": mode, "worker": hello.id }),
                    "unknown_identity",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "worker authentication failed",
                )
                .await;
                return Ok(());
            };
            if !constant_time_eq(stored_pk.as_bytes(), hello_pk.as_bytes()) {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": mode, "worker": hello.id }),
                    "unknown_identity",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "worker authentication failed",
                )
                .await;
                return Ok(());
            }

            let principal_id = format!("wid:{}", hello.id);
            let principal_name = format!("Ed25519 ({})", hello.id);

            match rec.identity_status {
                IdentityStatus::Active => {}
                IdentityStatus::Frozen => {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker")
                            .token(principal_id, principal_name)
                            .peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": mode, "worker": hello.id }),
                        "worker_frozen",
                    );
                    write_welcome_err(
                        &mut writer,
                        None,
                        "worker_frozen",
                        "worker identity is frozen",
                    )
                    .await;
                    return Ok(());
                }
                IdentityStatus::Revoked => {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker")
                            .token(principal_id, principal_name)
                            .peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": mode, "worker": hello.id }),
                        "worker_revoked",
                    );
                    write_welcome_err(
                        &mut writer,
                        None,
                        "unauthorized",
                        "worker identity is revoked",
                    )
                    .await;
                    return Ok(());
                }
            }

            let challenge = random_hex_secure(32)?;
            write_json_line(
                &mut writer,
                &AuthChallenge {
                    msg_type: "auth_challenge".to_string(),
                    challenge: challenge.clone(),
                },
            )
            .await?;

            let resp_line = match tokio::time::timeout(
                Duration::from_secs(10),
                read_line_capped(&mut buf_reader, 16 * 1024),
            )
            .await
            {
                Ok(Ok(Some(line))) => line,
                _ => {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker")
                            .token(principal_id, principal_name)
                            .peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": mode, "worker": hello.id }),
                        "invalid_signature",
                    );
                    write_welcome_err(
                        &mut writer,
                        None,
                        "unauthorized",
                        "worker authentication failed",
                    )
                    .await;
                    return Ok(());
                }
            };

            let sig_ok = serde_json::from_str::<AuthResponse>(resp_line.trim())
                .ok()
                .filter(|r| r.msg_type == "auth_response")
                .is_some_and(|r| {
                    identity::verify_auth_signature(
                        &stored_pk,
                        &hello.id,
                        &challenge,
                        &hello.nonce,
                        new_pk_opt.as_deref(),
                        &r.signature,
                    )
                    .is_ok()
                });
            if !sig_ok {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker")
                        .token(principal_id, principal_name)
                        .peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": mode, "worker": hello.id }),
                    "invalid_signature",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "worker authentication failed",
                )
                .await;
                return Ok(());
            }

            // Pending workers must not rotate: the worker only persists the new key on `ok`,
            // so rotating here would lock it out.
            if !rec.approved {
                state.emit_fleet_event(FleetEvent::EnrollmentPending {
                    worker_id: hello.id.clone(),
                    hostname: hello.hostname.clone(),
                    os: hello.os.clone(),
                    arch: hello.arch.clone(),
                    peer: peer.to_string(),
                    tags: hello.tags.clone(),
                    ts_ms: now_ms(),
                });
                write_welcome_err(
                    &mut writer,
                    Some(hello.id.clone()),
                    "pending_approval",
                    "worker is waiting for admin approval",
                )
                .await;
                return Ok(());
            }

            if let Some(ref new_pk) = new_pk_opt {
                if let Err(err) = state
                    .inventory
                    .rotate_worker_pubkey(&hello.id, &stored_pk, new_pk)
                {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker")
                            .token(principal_id, principal_name)
                            .peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": mode, "worker": hello.id }),
                        "rotate_failed",
                    );
                    write_welcome_err(&mut writer, None, "unauthorized", &err.to_string()).await;
                    return Ok(());
                }
                state.audit.ok(
                    "worker.key_rotated",
                    AuditActor::new("worker")
                        .token(principal_id.clone(), principal_name.clone())
                        .peer(peer),
                    Some(hello.id.clone()),
                    json!({ "worker": hello.id }),
                );
            }

            (principal_id, principal_name)
        }
        Some(WORKER_AUTH_PAIR) => {
            if !tls_active {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "pair" }),
                    "tls_required",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "tls_required",
                    "worker pairing requires a TLS-encrypted connection",
                )
                .await;
                return Ok(());
            }
            if !state.check_pair_rate(peer.ip()) {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "pair" }),
                    "pair_rate_limited",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "rate_limited",
                    "too many pairing attempts from this address; retry later",
                )
                .await;
                return Ok(());
            }
            let Some(pubkey) = hello
                .pubkey
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "pair" }),
                    "missing_pubkey",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "worker Ed25519 public key is required",
                )
                .await;
                return Ok(());
            };
            let raw_pubkey = match identity::validate_pubkey_b64(pubkey) {
                Ok(raw) => raw,
                Err(_) => {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker").peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": "pair" }),
                        "invalid_pubkey",
                    );
                    write_welcome_err(
                        &mut writer,
                        None,
                        "unauthorized",
                        "invalid worker Ed25519 public key",
                    )
                    .await;
                    return Ok(());
                }
            };
            let normalized_tags = match normalize_tags(&hello.tags) {
                Ok(tags) => tags,
                Err(err) => {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker").peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": "pair", "error": format!("{err:#}") }),
                        "invalid_tags",
                    );
                    write_welcome_err(
                        &mut writer,
                        None,
                        "invalid_tags",
                        &format!("invalid worker tags: {err:#}"),
                    )
                    .await;
                    return Ok(());
                }
            };
            if let Err(err) = state.inventory.ensure_activation_capacity(false) {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "pair", "error": format!("{err:#}") }),
                    "inventory_full",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "capacity",
                    &format!("worker registration refused: {err:#}"),
                )
                .await;
                return Ok(());
            }
            if let Err(err) = state.pairings.has_capacity_for_ip(peer.ip(), pubkey) {
                let reason = match err {
                    PairCreateError::CapacityFull => "pair_capacity_full",
                    PairCreateError::PerIpCapacityFull => "pair_ip_capacity_full",
                    PairCreateError::AlreadyPending => "pair_already_pending",
                    PairCreateError::RngFailed(_) => "pair_rng_failed",
                };
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "pair" }),
                    reason,
                );
                write_welcome_err(&mut writer, None, "capacity", &err.to_string()).await;
                return Ok(());
            }

            let fingerprint = identity::pubkey_fingerprint(&raw_pubkey);
            let challenge = random_hex_secure(32)?;
            write_json_line(
                &mut writer,
                &AuthChallenge {
                    msg_type: "auth_challenge".to_string(),
                    challenge: challenge.clone(),
                },
            )
            .await?;

            let resp_line = match tokio::time::timeout(
                Duration::from_secs(10),
                read_line_capped(&mut buf_reader, 16 * 1024),
            )
            .await
            {
                Ok(Ok(Some(line))) => line,
                _ => {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker").peer(peer),
                        peer.ip(),
                        json!({ "auth_mode": "pair" }),
                        "invalid_signature",
                    );
                    write_welcome_err(
                        &mut writer,
                        None,
                        "unauthorized",
                        "worker authentication challenge failed",
                    )
                    .await;
                    return Ok(());
                }
            };

            let sig_ok = serde_json::from_str::<AuthResponse>(resp_line.trim())
                .ok()
                .filter(|r| r.msg_type == "auth_response")
                .is_some_and(|r| {
                    identity::verify_auth_signature(
                        pubkey,
                        PAIR_AUTH_TRANSCRIPT_ID,
                        &challenge,
                        &hello.nonce,
                        None,
                        &r.signature,
                    )
                    .is_ok()
                });
            if !sig_ok {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "pair" }),
                    "invalid_signature",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "worker authentication failed",
                )
                .await;
                return Ok(());
            }

            let worker_name = hello
                .worker_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let created = match state.pairings.create(
                CreatePairingParams {
                    pubkey_b64: pubkey.to_string(),
                    fingerprint: fingerprint.clone(),
                    worker_name: worker_name.clone(),
                    hostname: hello.hostname.clone(),
                    os: hello.os.clone(),
                    arch: hello.arch.clone(),
                    version: hello.version.clone(),
                    peer,
                    tags: normalized_tags.clone(),
                },
                PAIR_CODE_TTL_SECS,
            ) {
                Ok(c) => c,
                Err(err) => {
                    write_welcome_err(&mut writer, None, "capacity", &err.to_string()).await;
                    return Ok(());
                }
            };

            let pair_id = created.view.id.clone();
            let mut decision_rx = created.decision_rx;

            if write_json_line(
                &mut writer,
                &PairPending {
                    msg_type: "pair_pending".to_string(),
                    pair_code: created.view.pair_code.clone(),
                    fingerprint: created.view.fingerprint.clone(),
                    expires_in_secs: PAIR_CODE_TTL_SECS,
                },
            )
            .await
            .is_err()
            {
                state.pairings.cancel_if_present(&pair_id);
                return Ok(());
            }

            // NEVER log `pair_code` in audit records.
            state.audit.ok(
                "worker.pair_requested",
                AuditActor::new("worker").peer(peer),
                Some(pair_id.clone()),
                json!({
                    "pair_id": pair_id,
                    "fingerprint": created.view.fingerprint,
                    "worker_name": created.view.worker_name,
                    "hostname": created.view.hostname,
                    "os": created.view.os,
                    "arch": created.view.arch,
                    "tags": created.view.tags,
                    "expires_at": created.view.expires_at,
                }),
            );

            state.emit_fleet_event(FleetEvent::PairingPending {
                pair_id: created.view.id.clone(),
                pair_code: created.view.pair_code.clone(),
                fingerprint: created.view.fingerprint.clone(),
                worker_name: created.view.worker_name.clone(),
                hostname: created.view.hostname.clone(),
                os: created.view.os.clone(),
                arch: created.view.arch.clone(),
                peer: created.view.peer.clone(),
                tags: created.view.tags.clone(),
                expires_at: created.view.expires_at,
                ts_ms: now_ms(),
            });

            let deadline = tokio::time::Instant::now() + Duration::from_secs(PAIR_CODE_TTL_SECS);
            let mut keepalive = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(PAIR_KEEPALIVE_SECS),
                Duration::from_secs(PAIR_KEEPALIVE_SECS),
            );
            keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            let (approved_id, approved_principal_id, approved_principal_name) = loop {
                tokio::select! {
                    decision = &mut decision_rx => {
                        match decision {
                            Ok(PairDecision::Approved { worker_id, .. }) => {
                                let pid = format!("wid:{worker_id}");
                                let pname = format!("Ed25519 ({worker_id})");
                                break (worker_id, pid, pname);
                            }
                            Ok(PairDecision::Denied { .. }) => {
                                write_welcome_err(
                                    &mut writer,
                                    None,
                                    "pair_denied",
                                    "pairing request was denied by an administrator",
                                )
                                .await;
                                return Ok(());
                            }
                            Err(_) => {
                                write_welcome_err(
                                    &mut writer,
                                    None,
                                    "pair_expired",
                                    "pairing request closed",
                                )
                                .await;
                                return Ok(());
                            }
                        }
                    }
                    read_res = buf_reader.fill_buf() => {
                        match read_res {
                            Ok(buf) if !buf.is_empty() => {
                                let n = buf.len();
                                buf_reader.consume(n);
                            }
                            _ => {
                                if state.pairings.cancel_if_present(&pair_id).is_some() {
                                    state.audit.ok(
                                        "worker.pair_cancelled",
                                        AuditActor::new("worker").peer(peer),
                                        Some(pair_id.clone()),
                                        json!({
                                            "pair_id": pair_id,
                                            "reason": "disconnect",
                                        }),
                                    );
                                    state.emit_fleet_event(FleetEvent::PairingResolved {
                                        pair_id: pair_id.clone(),
                                        worker_id: None,
                                        approved: false,
                                        by: "worker".to_string(),
                                        source: "disconnect".to_string(),
                                    });
                                }
                                return Ok(());
                            }
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        if state.pairings.expire_if_present(&pair_id).is_some() {
                            state.audit.ok(
                                "worker.pair_expired",
                                AuditActor::system(),
                                Some(pair_id.clone()),
                                json!({ "pair_id": pair_id }),
                            );
                            state.emit_fleet_event(FleetEvent::PairingResolved {
                                pair_id: pair_id.clone(),
                                worker_id: None,
                                approved: false,
                                by: "system".to_string(),
                                source: "expired".to_string(),
                            });
                        }
                        write_welcome_err(
                            &mut writer,
                            None,
                            "pair_expired",
                            "pairing request expired",
                        )
                        .await;
                        return Ok(());
                    }
                    _ = keepalive.tick() => {
                        if write_json_line(
                            &mut writer,
                            &PairWait {
                                msg_type: "pair_wait".to_string(),
                            },
                        )
                        .await
                        .is_err()
                        {
                            if state.pairings.cancel_if_present(&pair_id).is_some() {
                                state.emit_fleet_event(FleetEvent::PairingResolved {
                                    pair_id: pair_id.clone(),
                                    worker_id: None,
                                    approved: false,
                                    by: "worker".to_string(),
                                    source: "disconnect".to_string(),
                                });
                            }
                            return Ok(());
                        }
                    }
                }
            };

            hello.id = approved_id;
            (approved_principal_id, approved_principal_name)
        }
        None => {
            // G10: per-IP rate limit on legacy/enrollment attempts. Already-approved
            // workers reconnecting (e.g. after a server restart or NAT blip) must not
            // burn or hit the enrollment budget (neon review).
            if !state.inventory.is_approved(&hello.id) && !state.check_enroll_rate(peer.ip()) {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({ "auth_mode": "legacy" }),
                    "enroll_rate_limited",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "rate_limited",
                    "too many enrollment attempts from this address; retry later",
                )
                .await;
                return Ok(());
            }
            if state.settings.get().disable_legacy_worker_token {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker").peer(peer),
                    peer.ip(),
                    json!({
                        "auth_mode": "legacy",
                        "token_presented": hello.token.as_deref().is_some_and(|t| !t.is_empty()),
                    }),
                    "legacy_disabled",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "legacy worker token auth is disabled; use an activation token",
                )
                .await;
                return Ok(());
            }

            let auth = match state.authenticate_audited(Role::Worker, hello.token.as_deref(), peer)
            {
                Ok(auth) => auth,
                Err(err_code) => {
                    let msg = if err_code == "token_frozen" {
                        "worker token is frozen"
                    } else if err_code == "token_expired" {
                        "worker token has expired"
                    } else {
                        "worker authentication failed"
                    };
                    write_welcome_err(&mut writer, None, err_code, msg).await;
                    return Ok(());
                }
            };

            if let Err(err) = validate_worker_id(&hello.id) {
                write_welcome_err(&mut writer, None, "invalid hello", &err.to_string()).await;
                return Ok(());
            }

            // G4 Anti-Hijack Check: a worker ID bound to an Ed25519 identity can never
            // be claimed via a legacy static token or legacy enrollment token.
            if state.inventory.has_identity(&hello.id) {
                state.audit.denied_coalesced(
                    "auth.worker",
                    AuditActor::new("worker")
                        .token(auth.token_id.clone(), auth.token_name.clone())
                        .peer(peer),
                    peer.ip(),
                    json!({ "token_id": auth.token_id, "worker": hello.id }),
                    "identity_required",
                );
                write_welcome_err(
                    &mut writer,
                    None,
                    "unauthorized",
                    "worker id is bound to an Ed25519 identity",
                )
                .await;
                return Ok(());
            }

            let mut enrolled_first_bind = false;
            if auth.enroll {
                let bound_worker = state
                    .tokens
                    .list()
                    .into_iter()
                    .find(|t| t.id == auth.token_id)
                    .and_then(|t| t.bound_worker);
                if bound_worker.as_deref() != Some(hello.id.as_str())
                    && state.inventory.get(&hello.id).is_some_and(|r| r.approved)
                {
                    state.audit.denied_coalesced(
                        "auth.worker",
                        AuditActor::new("worker")
                            .token(auth.token_id.clone(), auth.token_name.clone())
                            .peer(peer),
                        peer.ip(),
                        json!({ "token_id": auth.token_id, "worker": hello.id }),
                        "enroll_existing_worker",
                    );
                    write_welcome_err(
                        &mut writer,
                        None,
                        "unauthorized",
                        "enrollment token cannot claim an already-approved worker id",
                    )
                    .await;
                    return Ok(());
                }

                match state
                    .tokens
                    .bind_enrollment_checked(&auth.token_id, &hello.id)
                {
                    Ok(BindOutcome::NewlyBound) => {
                        enrolled_first_bind = true;
                        state.audit.ok(
                            "worker.enrolled",
                            AuditActor::new("worker")
                                .token(auth.token_id.clone(), auth.token_name.clone())
                                .peer(peer),
                            Some(hello.id.clone()),
                            json!({ "token_id": auth.token_id, "worker": hello.id }),
                        );
                        state
                            .registry
                            .notify_token_changed(&auth.token_id, "enrolled");
                    }
                    Ok(BindOutcome::AlreadyBound) => {}
                    Err(bind_err) => {
                        let (err_code, audit_reason, message) = match bind_err {
                            BindError::AlreadyBound { .. } => (
                                "unauthorized",
                                "enroll_token_bound",
                                "enrollment token is already bound to another worker",
                            ),
                            BindError::Expired => {
                                ("token_expired", "token_expired", "worker token has expired")
                            }
                            _ => (
                                "unauthorized",
                                "unauthorized",
                                "worker authentication failed",
                            ),
                        };
                        state.audit.denied_coalesced(
                            "auth.worker",
                            AuditActor::new("worker")
                                .token(auth.token_id.clone(), auth.token_name.clone())
                                .peer(peer),
                            peer.ip(),
                            json!({ "token_id": auth.token_id, "worker": hello.id }),
                            audit_reason,
                        );
                        write_welcome_err(&mut writer, None, err_code, message).await;
                        return Ok(());
                    }
                }
            }

            if state.settings.get().require_worker_approval
                && !enrolled_first_bind
                && !state.inventory.is_approved(&hello.id)
            {
                let pending_info = WorkerInfo::from_hello(&hello, peer.to_string());
                let rec = match state
                    .inventory
                    .record_pending(&pending_info, now_unix_secs())
                {
                    Ok(rec) => rec,
                    // G10: the pending queue / inventory is full.
                    Err(err) => {
                        state.audit.denied_coalesced(
                            "auth.worker",
                            AuditActor::new("worker")
                                .token(auth.token_id.clone(), auth.token_name.clone())
                                .peer(peer),
                            peer.ip(),
                            json!({ "worker": hello.id, "error": format!("{err:#}") }),
                            "inventory_full",
                        );
                        write_welcome_err(
                            &mut writer,
                            None,
                            "capacity",
                            &format!("worker registration refused: {err:#}"),
                        )
                        .await;
                        return Ok(());
                    }
                };
                if !rec.approved {
                    state.emit_fleet_event(FleetEvent::EnrollmentPending {
                        worker_id: hello.id.clone(),
                        hostname: hello.hostname.clone(),
                        os: hello.os.clone(),
                        arch: hello.arch.clone(),
                        peer: peer.to_string(),
                        tags: hello.tags.clone(),
                        ts_ms: now_ms(),
                    });
                    if state.should_audit_pending(&hello.id, Instant::now()) {
                        state.audit.ok(
                            "worker.pending",
                            AuditActor::new("worker")
                                .token(auth.token_id.clone(), auth.token_name.clone())
                                .peer(peer),
                            Some(hello.id.clone()),
                            json!({
                                "worker": hello.id,
                                "hostname": hello.hostname,
                                "version": hello.version,
                                "tags": hello.tags,
                            }),
                        );
                    }
                    write_welcome_err(
                        &mut writer,
                        None,
                        "pending_approval",
                        "worker is waiting for admin approval",
                    )
                    .await;
                    return Ok(());
                }
            }

            (auth.token_id, auth.token_name)
        }
        Some(other) => {
            write_welcome_err(
                &mut writer,
                None,
                "invalid hello",
                &format!("unsupported auth_mode `{other}`"),
            )
            .await;
            return Ok(());
        }
    };

    // Conflict resolution: newest wins only with same nonce or proof old worker is unreachable.
    let existing = {
        let workers = state.workers.lock().expect("workers lock poisoned");
        workers.get(&hello.id).cloned()
    };

    if let Some(old) = existing {
        if old.nonce == hello.nonce {
            old.note_disconnect("replaced by a new connection (same nonce)");
            let _ = old.kill.send(true);
        } else {
            let alive = tokio::time::timeout(
                Duration::from_secs(3),
                old.rpc.request("ping", json!({ "ts": now_ms() })),
            )
            .await
            .is_ok_and(|res| res.is_ok());

            if alive {
                let _ = write_welcome(
                    &mut writer,
                    Welcome {
                        msg_type: "welcome".to_string(),
                        ok: false,
                        proto: Some(FLEET_PROTO_VERSION),
                        role: None,
                        worker_id: None,
                        heartbeat_secs: None,
                        server: None,
                        error: Some("id_conflict".to_string()),
                        message: Some(format!(
                            "worker id `{}` is already connected and responsive",
                            hello.id
                        )),
                    },
                )
                .await;
                return Ok(());
            }
            old.note_disconnect("replaced by a new connection (old one unresponsive)");
            let _ = old.kill.send(true);
        }

        // Check if another connection raced in during the ping probe.
        let raced = {
            let workers = state.workers.lock().expect("workers lock poisoned");
            workers
                .get(&hello.id)
                .filter(|cur| cur.conn_id != old.conn_id)
                .cloned()
        };
        if let Some(other) = raced {
            if other.nonce == hello.nonce {
                other.note_disconnect("replaced by a new connection (same nonce)");
                let _ = other.kill.send(true);
            } else {
                let _ = write_welcome(
                    &mut writer,
                    Welcome {
                        msg_type: "welcome".to_string(),
                        ok: false,
                        proto: Some(FLEET_PROTO_VERSION),
                        role: None,
                        worker_id: None,
                        heartbeat_secs: None,
                        server: None,
                        error: Some("id_conflict".to_string()),
                        message: Some(format!("worker id `{}` was claimed concurrently", hello.id)),
                    },
                )
                .await;
                return Ok(());
            }
        }
    }

    write_welcome(
        &mut writer,
        Welcome {
            msg_type: "welcome".to_string(),
            ok: true,
            proto: Some(FLEET_PROTO_VERSION),
            role: Some("worker".to_string()),
            worker_id: Some(hello.id.clone()),
            heartbeat_secs: Some(state.cfg.heartbeat.as_secs()),
            server: None,
            error: None,
            message: None,
        },
    )
    .await?;

    let conn_id = state.next_conn_id();
    let (kill_tx, mut kill_rx) = watch::channel(false);
    let (reg_kill_tx, mut reg_kill_rx) = watch::channel(false);
    let _conn_guard = state.registry.register(ConnEntry {
        conn_id,
        kind: ConnKind::Worker {
            worker_id: hello.id.clone(),
        },
        peer,
        token_id: principal_token_id.clone(),
        token_name: principal_token_name.clone(),
        connected_at: Instant::now(),
        kill: reg_kill_tx,
    });

    let active = if principal_token_id.starts_with("wid:") {
        state.inventory.is_identity_active(&hello.id)
    } else {
        state.tokens.is_token_active(&principal_token_id)
    };
    if !active {
        return Ok(());
    }

    let abort = AbortHandle::new();
    let killable_reader = KillableRead {
        inner: buf_reader,
        abort: Arc::clone(&abort),
    };
    let killable_writer = KillableWrite {
        inner: writer,
        abort: Arc::clone(&abort),
    };
    let (rpc, mut req_rx, mut notif_rx) =
        RpcClient::spawn_with_limit(killable_reader, killable_writer, state.cfg.max_frame_bytes);
    let max_inflight = hello.caps.max_inflight.clamp(1, 16);

    let worker_info = WorkerInfo::from_hello(&hello, peer.to_string());
    let effective_tags = match state
        .inventory
        .record_connect(&worker_info, now_unix_secs())
    {
        Ok(tags) => tags,
        // G10: the inventory is full — reject the connection rather than growing forever.
        Err(err) => {
            eprintln!("[fleet] worker `{}` rejected: {err:#}", hello.id);
            // Tell the worker why it is being dropped instead of a silent kill
            // (neon review). Best effort: the RPC channel may already be gone.
            let _ = rpc
                .notify(
                    "worker/kicked",
                    serde_json::json!({
                        "code": "capacity",
                        "message": format!("worker registration refused: {err:#}"),
                    }),
                )
                .await;
            let _ = kill_tx.send(true);
            return Ok(());
        }
    };
    let initial_caps = worker_info.caps.clone();
    let handle = Arc::new(WorkerHandle {
        info: worker_info,
        nonce: hello.nonce.clone(),
        conn_id,
        token_id: principal_token_id,
        token_name: principal_token_name,
        rpc: rpc.clone(),
        inflight: Arc::new(Semaphore::new(max_inflight)),
        active_tasks: AtomicUsize::new(0),
        missed_pings: AtomicU32::new(0),
        rtt_ms: AtomicU32::new(RTT_UNSET),
        connected_at: Instant::now(),
        kill: kill_tx.clone(),
        tags: std::sync::RwLock::new(effective_tags),
        caps: std::sync::RwLock::new(initial_caps),
        draining: AtomicBool::new(false),
        disc_reason: std::sync::Mutex::new(None),
        health: std::sync::Mutex::new(None),
    });

    {
        let mut workers = state.workers.lock().expect("workers lock poisoned");
        workers.insert(hello.id.clone(), Arc::clone(&handle));
    }

    // 1. Request guard: allow only `fleet/permission_request`, `fleet/tg_send`,
    // `fleet/knowledge_call` and `fleet/bug_report` from workers; reject everything else.
    let guard_state = Arc::clone(&state);
    let guard_worker = Arc::clone(&handle);
    let req_guard_task = tokio::spawn(async move {
        while let Some(req) = req_rx.recv().await {
            if req.method == "fleet/permission_request" {
                let st = Arc::clone(&guard_state);
                let wk = Arc::clone(&guard_worker);
                tokio::spawn(async move {
                    let val = st.handle_permission_request(&wk, req.params).await;
                    let _ = req.responder.ok(val).await;
                });
            } else if req.method == harness_core::fleet::proto::TG_SEND {
                let st = Arc::clone(&guard_state);
                let wk = Arc::clone(&guard_worker);
                tokio::spawn(async move {
                    let val = st.handle_tg_send(&wk, req.params).await;
                    let _ = req.responder.ok(val).await;
                });
            } else if req.method == harness_core::fleet::proto::KNOWLEDGE_CALL {
                let st = Arc::clone(&guard_state);
                let wk = Arc::clone(&guard_worker);
                tokio::spawn(async move {
                    let val = st.handle_knowledge_call(&wk, req.params).await;
                    let _ = req.responder.ok(val).await;
                });
            } else if req.method == harness_core::fleet::proto::BUG_REPORT_CALL {
                let st = Arc::clone(&guard_state);
                let wk = Arc::clone(&guard_worker);
                tokio::spawn(async move {
                    let val = st.handle_bug_report(&wk, req.params);
                    let _ = req.responder.ok(val).await;
                });
            } else {
                let _ = req
                    .responder
                    .err(
                        ERR_METHOD_NOT_FOUND,
                        format!("workers cannot invoke method `{}`", req.method),
                    )
                    .await;
            }
        }
    });

    // 2. Notification handler: forwards task events, completions, and goodbye.
    let notif_state = Arc::clone(&state);
    let notif_worker_id = hello.id.clone();
    let notif_kill = kill_tx.clone();
    let notif_handle = Arc::clone(&handle);
    let notif_task = tokio::spawn(async move {
        while let Some(notif) = notif_rx.recv().await {
            match notif.method.as_str() {
                "fleet/event" => {
                    let Some(task_id) = notif.params.get("task_id").and_then(Value::as_str) else {
                        continue;
                    };
                    let event = notif.params.get("event").cloned().unwrap_or(Value::Null);
                    let tasks = notif_state.tasks.lock().expect("tasks lock poisoned");
                    if let Some(entry) = tasks.get(task_id)
                        && entry.worker_id == notif_worker_id
                        && entry.worker_conn_id == conn_id
                        && entry.events.try_send(event).is_err()
                    {
                        entry.dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
                m if m == harness_core::fleet::proto::METHOD_AGENTS => {
                    notif_state.record_agents_snapshot(&notif_worker_id, conn_id, notif.params);
                }
                "fleet/exec_out" => {
                    notif_state.route_exec_out(&notif_worker_id, conn_id, &notif.params);
                }
                "shell/output" => {
                    notif_state.route_shell_output(&notif_worker_id, conn_id, &notif.params);
                }
                method @ ("tunnel/data" | "tunnel/credit" | "tunnel/close") => {
                    notif_state.route_worker_tunnel(conn_id, method, notif.params.clone());
                }
                "shell/exit" => {
                    notif_state.route_shell_exit(&notif_worker_id, conn_id, &notif.params);
                }
                "fleet/task_done" => {
                    let Some(task_id) = notif.params.get("task_id").and_then(Value::as_str) else {
                        continue;
                    };
                    if let Some(rem) = notif
                        .params
                        .get("acp_tasks")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok())
                    {
                        notif_handle.sync_health_acp_tasks(rem);
                    }
                    let mut tasks = notif_state.tasks.lock().expect("tasks lock poisoned");
                    if let Some(entry) = tasks.get_mut(task_id)
                        && entry.worker_id == notif_worker_id
                        && entry.worker_conn_id == conn_id
                        && let Some(done_tx) = entry.done.take()
                    {
                        if let Some(usage) = notif.params.get("usage") {
                            notif_state.rmm.record_prompt_usage(
                                &notif_worker_id,
                                &entry.token_id,
                                usage,
                            );
                        }
                        let _ = done_tx.send(notif.params);
                    }
                }
                "worker/interrupted_tasks" => {
                    let count = notif_state.mark_interrupted_tasks(
                        &notif_worker_id,
                        conn_id,
                        &notif.params,
                    );
                    if count > 0 {
                        eprintln!(
                            "[server] worker {} reported {count} interrupted task(s)",
                            notif_worker_id
                        );
                    }
                }
                "worker/goodbye" => {
                    let why = notif
                        .params
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("unspecified");
                    notif_handle.note_disconnect(&format!("goodbye ({why})"));
                    let _ = notif_kill.send(true);
                    break;
                }
                _ => {}
            }
        }
        notif_handle.note_disconnect("connection closed");
        let _ = notif_kill.send(true);
    });

    // 3. Heartbeat monitor.
    let hb_interval = state.cfg.heartbeat.max(Duration::from_millis(10));
    let ping_timeout = state.cfg.ping_timeout.max(Duration::from_millis(10));
    let max_missed = state.cfg.max_missed.max(1);
    let hb_handle = Arc::clone(&handle);
    let hb_kill = kill_tx.clone();
    let hb_inventory = Arc::clone(&state.inventory);
    let hb_rmm = Arc::clone(&state.rmm);
    let hb_worker_id = hello.id.clone();
    let hb_task = tokio::spawn(async move {
        let start = tokio::time::Instant::now() + hb_interval;
        let mut ticker = tokio::time::interval_at(start, hb_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let sent_at = Instant::now();
            let res = tokio::time::timeout(
                ping_timeout,
                hb_handle.rpc.request("ping", json!({ "ts": now_ms() })),
            )
            .await;

            match res {
                Ok(Ok(pong)) => {
                    hb_handle.missed_pings.store(0, Ordering::Relaxed);
                    if let Some(d) = pong.get("draining").and_then(Value::as_bool) {
                        hb_handle.draining.store(d, Ordering::Relaxed);
                    }
                    hb_handle.update_health_from_pong(&pong, now_ms());
                    hb_rmm.record_health(&hb_worker_id, &pong);
                    hb_inventory.touch(&hb_worker_id, now_unix_secs());
                    let rtt = sent_at.elapsed().as_millis().min((RTT_UNSET - 1) as u128) as u32;
                    hb_handle.rtt_ms.store(rtt, Ordering::Relaxed);
                }
                Ok(Err(_)) | Err(_) => {
                    let missed = hb_handle.missed_pings.fetch_add(1, Ordering::Relaxed) + 1;
                    if missed >= max_missed {
                        hb_handle.note_disconnect("heartbeat timeout");
                        let _ = hb_kill.send(true);
                        break;
                    }
                }
            }
        }
    });

    // Wait until goodbye, EOF, heartbeat failure, eviction, or registry kick sets kill = true.
    let mut kicked_by_registry = false;
    loop {
        if *kill_rx.borrow() {
            break;
        }
        if *reg_kill_rx.borrow() {
            kicked_by_registry = true;
            break;
        }
        tokio::select! {
            res = kill_rx.changed() => {
                if res.is_err() {
                    break;
                }
            }
            res = reg_kill_rx.changed() => {
                if res.is_err() || *reg_kill_rx.borrow() {
                    kicked_by_registry = true;
                    break;
                }
            }
        }
    }

    req_guard_task.abort();
    notif_task.abort();
    hb_task.abort();
    if kicked_by_registry {
        handle.note_disconnect("kicked by admin");
        abort.abort();
    }
    let disc_reason = handle
        .disc_reason
        .lock()
        .expect("disc lock poisoned")
        .clone()
        .unwrap_or_else(|| "connection closed".to_string());
    state
        .inventory
        .record_disconnect(&hello.id, &disc_reason, now_unix_secs());

    // Conditional cleanup: only remove this worker ID if our conn_id is still current.
    {
        let mut workers = state.workers.lock().expect("workers lock poisoned");
        if workers
            .get(&hello.id)
            .is_some_and(|cur| cur.conn_id == conn_id)
        {
            workers.remove(&hello.id);
        }
    }

    // Fail any tasks bound to this disconnected worker connection and drop their approvals.
    {
        let mut tasks = state.tasks.lock().expect("tasks lock poisoned");
        for (task_id, entry) in tasks.iter_mut() {
            if entry.worker_id == hello.id && entry.worker_conn_id == conn_id {
                for kill_tx in &entry.acp_kills {
                    let _ = kill_tx.send(true);
                }
                let _ = entry.first_slot.take();
                if let Some(done_tx) = entry.done.take() {
                    let _ = done_tx.send(json!({
                        "task_id": task_id,
                        "disconnected": true,
                        "stop_reason": "error",
                        "error": "worker disconnected",
                    }));
                }
            }
        }
        state
            .approvals
            .lock()
            .expect("approvals lock poisoned")
            .retain(|_, a| !(a.worker_id == hello.id && a.worker_conn_id == conn_id));
    }

    state.close_tunnels_of_worker_conn(conn_id);

    // Close any interactive shells bound to this disconnected worker connection.
    let dead_shells: Vec<ShellEntry> = {
        let mut shells = state.shells.lock().expect("shells lock poisoned");
        let ids: Vec<String> = shells
            .iter()
            .filter(|(_, e)| e.worker_id == hello.id && e.worker_conn_id == conn_id)
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| shells.remove(&id))
            .collect()
    };
    for entry in dead_shells {
        let ev = ShellEvent::Exit {
            code: None,
            reason: "worker disconnected".to_string(),
        };
        if let Some(tx) = entry.tx {
            let _ = tx.try_send(ev.clone());
        }
        for (_, vtx) in entry.viewers {
            let _ = vtx.try_send(ev.clone());
        }
    }

    Ok(())
}
