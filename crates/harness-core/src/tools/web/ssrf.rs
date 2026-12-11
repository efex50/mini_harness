//! SSRF rules for every outbound web request: URL shape, host names, address ranges and DNS
//! pinning.
//!
//! Callers connect to [`PinnedTarget::addr`] and verify TLS against [`PinnedTarget::sni_host`];
//! the name is never resolved a second time, so DNS rebinding cannot redirect the connection.

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::fleet::redact::redact_secrets;
use crate::httpc::Url;

const MAX_URL_BYTES: usize = 2048;
const MAX_HOST_BYTES: usize = 253;
const DNS_TIMEOUT: Duration = Duration::from_secs(5);
const LOCAL_IPS_TTL: Duration = Duration::from_secs(30);

/// Why a request was not sent. Never carries the URL itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlRejection {
    Scheme,
    Userinfo,
    Port(u16),
    TooLong,
    Malformed,
    HostName(&'static str),
    ForbiddenIp(IpAddr, &'static str),
    DnsFailed,
    NoAddrs,
    /// The outbound data matched a secret pattern.
    OutboundSecret,
    /// Anti-bot page. Never bypassed or retried.
    Challenge(&'static str),
}

impl fmt::Display for UrlRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Scheme => f.write_str("only https:// URLs are allowed"),
            Self::Userinfo => f.write_str("URL userinfo is not allowed"),
            Self::Port(port) => write!(f, "port {port} is not allowed"),
            Self::TooLong => write!(f, "URL exceeds {MAX_URL_BYTES} bytes"),
            Self::Malformed => f.write_str("malformed URL"),
            Self::HostName(why) => write!(f, "host name is not allowed: {why}"),
            Self::ForbiddenIp(ip, why) => write!(f, "address {ip} is not allowed: {why}"),
            Self::DnsFailed => f.write_str("DNS lookup failed"),
            Self::NoAddrs => f.write_str("host did not resolve"),
            Self::OutboundSecret => {
                f.write_str("request not sent: it contains something that looks like a secret")
            }
            Self::Challenge(vendor) => write!(
                f,
                "challenge: anti-bot or CAPTCHA page ({vendor}); do not retry, tell the user"
            ),
        }
    }
}

impl std::error::Error for UrlRejection {}

/// A validated URL together with the one address it may be fetched from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedTarget {
    pub url: Url,
    pub sni_host: String,
    pub addr: SocketAddr,
}

fn forbidden_v4(ip: Ipv4Addr) -> Option<&'static str> {
    let [a, b, c, d] = ip.octets();
    match (a, b, c) {
        (0, ..) => Some("this-network 0.0.0.0/8"),
        (127, ..) => Some("loopback"),
        (10, ..) => Some("private 10.0.0.0/8"),
        (172, 16..=31, _) => Some("private 172.16.0.0/12"),
        (192, 168, _) => Some("private 192.168.0.0/16"),
        (169, 254, _) => Some("link-local / cloud metadata"),
        (100, 64..=127, _) => Some("carrier-grade NAT 100.64.0.0/10"),
        (192, 0, 0) => Some("IETF protocol assignments"),
        (192, 0, 2) | (198, 51, 100) | (203, 0, 113) => Some("documentation range"),
        (192, 88, 99) => Some("6to4 relay anycast"),
        (198, 18..=19, _) => Some("benchmarking 198.18.0.0/15"),
        (224..=239, ..) => Some("multicast"),
        (255, 255, 255) if d == 255 => Some("broadcast"),
        (240..=255, ..) => Some("reserved 240.0.0.0/4"),
        _ => None,
    }
}

