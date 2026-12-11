//! Minimal HTTP/1.1 client over the workspace's rustls stack.
//!
//! The caller chooses the socket addresses, so an address check made before connecting cannot
//! be bypassed by DNS rebinding. Redirects are never followed, and error messages strictly
//! omit URL paths/queries, headers, and bodies so embedded secrets cannot leak into logs.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use anyhow::{Context, bail};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::tls::TlsClientOptions;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub struct HttpClientOptions {
    pub tls: TlsClientOptions,
    pub timeout: Duration,
    pub max_response_bytes: usize,
}

impl Default for HttpClientOptions {
    fn default() -> Self {
        Self {
            tls: TlsClientOptions::default(),
            timeout: DEFAULT_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    pub https: bool,
    /// Host without brackets.
    pub host: String,
    pub port: u16,
    /// Path plus query, always starting with `/`.
    pub target: String,
}

fn endpoint_label(url: &Url) -> String {
    format!(
        "{}://{}:{}",
        if url.https { "https" } else { "http" },
        url.host,
        url.port
    )
}

impl Url {
    pub fn parse(raw: &str) -> anyhow::Result<Url> {
        if raw.len() > 2048 || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
            bail!("URL is too long or contains whitespace/control characters");
        }
        let (https, rest) = if let Some(r) = raw.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = raw.strip_prefix("http://") {
            (false, r)
        } else {
            bail!("URL must start with https:// or http://");
        };
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, tail) = rest.split_at(end);
        if authority.contains('@') || authority.contains('\\') {
            bail!("URL userinfo is not allowed");
        }
        let default_port = if https { 443 } else { 80 };
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (h, after) = v6.split_once(']').context("bad IPv6 URL host")?;
            let port = match after.strip_prefix(':') {
                Some(p) => p
                    .parse::<u16>()
                    .map_err(|_| anyhow::anyhow!("bad URL port"))?,
                None if after.is_empty() => default_port,
                None => bail!("bad IPv6 URL host"),
            };
            (h, port)
        } else {
            match authority.split_once(':') {
                Some((h, p)) => (
                    h,
                    p.parse::<u16>()
                        .map_err(|_| anyhow::anyhow!("bad URL port"))?,
                ),
                None => (authority, default_port),
            }
        };
        if host.is_empty() {
            bail!("URL has no host");
        }
        let tail = tail.split('#').next().unwrap_or("");
        let target = if tail.starts_with('/') {
            tail.to_string()
        } else {
            format!("/{tail}")
        };
        Ok(Url {
            https,
            host: host.to_ascii_lowercase(),
            port,
            target,
        })
    }

    fn host_header(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == if self.https { 443 } else { 80 } {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    pub async fn resolve(&self) -> anyhow::Result<Vec<SocketAddr>> {
        self.resolve_with_timeout(DEFAULT_TIMEOUT).await
    }

    pub async fn resolve_with_timeout(&self, timeout: Duration) -> anyhow::Result<Vec<SocketAddr>> {
        let label = endpoint_label(self);
        let addrs: Vec<SocketAddr> = tokio::time::timeout(
            timeout,
            tokio::net::lookup_host((self.host.as_str(), self.port)),
        )
        .await
        .map_err(|_| anyhow::anyhow!("DNS lookup timed out for {label}"))?
        .with_context(|| format!("DNS lookup failed for {label}"))?
        .collect();
        if addrs.is_empty() {
            bail!("host did not resolve for {label}");
        }
        Ok(addrs)
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        || a >= 240
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (18..20).contains(&b)))
}

