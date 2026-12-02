//! PROXY protocol v1/v2 parsing for connections accepted from trusted proxies.
//!
//! The PROXY header is consumed before any application protocol (including TLS) and the
//! bytes that followed it are handed back through PrefixedStream, so downstream readers
//! see exactly the stream they would have seen without the header.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::str::FromStr;
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{Context as _, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};

/// The fixed 12-byte PROXY protocol v2 signature.
pub const V2_SIGNATURE: &[u8; 12] = b"\r\n\r\n\0\r\nQUIT\n";
/// Maximum size of a PROXY v1 header line including the trailing CRLF.
pub const V1_MAX_BYTES: usize = 107;
/// Maximum payload length allowed by PROXY v2 (address block + TLVs).
pub const V2_MAX_PAYLOAD_BYTES: usize = 520;
/// Maximum total size of a PROXY v2 header (16-byte header + payload).
pub const V2_MAX_BYTES: usize = 16 + V2_MAX_PAYLOAD_BYTES;
/// Default upper bound for receiving a complete PROXY header.
pub const DEFAULT_HEADER_TIMEOUT: Duration = Duration::from_secs(3);

const V1_PREFIX: &[u8] = b"PROXY ";
const UNTRUSTED_PEEK_MAX: usize = 12;
/// Keep the pre-read for untrusted peers short: protocols where the server speaks first
/// must not be delayed by the spoof check.
const UNTRUSTED_PEEK_TIMEOUT: Duration = Duration::from_millis(100);

/// A parsed IPv4 or IPv6 CIDR block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cidr {
    network: IpAddr,
    prefix: u8,
}

impl Cidr {
    fn parse(raw: &str) -> anyhow::Result<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            bail!("empty CIDR");
        }
        let (addr_part, prefix_part) = match raw.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix)),
            None => (raw, None),
        };
        let network: IpAddr = addr_part
            .parse()
            .with_context(|| format!("invalid IP address in CIDR '{raw}'"))?;
        let max_prefix = match network {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        let prefix = match prefix_part {
            Some(prefix) => {
                if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_digit()) {
                    bail!("invalid prefix length in CIDR '{raw}'");
                }
                let prefix: u8 = prefix
                    .parse()
                    .with_context(|| format!("invalid prefix length in CIDR '{raw}'"))?;
                if prefix > max_prefix {
                    bail!("prefix length /{prefix} exceeds /{max_prefix} in CIDR '{raw}'");
                }
                prefix
            }
            None => max_prefix,
        };
        Ok(Self { network, prefix })
    }

    fn contains(&self, ip: IpAddr) -> bool {
        match (self.network, ip) {
            (IpAddr::V4(network), IpAddr::V4(ip)) => {
                let mask = if self.prefix == 0 {
                    0
                } else {
                    u32::MAX << (32 - u32::from(self.prefix))
                };
                (u32::from(network) & mask) == (u32::from(ip) & mask)
            }
            (IpAddr::V6(network), IpAddr::V6(ip)) => {
                let mask = if self.prefix == 0 {
                    0
                } else {
                    u128::MAX << (128 - u32::from(self.prefix))
                };
                (u128::from(network) & mask) == (u128::from(ip) & mask)
            }
            _ => false,
        }
    }
}

/// A set of trusted CIDR blocks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CidrAllowlist {
    entries: Vec<Cidr>,
}

impl CidrAllowlist {
    /// An empty allowlist (PROXY protocol is disabled).
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse an iterator of CIDR strings such as '10.0.0.0/8' or '::1/128'.
    pub fn from_cidrs<I, S>(cidrs: I) -> anyhow::Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut allowlist = Self::new();
        for cidr in cidrs {
            allowlist.add(cidr.as_ref())?;
        }
        Ok(allowlist)
    }

    /// Parse a comma/whitespace separated list of CIDR blocks.
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        Self::from_cidrs(
            raw.split(|c: char| c == ',' || c.is_whitespace())
                .filter(|part| !part.is_empty()),
        )
    }

    /// Add a single CIDR block.
    pub fn add(&mut self, raw: &str) -> anyhow::Result<()> {
        self.entries.push(Cidr::parse(raw)?);
        Ok(())
    }

    /// Return true when 'ip' falls inside one of the configured blocks.
    pub fn contains(&self, ip: IpAddr) -> bool {
        self.entries.iter().any(|cidr| cidr.contains(ip))
    }

    /// Return true when no CIDR blocks are configured.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of configured CIDR blocks.
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

