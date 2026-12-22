use super::*;

pub(super) enum ConnectionExit {
    Fatal(i32),
    Shutdown,
    Disconnected {
        reason: String,
        healthy_uptime: bool,
    },
}

pub(super) async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

pub(super) async fn wait_shutdown_flag(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Runs the persistent fleet worker daemon with automatic reconnect, heartbeat watchdog,
/// strict workspace/permission enforcement, and graceful signal shutdown.
pub async fn run_worker(mut cfg: WorkerConfig) -> anyhow::Result<i32> {
    if cfg.pair && cfg.tls.as_ref().is_none_or(|t| !t.is_enabled()) {
        anyhow::bail!("--pair requires TLS");
    }
    validate_worker_id(&cfg.id)?;
    if cfg.managed {
        apply_managed_file(&mut cfg);
    }
    let guard = WorkspaceGuard::new(cfg.cwd.clone(), cfg.allow_outside_workspace)?;
    let nonce = random_hex(16);
    let log = WorkerLog::new();
    let policy_host = PolicyHost::load(&cfg)?;
    if let Some(host) = &policy_host {
        wlog!(
            log,
            "local policy active serial={} audit={}",
            host.policy().serial,
            host.audit.path().display()
        );
    }

    let mut update_deadline: Option<Instant> = None;
    let pending_update_path = default_update_pending_path(&cfg);
    if let Ok(current_exe) = std::env::current_exe() {
        match crate::update::recover_pending(&pending_update_path, &current_exe) {
            Ok(crate::update::RecoveryOutcome::None) => {}
            Ok(crate::update::RecoveryOutcome::AwaitingCommit(p)) => {
                update_deadline = Some(Instant::now() + Duration::from_secs(90));
                wlog!(
                    log,
                    "update to {} is pending; commit after a healthy connection",
                    p.to
                );
            }
            Ok(crate::update::RecoveryOutcome::RolledBack { from, to }) => {
                wlog!(
                    log,
                    warn: "update {from} -> {to} did not become healthy; rolled back to {from}"
                );
            }
            Err(err) => wlog!(log, warn: "failed to recover pending update: {err:#}"),
        }
    }

    let desktop_host = DesktopHost::load(&cfg)?;
    desktop_host.purge();
    let purge_host = Arc::clone(&desktop_host);
    let purge_task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
            purge_host.purge();
        }
    });

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let signal_task = tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        let _ = shutdown_tx.send(true);
        wait_for_shutdown_signal().await;
        std::process::exit(130);
    });

    let mut pending_activation_token = cfg
        .activation_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let mut pending_rotate = cfg.rotate_key;
    let mut pending_reactivate = cfg.reactivate;
    let mut pending_pair = cfg.pair;
    let identity_path: Option<PathBuf> = cfg.identity_file.clone().or_else(|| {
        (pending_activation_token.is_some() || pending_rotate || pending_reactivate || pending_pair)
            .then(default_worker_identity_path)
    });

    let mut attempt: u32 = 0;
    let exit_code = loop {
        if *shutdown_rx.borrow() {
            break 0;
        }
        if cfg.managed {
            apply_managed_file(&mut cfg);
        }

        match run_worker_connection(
            &cfg,
            &guard,
            &nonce,
            &log,
            &mut shutdown_rx,
            identity_path.as_deref(),
            &mut pending_activation_token,
            &mut pending_rotate,
            &mut pending_reactivate,
            &mut pending_pair,
            policy_host.clone(),
            Arc::clone(&desktop_host),
        )
        .await
        {
            Ok(ConnectionExit::Fatal(code)) => break code,
            Ok(ConnectionExit::Shutdown) => break 0,
            Ok(ConnectionExit::Disconnected {
                reason,
                healthy_uptime,
            }) => {
                wlog!(log, warn: "disconnected: {reason}");
                if healthy_uptime {
                    attempt = 0;
                }
            }
            Err(err) => {
                wlog!(log, error: "connection error: {err:#}");
            }
        }

        // F8: a pending update that cannot establish a healthy connection within 90 s is
        // rolled back and the supervisor restarts the old binary (exit 75).
        if let Some(deadline) = update_deadline
            && Instant::now() >= deadline
        {
            match crate::update::read_pending(&pending_update_path) {
                Ok(Some(pending)) => {
                    if let Ok(current_exe) = std::env::current_exe() {
                        match crate::update::rollback(&pending_update_path, &current_exe, &pending)
                        {
                            Ok(()) => wlog!(
                                log,
                                warn: "update {} -> {} failed the health check; rolled back",
                                pending.from,
                                pending.to
                            ),
                            Err(err) => {
                                wlog!(log, error: "update rollback failed: {err:#}");
                            }
                        }
                    }
                    break 75;
                }
                Ok(None) => {
                    update_deadline = None;
                }
                Err(err) => wlog!(log, warn: "failed to read pending update: {err:#}"),
            }
        }

        let delay = backoff_delay(attempt).min(Duration::from_secs(60));
        attempt = attempt.saturating_add(1);
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = wait_shutdown_flag(&mut shutdown_rx) => break 0,
        }
    };

    signal_task.abort();
    purge_task.abort();
    Ok(exit_code)
}

