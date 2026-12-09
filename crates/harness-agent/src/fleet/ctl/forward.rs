use super::*;

/// Tunnel notifications for one forwarded connection, created by whichever side comes first
/// (the `tunnel/open` reply or the first event).
pub(super) type TunnelSlot = (
    mpsc::UnboundedSender<IncomingNotification>,
    Option<mpsc::UnboundedReceiver<IncomingNotification>>,
);
pub(super) type TunnelRoutes = Arc<std::sync::Mutex<HashMap<String, TunnelSlot>>>;

pub(super) fn tunnel_slot<T>(
    routes: &TunnelRoutes,
    id: &str,
    f: impl FnOnce(&mut TunnelSlot) -> T,
) -> T {
    let mut map = routes.lock().unwrap_or_else(|p| p.into_inner());
    let slot = map.entry(id.to_string()).or_insert_with(|| {
        let (tx, rx) = mpsc::unbounded_channel();
        (tx, Some(rx))
    });
    f(slot)
}

pub(super) async fn forward_one(
    rpc: RpcClient,
    routes: TunnelRoutes,
    stream: tokio::net::TcpStream,
    worker: String,
    port: u16,
) -> Result<()> {
    let reply = rpc
        .request(TUNNEL_OPEN, json!({ "worker": worker, "port": port }))
        .await?;
    let id = reply
        .get("tunnel_id")
        .and_then(Value::as_str)
        .context("server reply lacks tunnel_id")?
        .to_string();
    let mut events = tunnel_slot(&routes, &id, |slot| slot.1.take())
        .context("duplicate tunnel id from server")?;
    let (mut read, mut write) = stream.into_split();
    let mut buf = vec![0u8; TUNNEL_CHUNK_BYTES];
    let mut unacked: u64 = 0;
    let result = loop {
        let room = TUNNEL_CREDIT_WINDOW
            .saturating_sub(unacked)
            .min(TUNNEL_CHUNK_BYTES as u64) as usize;
        tokio::select! {
            n = read.read(&mut buf[..room]), if room > 0 => match n {
                Ok(0) | Err(_) => break Ok(()),
                Ok(n) => {
                    unacked += n as u64;
                    let params = json!({ "tunnel_id": id, "b64": b64_encode(&buf[..n]) });
                    if let Err(err) = rpc.notify(TUNNEL_DATA, params).await {
                        break Err(err);
                    }
                }
            },
            event = events.recv() => {
                let Some(event) = event else { break Ok(()) };
                match event.method.as_str() {
                    TUNNEL_DATA => {
                        let Some(data) = event.params.get("b64")
                            .and_then(Value::as_str)
                            .and_then(decode_tunnel_chunk)
                        else {
                            break Err(anyhow::anyhow!("invalid tunnel data"));
                        };
                        if write.write_all(&data).await.is_err() {
                            break Ok(());
                        }
                        let params = json!({ "tunnel_id": id, "bytes": data.len() });
                        if let Err(err) = rpc.notify(TUNNEL_CREDIT, params).await {
                            break Err(err);
                        }
                    }
                    TUNNEL_CREDIT => {
                        let n = event.params.get("bytes").and_then(Value::as_u64).unwrap_or(0);
                        unacked = unacked.saturating_sub(n);
                    }
                    _ => {
                        let reason = event.params.get("reason").and_then(Value::as_str);
                        eprintln!(
                            "[forward] closed: {}",
                            sanitize_terminal(reason.unwrap_or("closed"))
                        );
                        break Ok(());
                    }
                }
            }
        }
    };
    let _ = rpc.notify(TUNNEL_CLOSE, json!({ "tunnel_id": id })).await;
    routes.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
    result
}

/// Relays every connection accepted on `listener` to `worker:127.0.0.1:port` until the fleet
/// connection ends.
pub async fn forward_connections(
    rpc: RpcClient,
    mut notifications: mpsc::UnboundedReceiver<IncomingNotification>,
    listener: tokio::net::TcpListener,
    worker: String,
    port: u16,
) -> Result<()> {
    let routes: TunnelRoutes = Arc::default();
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted.context("accept failed")?;
                if connections.len() >= TUNNEL_MAX_PER_WORKER {
                    eprintln!("[forward] too many connections; dropping one");
                    continue;
                }
                let (rpc, routes, worker) = (rpc.clone(), Arc::clone(&routes), worker.clone());
                connections.spawn(async move {
                    if let Err(err) = forward_one(rpc, routes, stream, worker, port).await {
                        eprintln!("[forward] {}", with_hint(sanitize_terminal(&format!("{err:#}"))));
                    }
                });
            }
            notification = notifications.recv() => {
                let Some(notification) = notification else {
                    bail!("fleet server connection closed");
                };
                if let Some(id) = notification.params.get("tunnel_id").and_then(Value::as_str) {
                    let id = id.to_string();
                    tunnel_slot(&routes, &id, |slot| {
                        let _ = slot.0.send(notification);
                    });
                }
            }
            Some(_) = connections.join_next() => {}
        }
    }
}

/// `fleet forward <worker> <remote_port> [--local <port>]`. Listens on loopback only.
pub async fn run_fleet_forward(
    server: &str,
    token: Option<String>,
    tls: Option<crate::tls::TlsClientOptions>,
    worker: String,
    remote_port: u16,
    local: Option<u16>,
) -> i32 {
    let local = local.unwrap_or(remote_port);
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", local)).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!(
                "cannot listen on 127.0.0.1:{local}: {err} (fix: pick one with --local <port>)"
            );
            return EXIT_CTL_ERR;
        }
    };
    let bound = listener.local_addr().map_or(local, |a| a.port());
    let (rpc, notifications, _) = match connect_ctl(server, token, tls.as_ref()).await {
        Ok(c) => c,
        Err(err) => {
            eprintln!("{err:#}");
            return EXIT_CTL_ERR;
        }
    };
    println!("forwarding 127.0.0.1:{bound} -> {worker}:127.0.0.1:{remote_port} (Ctrl-C to stop)");
    tokio::select! {
        result = forward_connections(rpc, notifications, listener, worker, remote_port) => {
            if let Err(err) = result {
                eprintln!("{err:#}");
            }
            EXIT_CTL_ERR
        }
        _ = tokio::signal::ctrl_c() => EXIT_INTERRUPTED,
    }
}
