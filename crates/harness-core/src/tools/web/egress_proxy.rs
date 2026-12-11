//! Per-session HTTP `CONNECT` proxy on a Unix socket: the only way out of the browser
//! container, which runs with `--network=none`.
//!
//! The proxy resolves names itself and applies the SSRF rules of [`super::ssrf`] to every
//! connection. TLS stays end to end; only the destination is policed.

use std::time::Duration;

pub const EGRESS_MAX_CONNECTIONS: usize = 64;
pub const EGRESS_SESSION_BYTES: u64 = 300 * 1024 * 1024;
pub const EGRESS_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct EgressProxyOptions {
    /// Also permit `CONNECT host:80`.
    pub allow_port_80: bool,
    pub max_connections: usize,
    /// Both directions of every connection of the session together.
    pub max_bytes: u64,
    pub idle_timeout: Duration,
    /// Unit tests connect from the proxy's own uid; production builds always refuse that.
    #[cfg(test)]
    pub(crate) allow_same_uid_for_test: bool,
}

impl Default for EgressProxyOptions {
    fn default() -> Self {
        Self {
            allow_port_80: false,
            max_connections: EGRESS_MAX_CONNECTIONS,
            max_bytes: EGRESS_SESSION_BYTES,
            idle_timeout: EGRESS_IDLE_TIMEOUT,
            #[cfg(test)]
            allow_same_uid_for_test: false,
        }
    }
}

#[cfg(unix)]
pub use unix::EgressProxyHandle;

#[cfg(unix)]
mod unix {
    use std::future::Future;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use anyhow::{Context, bail};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::{TcpStream, UnixListener, UnixStream};
    use tokio::sync::Semaphore;
    use tokio::task::{JoinHandle, JoinSet};

    use super::EgressProxyOptions;
    use crate::httpc::Url;
    use crate::tools::web::ssrf::{resolve_pinned, validate_public_host};

    const HEAD_MAX_BYTES: usize = 8 * 1024;
    const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

    /// The only legitimate client is the browser container, whose user maps to a subordinate
    /// uid. A peer with our own uid is some other host process (for instance a shell tool)
    /// trying to borrow the way out. An unreadable credential is refused too.
    fn peer_allowed(stream: &UnixStream, options: &EgressProxyOptions) -> bool {
        #[cfg(test)]
        if options.allow_same_uid_for_test {
            return true;
        }
        #[cfg(not(test))]
        let _ = options;
        // SAFETY: geteuid has no preconditions.
        let host_uid = unsafe { libc::geteuid() };
        stream.peer_cred().is_ok_and(|cred| cred.uid() != host_uid)
    }

    struct Shared {
        options: EgressProxyOptions,
        used: AtomicU64,
    }

    /// Running proxy. Dropping it closes every connection and removes the socket.
    pub struct EgressProxyHandle {
        socket: PathBuf,
        accept: JoinHandle<()>,
        shared: Arc<Shared>,
    }

    impl Drop for EgressProxyHandle {
        fn drop(&mut self) {
            // The accept task owns the connection tasks, so they are aborted with it.
            self.accept.abort();
            let _ = std::fs::remove_file(&self.socket);
        }
    }