pub(super) enum ChallengeOrWelcome {
    Challenge(AuthChallenge),
    Welcome(Welcome),
}

pub(super) async fn read_challenge_or_welcome<R: tokio::io::AsyncBufRead + Unpin>(
    buf_reader: &mut R,
) -> anyhow::Result<ChallengeOrWelcome> {
    let line = tokio::time::timeout(
        Duration::from_secs(10),
        read_line_capped(buf_reader, 64 * 1024),
    )
    .await
    .map_err(|_| anyhow!("timed out waiting for fleet auth challenge"))??
    .ok_or_else(|| anyhow!("fleet server closed connection during auth handshake"))?;
    let trimmed = line.trim();
    let first: FirstLine =
        serde_json::from_str(trimmed).context("invalid handshake JSON from fleet server")?;
    match first.msg_type.as_str() {
        "auth_challenge" => {
            let chal: AuthChallenge = serde_json::from_str(trimmed)
                .context("invalid auth_challenge JSON from fleet server")?;
            Ok(ChallengeOrWelcome::Challenge(chal))
        }
        "welcome" => {
            let welcome: Welcome =
                serde_json::from_str(trimmed).context("invalid welcome JSON from fleet server")?;
            Ok(ChallengeOrWelcome::Welcome(welcome))
        }
        other => anyhow::bail!("unexpected handshake message type `{other}`"),
    }
}

pub(super) async fn read_welcome<R: tokio::io::AsyncBufRead + Unpin>(
    buf_reader: &mut R,
) -> anyhow::Result<Welcome> {
    let welcome_line = tokio::time::timeout(
        Duration::from_secs(10),
        read_line_capped(buf_reader, 64 * 1024),
    )
    .await
    .map_err(|_| anyhow!("timed out waiting for fleet welcome handshake"))??
    .ok_or_else(|| anyhow!("fleet server closed connection during handshake"))?;

    serde_json::from_str(welcome_line.trim())
        .context("invalid welcome handshake JSON from fleet server")
}

pub(super) enum PairAckOrWelcome {
    Pending(PairPending),
    Welcome(Welcome),
}

pub(super) async fn read_pair_ack_or_welcome<R: tokio::io::AsyncBufRead + Unpin>(
    buf_reader: &mut R,
) -> anyhow::Result<PairAckOrWelcome> {
    let line = tokio::time::timeout(
        Duration::from_secs(10),
        read_line_capped(buf_reader, 64 * 1024),
    )
    .await
    .map_err(|_| anyhow!("timed out waiting for pair acknowledgement"))??
    .ok_or_else(|| anyhow!("fleet server closed connection during pair handshake"))?;
    let trimmed = line.trim();
    let first: FirstLine =
        serde_json::from_str(trimmed).context("invalid pair handshake JSON from fleet server")?;
    match first.msg_type.as_str() {
        "pair_pending" => {
            let pending: PairPending = serde_json::from_str(trimmed)
                .context("invalid pair_pending JSON from fleet server")?;
            Ok(PairAckOrWelcome::Pending(pending))
        }
        "welcome" => {
            let welcome: Welcome =
                serde_json::from_str(trimmed).context("invalid welcome JSON from fleet server")?;
            Ok(PairAckOrWelcome::Welcome(welcome))
        }
        other => anyhow::bail!("unexpected pair handshake message type `{other}`"),
    }
}