impl FromStr for CidrAllowlist {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// PROXY protocol configuration.
#[derive(Debug, Clone)]
pub struct ProxyProtocolConfig {
    /// Peers inside these CIDR blocks are trusted to send a PROXY header.
    pub trusted_cidrs: CidrAllowlist,
    /// How long a trusted peer has to deliver the complete header.
    pub header_timeout: Duration,
}

impl Default for ProxyProtocolConfig {
    fn default() -> Self {
        Self {
            trusted_cidrs: CidrAllowlist::default(),
            header_timeout: DEFAULT_HEADER_TIMEOUT,
        }
    }
}

impl ProxyProtocolConfig {
    /// Build a config with the default three second header timeout.
    pub fn new(trusted_cidrs: CidrAllowlist) -> Self {
        Self {
            trusted_cidrs,
            header_timeout: DEFAULT_HEADER_TIMEOUT,
        }
    }

    /// PROXY handling is enabled only when at least one trusted proxy is configured.
    pub fn is_enabled(&self) -> bool {
        !self.trusted_cidrs.is_empty()
    }
}

/// A stream that returns a pre-read prefix before delegating to the inner stream.
///
/// Used for bytes that were read while looking for a PROXY header (or while peeking for
/// spoofed headers from untrusted peers). Writes always go straight to the inner stream.
#[derive(Debug)]
pub struct PrefixedStream<S> {
    inner: S,
    prefix: Vec<u8>,
    position: usize,
}

impl<S> PrefixedStream<S> {
    /// Wrap 'inner', returning 'prefix' to the first readers.
    pub fn new(inner: S, prefix: Vec<u8>) -> Self {
        Self {
            inner,
            prefix,
            position: 0,
        }
    }

    /// Bytes that have not been returned yet.
    pub fn prefix(&self) -> &[u8] {
        &self.prefix[self.position..]
    }

    /// Consume the wrapper and return the inner stream. Any unread prefix is discarded.
    pub fn into_inner(self) -> S {
        self.inner
    }

    /// Borrow the inner stream.
    pub fn get_ref(&self) -> &S {
        &self.inner
    }