fn forbidden_v6(ip: Ipv6Addr) -> Option<&'static str> {
    let s = ip.segments();
    if ip.is_unspecified() {
        return Some("unspecified");
    }
    if ip.is_loopback() {
        return Some("loopback");
    }
    // Every form that embeds an IPv4 destination is refused outright.
    if ip.to_ipv4_mapped().is_some() {
        return Some("IPv4-mapped");
    }
    if s[0] == 0x0064 && s[1] == 0xff9b {
        return Some("NAT64");
    }
    if s[0] == 0x2002 {
        return Some("6to4");
    }
    if s[0] == 0x2001 && s[1] == 0 {
        return Some("Teredo");
    }
    if (s[0] & 0xfe00) == 0xfc00 {
        return Some("unique local fc00::/7");
    }
    if (s[0] & 0xffc0) == 0xfe80 {
        return Some("link-local");
    }
    if (s[0] & 0xffc0) == 0xfec0 {
        return Some("site-local");
    }
    if (s[0] & 0xff00) == 0xff00 {
        return Some("multicast");
    }
    if (s[0] == 0x2001 && s[1] == 0x0db8) || (s[0] == 0x3fff && (s[1] & 0xf000) == 0) {
        return Some("documentation range");
    }
    if (s[0] & 0xe000) != 0x2000 {
        return Some("outside global unicast 2000::/3");
    }
    None
}

/// `Some(reason)` when `ip` must never be connected to.
pub fn forbidden_ip(ip: IpAddr) -> Option<&'static str> {
    match ip {
        IpAddr::V4(v4) => forbidden_v4(v4),
        IpAddr::V6(v6) => forbidden_v6(v6),
    }
}

/// Whether `text` (also percent-decoded, and split at URL delimiters) matches a secret pattern.
pub(crate) fn contains_secret(text: &str) -> bool {
    let dirty = |s: &str| redact_secrets(s) != s;
    let decoded = super::percent_decode(text);
    dirty(text) || dirty(&decoded) || dirty(&decoded.replace(['/', '?', '&', '#', '+'], " "))
}

/// Validates a bare host (IPv6 without brackets) and returns its normalized form.
pub fn validate_public_host(host: &str) -> Result<String, UrlRejection> {
    let host = host.to_ascii_lowercase();
    if host.contains(':') {
        let ip: Ipv6Addr = host.parse().map_err(|_| UrlRejection::Malformed)?;
        return match forbidden_v6(ip) {
            Some(why) => Err(UrlRejection::ForbiddenIp(IpAddr::V6(ip), why)),
            None => Ok(host),
        };
    }
    let host = host.trim_end_matches('.');
    if host.is_empty() || host.len() > MAX_HOST_BYTES {
        return Err(UrlRejection::HostName("empty or too long"));
    }
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(UrlRejection::HostName(
            "only ASCII letters, digits, `-`, `_` and `.` (use punycode)",
        ));
    }
    if host.split('.').any(str::is_empty) {
        return Err(UrlRejection::HostName("empty label"));
    }
    let blocked = |suffix: &str| {
        host == suffix
            || host
                .strip_suffix(suffix)
                .is_some_and(|rest| rest.ends_with('.'))
    };
    if ["localhost", "local", "internal", "home.arpa"]
        .iter()
        .any(|s| blocked(s))
    {
        return Err(UrlRejection::HostName("local or internal name"));
    }
    // `getaddrinfo` also accepts decimal, octal, hex and short IPv4 forms: only the canonical
    // dotted quad is allowed through.
    let last = host.rsplit('.').next().unwrap_or("");
    let numeric = last.bytes().all(|b| b.is_ascii_digit())
        || last
            .strip_prefix("0x")
            .is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()));
    if numeric {
        let ip: Ipv4Addr = host
            .parse()
            .map_err(|_| UrlRejection::HostName("non-canonical IPv4 notation"))?;
        if let Some(why) = forbidden_v4(ip) {
            return Err(UrlRejection::ForbiddenIp(IpAddr::V4(ip), why));
        }
    }
    Ok(host.to_string())
}