pub(super) async fn read_pair_welcome<R: tokio::io::AsyncBufRead + Unpin>(
    buf_reader: &mut R,
    shutdown_rx: &mut watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> anyhow::Result<Option<Welcome>> {
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            anyhow::bail!("timed out waiting for pairing approval");
        }
        let remaining = deadline.saturating_duration_since(now);
        let read_timeout = remaining.min(Duration::from_secs(PAIR_READ_TIMEOUT_SECS));

        let line = tokio::select! {
            _ = wait_shutdown_flag(shutdown_rx) => return Ok(None),
            res = tokio::time::timeout(read_timeout, read_line_capped(buf_reader, 64 * 1024)) => {
                res.map_err(|_| anyhow!("timed out waiting for pairing approval/keepalive"))??
                    .ok_or_else(|| anyhow!("fleet server closed connection while waiting for pairing approval"))?
            }
        };

        let trimmed = line.trim();
        let first: FirstLine =
            serde_json::from_str(trimmed).context("invalid pair wait JSON from fleet server")?;
        match first.msg_type.as_str() {
            "pair_wait" => continue,
            "welcome" => {
                let welcome: Welcome = serde_json::from_str(trimmed)
                    .context("invalid welcome JSON from fleet server")?;
                return Ok(Some(welcome));
            }
            other => anyhow::bail!("unexpected pair wait message type `{other}`"),
        }
    }
}