    /// Mutably borrow the inner stream.
    pub fn get_mut(&mut self) -> &mut S {
        &mut self.inner
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.position < this.prefix.len() && buf.remaining() > 0 {
            let take = (this.prefix.len() - this.position).min(buf.remaining());
            buf.put_slice(&this.prefix[this.position..this.position + take]);
            this.position += take;
            if this.position == this.prefix.len() {
                this.prefix.clear();
                this.position = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

/// Accept a connection, consuming a PROXY header when the peer is trusted.
///
/// * PROXY handling disabled: the peer address is returned unchanged.
/// * Trusted peer: a valid v1 or v2 header is mandatory and must arrive within
///   'cfg.header_timeout'. The header's source address becomes the effective client.
/// * Untrusted peer: the first bytes are peeked briefly. A PROXY header from such a peer
///   is rejected as spoofing; anything else is passed through untouched.
pub async fn accept_with_proxy_protocol<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    peer: SocketAddr,
    cfg: &ProxyProtocolConfig,
) -> anyhow::Result<(SocketAddr, PrefixedStream<S>)> {
    if !cfg.is_enabled() {
        return Ok((peer, PrefixedStream::new(stream, Vec::new())));
    }

    if cfg.trusted_cidrs.contains(peer.ip()) {
        let (client, leftover) = read_trusted_header(&mut stream, peer, cfg.header_timeout).await?;
        return Ok((client, PrefixedStream::new(stream, leftover)));
    }

    let prefix = peek_untrusted(&mut stream, cfg.header_timeout).await?;
    if is_spoofed_proxy_header(&prefix) || (!prefix.is_empty() && could_be_proxy_prefix(&prefix)) {
        bail!("spoofed PROXY protocol header from untrusted peer {peer}");
    }
    Ok((peer, PrefixedStream::new(stream, prefix)))
}

async fn read_trusted_header<S: AsyncRead + Unpin>(
    stream: &mut S,
    peer: SocketAddr,
    timeout: Duration,
) -> anyhow::Result<(SocketAddr, Vec<u8>)> {
    let mut buf = Vec::with_capacity(512);
    let result = tokio::time::timeout(timeout, async {
        let mut chunk = [0u8; 512];
        loop {
            match parse_header(&buf, peer) {
                HeaderParse::Complete { addr, consumed } => {
                    let leftover = buf.split_off(consumed);
                    return Ok::<_, anyhow::Error>((addr, leftover));
                }
                HeaderParse::Invalid(reason) => return Err(anyhow::anyhow!(reason)),
                HeaderParse::NeedMore => {}
            }

            let read = stream
                .read(&mut chunk)
                .await
                .context("failed to read PROXY protocol header")?;
            if read == 0 {
                bail!("connection closed before a complete PROXY protocol header arrived");
            }
            buf.extend_from_slice(&chunk[..read]);
        }
    })
    .await;

    match result {
        Ok(result) => result,
        Err(_) => bail!(
            "timed out after {} ms waiting for PROXY protocol header from {peer}",
            timeout.as_millis()
        ),
    }
}

async fn peek_untrusted<S: AsyncRead + Unpin>(
    stream: &mut S,
    header_timeout: Duration,
) -> anyhow::Result<Vec<u8>> {
    let timeout = header_timeout.min(UNTRUSTED_PEEK_TIMEOUT);
    let mut prefix = Vec::with_capacity(UNTRUSTED_PEEK_MAX);

    let result = tokio::time::timeout(timeout, async {
        let mut chunk = [0u8; UNTRUSTED_PEEK_MAX];
        while prefix.len() < UNTRUSTED_PEEK_MAX && could_be_proxy_prefix(&prefix) {
            let read = stream
                .read(&mut chunk[..UNTRUSTED_PEEK_MAX - prefix.len()])
                .await
                .context("failed to inspect connection prefix")?;
            if read == 0 {
                break;
            }
            prefix.extend_from_slice(&chunk[..read]);
        }
        Ok::<(), anyhow::Error>(())
    })
    .await;

    match result {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(err),
        // A timeout leaves any partial prefix for the spoof check below.
        Err(_) => {}
    }
    Ok(prefix)
}

fn is_spoofed_proxy_header(prefix: &[u8]) -> bool {
    prefix.starts_with(V1_PREFIX)
        || (prefix.len() >= V2_SIGNATURE.len() && &prefix[..V2_SIGNATURE.len()] == V2_SIGNATURE)
}

fn could_be_proxy_prefix(prefix: &[u8]) -> bool {
    V1_PREFIX.starts_with(prefix) || V2_SIGNATURE.starts_with(prefix)
}

enum HeaderParse {
    NeedMore,
    Complete { addr: SocketAddr, consumed: usize },
    Invalid(String),
}

fn parse_header(buf: &[u8], peer: SocketAddr) -> HeaderParse {
    if buf.is_empty() {
        return HeaderParse::NeedMore;
    }
    if buf.starts_with(V2_SIGNATURE) {
        return parse_v2(buf, peer);
    }
    if V2_SIGNATURE.starts_with(buf) {
        return HeaderParse::NeedMore;
    }
    if buf.starts_with(V1_PREFIX) || V1_PREFIX.starts_with(buf) {
        return parse_v1(buf, peer);
    }
    HeaderParse::Invalid("missing PROXY protocol header".to_string())
}

fn parse_v1(buf: &[u8], peer: SocketAddr) -> HeaderParse {
    let Some(line_end) = find_subslice(buf, b"\r\n") else {
        if buf.len() > V1_MAX_BYTES {
            return HeaderParse::Invalid("PROXY v1 header exceeds 107 bytes".to_string());
        }
        if buf.contains(&b'\n') {
            return HeaderParse::Invalid("PROXY v1 header must terminate with CRLF".to_string());
        }
        return HeaderParse::NeedMore;
    };

    let consumed = line_end + 2;
    if consumed > V1_MAX_BYTES {
        return HeaderParse::Invalid("PROXY v1 header exceeds 107 bytes".to_string());
    }
    if buf[..line_end].contains(&b'\n') {
        return HeaderParse::Invalid("PROXY v1 header must terminate with CRLF".to_string());
    }
    let Ok(line) = std::str::from_utf8(&buf[..line_end]) else {
        return HeaderParse::Invalid("PROXY v1 header is not valid UTF-8".to_string());
    };

    match parse_v1_line(line, peer) {
        Ok(addr) => HeaderParse::Complete { addr, consumed },
        Err(err) => HeaderParse::Invalid(err.to_string()),
    }
}

fn parse_v1_line(line: &str, peer: SocketAddr) -> anyhow::Result<SocketAddr> {
    let parts: Vec<&str> = line.split(' ').collect();
    if parts.len() < 2 || parts[0] != "PROXY" {
        bail!("invalid PROXY v1 header");
    }

    match parts[1] {
        "UNKNOWN" => Ok(peer),
        protocol @ ("TCP4" | "TCP6") => {
            if parts.len() != 6 {
                bail!("invalid PROXY v1 {protocol} header field count");
            }
            if parts[2..].iter().any(|part| part.is_empty()) {
                bail!("invalid PROXY v1 {protocol} header spacing");
            }

            let source: IpAddr = parts[2].parse().with_context(|| {
                format!("invalid source address in PROXY v1 header: {}", parts[2])
            })?;
            let destination: IpAddr = parts[3].parse().with_context(|| {
                format!(
                    "invalid destination address in PROXY v1 header: {}",
                    parts[3]
                )
            })?;
            let source_port = parse_v1_port(parts[4])?;
            parse_v1_port(parts[5])?;

            match (protocol, source, destination) {
                ("TCP4", IpAddr::V4(_), IpAddr::V4(_)) => {}
                ("TCP6", IpAddr::V6(_), IpAddr::V6(_)) => {}
                ("TCP4", _, _) => bail!("PROXY v1 TCP4 header contains a non-IPv4 address"),
                ("TCP6", _, _) => bail!("PROXY v1 TCP6 header contains a non-IPv6 address"),
                _ => unreachable!("protocol was matched above"),
            }

            Ok(SocketAddr::new(source, source_port))
        }
        other => bail!("unsupported PROXY v1 protocol '{other}'"),
    }
}

fn parse_v1_port(raw: &str) -> anyhow::Result<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        bail!("invalid port '{raw}' in PROXY v1 header");
    }
    if raw.len() > 1 && raw.starts_with('0') {
        bail!("port '{raw}' in PROXY v1 header must not have leading zeros");
    }
    raw.parse::<u16>()
        .with_context(|| format!("invalid port '{raw}' in PROXY v1 header"))
}

fn parse_v2(buf: &[u8], peer: SocketAddr) -> HeaderParse {
    if buf.len() < 16 {
        return HeaderParse::NeedMore;
    }

    let version_command = buf[12];
    let family_protocol = buf[13];
    let payload_len = usize::from(u16::from_be_bytes([buf[14], buf[15]]));

    let version = version_command >> 4;
    if version != 2 {
        return HeaderParse::Invalid(format!("unsupported PROXY v2 version {version}"));
    }
    if payload_len > V2_MAX_PAYLOAD_BYTES {
        return HeaderParse::Invalid(format!(
            "PROXY v2 payload length {payload_len} exceeds {V2_MAX_PAYLOAD_BYTES} bytes"
        ));
    }

    let total = 16 + payload_len;
    if buf.len() < total {
        return HeaderParse::NeedMore;
    }

    let command = version_command & 0x0f;
    let family = family_protocol >> 4;
    let protocol = family_protocol & 0x0f;

    let addr = match command {
        // LOCAL: health checks and other locally generated connections.
        0x0 => peer,
        // PROXY: the address block carries the original connection endpoints.
        0x1 => match family {
            0x0 => peer,
            0x1 => {
                if protocol != 0x1 {
                    return HeaderParse::Invalid(
                        "PROXY v2 IPv4 address block must use TCP".to_string(),
                    );
                }
                if payload_len < 12 {
                    return HeaderParse::Invalid(
                        "PROXY v2 IPv4 address block is too short".to_string(),
                    );
                }
                let source = Ipv4Addr::new(buf[16], buf[17], buf[18], buf[19]);
                let source_port = u16::from_be_bytes([buf[24], buf[25]]);
                SocketAddr::new(IpAddr::V4(source), source_port)
            }
            0x2 => {
                if protocol != 0x1 {
                    return HeaderParse::Invalid(
                        "PROXY v2 IPv6 address block must use TCP".to_string(),
                    );
                }
                if payload_len < 36 {
                    return HeaderParse::Invalid(
                        "PROXY v2 IPv6 address block is too short".to_string(),
                    );
                }
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&buf[16..32]);
                let source = Ipv6Addr::from(octets);
                let source_port = u16::from_be_bytes([buf[48], buf[49]]);
                SocketAddr::new(IpAddr::V6(source), source_port)
            }
            other => {
                return HeaderParse::Invalid(format!(
                    "unsupported PROXY v2 address family 0x{other:x}"
                ));
            }
        },
        other => {
            return HeaderParse::Invalid(format!("unsupported PROXY v2 command 0x{other:x}"));
        }
    };