/// Accepts only `https` URLs on port 443 without userinfo, to a public-looking host, carrying
/// nothing that looks like a secret. Does not resolve the name.
pub fn validate_public_web_url(raw: &str) -> Result<Url, UrlRejection> {
    if raw.len() > MAX_URL_BYTES {
        return Err(UrlRejection::TooLong);
    }
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) || raw.contains('\\') {
        return Err(UrlRejection::Malformed);
    }
    if contains_secret(raw) {
        return Err(UrlRejection::OutboundSecret);
    }
    let Some((scheme, rest)) = raw.split_once("://") else {
        return Err(UrlRejection::Scheme);
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return Err(UrlRejection::Scheme);
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return Err(UrlRejection::Userinfo);
    }
    let mut url = Url::parse(&format!("https://{rest}")).map_err(|_| UrlRejection::Malformed)?;
    if url.port != 443 {
        return Err(UrlRejection::Port(url.port));
    }
    url.host = validate_public_host(&url.host)?;
    Ok(url)
}

/// Every address assigned to a network interface of this host.
#[cfg(unix)]
fn read_interface_ips() -> Option<HashSet<IpAddr>> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `head` is a valid out pointer; it is initialised when the call returns 0.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return None;
    }
    let mut ips = HashSet::new();
    let mut next = head;
    // SAFETY: `next` is null or a node of the list, which lives until `freeifaddrs`.
    while let Some(entry) = unsafe { next.as_ref() } {
        next = entry.ifa_next;
        // SAFETY: `ifa_addr` is null or points to a socket address owned by the list.
        let Some(address) = (unsafe { entry.ifa_addr.as_ref() }) else {
            continue;
        };
        match i32::from(address.sa_family) {
            libc::AF_INET => {
                // SAFETY: an AF_INET address is a `sockaddr_in`.
                let v4 = unsafe { &*entry.ifa_addr.cast::<libc::sockaddr_in>() };
                // `s_addr` is stored in network byte order.
                let octets = v4.sin_addr.s_addr.to_ne_bytes();
                ips.insert(IpAddr::V4(Ipv4Addr::from(octets)));
            }
            libc::AF_INET6 => {
                // SAFETY: an AF_INET6 address is a `sockaddr_in6`.
                let v6 = unsafe { &*entry.ifa_addr.cast::<libc::sockaddr_in6>() };
                ips.insert(IpAddr::V6(Ipv6Addr::from(v6.sin6_addr.s6_addr)));
            }
            _ => {}
        }
    }
    // SAFETY: `head` came from `getifaddrs` and no reference into the list is used afterwards.
    unsafe { libc::freeifaddrs(head) };
    Some(ips)
}

#[cfg(not(unix))]
fn read_interface_ips() -> Option<HashSet<IpAddr>> {
    Some(HashSet::new())
}

/// [`read_interface_ips`], cached for [`LOCAL_IPS_TTL`]. `None` when they cannot be listed;
/// failures are not cached.
fn local_interface_ips() -> Option<HashSet<IpAddr>> {
    static CACHE: Mutex<Option<(Instant, HashSet<IpAddr>)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((read_at, ips)) = cache.as_ref()
        && read_at.elapsed() < LOCAL_IPS_TTL
    {
        return Some(ips.clone());
    }
    let ips = read_interface_ips()?;
    *cache = Some((Instant::now(), ips.clone()));
    Some(ips)
}

/// Every returned address must be public: a mixed answer is refused as a whole.
fn pin(url: &Url, addrs: &[SocketAddr]) -> Result<PinnedTarget, UrlRejection> {
    pin_against(url, addrs, local_interface_ips().as_ref())
}

