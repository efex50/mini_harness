use std::fs::File;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Once};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::Context as _;
#[cfg(feature = "server")]
use rustls::ServerConfig;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
#[cfg(feature = "server")]
use tokio_rustls::TlsAcceptor;
use tokio_rustls::TlsConnector;

const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

static CRYPTO_PROVIDER_INIT: Once = Once::new();

fn ensure_crypto_provider() {
    CRYPTO_PROVIDER_INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Server-side TLS configuration paths (PEM certificate chain and private key).
#[cfg(feature = "server")]
#[derive(Debug, Clone)]
pub struct TlsServerOptions {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
}

/// Client-side TLS configuration options.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TlsClientOptions {
    pub enabled: bool,
    pub ca_cert: Option<PathBuf>,
    pub server_name: Option<String>,
    pub insecure_skip_verify: bool,
}

impl TlsClientOptions {
    /// Returns `true` if TLS should be used for client connections.
    pub fn is_enabled(&self) -> bool {
        self.enabled || self.ca_cert.is_some() || self.insecure_skip_verify
    }
}

/// Unified transport stream covering plain TCP as well as server and client TLS.
pub enum TransportStream {
    Plain(TcpStream),
    #[cfg(feature = "server")]
    ServerTls(Box<tokio_rustls::server::TlsStream<TcpStream>>),
    ClientTls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for TransportStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            #[cfg(feature = "server")]
            Self::ServerTls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
            Self::ClientTls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TransportStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            #[cfg(feature = "server")]
            Self::ServerTls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
            Self::ClientTls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            #[cfg(feature = "server")]
            Self::ServerTls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
            Self::ClientTls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            #[cfg(feature = "server")]
            Self::ServerTls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
            Self::ClientTls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}

fn load_pem_certs(path: &Path, label: &str) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let file = File::open(path)
        .with_context(|| format!("failed to open {label} file '{}'", path.display()))?;
    let mut reader = BufReader::new(file);
    let certs = rustls_pemfile::certs(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("failed to parse PEM certificates from '{}'", path.display()))?;
    if certs.is_empty() {
        anyhow::bail!("no PEM certificates found in '{}'", path.display());
    }
    Ok(certs)
}

/// Build a [`TlsAcceptor`] from the given PEM certificate chain and private key paths.
#[cfg(feature = "server")]
pub fn build_tls_acceptor(opts: &TlsServerOptions) -> anyhow::Result<TlsAcceptor> {
    ensure_crypto_provider();

    let certs = load_pem_certs(&opts.cert_path, "TLS certificate")?;

    let key_file = File::open(&opts.key_path).with_context(|| {
        format!(
            "failed to open TLS private key file '{}'",
            opts.key_path.display()
        )
    })?;
    let mut key_reader = BufReader::new(key_file);
    let key = rustls_pemfile::private_key(&mut key_reader)
        .with_context(|| {
            format!(
                "failed to parse PEM private key from '{}'",
                opts.key_path.display()
            )
        })?
        .with_context(|| format!("no private key found in '{}'", opts.key_path.display()))?;

    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .with_context(|| {
            format!(
                "failed to build TLS server config from cert '{}' and key '{}'",
                opts.cert_path.display(),
                opts.key_path.display()
            )
        })?;

    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// Accept an incoming TCP connection, optionally wrapping it in server-side TLS.
#[cfg(feature = "server")]
pub async fn accept_stream(
    stream: TcpStream,
    acceptor: Option<&TlsAcceptor>,
) -> anyhow::Result<TransportStream> {
    let _ = stream.set_nodelay(true);
    match acceptor {
        Some(acc) => {
            let tls_stream = tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acc.accept(stream))
                .await
                .context("server TLS handshake timed out")?
                .context("server TLS handshake failed")?;
            Ok(TransportStream::ServerTls(Box::new(tls_stream)))
        }
        None => Ok(TransportStream::Plain(stream)),
    }
}

#[derive(Debug)]
struct NoCertificateVerification;

impl ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Build a [`TlsConnector`] from the given client TLS options.
pub fn build_tls_connector(opts: &TlsClientOptions) -> anyhow::Result<TlsConnector> {
    ensure_crypto_provider();

    let config = if opts.insecure_skip_verify {
        ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertificateVerification))
            .with_no_client_auth()
    } else {
        let mut root_store = RootCertStore::empty();
        root_store
            .roots
            .extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

        if let Some(ref ca) = opts.ca_cert {
            let ca_certs = load_pem_certs(ca, "TLS CA certificate")?;
            let (added, _) = root_store.add_parsable_certificates(ca_certs);
            if added == 0 {
                anyhow::bail!(
                    "no valid CA certificates could be loaded from '{}'",
                    ca.display()
                );
            }
        }

        ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth()
    };

    Ok(TlsConnector::from(Arc::new(config)))
}

/// Extract the hostname or IP literal from a `host[:port]` or `[ipv6][:port]` address.
pub fn extract_server_host(server_addr: &str) -> String {
    let trimmed = server_addr.trim();
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        return rest[..end].to_string();
    }

    // Only strip a trailing `:port` when there is a single colon (not a bare IPv6 literal).
    if trimmed.matches(':').count() == 1
        && let Some((host, _port)) = trimmed.rsplit_once(':')
    {
        return host.to_string();
    }

    trimmed.to_string()
}

/// Connect to `server_addr` over TCP, optionally upgrading to TLS according to `tls`.
pub async fn connect_stream(
    server_addr: &str,
    tls: Option<&TlsClientOptions>,
) -> anyhow::Result<TransportStream> {
    let stream = TcpStream::connect(server_addr)
        .await
        .with_context(|| format!("failed to connect to '{server_addr}'"))?;
    let _ = stream.set_nodelay(true);

    if let Some(opts) = tls
        && opts.is_enabled()
    {
        let connector = build_tls_connector(opts)?;
        let host = opts
            .server_name
            .clone()
            .unwrap_or_else(|| extract_server_host(server_addr));
        let server_name = ServerName::try_from(host.clone())
            .map_err(|err| anyhow::anyhow!("invalid TLS server name '{host}': {err}"))?;

        let tls_stream = tokio::time::timeout(
            TLS_HANDSHAKE_TIMEOUT,
            connector.connect(server_name, stream),
        )
        .await
        .context("client TLS handshake timed out")?
        .context("client TLS handshake failed")?;

        return Ok(TransportStream::ClientTls(Box::new(tls_stream)));
    }

    Ok(TransportStream::Plain(stream))
}

#[cfg(feature = "server")]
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
#[cfg(feature = "server")]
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
    #[cfg(feature = "server")]
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    #[cfg(feature = "server")]
    use tokio::net::TcpListener;

    #[cfg(feature = "server")]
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

    #[cfg(feature = "server")]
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

    #[test]
    fn extract_server_host_handles_ipv4_ipv6_and_dns() {
        assert_eq!(extract_server_host("[::1]:7878"), "::1");
        assert_eq!(extract_server_host("[::1]"), "::1");
        assert_eq!(extract_server_host("::1"), "::1");
        assert_eq!(extract_server_host("127.0.0.1:7878"), "127.0.0.1");
        assert_eq!(extract_server_host("example.com:7878"), "example.com");
        assert_eq!(extract_server_host("example.com"), "example.com");
    }
}