    HeaderParse::Complete {
        addr,
        consumed: total,
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    const PAYLOAD: &[u8] = b"hello after header";

    fn config_for(peer: SocketAddr, timeout: Duration) -> ProxyProtocolConfig {
        let cidr = if peer.is_ipv4() {
            "127.0.0.0/8"
        } else {
            "::1/128"
        };
        ProxyProtocolConfig {
            trusted_cidrs: CidrAllowlist::from_cidrs([cidr]).unwrap(),
            header_timeout: timeout,
        }
    }

    async fn accept_header(
        header_and_payload: &[u8],
        peer: &str,
    ) -> anyhow::Result<(SocketAddr, Vec<u8>)> {
        let (mut client, server) = tokio::io::duplex(8192);
        client.write_all(header_and_payload).await.unwrap();
        drop(client);

        let peer: SocketAddr = peer.parse().unwrap();
        let cfg = config_for(peer, Duration::from_secs(1));
        let (addr, mut stream) = accept_with_proxy_protocol(server, peer, &cfg).await?;
        let mut remainder = Vec::new();
        stream.read_to_end(&mut remainder).await.unwrap();
        Ok((addr, remainder))
    }

    fn v2_header(command: u8, family_protocol: u8, payload: &[u8]) -> Vec<u8> {
        let mut header = Vec::new();
        header.extend_from_slice(V2_SIGNATURE);
        header.push(0x20 | command);
        header.push(family_protocol);
        header.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        header.extend_from_slice(payload);
        header
    }

    #[test]
    fn cidr_allowlist_parses_ipv4_and_ipv6() {
        let allowlist = CidrAllowlist::parse("127.0.0.1/32, 10.0.0.0/8 ::1/128 fe80::/10").unwrap();
        assert!(allowlist.contains("127.0.0.1".parse().unwrap()));
        assert!(!allowlist.contains("127.0.0.2".parse().unwrap()));
        assert!(allowlist.contains("10.255.3.4".parse().unwrap()));
        assert!(!allowlist.contains("11.0.0.1".parse().unwrap()));
        assert!(allowlist.contains("::1".parse().unwrap()));
        assert!(!allowlist.contains("::2".parse().unwrap()));
        assert!(allowlist.contains("fe80::1234".parse().unwrap()));
        assert!(!allowlist.contains("fec0::1".parse().unwrap()));

        assert!(CidrAllowlist::parse("10.0.0.0/33").is_err());
        assert!(CidrAllowlist::parse("not-a-cidr").is_err());
    }

    #[tokio::test]
    async fn valid_v1_tcp4_is_accepted() {
        let peer: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let mut request = b"PROXY TCP4 203.0.113.9 198.51.100.2 12345 443\r\n".to_vec();
        request.extend_from_slice(PAYLOAD);

        let (addr, remainder) = accept_header(&request, &peer.to_string()).await.unwrap();
        assert_eq!(addr, "203.0.113.9:12345".parse().unwrap());
        assert_eq!(remainder, PAYLOAD);
    }

    #[tokio::test]
    async fn valid_v1_tcp6_is_accepted() {
        let peer: SocketAddr = "[::1]:9999".parse().unwrap();
        let mut request = b"PROXY TCP6 2001:db8::1 2001:db8::2 1234 443\r\n".to_vec();
        request.extend_from_slice(PAYLOAD);

        let (addr, remainder) = accept_header(&request, &peer.to_string()).await.unwrap();
        assert_eq!(addr, "[2001:db8::1]:1234".parse().unwrap());
        assert_eq!(remainder, PAYLOAD);
    }

    #[tokio::test]
    async fn valid_v1_unknown_uses_peer_address() {
        let peer: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let mut request = b"PROXY UNKNOWN\r\n".to_vec();
        request.extend_from_slice(PAYLOAD);

        let (addr, remainder) = accept_header(&request, &peer.to_string()).await.unwrap();
        assert_eq!(addr, peer);
        assert_eq!(remainder, PAYLOAD);
    }

    #[tokio::test]
    async fn valid_v2_ipv4_is_accepted() {
        let peer: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let mut payload = Vec::new();
        payload.extend_from_slice(&[203, 0, 113, 7]);
        payload.extend_from_slice(&[198, 51, 100, 8]);
        payload.extend_from_slice(&12345u16.to_be_bytes());
        payload.extend_from_slice(&443u16.to_be_bytes());
        let mut request = v2_header(0x1, 0x11, &payload);
        request.extend_from_slice(PAYLOAD);

        let (addr, remainder) = accept_header(&request, &peer.to_string()).await.unwrap();
        assert_eq!(addr, "203.0.113.7:12345".parse().unwrap());
        assert_eq!(remainder, PAYLOAD);
    }

    #[tokio::test]
    async fn valid_v2_ipv6_is_accepted() {
        let peer: SocketAddr = "[::1]:9999".parse().unwrap();
        let source = Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 5);
        let destination = Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 6);
        let mut payload = Vec::new();
        payload.extend_from_slice(&source.octets());
        payload.extend_from_slice(&destination.octets());
        payload.extend_from_slice(&4321u16.to_be_bytes());
        payload.extend_from_slice(&443u16.to_be_bytes());
        let mut request = v2_header(0x1, 0x21, &payload);
        request.extend_from_slice(PAYLOAD);