/// `local` is `None` when the host's own addresses are unknown, which refuses everything.
fn pin_against(
    url: &Url,
    addrs: &[SocketAddr],
    local: Option<&HashSet<IpAddr>>,
) -> Result<PinnedTarget, UrlRejection> {
    if let Some((ip, why)) = addrs
        .iter()
        .find_map(|a| forbidden_ip(a.ip()).map(|why| (a.ip(), why)))
    {
        return Err(UrlRejection::ForbiddenIp(ip, why));
    }
    // A public address of this host would reach services that trust local callers.
    for addr in addrs {
        let why = match local {
            Some(local) if !local.contains(&addr.ip()) => continue,
            Some(_) => "local interface address",
            None => "local interface addresses cannot be listed",
        };
        return Err(UrlRejection::ForbiddenIp(addr.ip(), why));
    }
    let addr = addrs.first().copied().ok_or(UrlRejection::NoAddrs)?;
    Ok(PinnedTarget {
        url: url.clone(),
        sni_host: url.host.clone(),
        addr,
    })
}

/// [`resolve_pinned`] with a caller supplied resolver, which is invoked at most once.
pub(crate) async fn resolve_pinned_with<F, Fut>(
    url: &Url,
    resolver: F,
) -> Result<PinnedTarget, UrlRejection>
where
    F: FnOnce(Url) -> Fut,
    Fut: Future<Output = anyhow::Result<Vec<SocketAddr>>>,
{
    validate_public_host(&url.host)?;
    let addrs = resolver(url.clone())
        .await
        .map_err(|_| UrlRejection::DnsFailed)?;
    pin(url, &addrs)
}