    async fn dial_pinned(host: String, port: u16) -> anyhow::Result<TcpStream> {
        let url = Url {
            https: true,
            host,
            port,
            target: "/".to_string(),
        };
        let target = resolve_pinned(&url).await?;
        tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(target.addr))
            .await
            .context("connect timed out")?
            .context("connect failed")
    }

    impl EgressProxyHandle {
        /// Binds `socket`, which must not exist yet.
        pub fn start(socket: &Path, options: EgressProxyOptions) -> anyhow::Result<Self> {
            Self::start_with_dialer(socket, options, dial_pinned)
        }

        pub(super) fn start_with_dialer<F, Fut>(
            socket: &Path,
            options: EgressProxyOptions,
            dial: F,
        ) -> anyhow::Result<Self>
        where
            F: Fn(String, u16) -> Fut + Send + Sync + 'static,
            Fut: Future<Output = anyhow::Result<TcpStream>> + Send + 'static,
        {
            let listener = UnixListener::bind(socket).context("failed to bind egress socket")?;
            // The container user maps to a subordinate uid, so the socket must be world
            // writable; the containing directory limits who can reach it on the host.
            std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o666))
                .context("failed to set egress socket permissions")?;
            let slots = Arc::new(Semaphore::new(options.max_connections));
            let shared = Arc::new(Shared {
                options,
                used: AtomicU64::new(0),
            });
            let dial = Arc::new(dial);
            let state = shared.clone();
            let accept = tokio::spawn(async move {
                let mut connections = JoinSet::new();
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    };
                    while connections.try_join_next().is_some() {}
                    let Ok(permit) = slots.clone().try_acquire_owned() else {
                        let _ = stream.try_write(b"HTTP/1.1 503 Service Unavailable\r\n\r\n");
                        continue;
                    };
                    let allowed = peer_allowed(&stream, &state.options);
                    let (state, dial) = (state.clone(), dial.clone());
                    connections.spawn(async move {
                        let _permit = permit;
                        let served = if allowed {
                            handle(&mut stream, &state, &*dial).await
                        } else {
                            refuse(&mut stream, "403 Forbidden").await
                        };
                        if let Err(err) = served {
                            tracing::debug!("egress connection closed: {err}");
                        }
                    });
                }
            });
            Ok(Self {
                socket: socket.to_path_buf(),
                accept,
                shared,
            })
        }

        pub fn socket_path(&self) -> &Path {
            &self.socket
        }

        pub fn bytes_used(&self) -> u64 {
            self.shared.used.load(Ordering::Relaxed)
        }
    }

    /// `CONNECT host:port HTTP/1.x`, IPv6 hosts in brackets.
    fn parse_connect(line: &str) -> Option<(&str, u16)> {
        let mut parts = line.split(' ');
        let (method, authority, version) = (parts.next()?, parts.next()?, parts.next()?);
        if method != "CONNECT" || !version.starts_with("HTTP/1.") || parts.next().is_some() {
            return None;
        }
        let (host, port) = authority.rsplit_once(':')?;
        let host = match host.strip_prefix('[') {
            Some(v6) => v6.strip_suffix(']')?,
            None if host.contains(':') => return None,
            None => host,
        };
        Some((host, port.parse().ok()?))
    }

    /// Returns the request head and whatever was read past it.
    async fn read_head(stream: &mut UnixStream) -> anyhow::Result<(String, Vec<u8>)> {
        let mut data = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                let rest = data.split_off(end + 4);
                return Ok((String::from_utf8_lossy(&data).into_owned(), rest));
            }
            if data.len() >= HEAD_MAX_BYTES {
                bail!("request head too large");
            }
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                bail!("closed before the request head");
            }
            data.extend_from_slice(&buf[..n]);
        }
    }

    async fn refuse(stream: &mut UnixStream, status: &str) -> anyhow::Result<()> {
        let reply = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        stream.write_all(reply.as_bytes()).await?;
        stream.shutdown().await?;
        bail!("refused: {status}");
    }

    fn charge(shared: &Shared, bytes: usize) -> anyhow::Result<()> {
        let bytes = bytes as u64;
        let before = shared.used.fetch_add(bytes, Ordering::Relaxed);
        if before.saturating_add(bytes) > shared.options.max_bytes {
            bail!("session byte budget exhausted");
        }
        Ok(())
    }

    /// Copies one direction. The connection is idle only when neither direction moved data.
    async fn pump<R, W>(
        mut reader: R,
        mut writer: W,
        shared: &Shared,
        started: Instant,
        last_activity_ms: &AtomicU64,
    ) -> anyhow::Result<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let idle = shared.options.idle_timeout;
        let now_ms = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let n = match tokio::time::timeout(idle, reader.read(&mut buf)).await {
                Ok(read) => read?,
                Err(_) => {
                    let quiet = now_ms().saturating_sub(last_activity_ms.load(Ordering::Relaxed));
                    if u128::from(quiet) >= idle.as_millis() {
                        bail!("idle timeout");
                    }
                    continue;
                }
            };
            if n == 0 {
                let _ = writer.shutdown().await;
                return Ok(());
            }
            charge(shared, n)?;
            tokio::time::timeout(idle, writer.write_all(&buf[..n]))
                .await
                .context("write timed out")??;
            last_activity_ms.store(now_ms(), Ordering::Relaxed);
        }
    }

    async fn handle<F, Fut>(
        stream: &mut UnixStream,
        shared: &Shared,
        dial: &F,
    ) -> anyhow::Result<()>
    where
        F: Fn(String, u16) -> Fut,
        Fut: Future<Output = anyhow::Result<TcpStream>>,
    {
        let (head, early) = tokio::time::timeout(HEAD_TIMEOUT, read_head(stream))
            .await
            .context("request head timed out")??;
        let line = head.lines().next().unwrap_or("");
        let Some((host, port)) = parse_connect(line) else {
            return refuse(stream, "405 Method Not Allowed").await;
        };
        if !(port == 443 || (port == 80 && shared.options.allow_port_80)) {
            return refuse(stream, "403 Forbidden").await;
        }
        let Ok(host) = validate_public_host(host) else {
            return refuse(stream, "403 Forbidden").await;
        };
        if shared.used.load(Ordering::Relaxed) >= shared.options.max_bytes {
            return refuse(stream, "403 Forbidden").await;
        }
        let mut upstream = match dial(host, port).await {
            Ok(upstream) => upstream,
            Err(_) => return refuse(stream, "403 Forbidden").await,
        };
        stream
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .await?;
        if !early.is_empty() {
            charge(shared, early.len())?;
            upstream.write_all(&early).await?;
        }
        let (client_read, client_write) = stream.split();
        let (server_read, server_write) = upstream.split();
        let started = Instant::now();
        let last = AtomicU64::new(0);
        tokio::try_join!(
            pump(client_read, server_write, shared, started, &last),
            pump(server_read, client_write, shared, started, &last),
        )?;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use tokio::net::TcpListener;

        async fn send(socket: &Path, request: &str) -> String {
            let mut stream = UnixStream::connect(socket).await.expect("connect");
            stream.write_all(request.as_bytes()).await.expect("write");
            let mut out = Vec::new();
            let _ = stream.read_to_end(&mut out).await;
            String::from_utf8_lossy(&out).into_owned()
        }

        fn same_uid_options() -> EgressProxyOptions {
            EgressProxyOptions {
                allow_same_uid_for_test: true,
                ..Default::default()
            }
        }

        #[tokio::test]
        async fn same_uid_peers_are_refused() {
            let dir = tempfile::tempdir().expect("tempdir");
            let socket = dir.path().join("e.sock");
            let _proxy =
                EgressProxyHandle::start(&socket, EgressProxyOptions::default()).expect("start");
            // Nothing is written: the proxy answers and closes without reading.
            let mut stream = UnixStream::connect(&socket).await.expect("connect");
            let mut out = Vec::new();
            let _ = stream.read_to_end(&mut out).await;
            let reply = String::from_utf8_lossy(&out);
            assert!(reply.starts_with("HTTP/1.1 403 Forbidden"), "{reply}");
        }

        #[tokio::test]
        async fn private_targets_other_ports_and_methods_are_refused() {
            let dir = tempfile::tempdir().expect("tempdir");
            let socket = dir.path().join("e.sock");
            let proxy = EgressProxyHandle::start(&socket, same_uid_options()).expect("start");
            for (target, status) in [
                ("CONNECT 127.0.0.1:443", "403"),
                ("CONNECT 192.168.1.1:443", "403"),
                ("CONNECT [::1]:443", "403"),
                ("CONNECT localhost:443", "403"),
                ("CONNECT 2130706433:443", "403"),
                ("CONNECT example.com:22", "403"),
                ("CONNECT example.com:80", "403"),
                ("GET http://example.com/", "405"),
            ] {
                let reply = send(&socket, &format!("{target} HTTP/1.1\r\n\r\n")).await;
                assert!(
                    reply.starts_with(&format!("HTTP/1.1 {status}")),
                    "{target}: {reply}"
                );
            }
            drop(proxy);
            assert!(!socket.exists());
        }

        #[tokio::test]
        async fn tunnel_relays_and_enforces_the_byte_budget() {
            let server = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = server.local_addr().expect("addr");
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = server.accept().await {
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4];
                        if socket.read_exact(&mut buf).await.is_ok() {
                            let _ = socket.write_all(b"pong").await;
                        }
                    });
                }
            });
            let dir = tempfile::tempdir().expect("tempdir");
            let socket = dir.path().join("e.sock");
            let options = EgressProxyOptions {
                max_bytes: 8,
                ..same_uid_options()
            };
            let proxy =
                EgressProxyHandle::start_with_dialer(&socket, options, move |_, _| async move {
                    Ok(TcpStream::connect(addr).await?)
                })
                .expect("start");
            let request = "CONNECT example.com:443 HTTP/1.1\r\n\r\nping";
            let reply = send(&socket, request).await;
            assert!(
                reply.starts_with("HTTP/1.1 200") && reply.ends_with("pong"),
                "{reply}"
            );
            assert_eq!(proxy.bytes_used(), 8);
            let reply = send(&socket, request).await;
            assert!(reply.starts_with("HTTP/1.1 403"), "{reply}");
        }
    }
}