pub(super) async fn write_json_line<W: tokio::io::AsyncWriteExt + Unpin, T: serde::Serialize>(
    writer: &mut W,
    msg: &T,
) -> anyhow::Result<()> {
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_worker_connection(
    cfg: &WorkerConfig,
    guard: &WorkspaceGuard,
    nonce: &str,
    log: &WorkerLog,
    shutdown_rx: &mut watch::Receiver<bool>,
    identity_path: Option<&Path>,
    pending_activation_token: &mut Option<String>,
    pending_rotate: &mut bool,
    pending_reactivate: &mut bool,
    pending_pair: &mut bool,
    policy_host: Option<Arc<PolicyHost>>,
    desktop_host: Arc<DesktopHost>,
) -> anyhow::Result<ConnectionExit> {
    let transport = tokio::select! {
        res = crate::tls::connect_stream(&cfg.server, cfg.tls.as_ref()) => {
            res.with_context(|| format!("failed to connect to fleet server `{}`", cfg.server))?
        }
        _ = wait_shutdown_flag(shutdown_rx) => return Ok(ConnectionExit::Shutdown),
    };
    let (reader, mut writer) = tokio::io::split(transport);
    let mut buf_reader = BufReader::new(reader);

    let caps = WorkerCaps {
        tools: advertised_tools(cfg),
        prompt: cfg!(feature = "acp") && cfg.allow_prompt,
        max_tasks: cfg.max_tasks,
        max_inflight: cfg.max_inflight,
        control: cfg.allow_remote_control,
        exec_stream: true,
        shell_pty: cfg.allow_remote_shell && cfg!(all(unix, feature = "shell-pty")),
        shell_reattach: cfg.allow_remote_shell && cfg!(all(unix, feature = "shell-pty")),
        introspect: true,
        // Ask-mode exec approvals are forwarded to the F18 queue by both the full worker and
        // worker-lite, so advertise the capability whenever the effective mode is ask.
        remote_approval: cfg.permission == PermissionMode::Ask,
        sessions: cfg!(feature = "acp") && cfg.persist_history,
        files: true,
        upload: cfg.allow_remote_upload,
        ed25519_auth: true,
        configure: cfg.managed,
        subdir: true,
        scoped_tool_call: true,
        scope: cfg!(feature = "acp"),
        skills: cfg!(feature = "acp"),
        tg_relay: cfg!(feature = "acp"),
        knowledge_relay: cfg!(feature = "acp"),
        probe_subdir: true,
        confined: cfg!(feature = "acp") && harness_core::tools::shell::bwrap_caps().await.available,
        backends: installed_backends(),
        pre_approved_exec: true,
        task_steer: cfg!(feature = "acp") && cfg.allow_prompt,
    };

    let make_hello = |token: Option<String>,
                      id: String,
                      auth_mode: Option<&str>,
                      pubkey: Option<String>,
                      new_pubkey: Option<String>,
                      worker_name: Option<String>| WorkerHello {
        msg_type: "worker_hello".to_string(),
        proto: FLEET_PROTO_VERSION,
        token,
        id,
        nonce: nonce.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        hostname: read_hostname_raw(),
        cwd: guard.root().to_string_lossy().into_owned(),
        tags: cfg.tags.clone(),
        permission: cfg.permission.to_string(),
        allow_outside_workspace: cfg.allow_outside_workspace,
        caps: caps.clone(),
        auth_mode: auth_mode.map(ToString::to_string),
        pubkey,
        new_pubkey,
        worker_name,
    };

    let mut effective_worker_id = cfg.id.clone();
    let welcome = if let Some(id_path) = identity_path {
        let existing_cred = if *pending_reactivate {
            None
        } else {
            load_credential_file(id_path)?
        };

        if let Some(cred) = existing_cred {
            if *pending_pair && cred.server != cfg.server {
                wlog!(
                    log,
                    error: "existing worker identity at {} is bound to server `{}` (not `{}`); refusing to reuse for --pair",
                    id_path.display(),
                    cred.server,
                    cfg.server
                );
                return Ok(ConnectionExit::Fatal(2));
            }
            effective_worker_id = cred.worker_id.clone();
            if *pending_rotate {
                let (new_pkcs8, new_pub) = generate_ed25519_keypair()?;
                let new_pkcs8_b64 = b64_encode(&new_pkcs8);
                let new_pub_b64 = b64_encode(&new_pub);
                let hello = make_hello(
                    None,
                    cred.worker_id.clone(),
                    Some(WORKER_AUTH_ROTATE),
                    Some(cred.pubkey_b64.clone()),
                    Some(new_pub_b64.clone()),
                    cfg.worker_name.clone(),
                );
                write_json_line(&mut writer, &hello).await?;

                match read_challenge_or_welcome(&mut buf_reader).await? {
                    ChallengeOrWelcome::Welcome(w) => w,
                    ChallengeOrWelcome::Challenge(chal) => {
                        let sig = sign_auth_challenge(
                            &cred.pkcs8_b64,
                            &cred.worker_id,
                            &chal.challenge,
                            nonce,
                            Some(&new_pub_b64),
                        )?;
                        write_json_line(
                            &mut writer,
                            &AuthResponse {
                                msg_type: "auth_response".to_string(),
                                signature: sig,
                            },
                        )
                        .await?;
                        let w = read_welcome(&mut buf_reader).await?;
                        if w.ok {
                            let new_cred = WorkerCredentialFile {
                                version: WORKER_CREDENTIAL_VERSION,
                                worker_id: cred.worker_id.clone(),
                                server: cfg.server.clone(),
                                pkcs8_b64: new_pkcs8_b64,
                                pubkey_b64: new_pub_b64,
                                created_at: now_ms() / 1000,
                            };
                            save_credential_file(id_path, &new_cred)?;
                            *pending_rotate = false;
                        }
                        w
                    }
                }
            } else {
                let hello = make_hello(
                    None,
                    cred.worker_id.clone(),
                    Some(WORKER_AUTH_ED25519),
                    Some(cred.pubkey_b64.clone()),
                    None,
                    cfg.worker_name.clone(),
                );
                write_json_line(&mut writer, &hello).await?;

                let w = match read_challenge_or_welcome(&mut buf_reader).await? {
                    ChallengeOrWelcome::Welcome(w) => w,
                    ChallengeOrWelcome::Challenge(chal) => {
                        let sig = sign_auth_challenge(
                            &cred.pkcs8_b64,
                            &cred.worker_id,
                            &chal.challenge,
                            nonce,
                            None,
                        )?;
                        write_json_line(
                            &mut writer,
                            &AuthResponse {
                                msg_type: "auth_response".to_string(),
                                signature: sig,
                            },
                        )
                        .await?;
                        read_welcome(&mut buf_reader).await?
                    }
                };
                if w.ok {
                    *pending_pair = false;
                }
                w
            }
        } else if let Some(act_tok) = pending_activation_token.as_ref() {
            let (pkcs8, pubkey) = generate_ed25519_keypair()?;
            let pkcs8_b64 = b64_encode(&pkcs8);
            let pub_b64 = b64_encode(&pubkey);
            let hello = make_hello(
                Some(act_tok.clone()),
                cfg.id.clone(),
                Some(WORKER_AUTH_ACTIVATE),
                Some(pub_b64.clone()),
                None,
                cfg.worker_name.clone().or_else(|| Some(cfg.id.clone())),
            );
            write_json_line(&mut writer, &hello).await?;

            match read_challenge_or_welcome(&mut buf_reader).await? {
                ChallengeOrWelcome::Welcome(w) => w,
                ChallengeOrWelcome::Challenge(chal) => {
                    let sig = sign_auth_challenge(
                        &pkcs8_b64,
                        "__activate__",
                        &chal.challenge,
                        nonce,
                        None,
                    )?;
                    write_json_line(
                        &mut writer,
                        &AuthResponse {
                            msg_type: "auth_response".to_string(),
                            signature: sig,
                        },
                    )
                    .await?;
                    let w = read_welcome(&mut buf_reader).await?;
                    if let Some(ref assigned_id) = w.worker_id
                        && (w.ok || w.error.as_deref() == Some("pending_approval"))
                    {
                        let cred = WorkerCredentialFile {
                            version: WORKER_CREDENTIAL_VERSION,
                            worker_id: assigned_id.clone(),
                            server: cfg.server.clone(),
                            pkcs8_b64,
                            pubkey_b64: pub_b64,
                            created_at: now_ms() / 1000,
                        };
                        save_credential_file(id_path, &cred)?;
                        remove_activation_token_file(cfg, log);
                        *pending_activation_token = None;
                        *pending_reactivate = false;
                        effective_worker_id = assigned_id.clone();
                    }
                    w
                }
            }
        } else if *pending_pair {
            if cfg.tls.as_ref().is_some_and(|t| t.insecure_skip_verify) {
                wlog!(
                    log,
                    warn: "pairing with --tls-insecure; verify the key fingerprint on the server carefully"
                );
            }
            let (pkcs8, pubkey) = generate_ed25519_keypair()?;
            let pkcs8_b64 = b64_encode(&pkcs8);
            let pub_b64 = b64_encode(&pubkey);
            let local_fp = pubkey_fingerprint_from_b64(&pub_b64)?;
            let hello = make_hello(
                None,
                cfg.id.clone(),
                Some(WORKER_AUTH_PAIR),
                Some(pub_b64.clone()),
                None,
                cfg.worker_name.clone().or_else(|| Some(cfg.id.clone())),
            );
            write_json_line(&mut writer, &hello).await?;

            match read_challenge_or_welcome(&mut buf_reader).await? {
                ChallengeOrWelcome::Welcome(w) => w,
                ChallengeOrWelcome::Challenge(chal) => {
                    let sig = sign_auth_challenge(
                        &pkcs8_b64,
                        PAIR_AUTH_TRANSCRIPT_ID,
                        &chal.challenge,
                        nonce,
                        None,
                    )?;
                    write_json_line(
                        &mut writer,
                        &AuthResponse {
                            msg_type: "auth_response".to_string(),
                            signature: sig,
                        },
                    )
                    .await?;
                    match read_pair_ack_or_welcome(&mut buf_reader).await? {
                        PairAckOrWelcome::Welcome(w) => w,
                        PairAckOrWelcome::Pending(pending) => {
                            if !constant_time_eq(
                                pending.fingerprint.as_bytes(),
                                local_fp.as_bytes(),
                            ) {
                                wlog!(
                                    log,
                                    error: "server returned mismatched key fingerprint during pairing (expected {}, got {}); aborting",
                                    local_fp,
                                    pending.fingerprint
                                );
                                return Ok(ConnectionExit::Fatal(2));
                            }
                            eprintln!(
                                "Pair code: {} | Key fingerprint: {} — Approve in Telegram or Admin Web UI",
                                pending.pair_code, pending.fingerprint
                            );
                            wlog!(
                                log,
                                "pairing pending: code={} fingerprint={} expires_in={}s",
                                pending.pair_code,
                                pending.fingerprint,
                                pending.expires_in_secs
                            );
                            let wait_secs =
                                pending.expires_in_secs.clamp(60, PAIR_CODE_TTL_SECS) + 30;
                            let deadline =
                                tokio::time::Instant::now() + Duration::from_secs(wait_secs);
                            let Some(w) =
                                read_pair_welcome(&mut buf_reader, shutdown_rx, deadline).await?
                            else {
                                return Ok(ConnectionExit::Shutdown);
                            };
                            if w.ok {
                                let Some(assigned_id) = w.worker_id.clone() else {
                                    wlog!(log, error: "pair welcome missing worker_id");
                                    return Ok(ConnectionExit::Fatal(2));
                                };
                                let cred = WorkerCredentialFile {
                                    version: WORKER_CREDENTIAL_VERSION,
                                    worker_id: assigned_id.clone(),
                                    server: cfg.server.clone(),
                                    pkcs8_b64,
                                    pubkey_b64: pub_b64,
                                    created_at: now_ms() / 1000,
                                };
                                save_credential_file(id_path, &cred)?;
                                *pending_pair = false;
                                *pending_reactivate = false;
                                effective_worker_id = assigned_id;
                            }
                            w
                        }
                    }
                }
            }
        } else if *pending_rotate {
            wlog!(
                log,
                error: "cannot rotate key: no worker identity file at {}",
                id_path.display()
            );
            return Ok(ConnectionExit::Fatal(2));
        } else if *pending_reactivate {
            wlog!(log, error: "--reactivate requires --activation-token");
            return Ok(ConnectionExit::Fatal(2));
        } else {
            wlog!(
                log,
                error: "{}",
                with_hint(format!(
                    "no worker identity file at {} and no --activation-token provided",
                    id_path.display()
                ))
            );
            return Ok(ConnectionExit::Fatal(2));
        }
    } else {
        let hello = make_hello(
            cfg.token.clone(),
            cfg.id.clone(),
            None,
            None,
            None,
            cfg.worker_name.clone(),
        );
        write_json_line(&mut writer, &hello).await?;
        read_welcome(&mut buf_reader).await?
    };

    if welcome.msg_type != "welcome" {
        return Ok(ConnectionExit::Disconnected {
            reason: format!("unexpected handshake message type `{}`", welcome.msg_type),
            healthy_uptime: false,
        });
    }
    if !welcome.ok {
        return match welcome.error.as_deref() {
            Some("unauthorized") => {
                let msg = format!(
                    "authentication failed (unauthorized): {}",
                    welcome
                        .message
                        .as_deref()
                        .unwrap_or("server rejected the credentials")
                );
                wlog!(log, error: "{}", with_hint(msg));
                Ok(ConnectionExit::Fatal(2))
            }
            Some("invalid hello") | Some("proto_unsupported") => {
                wlog!(
                    log,
                    error: "fatal handshake error: {}",
                    welcome.message.as_deref().unwrap_or("invalid hello")
                );
                Ok(ConnectionExit::Fatal(4))
            }
            Some("id_conflict") => Ok(ConnectionExit::Disconnected {
                reason: "worker id conflict; retrying".to_string(),
                healthy_uptime: false,
            }),
            Some("worker_frozen") => {
                wlog!(
                    log,
                    warn: "worker identity `{}` is frozen; retrying",
                    effective_worker_id
                );
                Ok(ConnectionExit::Disconnected {
                    reason: welcome
                        .message
                        .unwrap_or_else(|| "worker identity is frozen".to_string()),
                    healthy_uptime: false,
                })
            }
            Some("pending_approval") => {
                wlog!(
                    log,
                    warn: "waiting for admin approval (worker id `{}` is pending); retrying",
                    effective_worker_id
                );
                Ok(ConnectionExit::Disconnected {
                    reason: welcome
                        .message
                        .unwrap_or_else(|| "worker is waiting for admin approval".to_string()),
                    healthy_uptime: false,
                })
            }
            Some(
                code @ ("tls_required" | "pair_denied" | "pair_expired" | "pair_already_pending"),
            ) => {
                let detail = welcome.message.as_deref().unwrap_or(code);
                wlog!(log, error: "pairing failed ({code}): {detail}");
                Ok(ConnectionExit::Fatal(2))
            }
            Some("rate_limited") if *pending_pair => {
                let detail = welcome.message.as_deref().unwrap_or("pairing rate limited");
                wlog!(log, error: "pairing failed (rate_limited): {detail}");
                Ok(ConnectionExit::Fatal(2))
            }
            other => {
                let code = other.unwrap_or("unknown error");
                let detail = welcome.message.as_deref().unwrap_or(code);
                let reason = with_hint(format!("handshake rejected ({code}): {detail}"));
                wlog!(log, error: "{reason}");
                Ok(ConnectionExit::Disconnected {
                    reason,
                    healthy_uptime: false,
                })
            }
        };
    }

    // The one-time token is no longer needed after a successful handshake.
    remove_activation_token_file(cfg, log);
    let connected_id = welcome
        .worker_id
        .clone()
        .unwrap_or_else(|| effective_worker_id.clone());
    wlog!(log, "connected to {} as {}", cfg.server, connected_id);

    // F8: the new binary proved it can start and authenticate; drop the rollback backup.
    if let Ok(current_exe) = std::env::current_exe() {
        match crate::update::commit_pending(&default_update_pending_path(cfg), &current_exe) {
            Ok(true) => wlog!(log, "pending update committed after a healthy connection"),
            Ok(false) => {}
            Err(err) => wlog!(log, warn: "failed to commit pending update: {err:#}"),
        }
    }

    let up_since = Instant::now();
    let heartbeat_secs = welcome.heartbeat_secs.unwrap_or(15);
    let watchdog_timeout = Duration::from_secs(heartbeat_secs.saturating_mul(3).max(15));

    let (rpc, mut req_rx, mut notif_rx) =
        RpcClient::spawn_with_limit(buf_reader, writer, 4 * 1024 * 1024);
    let mut runtime_cfg = cfg.clone();
    runtime_cfg.id = connected_id;
    let running_tasks = RunningTaskStore::new(default_running_tasks_path(cfg));
    let runtime = WorkerRuntime::with_log(
        runtime_cfg,
        guard.clone(),
        rpc.clone(),
        log.clone(),
        policy_host,
        desktop_host,
        running_tasks.clone(),
    );

    // F24: report tasks left over from a previous crash/restart, then clear the journal.
    let leftover = running_tasks.load();
    if !leftover.is_empty() {
        let count = leftover.len();
        match rpc
            .notify(
                "worker/interrupted_tasks",
                json!({ "reason": "restart", "tasks": leftover }),
            )
            .await
        {
            Ok(()) => {
                if let Err(err) = running_tasks.clear() {
                    wlog!(log, warn: "failed to clear running tasks journal: {err:#}");
                }
                wlog!(log, warn: "reported {count} interrupted task(s) after restart");
            }
            Err(err) => {
                wlog!(log, warn: "failed to report interrupted tasks: {err:#}");
            }
        }
    }

    let mut exit_rx = runtime.exit_tx.subscribe();
    #[cfg(feature = "acp")]
    let mut tg_rx = runtime.tg_rx.lock().await.take();
    #[cfg(not(feature = "acp"))]
    let mut tg_rx = ();
    #[cfg(feature = "acp")]
    let mut kb_rx = runtime.kb_rx.lock().await.take();
    #[cfg(not(feature = "acp"))]
    let mut kb_rx = ();
    #[cfg(feature = "acp")]
    let mut bug_rx = runtime.bug_rx.lock().await.take();
    #[cfg(not(feature = "acp"))]
    let mut bug_rx = ();

    let disconnect_reason = loop {
        let elapsed = runtime.last_ping.lock().await.elapsed();
        let remaining = watchdog_timeout.saturating_sub(elapsed);
        if remaining.is_zero() {
            break "heartbeat watchdog expired".to_string();
        }

        tokio::select! {
            maybe_req = req_rx.recv() => {
                let Some(req) = maybe_req else {
                    break "RPC stream closed".to_string();
                };
                let rt = Arc::clone(&runtime);
                tokio::spawn(async move {
                    rt.handle_request(req).await;
                });
            }
            maybe_notif = notif_rx.recv() => {
                let Some(notif) = maybe_notif else {
                    break "RPC notification channel closed".to_string();
                };
                runtime.handle_notification(notif).await;
            }
            tg_params = recv_tg_send(&mut tg_rx) => {
                #[cfg(feature = "acp")]
                {
                    let rpc_c = rpc.clone();
                    let pending_c = Arc::clone(&runtime.tg_pending);
                    let log_c = log.clone();
                    tokio::spawn(async move {
                        tg_relay::dispatch_tg_send(&rpc_c, &pending_c, &log_c, tg_params).await;
                    });
                }
                #[cfg(not(feature = "acp"))]
                match tg_params {}
            }
            kb_params = recv_knowledge_call(&mut kb_rx) => {
                #[cfg(feature = "acp")]
                {
                    let rpc_c = rpc.clone();
                    let pending_c = Arc::clone(&runtime.kb_pending);
                    let log_c = log.clone();
                    tokio::spawn(async move {
                        knowledge_relay::dispatch_knowledge_call(&rpc_c, &pending_c, &log_c, kb_params).await;
                    });
                }
                #[cfg(not(feature = "acp"))]
                match kb_params {}
            }
            bug_params = recv_bug_report(&mut bug_rx) => {
                #[cfg(feature = "acp")]
                {
                    let rpc_c = rpc.clone();
                    let pending_c = Arc::clone(&runtime.bug_pending);
                    let log_c = log.clone();
                    tokio::spawn(async move {
                        bug_relay::dispatch_bug_report(&rpc_c, &pending_c, &log_c, bug_params).await;
                    });
                }
                #[cfg(not(feature = "acp"))]
                match bug_params {}
            }
            _ = tokio::time::sleep(remaining) => {
                if runtime.last_ping.lock().await.elapsed() >= watchdog_timeout {
                    break "heartbeat watchdog expired".to_string();
                }
            }
            res = exit_rx.changed() => {
                if res.is_ok() && let Some(code) = *exit_rx.borrow() {
                    runtime.cancel_all_and_drain(Duration::from_secs(5)).await;
                    if let Err(err) = rpc
                        .notify("worker/goodbye", json!({ "reason": "remote_control" }))
                        .await
                    {
                        wlog!(log, warn: "failed to send worker/goodbye: {err:#}");
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    return Ok(if code == 0 {
                        ConnectionExit::Shutdown
                    } else {
                        ConnectionExit::Fatal(code)
                    });
                }
            }
            _ = wait_shutdown_flag(shutdown_rx) => {
                runtime.cancel_all_and_drain(Duration::from_secs(5)).await;
                if let Err(err) = rpc
                    .notify("worker/goodbye", json!({ "reason": "signal" }))
                    .await
                {
                    wlog!(log, warn: "failed to send worker/goodbye: {err:#}");
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                return Ok(ConnectionExit::Shutdown);
            }
        }
    };

    runtime.cancel_all_and_drain(Duration::from_secs(1)).await;
    Ok(ConnectionExit::Disconnected {
        reason: disconnect_reason,
        healthy_uptime: up_since.elapsed() >= Duration::from_secs(60),
    })
}

#[cfg(feature = "acp")]
async fn recv_tg_send(rx: &mut Option<mpsc::UnboundedReceiver<TgSendParams>>) -> TgSendParams {
    match rx {
        Some(r) => match r.recv().await {
            Some(p) => p,
            None => {
                *rx = None;
                std::future::pending().await
            }
        },
        None => std::future::pending().await,
    }
}

#[cfg(not(feature = "acp"))]
async fn recv_tg_send(_rx: &mut ()) -> std::convert::Infallible {
    std::future::pending().await
}

#[cfg(feature = "acp")]
async fn recv_knowledge_call(
    rx: &mut Option<mpsc::UnboundedReceiver<harness_core::fleet::proto::KnowledgeCallParams>>,
) -> harness_core::fleet::proto::KnowledgeCallParams {
    match rx {
        Some(r) => match r.recv().await {
            Some(p) => p,
            None => {
                *rx = None;
                std::future::pending().await
            }
        },
        None => std::future::pending().await,
    }
}

#[cfg(not(feature = "acp"))]
async fn recv_knowledge_call(_rx: &mut ()) -> std::convert::Infallible {
    std::future::pending().await
}

#[cfg(feature = "acp")]
async fn recv_bug_report(
    rx: &mut Option<mpsc::UnboundedReceiver<harness_core::fleet::proto::BugReportCallParams>>,
) -> harness_core::fleet::proto::BugReportCallParams {
    match rx {
        Some(r) => match r.recv().await {
            Some(p) => p,
            None => {
                *rx = None;
                std::future::pending().await
            }
        },
        None => std::future::pending().await,
    }
}

#[cfg(not(feature = "acp"))]
async fn recv_bug_report(_rx: &mut ()) -> std::convert::Infallible {
    std::future::pending().await
}