        let (addr, remainder) = accept_header(&request, &peer.to_string()).await.unwrap();
        assert_eq!(addr, SocketAddr::new(IpAddr::V6(source), 4321));
        assert_eq!(remainder, PAYLOAD);
    }

    #[tokio::test]
    async fn valid_v2_local_uses_peer_address() {
        let peer: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let mut request = v2_header(0x0, 0x00, &[]);
        request.extend_from_slice(PAYLOAD);

        let (addr, remainder) = accept_header(&request, &peer.to_string()).await.unwrap();
        assert_eq!(addr, peer);
        assert_eq!(remainder, PAYLOAD);
    }

    #[tokio::test]
    async fn valid_v2_unspec_uses_peer_address() {
        let peer: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let mut request = v2_header(0x1, 0x00, &[]);
        request.extend_from_slice(PAYLOAD);

        let (addr, remainder) = accept_header(&request, &peer.to_string()).await.unwrap();
        assert_eq!(addr, peer);
        assert_eq!(remainder, PAYLOAD);
    }

    #[tokio::test]
    async fn spoofed_v1_header_from_untrusted_peer_is_rejected() {
        let (mut client, server) = tokio::io::duplex(1024);
        client
            .write_all(b"PROXY TCP4 1.2.3.4 5.6.7.8 1 2\r\n")
            .await
            .unwrap();

        let peer: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let cfg = ProxyProtocolConfig {
            trusted_cidrs: CidrAllowlist::from_cidrs(["10.0.0.0/8"]).unwrap(),
            header_timeout: Duration::from_secs(1),
        };
        let err = accept_with_proxy_protocol(server, peer, &cfg)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("spoofed PROXY protocol header"), "{err}");
    }

    #[tokio::test]
    async fn spoofed_v2_header_from_untrusted_peer_is_rejected() {
        let (mut client, server) = tokio::io::duplex(1024);
        client.write_all(V2_SIGNATURE).await.unwrap();

        let peer: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let cfg = ProxyProtocolConfig {
            trusted_cidrs: CidrAllowlist::from_cidrs(["10.0.0.0/8"]).unwrap(),
            header_timeout: Duration::from_secs(1),
        };
        let err = accept_with_proxy_protocol(server, peer, &cfg)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("spoofed PROXY protocol header"), "{err}");
    }

    #[tokio::test]
    async fn untrusted_non_proxy_prefix_passes_through() {
        let (mut client, server) = tokio::io::duplex(1024);
        client.write_all(PAYLOAD).await.unwrap();
        drop(client);

        let peer: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let cfg = ProxyProtocolConfig {
            trusted_cidrs: CidrAllowlist::from_cidrs(["10.0.0.0/8"]).unwrap(),
            header_timeout: Duration::from_secs(1),
        };
        let (addr, mut stream) = accept_with_proxy_protocol(server, peer, &cfg)
            .await
            .unwrap();
        assert_eq!(addr, peer);
        let mut remainder = Vec::new();
        stream.read_to_end(&mut remainder).await.unwrap();
        assert_eq!(remainder, PAYLOAD);
    }

    #[tokio::test]
    async fn trusted_peer_missing_header_times_out() {
        let (_client, server) = tokio::io::duplex(1024);
        let peer: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let cfg = config_for(peer, Duration::from_millis(40));

        let err = accept_with_proxy_protocol(server, peer, &cfg)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("timed out"), "{err}");
    }

    #[tokio::test]
    async fn trusted_peer_closed_before_header_is_rejected() {
        let (client, server) = tokio::io::duplex(1024);
        drop(client);
        let peer: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let cfg = config_for(peer, Duration::from_secs(1));

        let err = accept_with_proxy_protocol(server, peer, &cfg)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("closed before"), "{err}");
    }

    #[tokio::test]
    async fn trusted_peer_malformed_header_is_rejected() {
        let peer: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let err = accept_header(b"GET / HTTP/1.1\r\n", &peer.to_string())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing PROXY protocol header"), "{err}");

        let err = accept_header(b"PROXY TCP4 nope 5.6.7.8 1 2\r\n", &peer.to_string())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid source address"), "{err}");
    }

    #[tokio::test]
    async fn trusted_peer_oversized_v1_header_is_rejected() {
        let peer: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let mut request = b"PROXY TCP4 1.2.3.4 5.6.7.8 1 ".to_vec();
        request.extend(std::iter::repeat_n(b'x', 200));
        let err = accept_header(&request, &peer.to_string())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("exceeds 107 bytes"), "{err}");
    }

    #[tokio::test]
    async fn trusted_peer_oversized_v2_header_is_rejected() {
        let peer: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let mut request = Vec::new();
        request.extend_from_slice(V2_SIGNATURE);
        request.push(0x21);
        request.push(0x11);
        request.extend_from_slice(&(V2_MAX_PAYLOAD_BYTES as u16 + 1).to_be_bytes());
        let err = accept_header(&request, &peer.to_string())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("exceeds 520 bytes"), "{err}");
    }

    #[tokio::test]
    async fn disabled_config_returns_peer_and_original_stream() {
        let (mut client, server) = tokio::io::duplex(1024);
        client.write_all(PAYLOAD).await.unwrap();
        drop(client);

        let peer: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let cfg = ProxyProtocolConfig::default();
        assert!(!cfg.is_enabled());
        let (addr, mut stream) = accept_with_proxy_protocol(server, peer, &cfg)
            .await
            .unwrap();
        assert_eq!(addr, peer);
        let mut remainder = Vec::new();
        stream.read_to_end(&mut remainder).await.unwrap();
        assert_eq!(remainder, PAYLOAD);
    }
}
