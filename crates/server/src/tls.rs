use std::path::Path;

use anyhow::Context as _;
pub use harness_core::tls::{
    TlsClientOptions, TlsServerOptions, TransportStream, accept_stream, build_tls_acceptor,
    build_tls_connector, connect_stream, extract_server_host,
};

use std::net::SocketAddr;

use harness_core::proxy_proto::{ProxyProtocolConfig, accept_with_proxy_protocol};
use harness_core::tls::TlsAcceptor;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

const PROXIED_TLS_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A server-side byte stream after PROXY header and TLS processing.
pub trait ServerStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> ServerStream for T {}

/// Consumes the PROXY header (if configured) *before* TLS, returning the effective client
/// address together with the stream carrying the application protocol.
pub async fn accept_client(
    stream: TcpStream,
    peer: SocketAddr,
    proxy: &ProxyProtocolConfig,
    acceptor: Option<&TlsAcceptor>,
) -> anyhow::Result<(SocketAddr, Box<dyn ServerStream>)> {
    let _ = stream.set_nodelay(true);
    let (client, stream) = accept_with_proxy_protocol(stream, peer, proxy)
        .await
        .with_context(|| format!("PROXY protocol rejected connection from {peer}"))?;
    let Some(acceptor) = acceptor else {
        return Ok((client, Box::new(stream)));
    };
    let tls = tokio::time::timeout(PROXIED_TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream))
        .await
        .context("server TLS handshake timed out")?
        .context("server TLS handshake failed")?;
    Ok((client, Box::new(tls)))
}

fn ensure_parent_dir(path: &Path, label: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create parent directory for {label} '{}'",
                path.display()
            )
        })?;
    }
    Ok(())
}

/// Generate a self-signed certificate and private key in PEM format for the given SANs.
///
/// Defaults to `["localhost", "127.0.0.1"]` when `sans` is empty.
pub fn generate_self_signed_cert(
    sans: &[String],
    cert_out: &Path,
    key_out: &Path,
) -> anyhow::Result<()> {
    let sans_vec = if sans.is_empty() {
        vec!["localhost".to_string(), "127.0.0.1".to_string()]
    } else {
        sans.to_vec()
    };

    let certified = rcgen::generate_simple_self_signed(sans_vec)
        .context("failed to generate self-signed TLS certificate")?;

    ensure_parent_dir(cert_out, "TLS certificate")?;
    ensure_parent_dir(key_out, "TLS private key")?;

    std::fs::write(cert_out, certified.cert.pem()).with_context(|| {
        format!(
            "failed to write TLS certificate to '{}'",
            cert_out.display()
        )
    })?;
    std::fs::write(key_out, certified.key_pair.serialize_pem())
        .with_context(|| format!("failed to write TLS private key to '{}'", key_out.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(key_out, std::fs::Permissions::from_mode(0o600)).with_context(
            || {
                format!(
                    "failed to set 0600 permissions on TLS private key '{}'",
                    key_out.display()
                )
            },
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn echo_once(
        listener: &TcpListener,
        acceptor: Option<TlsAcceptor>,
    ) -> tokio::task::JoinHandle<anyhow::Result<()>> {
        let (tcp, _) = listener.accept().await.expect("accept tcp");
        tokio::spawn(async move {
            let mut stream = accept_stream(tcp, acceptor.as_ref()).await?;
            let mut buf = [0u8; 64];
            let n = stream.read(&mut buf).await?;
            stream.write_all(&buf[..n]).await?;
            stream.flush().await?;
            stream.shutdown().await?;
            Ok(())
        })
    }

    #[tokio::test]
    async fn tls_roundtrip_with_custom_ca_and_insecure_and_untrusted_rejection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cert_path = dir.path().join("certs/server.crt");
        let key_path = dir.path().join("certs/server.key");

        generate_self_signed_cert(
            &["localhost".to_string(), "127.0.0.1".to_string()],
            &cert_path,
            &key_path,
        )
        .expect("generate self-signed cert");

        let acceptor = build_tls_acceptor(&TlsServerOptions {
            cert_path: cert_path.clone(),
            key_path,
        })
        .expect("build acceptor");

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr").to_string();

        // 1. TLS client with custom CA succeeds and echoes bytes.
        let ca_opts = TlsClientOptions {
            enabled: true,
            ca_cert: Some(cert_path),
            server_name: None,
            insecure_skip_verify: false,
        };
        let (srv_res, cli_res) = tokio::join!(
            async {
                echo_once(&listener, Some(acceptor.clone()))
                    .await
                    .await
                    .expect("join")
            },
            async {
                let mut stream = connect_stream(&addr, Some(&ca_opts)).await?;
                assert!(matches!(stream, TransportStream::ClientTls(_)));
                stream.write_all(b"ping-ca").await?;
                stream.flush().await?;
                let mut reply = vec![0u8; 7];
                stream.read_exact(&mut reply).await?;
                Ok::<_, anyhow::Error>(reply)
            }
        );
        srv_res.expect("server echo with CA");
        assert_eq!(cli_res.expect("client echo with CA"), b"ping-ca");

        // 2. TLS client without CA and without insecure_skip_verify is rejected.
        let untrusted_opts = TlsClientOptions {
            enabled: true,
            ca_cert: None,
            server_name: None,
            insecure_skip_verify: false,
        };
        let (srv_rej, cli_rej) = tokio::join!(
            async {
                echo_once(&listener, Some(acceptor.clone()))
                    .await
                    .await
                    .expect("join")
            },
            connect_stream(&addr, Some(&untrusted_opts)),
        );
        assert!(
            cli_rej.is_err(),
            "untrusted self-signed cert must be rejected"
        );
        assert!(srv_rej.is_err(), "server should observe handshake failure");

        // 3. TLS client with insecure_skip_verify: true succeeds.
        let insecure_opts = TlsClientOptions {
            enabled: true,
            ca_cert: None,
            server_name: None,
            insecure_skip_verify: true,
        };
        let (srv_ins, cli_ins) = tokio::join!(
            async {
                echo_once(&listener, Some(acceptor.clone()))
                    .await
                    .await
                    .expect("join")
            },
            async {
                let mut stream = connect_stream(&addr, Some(&insecure_opts)).await?;
                assert!(matches!(stream, TransportStream::ClientTls(_)));
                stream.write_all(b"ping-insecure").await?;
                stream.flush().await?;
                let mut reply = vec![0u8; 13];
                stream.read_exact(&mut reply).await?;
                Ok::<_, anyhow::Error>(reply)
            }
        );
        srv_ins.expect("server echo with insecure client");
        assert_eq!(cli_ins.expect("client echo insecure"), b"ping-insecure");

        // 4. Plain TCP connect_stream + accept_stream succeeds.
        let (srv_plain, cli_plain) = tokio::join!(
            async { echo_once(&listener, None).await.await.expect("join") },
            async {
                let mut stream = connect_stream(&addr, None).await?;
                assert!(matches!(stream, TransportStream::Plain(_)));
                stream.write_all(b"ping-plain").await?;
                stream.flush().await?;
                let mut reply = vec![0u8; 10];
                stream.read_exact(&mut reply).await?;
                Ok::<_, anyhow::Error>(reply)
            }
        );
        srv_plain.expect("server echo plain");
        assert_eq!(cli_plain.expect("client echo plain"), b"ping-plain");
    }
}