/// Whether `ip` is a globally routable unicast address.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let embedded = |hi: u16, lo: u16| Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo));
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            // NAT64 and 6to4 tunnel an IPv4 destination.
            if s[0] == 0x64 && s[1] == 0xff9b {
                return s[2..6] == [0, 0, 0, 0] && is_public_v4(embedded(s[6], s[7]));
            }
            if s[0] == 0x2002 {
                return is_public_v4(embedded(s[1], s[2]));
            }
            // Only global unicast (2000::/3), minus documentation space.
            (s[0] & 0xe000) == 0x2000 && !(s[0] == 0x2001 && s[1] == 0x0db8)
        }
    }
}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    /// Header names are lowercased; order and duplicates are preserved. May hold secrets
    /// (cookies, redirect targets): never log them unredacted.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    /// First value of the header `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn dechunk(mut raw: &[u8], max_bytes: usize) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = raw
            .windows(2)
            .position(|w| w == b"\r\n")
            .context("truncated chunked body")?;
        let size_line =
            std::str::from_utf8(&raw[..eol]).map_err(|_| anyhow::anyhow!("invalid chunk size"))?;
        let size_str = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|_| anyhow::anyhow!("invalid chunk size"))?;
        raw = &raw[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        if size > raw.len() {
            bail!("truncated chunked body");
        }
        if out.len().saturating_add(size) > max_bytes {
            bail!("HTTP response too large");
        }
        out.extend_from_slice(&raw[..size]);
        if raw.get(size..size + 2) != Some(b"\r\n".as_slice()) {
            bail!("malformed chunked body");
        }
        raw = &raw[size + 2..];
    }
}

fn parse_response(raw: &[u8], max_response_bytes: usize) -> anyhow::Result<Response> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("malformed HTTP response")?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .context("malformed HTTP status line")?;
    let body = &raw[split + 4..];
    let chunked = head.lines().skip(1).any(|l| {
        if let Some((name, val)) = l.split_once(':') {
            name.trim().eq_ignore_ascii_case("transfer-encoding")
                && val
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
        } else {
            false
        }
    });
    let headers = head
        .lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    Ok(Response {
        status,
        headers,
        body: if chunked {
            dechunk(body, max_response_bytes)?
        } else {
            body.to_vec()
        },
    })
}

async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    request: &[u8],
    max_response_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    stream.write_all(request).await?;
    stream.flush().await?;
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stream.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                if out.len().saturating_add(n) > max_response_bytes {
                    bail!("HTTP response too large");
                }
                out.extend_from_slice(&buf[..n]);
            }
            // Many servers close without a TLS close_notify.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && !out.is_empty() => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(out)
}

fn validate_request(url: &Url, method: &str, headers: &[(String, String)]) -> anyhow::Result<()> {
    if url.host.is_empty()
        || url
            .host
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        bail!("invalid HTTP host");
    }
    let label = endpoint_label(url);
    if method.is_empty()
        || method.contains(['\r', '\n', '\0', ' '])
        || method.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        bail!("invalid HTTP method for {label}");
    }
    if url.target.is_empty()
        || !url.target.starts_with('/')
        || url.target.contains(['\r', '\n', '\0', ' '])
        || url
            .target
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        bail!("invalid HTTP request target for {label}");
    }
    for (k, v) in headers {
        if k.is_empty() || k.contains(['\r', '\n', '\0', ':']) || v.contains(['\r', '\n', '\0']) {
            bail!("invalid HTTP header for {label}");
        }
        if k.eq_ignore_ascii_case("host")
            || k.eq_ignore_ascii_case("content-length")
            || k.eq_ignore_ascii_case("connection")
        {
            bail!("disallowed HTTP header for {label}");
        }
    }
    Ok(())
}