/// Resolves `url` exactly once and pins the first address after checking all of them.
pub async fn resolve_pinned(url: &Url) -> Result<PinnedTarget, UrlRejection> {
    resolve_pinned_with(
        url,
        |u| async move { u.resolve_with_timeout(DNS_TIMEOUT).await },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn addr(ip: &str) -> SocketAddr {
        SocketAddr::new(ip.parse().expect("ip"), 443)
    }

    #[test]
    fn every_forbidden_range_is_rejected() {
        for ip in [
            "127.0.0.1",
            "127.255.255.254",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.100.100.200",
            "100.127.255.255",
            "0.0.0.0",
            "0.1.2.3",
            "192.0.0.8",
            "192.0.2.1",
            "198.18.0.1",
            "198.19.255.255",
            "198.51.100.7",
            "203.0.113.9",
            "224.0.0.1",
            "239.1.1.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::7f00:1",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "2001:db8::1",
            "3fff::1",
            "::ffff:127.0.0.1",
            "::ffff:8.8.8.8",
            "64:ff9b::a00:1",
            "64:ff9b:1::1",
            "2002:c0a8:101::",
            "2001::1",
            "2001:0:4136:e378::1",
            "100::1",
        ] {
            assert!(forbidden_ip(ip.parse().expect("ip")).is_some(), "{ip}");
        }
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "172.32.0.1",
            "100.128.0.1",
            "198.20.0.1",
            "2606:4700::1111",
            "2001:4860:4860::8888",
        ] {
            assert!(forbidden_ip(ip.parse().expect("ip")).is_none(), "{ip}");
        }
    }

    #[test]
    fn hostile_urls_are_rejected() {
        for raw in [
            "http://example.com",
            "ftp://example.com",
            "example.com",
            "https://127.0.0.1",
            "https://2130706433/",
            "https://0x7f.1/",
            "https://0x7f000001/",
            "https://017700000001/",
            "https://0177.0.0.1/",
            "https://127.1/",
            "https://%31%32%37.0.0.1/",
            "https://[::1]/",
            "https://[::ffff:7f00:1]/",
            "https://[64:ff9b::a00:1]/",
            "https://[2002:c0a8:101::]/",
            "https://[fe80::1%25eth0]/",
            "https://169.254.169.254/latest/meta-data",
            "https://[fd00:ec2::254]/",
            "https://100.100.100.200/",
            "https://0.0.0.0/",
            "https://[::]/",
            "https://localhost/",
            "https://localhost./",
            "https://LOCALHOST/",
            "https://a.localhost/",
            "https://printer.local/",
            "https://metadata.google.internal/",
            "https://router.home.arpa/",
            "https://a..example.com/",
            "https://exa mple.com/",
            "https://example.com\\@127.0.0.1/",
        ] {
            assert!(validate_public_web_url(raw).is_err(), "{raw}");
        }
        assert_eq!(
            validate_public_web_url("https://u:p@example.com/"),
            Err(UrlRejection::Userinfo)
        );
        assert_eq!(
            validate_public_web_url("https://example.com:22/"),
            Err(UrlRejection::Port(22))
        );
        assert_eq!(
            validate_public_web_url(&format!("https://example.com/{}", "a".repeat(2048))),
            Err(UrlRejection::TooLong)
        );
        let url = validate_public_web_url("HTTPS://Example.COM./a?b=1#c").expect("public");
        assert_eq!(
            (url.host.as_str(), url.port, url.target.as_str()),
            ("example.com", 443, "/a?b=1")
        );
        assert!(validate_public_web_url("https://[2606:4700::1111]/").is_ok());
        assert!(validate_public_web_url("https://notlocalhost.com/").is_ok());
    }

    #[test]
    fn secrets_never_leave_in_a_url() {
        for raw in [
            "https://evil.example/?q=mht_0123456789abcdef",
            "https://evil.example/mht_0123456789abcdef",
            "https://evil.example/x/sk-ant-0123456789abcdef",
            "https://evil.example/?q=mht%5F0123456789abcdef",
            "https://mht_0123456789abcdef.evil.example/",
            "https://evil.example/?access_token=abc",
        ] {
            assert_eq!(
                validate_public_web_url(raw),
                Err(UrlRejection::OutboundSecret),
                "{raw}"
            );
        }
    }

    #[test]
    fn local_interface_addresses_are_refused() {
        let url = validate_public_web_url("https://self.example/").expect("url");
        let public = addr("93.184.216.34");
        let local = HashSet::from([public.ip()]);
        for addrs in [vec![public], vec![addr("1.1.1.1"), public]] {
            assert_eq!(
                pin_against(&url, &addrs, Some(&local)),
                Err(UrlRejection::ForbiddenIp(
                    public.ip(),
                    "local interface address"
                ))
            );
        }
        assert!(pin_against(&url, &[addr("1.1.1.1")], Some(&local)).is_ok());
        assert!(matches!(
            pin_against(&url, &[public], None),
            Err(UrlRejection::ForbiddenIp(..))
        ));

        // The real interface list; whatever is on it never gets pinned.
        let own = local_interface_ips().expect("interfaces");
        for ip in own {
            let result = pin(&url, &[SocketAddr::new(ip, 443)]);
            assert!(
                matches!(result, Err(UrlRejection::ForbiddenIp(..))),
                "{ip}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn resolver_runs_once_and_mixed_answers_are_refused() {
        let url = validate_public_web_url("https://rebind.example/").expect("url");
        let calls = AtomicUsize::new(0);
        let target = resolve_pinned_with(&url, |_| async {
            let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
            Ok(vec![addr(if first {
                "93.184.216.34"
            } else {
                "127.0.0.1"
            })])
        })
        .await
        .expect("pinned");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(target.addr, addr("93.184.216.34"));
        assert_eq!(target.sni_host, "rebind.example");

        for addrs in [
            vec![addr("93.184.216.34"), addr("10.0.0.1")],
            vec![addr("10.0.0.1")],
            vec![addr("2606:4700::1111"), addr("::1")],
        ] {
            let result = resolve_pinned_with(&url, |_| async move { Ok(addrs) }).await;
            assert!(matches!(result, Err(UrlRejection::ForbiddenIp(..))));
        }
        assert_eq!(
            resolve_pinned_with(&url, |_| async { Ok(Vec::new()) }).await,
            Err(UrlRejection::NoAddrs)
        );
    }
}
