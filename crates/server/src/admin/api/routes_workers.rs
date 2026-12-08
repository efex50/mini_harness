use super::*;

pub(super) async fn dispatch(
    app: &Arc<AdminAppState>,
    req: &HttpRequest,
    peer: SocketAddr,
    identity: &AdminIdentity,
    actor: &AuditActor,
) -> Option<HttpResponse> {
    let method = req.method.as_str();
    let path = req.path.as_str();

    Some(match (method, path) {
        ("GET", "/api/overview") => HttpResponse::json(200, &app.core.overview()),
        ("GET", "/api/stats") => HttpResponse::json(200, &stats_document()),
        ("GET", "/api/connections") => {
            HttpResponse::json(200, &json!({ "connections": app.core.list_connections() }))
        }
        ("POST", p) if p.starts_with("/api/connections/") && p.ends_with("/disconnect") => {
            let Some(id_str) = strip_segment(p, "/api/connections/", "/disconnect") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            let Ok(conn_id) = id_str.parse::<u64>() else {
                return Some(HttpResponse::error_json(400, "invalid connection id"));
            };
            let disconnected = app.core.disconnect_connection(conn_id);
            HttpResponse::json(200, &json!({ "disconnected": disconnected }))
        }
        ("GET", "/api/workers") => HttpResponse::json(
            200,
            &json!({
                "server_version": env!("CARGO_PKG_VERSION"),
                "persistent": app.core.fleet.inventory.is_persistent(),
                "workers": visible_workers(app, identity),
            }),
        ),
        ("GET", "/api/workers/install-command") => handle_install_command(app, req, actor),
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/leases") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/leases") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            if identity.principal.level < AdminLevel::Admin {
                return Some(HttpResponse::error_json(
                    403,
                    "insufficient role: leases require admin",
                ));
            }
            let body: crate::fleet::LeaseGrantRequest = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(err) => {
                    return Some(HttpResponse::error_json(
                        400,
                        &format!("invalid lease request: {err}"),
                    ));
                }
            };
            // The lease owner is always the authenticated admin, never client supplied.
            let principal = format!("admin:{}", identity.principal.token_id);
            match app.core.grant_lease(id, principal, body).await {
                Ok(lease) => HttpResponse::json(201, &lease),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("DELETE", p) if p.starts_with("/api/workers/") && p.contains("/leases/") => {
            let Some((id, lease_id)) = p
                .strip_prefix("/api/workers/")
                .and_then(|rest| rest.split_once("/leases/"))
                .filter(|(id, lease)| {
                    !id.is_empty() && !id.contains('/') && !lease.is_empty() && !lease.contains('/')
                })
            else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            if identity.principal.level < AdminLevel::Admin {
                return Some(HttpResponse::error_json(
                    403,
                    "insufficient role: leases require admin",
                ));
            }
            match app.core.revoke_lease(id, lease_id).await {
                Ok(result) => HttpResponse::json(200, &result),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("PATCH", p) if p.starts_with("/api/workers/") && p.ends_with("/config") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/config") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            if identity.principal.level < AdminLevel::Admin {
                return Some(HttpResponse::error_json(
                    403,
                    "insufficient role: changing worker configuration requires admin",
                ));
            }
            let body: PatchWorkerConfigBody = if req.body.iter().all(u8::is_ascii_whitespace) {
                PatchWorkerConfigBody::default()
            } else {
                match serde_json::from_slice(&req.body) {
                    Ok(b) => b,
                    Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
                }
            };
            if let Some(tags) = &body.tags
                && let Err(msg) = validate_tag_list("tags", tags)
            {
                return Some(HttpResponse::error_json(400, &msg));
            }
            if let Some(max_tasks) = body.max_tasks
                && !(1..=64).contains(&max_tasks)
            {
                return Some(HttpResponse::error_json(400, "max_tasks must be 1..=64"));
            }
            let params = crate::fleet::proto::WorkerConfigureParams {
                permission: body.permission,
                allow_remote_shell: body.allow_remote_shell,
                allow_remote_upload: body.allow_remote_upload,
                allow_remote_control: body.allow_remote_control,
                max_tasks: body.max_tasks,
                tags: body.tags,
            };
            match app
                .core
                .configure_worker(id, serde_json::to_value(params).unwrap_or(Value::Null))
                .await
            {
                Ok(config) => HttpResponse::json(200, &json!({ "worker": id, "config": config })),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("PATCH", p) if p.starts_with("/api/workers/") => {
            let Some(id) = p
                .strip_prefix("/api/workers/")
                .filter(|id| !id.is_empty() && !id.contains('/'))
            else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            let body: PatchWorkerBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
            };
            if (body.extra_tags.is_some()
                || body.removed_tags.is_some()
                || body.approved_tags.is_some())
                && identity.principal.level < AdminLevel::Admin
            {
                return Some(HttpResponse::error_json(
                    403,
                    "insufficient role: changing worker tags requires admin",
                ));
            }
            if let Err(msg) = validate_patch_body(&body) {
                return Some(HttpResponse::error_json(400, &msg));
            }
            if (body.extra_tags.is_some()
                || body.removed_tags.is_some()
                || body.approved_tags.is_some())
                && !rmm_api::may_change_tags(app, identity, id, body.extra_tags.as_deref())
            {
                return Some(HttpResponse::error_json(
                    403,
                    "changing tags needs admin scope on both the old and the new tags",
                ));
            }
            let mut view = match app.core.patch_worker(
                id,
                body.extra_tags.as_deref(),
                body.removed_tags.as_deref(),
                body.notes.as_deref(),
            ) {
                Ok(Some(view)) => view,
                Ok(None) => return Some(HttpResponse::error_json(404, "worker not found")),
                Err(err) => return Some(HttpResponse::error_json(400, &format!("{err:#}"))),
            };
            if let Some(ref approved_tags) = body.approved_tags {
                match app
                    .core
                    .patch_worker_approved_tags(id, Some(approved_tags.as_slice()))
                {
                    Ok(Some(rec)) => {
                        view = app.core.worker_inventory_view(&rec);
                    }
                    Ok(None) => return Some(HttpResponse::error_json(404, "worker not found")),
                    Err(err) => return Some(HttpResponse::error_json(400, &format!("{err:#}"))),
                }
            }
            HttpResponse::json(200, &json!({ "worker": view }))
        }
        ("DELETE", p) if p.starts_with("/api/workers/") => {
            let Some(id) = p
                .strip_prefix("/api/workers/")
                .filter(|id| !id.is_empty() && !id.contains('/'))
            else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            match app.core.forget_worker(id) {
                Ok(()) => HttpResponse::json(200, &json!({ "forgotten": true })),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/approve") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/approve") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            match app
                .core
                .approve_worker_by(id, &identity.principal.token_name)
            {
                Ok((view, _)) => HttpResponse::json(200, &json!({ "worker": view })),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/reject") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/reject") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            match app
                .core
                .reject_worker_by(id, &identity.principal.token_name)
            {
                Ok(()) => HttpResponse::json(200, &json!({ "rejected": true })),
                Err((status, msg)) => HttpResponse::error_json(status, &msg),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/freeze") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/freeze") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            match app.core.freeze_worker_identity(id) {
                Ok(Some((rec, kicked))) => HttpResponse::json(
                    200,
                    &json!({
                        "worker": app.core.worker_inventory_view(&rec),
                        "kicked": kicked,
                    }),
                ),
                Ok(None) => HttpResponse::error_json(404, "worker not found"),
                Err(err) => HttpResponse::error_json(400, &format!("{err:#}")),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/unfreeze") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/unfreeze") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            match app.core.unfreeze_worker_identity(id) {
                Ok(Some(rec)) => HttpResponse::json(
                    200,
                    &json!({ "worker": app.core.worker_inventory_view(&rec) }),
                ),
                Ok(None) => HttpResponse::error_json(404, "worker not found"),
                Err(err) => HttpResponse::error_json(400, &format!("{err:#}")),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/revoke") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/revoke") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            match app.core.revoke_worker_identity(id) {
                Ok(Some((rec, kicked))) => HttpResponse::json(
                    200,
                    &json!({
                        "worker": app.core.worker_inventory_view(&rec),
                        "kicked": kicked,
                    }),
                ),
                Ok(None) => HttpResponse::error_json(404, "worker not found"),
                Err(err) => HttpResponse::error_json(400, &format!("{err:#}")),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/reactivate") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/reactivate") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            let body: ReactivateWorkerBody = if req.body.iter().all(u8::is_ascii_whitespace) {
                ReactivateWorkerBody::default()
            } else {
                match serde_json::from_slice(&req.body) {
                    Ok(b) => b,
                    Err(_) => return Some(HttpResponse::error_json(400, "invalid JSON body")),
                }
            };
            let ttl_secs = body.ttl_secs.unwrap_or(900);
            match app.core.create_reactivation_token(id, ttl_secs) {
                Ok(Some(created)) => {
                    let mut command = format!(
                        "mini_harness worker --server {} --activation-token {} --reactivate",
                        app.fleet_addr, created.secret
                    );
                    if app.fleet_tls {
                        command.push_str(" --tls");
                    }
                    HttpResponse::json(
                        201,
                        &json!({
                            "token": created.view,
                            "secret": created.secret,
                            "command": command,
                            "expires_at": created.view.expires_at,
                        }),
                    )
                }
                Ok(None) => HttpResponse::error_json(404, "worker not found"),
                Err(err) => HttpResponse::error_json(400, &format!("{err:#}")),
            }
        }
        ("POST", p) if p.starts_with("/api/workers/") && p.ends_with("/shell/ticket") => {
            let Some(id) = strip_segment(p, "/api/workers/", "/shell/ticket") else {
                return Some(HttpResponse::error_json(404, "not found"));
            };
            handle_shell_ticket(app, req, peer, id, identity)
        }
        _ => return None,
    })
}