/// Sends one request to the first reachable address in `addrs` using default options.
pub async fn request(
    url: &Url,
    addrs: &[SocketAddr],
    method: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> anyhow::Result<Response> {
    request_with_options(
        url,
        addrs,
        method,
        headers,
        body,
        &HttpClientOptions::default(),
    )
    .await
}

/// Sends one request with custom timeout and response size cap.
pub async fn request_with_timeout(
    url: &Url,
    addrs: &[SocketAddr],
    method: &str,
    headers: &[(String, String)],
    body: &[u8],
    timeout: Duration,
    max_response_bytes: usize,
) -> anyhow::Result<Response> {
    let opts = HttpClientOptions {
        tls: TlsClientOptions::default(),
        timeout,
        max_response_bytes,
    };
    request_with_options(url, addrs, method, headers, body, &opts).await
}

/// Sends one request with full timeout, response size cap, and TLS options.
pub async fn request_with_options(
    url: &Url,
    addrs: &[SocketAddr],
    method: &str,
    headers: &[(String, String)],
    body: &[u8],
    opts: &HttpClientOptions,
) -> anyhow::Result<Response> {
    if !url.https
        && (opts.tls.enabled
            || opts.tls.ca_cert.is_some()
            || opts.tls.insecure_skip_verify
            || opts.tls.server_name.is_some())
    {
        bail!("TLS options require an https:// URL");
    }

    validate_request(url, method, headers)?;
    let label = endpoint_label(url);

    let mut head = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: mini-harness\r\nConnection: close\r\nContent-Length: {}\r\n",
        url.target,
        url.host_header(),
        body.len()
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(body);

    tokio::time::timeout(opts.timeout, async {
        let tcp = TcpStream::connect(addrs)
            .await
            .with_context(|| format!("failed to connect to {label}"))?;
        let raw = if url.https {
            let mut tls_opts = opts.tls.clone();
            tls_opts.enabled = true;
            let connector = crate::tls::build_tls_connector(&tls_opts)
                .with_context(|| format!("failed to build TLS connector for {label}"))?;
            let sni = tls_opts.server_name.as_deref().unwrap_or(&url.host);
            let name = ServerName::try_from(sni.to_string())
                .map_err(|_| anyhow::anyhow!("invalid TLS server name for {label}"))?;
            let tls = connector
                .connect(name, tcp)
                .await
                .with_context(|| format!("TLS handshake failed for {label}"))?;
            exchange(tls, &bytes, opts.max_response_bytes)
                .await
                .with_context(|| format!("HTTP exchange failed for {label}"))?
        } else {
            exchange(tcp, &bytes, opts.max_response_bytes)
                .await
                .with_context(|| format!("HTTP exchange failed for {label}"))?
        };
        parse_response(&raw, opts.max_response_bytes)
            .with_context(|| format!("invalid HTTP response from {label}"))
    })
    .await
    .map_err(|_| anyhow::anyhow!("HTTP request timed out for {label}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn url_parsing_and_public_ip_filter() {
        let u = Url::parse("https://Example.com:8443/a?b=1#c").unwrap();
        assert_eq!(
            (u.https, u.host.as_str(), u.port, u.target.as_str()),
            (true, "example.com", 8443, "/a?b=1")
        );
        assert_eq!(Url::parse("http://[::1]/x").unwrap().host, "::1");
        for bad in ["ftp://x", "https://u:p@host/", "https://", "https://a b/"] {
            assert!(Url::parse(bad).is_err(), "{bad}");
        }
        for blocked in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "::ffff:127.0.0.1",
            "64:ff9b::a00:1",
            "2002:7f00:1::",
        ] {
            assert!(!is_public_ip(blocked.parse().unwrap()), "{blocked}");
        }
        for ok in ["1.1.1.1", "93.184.216.34", "2606:4700::1111"] {
            assert!(is_public_ip(ok.parse().unwrap()), "{ok}");
        }
    }

    #[test]
    fn url_parse_errors_never_leak_raw_secret_tokens() {
        let secret = "bot123456:SECRET_TOKEN_987654";
        let query_secret = "SUPER_SECRET_QUERY_VAL";
        let cases = [
            format!("ftp://api.telegram.org/{secret}/getMe?k={query_secret}"),
            format!("https://user:pass@api.telegram.org/{secret}/getMe?k={query_secret}"),
            format!("https://api.telegram.org:notaport/{secret}/getMe?k={query_secret}"),
            format!("https://[::1/{secret}/getMe?k={query_secret}"),
            format!("https://api.telegram.org/{secret} space/getMe?k={query_secret}"),
            format!(
                "https://api.telegram.org/{secret}/{}?k={query_secret}",
                "a".repeat(2100)
            ),
        ];
        for raw in cases {
            let err = Url::parse(&raw).unwrap_err();
            let msg = format!("{err:#}");
            assert!(!msg.contains(secret), "secret leaked in parse error: {msg}");
            assert!(
                !msg.contains(query_secret),
                "query secret leaked in parse error: {msg}"
            );
            assert!(
                !msg.contains("user:pass"),
                "userinfo leaked in parse error: {msg}"
            );
        }
    }

    #[test]
    fn response_parsing_handles_chunked_and_limits() {
        let r = parse_response(
            b"HTTP/1.1 201 Created\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
            DEFAULT_MAX_RESPONSE_BYTES,
        )
        .unwrap();
        assert_eq!((r.status, r.body.as_slice()), (201, b"abc".as_slice()));

        // Multi-chunk with chunk extensions and lowercase header.
        let r2 = parse_response(
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: gzip, chunked\r\n\r\n5;ext=1\r\nhello\r\n6\r\n world\r\n0\r\n\r\n",
            DEFAULT_MAX_RESPONSE_BYTES,
        )
        .unwrap();
        assert_eq!(
            (r2.status, r2.body.as_slice()),
            (200, b"hello world".as_slice())
        );

        // Truncated chunked body fails.
        assert!(
            parse_response(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhi",
                DEFAULT_MAX_RESPONSE_BYTES,
            )
            .is_err()
        );

        // Enforces max_bytes inside dechunk.
        assert!(
            parse_response(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
                4,
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn connection_refused_and_timeout_redact_secrets() {
        // Bind and immediately drop to obtain an unused loopback port.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = listener.local_addr().unwrap();
        drop(listener);

        let token = "bot123456:SECRET_TOKEN";
        let hdr_secret = "HEADER_SECRET_VALUE";
        let body_secret = "BODY_SECRET_PAYLOAD";
        let url = Url::parse(&format!(
            "http://127.0.0.1:{}/{token}/getMe?token=QUERY_SECRET",
            closed_addr.port()
        ))
        .unwrap();
        let headers = vec![("Authorization".to_string(), format!("Bearer {hdr_secret}"))];

        let err = request_with_timeout(
            &url,
            &[closed_addr],
            "POST",
            &headers,
            body_secret.as_bytes(),
            Duration::from_secs(2),
            DEFAULT_MAX_RESPONSE_BYTES,
        )
        .await
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains(&format!("http://127.0.0.1:{}", closed_addr.port())),
            "expected endpoint label in error: {msg}"
        );
        for leaked in [
            token,
            "SECRET_TOKEN",
            "QUERY_SECRET",
            hdr_secret,
            body_secret,
        ] {
            assert!(!msg.contains(leaked), "leaked `{leaked}` in error: {msg}");
        }

        // Now test timeout against a server that accepts and never responds.
        let stall_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stall_addr = stall_listener.local_addr().unwrap();
        let _stall_task = tokio::spawn(async move {
            if let Ok((_sock, _)) = stall_listener.accept().await {
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        });

        let stall_url = Url::parse(&format!(
            "http://127.0.0.1:{}/{token}/getUpdates?offset=1",
            stall_addr.port()
        ))
        .unwrap();
        let err = request_with_timeout(
            &stall_url,
            &[stall_addr],
            "GET",
            &headers,
            body_secret.as_bytes(),
            Duration::from_millis(80),
            DEFAULT_MAX_RESPONSE_BYTES,
        )
        .await
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains(&format!("http://127.0.0.1:{}", stall_addr.port())),
            "expected endpoint label in timeout error: {msg}"
        );
        for leaked in [token, "SECRET_TOKEN", hdr_secret, body_secret] {
            assert!(
                !msg.contains(leaked),
                "leaked `{leaked}` in timeout error: {msg}"
            );
        }
    }

    #[tokio::test]
    async fn rejects_header_and_request_line_smuggling() {
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let url = Url::parse("http://127.0.0.1:1/bot123456:SECRET_TOKEN/send").unwrap();

        let bad_headers = [
            ("X-Bad\r\nInjected", "val"),
            ("X-Bad\nInjected", "val"),
            ("X-Bad\0Null", "val"),
            ("X-Header", "val\r\nInjected: 1"),
            ("X-Header", "val\nInjected: 1"),
            ("X-Header", "val\0null"),
            ("Host", "evil.example"),
            ("host", "evil.example"),
            ("Content-Length", "0"),
            ("content-length", "999"),
            ("Connection", "keep-alive"),
            ("connection", "upgrade"),
        ];
        for (k, v) in bad_headers {
            let err = request(
                &url,
                &[addr],
                "POST",
                &[(k.to_string(), v.to_string())],
                b"",
            )
            .await
            .unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                !msg.contains("SECRET_TOKEN") && !msg.contains("evil.example"),
                "leaked secret or header value in error: {msg}"
            );
        }

        for bad_method in ["GET / HTTP/1.1\r\n", "GE T", "GET\n", "GET\0", ""] {
            assert!(
                request(&url, &[addr], bad_method, &[], b"").await.is_err(),
                "expected bad method `{bad_method:?}` to fail"
            );
        }

        for bad_target in [
            "/ok HTTP/1.1",
            "/ok\r\nHost: evil",
            "/ok\n",
            "/ok\0",
            "no-leading-slash",
        ] {
            let crafted = Url {
                https: false,
                host: "127.0.0.1".to_string(),
                port: 1,
                target: bad_target.to_string(),
            };
            assert!(
                request(&crafted, &[addr], "GET", &[], b"").await.is_err(),
                "expected bad target `{bad_target:?}` to fail"
            );
        }
    }

    #[tokio::test]
    async fn tls_options_rejected_on_http_url() {
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let url = Url::parse("http://127.0.0.1:1/test").unwrap();

        let cases = [
            TlsClientOptions {
                enabled: true,
                ..Default::default()
            },
            TlsClientOptions {
                ca_cert: Some(std::path::PathBuf::from("/tmp/ca.pem")),
                ..Default::default()
            },
            TlsClientOptions {
                insecure_skip_verify: true,
                ..Default::default()
            },
            TlsClientOptions {
                server_name: Some("example.com".to_string()),
                ..Default::default()
            },
        ];

        for tls in cases {
            let opts = HttpClientOptions {
                tls,
                ..Default::default()
            };
            let err = request_with_options(&url, &[addr], "GET", &[], b"", &opts)
                .await
                .unwrap_err();
            assert!(
                format!("{err:#}").contains("TLS options require an https:// URL"),
                "unexpected error: {err:#}"
            );
        }
    }

    #[tokio::test]
    async fn custom_ca_https_roundtrip_and_sni_and_untrusted_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let cert_path = dir.path().join("server.crt");
        let key_path = dir.path().join("server.key");

        let certified = rcgen::generate_simple_self_signed(vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
            "custom.sni.test".to_string(),
        ])
        .unwrap();
        std::fs::write(&cert_path, certified.cert.pem()).unwrap();
        std::fs::write(&key_path, certified.key_pair.serialize_pem()).unwrap();

        let acceptor = crate::tls::build_tls_acceptor(&crate::tls::TlsServerOptions {
            cert_path: cert_path.clone(),
            key_path,
        })
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let addrs = [addr];

        let serve_once = |acc: tokio_rustls::TlsAcceptor, resp_bytes: &'static [u8]| {
            let listener_ref = &listener;
            async move {
                let (tcp, _) = listener_ref.accept().await.unwrap();
                tokio::spawn(async move {
                    if let Ok(mut tls) = acc.accept(tcp).await {
                        let mut req = [0u8; 1024];
                        let _ = tls.read(&mut req).await;
                        let _ = tls.write_all(resp_bytes).await;
                        let _ = tls.flush().await;
                        let _ = tls.shutdown().await;
                    }
                })
            }
        };

        // 1. Custom CA succeeds even when `tls.enabled` is false (https:// URL implies TLS).
        let url = Url::parse(&format!(
            "https://127.0.0.1:{}/bot123456:SECRET_TOKEN/getMe",
            addr.port()
        ))
        .unwrap();
        let opts = HttpClientOptions {
            tls: TlsClientOptions {
                enabled: false,
                ca_cert: Some(cert_path.clone()),
                server_name: None,
                insecure_skip_verify: false,
            },
            timeout: Duration::from_secs(5),
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        };
        let (srv, cli) = tokio::join!(
            serve_once(
                acceptor.clone(),
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"ok\":true}"
            ),
            request_with_options(&url, &addrs, "GET", &[], b"", &opts),
        );
        srv.await.unwrap();
        let resp = cli.unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, br#"{"ok":true}"#);

        // 2. Custom SNI override succeeds against SAN `custom.sni.test`.
        let sni_opts = HttpClientOptions {
            tls: TlsClientOptions {
                enabled: true,
                ca_cert: Some(cert_path),
                server_name: Some("custom.sni.test".to_string()),
                insecure_skip_verify: false,
            },
            timeout: Duration::from_secs(5),
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        };
        let (srv2, cli2) = tokio::join!(
            serve_once(
                acceptor.clone(),
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n"
            ),
            request_with_options(&url, &addrs, "GET", &[], b"", &sni_opts),
        );
        srv2.await.unwrap();
        let resp2 = cli2.unwrap();
        assert_eq!(resp2.status, 200);
        assert_eq!(resp2.body, b"ok");

        // 3. Default options without custom CA reject self-signed cert and redact URL target.
        let (srv3, cli3) = tokio::join!(
            serve_once(acceptor, b"HTTP/1.1 200 OK\r\n\r\nno"),
            request(&url, &addrs, "GET", &[], b""),
        );
        srv3.await.unwrap();
        let err = cli3.unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            !msg.contains("SECRET_TOKEN"),
            "TLS handshake error leaked target secret: {msg}"
        );
    }

    #[tokio::test]
    async fn live_chunked_response_and_max_response_bytes_enforcement() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let addrs = [addr];
        let url = Url::parse(&format!(
            "http://127.0.0.1:{}/bot123456:SECRET_TOKEN/updates",
            addr.port()
        ))
        .unwrap();

        // 1. Live chunked response decoding.
        let srv1 = async {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await;
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n",
            )
            .await
            .unwrap();
            sock.shutdown().await.unwrap();
        };
        let ((), res1) = tokio::join!(
            srv1,
            request_with_timeout(&url, &addrs, "GET", &[], b"", Duration::from_secs(2), 1024)
        );
        let resp = res1.unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"Wikipedia");

        // 2. Response exceeding max_response_bytes is rejected without leaking target.
        let srv2 = async {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await;
            let big = format!("HTTP/1.1 200 OK\r\n\r\n{}", "x".repeat(512));
            let _ = sock.write_all(big.as_bytes()).await;
            let _ = sock.shutdown().await;
        };
        let ((), res2) = tokio::join!(
            srv2,
            request_with_timeout(&url, &addrs, "GET", &[], b"", Duration::from_secs(2), 64)
        );
        let err = res2.unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("HTTP response too large"),
            "expected size error, got: {msg}"
        );
        assert!(
            !msg.contains("SECRET_TOKEN"),
            "size error leaked target secret: {msg}"
        );
    }
}
