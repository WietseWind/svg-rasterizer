//! Outbound URL guard (SSRF protection).
//!
//! The service fetches a caller-given URL. Without a guard, a caller can make it connect to loopback,
//! the docker network, the host, cloud metadata or our own infrastructure, and read the result from the
//! error text. Three layers close that:
//!
//! 1. `validate_url`: only http/https, ports 80/443, no user info, no IP literal outside the public
//!    internet (or in `EXTRA_BLOCKED_CIDRS`), no single-label or local host names. Checked for the request URL and for every redirect hop.
//! 2. `GuardedResolver`: every DNS answer is checked; if any address is not public, the name is refused.
//!    This also covers DNS rebinding (the check runs on the address that is used for the connection).
//! 3. Redirects: at most `MAX_REDIRECTS`, and each hop goes through `validate_url`.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::OnceLock;

use hyper::client::connect::dns::Name;
use reqwest::dns::{Addrs, Resolve, Resolving};
use reqwest::Url;

/// Maximum number of redirects that a fetch follows.
pub const MAX_REDIRECTS: usize = 3;

/// Extra address ranges to refuse, from the env var `EXTRA_BLOCKED_CIDRS` (comma-separated, e.g.
/// `198.51.100.0/24,2001:db8::/32`). Use it for your own public ranges: services there may trust
/// the egress address of this service. Read once; an invalid entry stops the service at start.
fn extra_blocked() -> &'static [(IpAddr, u8)] {
    static EXTRA: OnceLock<Vec<(IpAddr, u8)>> = OnceLock::new();
    EXTRA.get_or_init(|| {
        std::env::var("EXTRA_BLOCKED_CIDRS")
            .map(|v| parse_cidrs(&v).expect("Invalid EXTRA_BLOCKED_CIDRS"))
            .unwrap_or_default()
    })
}

/// Load `EXTRA_BLOCKED_CIDRS` at start (an invalid value stops the service there, not at the first
/// request). Returns the number of extra ranges.
pub fn init() -> usize {
    extra_blocked().len()
}

/// Parse a comma-separated list of CIDR ranges.
pub fn parse_cidrs(list: &str) -> Result<Vec<(IpAddr, u8)>, String> {
    list.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|item| {
            let (ip, prefix) = item.split_once('/').ok_or_else(|| format!("missing /prefix in {}", item))?;
            let ip: IpAddr = ip.parse().map_err(|_| format!("bad address in {}", item))?;
            let prefix: u8 = prefix.parse().map_err(|_| format!("bad prefix in {}", item))?;
            let max = if ip.is_ipv4() { 32 } else { 128 };
            if prefix > max {
                return Err(format!("prefix too long in {}", item));
            }
            Ok((ip, prefix))
        })
        .collect()
}

fn in_ranges(ip: IpAddr, ranges: &[(IpAddr, u8)]) -> bool {
    ranges.iter().any(|(net, p)| match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(n)) => v4_in(a, *n, *p),
        (IpAddr::V6(a), IpAddr::V6(n)) => v6_in(a, *n, *p),
        _ => false,
    })
}

/// Host name suffixes that never point to a public service (or are known DNS-rebind helpers).
const BLOCKED_NAME_SUFFIXES: &[&str] = &[
    "localhost",
    "localdomain",
    "local",
    "internal",
    "lan",
    "intranet",
    "corp",
    "home.arpa",
    "nip.io",
    "sslip.io",
    "xip.io",
    "rbndr.us",
    "localtest.me",
    "lvh.me",
    "traefik.me",
    "vcap.me",
    "lacolhost.com",
    "1u.ms",
];

fn v4_in(ip: Ipv4Addr, net: Ipv4Addr, prefix: u8) -> bool {
    let mask: u32 = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
    (u32::from(ip) & mask) == (u32::from(net) & mask)
}

fn v6_in(ip: Ipv6Addr, net: Ipv6Addr, prefix: u8) -> bool {
    let mask: u128 = if prefix == 0 { 0 } else { u128::MAX << (128 - prefix) };
    (u128::from(ip) & mask) == (u128::from(net) & mask)
}

/// True only for an IPv4 address on the public internet that is not in `EXTRA_BLOCKED_CIDRS`.
pub fn ipv4_is_public(ip: Ipv4Addr) -> bool {
    const NOT_PUBLIC: &[(Ipv4Addr, u8)] = &[
        (Ipv4Addr::new(0, 0, 0, 0), 8),       // "this network"
        (Ipv4Addr::new(10, 0, 0, 0), 8),      // private
        (Ipv4Addr::new(100, 64, 0, 0), 10),   // CGNAT
        (Ipv4Addr::new(127, 0, 0, 0), 8),     // loopback
        (Ipv4Addr::new(169, 254, 0, 0), 16),  // link-local, cloud metadata
        (Ipv4Addr::new(172, 16, 0, 0), 12),   // private, docker networks
        (Ipv4Addr::new(192, 0, 0, 0), 24),    // IETF protocol assignments
        (Ipv4Addr::new(192, 0, 2, 0), 24),    // documentation
        (Ipv4Addr::new(192, 88, 99, 0), 24),  // 6to4 relay anycast
        (Ipv4Addr::new(192, 168, 0, 0), 16),  // private
        (Ipv4Addr::new(198, 18, 0, 0), 15),   // benchmarking
        (Ipv4Addr::new(198, 51, 100, 0), 24), // documentation
        (Ipv4Addr::new(203, 0, 113, 0), 24),  // documentation
        (Ipv4Addr::new(224, 0, 0, 0), 4),     // multicast
        (Ipv4Addr::new(240, 0, 0, 0), 4),     // reserved + broadcast
    ];
    !NOT_PUBLIC.iter().any(|(net, p)| v4_in(ip, *net, *p)) && !in_ranges(IpAddr::V4(ip), extra_blocked())
}

/// True only for a global unicast IPv6 address that is not in `EXTRA_BLOCKED_CIDRS` and does not
/// embed a non-public IPv4 address.
pub fn ipv6_is_public(ip: Ipv6Addr) -> bool {
    let seg = ip.segments();
    // IPv4-mapped (::ffff:a.b.c.d) and IPv4-compatible (::a.b.c.d): judge the IPv4 address.
    if seg[0..5] == [0, 0, 0, 0, 0] && (seg[5] == 0xffff || seg[5] == 0) {
        let v4 = Ipv4Addr::new((seg[6] >> 8) as u8, seg[6] as u8, (seg[7] >> 8) as u8, seg[7] as u8);
        return seg[5] == 0xffff && ipv4_is_public(v4);
    }
    // NAT64 well-known prefix 64:ff9b::/96: judge the embedded IPv4 address.
    if v6_in(ip, Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, 0, 0), 96) {
        let v4 = Ipv4Addr::new((seg[6] >> 8) as u8, seg[6] as u8, (seg[7] >> 8) as u8, seg[7] as u8);
        return ipv4_is_public(v4);
    }
    // 6to4 2002::/16: judge the embedded IPv4 address.
    if v6_in(ip, Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16) {
        let v4 = Ipv4Addr::new((seg[1] >> 8) as u8, seg[1] as u8, (seg[2] >> 8) as u8, seg[2] as u8);
        return ipv4_is_public(v4);
    }
    // Only global unicast 2000::/3 is public.
    if !v6_in(ip, Ipv6Addr::new(0x2000, 0, 0, 0, 0, 0, 0, 0), 3) {
        return false;
    }
    const NOT_PUBLIC: &[(Ipv6Addr, u8)] = &[
        (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 32),     // Teredo (embedded address is hidden)
        (Ipv6Addr::new(0x2001, 0x2, 0, 0, 0, 0, 0, 0), 48),   // benchmarking
        (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32), // documentation
        (Ipv6Addr::new(0x2001, 0x10, 0, 0, 0, 0, 0, 0), 28),  // ORCHID
        (Ipv6Addr::new(0x2001, 0x20, 0, 0, 0, 0, 0, 0), 28),  // ORCHIDv2
    ];
    !NOT_PUBLIC.iter().any(|(net, p)| v6_in(ip, *net, *p)) && !in_ranges(IpAddr::V6(ip), extra_blocked())
}

/// True only for an address on the public internet that is not in `EXTRA_BLOCKED_CIDRS`.
pub fn ip_is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => ipv4_is_public(v4),
        IpAddr::V6(v6) => ipv6_is_public(v6),
    }
}

fn name_is_blocked(name: &str) -> bool {
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    if name.is_empty() || !name.contains('.') {
        return true; // single-label names: docker service names, "localhost", ...
    }
    BLOCKED_NAME_SUFFIXES
        .iter()
        .any(|s| name == *s || name.ends_with(&format!(".{}", s)))
}

/// Check a URL before the service fetches it (also used for every redirect hop).
/// The error text is safe to show to the caller.
pub fn validate_url(raw: &str) -> Result<Url, &'static str> {
    let url = Url::parse(raw).map_err(|_| "URL is not valid")?;
    match url.scheme() {
        "http" | "https" => {}
        _ => return Err("URL scheme not allowed (only http and https)"),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URL with user info not allowed");
    }
    match url.port_or_known_default() {
        Some(80) | Some(443) => {}
        _ => return Err("URL port not allowed (only 80 and 443)"),
    }
    // The URL parser already normalises IPv4 forms (hex, octal, decimal, short) to dotted form,
    // and writes IPv6 hosts in brackets.
    let host = url.host_str().ok_or("URL has no host")?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    match bare.parse::<IpAddr>() {
        Ok(ip) => {
            if !ip_is_public(ip) {
                return Err("URL host not allowed");
            }
        }
        Err(_) => {
            if name_is_blocked(bare) {
                return Err("URL host not allowed");
            }
        }
    }
    Ok(url)
}

/// DNS resolver for reqwest that refuses a name when any of its addresses is not public.
/// reqwest uses it for every connection, also after a redirect, so a DNS answer that changes
/// between the check and the connection (rebinding) cannot reach an internal address.
pub struct GuardedResolver;

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            if name_is_blocked(&host) {
                return Err(Box::new(io::Error::new(io::ErrorKind::PermissionDenied, "host not allowed"))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if addrs.is_empty() || addrs.iter().any(|a| !ip_is_public(a.ip())) {
                log::warn!("Blocked outbound connection: {} resolves to a non-public address", host);
                return Err(Box::new(io::Error::new(io::ErrorKind::PermissionDenied, "address not allowed"))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// Redirect policy: at most `MAX_REDIRECTS`, and every hop must pass `validate_url`.
pub fn redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else if validate_url(attempt.url().as_str()).is_err() {
            log::warn!("Blocked redirect to {}", attempt.url());
            attempt.error("redirect target not allowed")
        } else {
            attempt.follow()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_and_non_public_addresses() {
        for ok in ["1.1.1.1", "8.8.8.8", "104.16.1.1", "2606:4700::1111", "2a00:1450:4001::200e", "::ffff:8.8.8.8", "64:ff9b::808:808"] {
            assert!(ip_is_public(ok.parse().unwrap()), "{} must be public", ok);
        }
        for bad in [
            "127.0.0.1", "10.1.2.3", "172.17.0.1", "172.18.0.39", "192.168.1.1", "169.254.169.254", "100.100.100.200",
            "0.0.0.0", "255.255.255.255", "224.0.0.1",
            "::1", "::", "fe80::1", "fc00::1", "fd12::1", "ff02::1", "::ffff:127.0.0.1", "::127.0.0.1",
            "::ffff:169.254.169.254", "64:ff9b::7f00:1", "2002:7f00:1::", "2001:0:4136:e378::1", "2001:db8::1",
        ] {
            assert!(!ip_is_public(bad.parse().unwrap()), "{} must not be public", bad);
        }
    }

    #[test]
    fn url_validation() {
        for ok in [
            "https://xaman.app/_nuxt/logo-light.862dc64c.svg",
            "https://xumm.app/ipfs/65098a9e5091879e3efd05ec1234d6c3?v=2",
            "http://example.com/a.svg",
            "https://example.com:443/a.svg",
            "https://8.8.8.8/a.svg",
        ] {
            assert!(validate_url(ok).is_ok(), "{} must be allowed", ok);
        }
        for bad in [
            "http://127.0.0.1:3000/", "http://localhost/", "http://localhost./", "http://traefik/", "http://coolify:8000/",
            "http://172.17.0.1:8000/", "http://0x7f000001/", "http://2130706433/", "http://0177.0.0.1/", "http://127.1/",
            "http://[::1]/", "http://[::ffff:127.0.0.1]/", "http://169.254.169.254/latest/meta-data/",
            "http://metadata.google.internal/", "http://host.docker.internal/", "http://a.127.0.0.1.nip.io/",
            "http://x.rbndr.us/", "file:///etc/passwd", "gopher://127.0.0.1:6379/_x", "ftp://example.com/a.svg",
            "data:image/svg+xml,<svg/>", "https://user:pw@example.com/a.svg", "https://example.com@127.0.0.1/",
            "http://example.com:8000/a.svg", "https://example.com:6379/", "not a url", "",
        ] {
            assert!(validate_url(bad).is_err(), "{} must be refused", bad);
        }
    }

    #[test]
    fn extra_ranges() {
        let r = parse_cidrs("198.51.100.0/24, 2001:db8:100::/48").unwrap();
        assert!(in_ranges("198.51.100.7".parse().unwrap(), &r));
        assert!(in_ranges("2001:db8:100::1".parse().unwrap(), &r));
        assert!(!in_ranges("198.51.101.7".parse().unwrap(), &r));
        assert!(!in_ranges("8.8.8.8".parse().unwrap(), &r));
        assert!(parse_cidrs("1.2.3.4").is_err());
        assert!(parse_cidrs("1.2.3.4/33").is_err());
        assert!(parse_cidrs("").unwrap().is_empty());
    }

    #[tokio::test]
    async fn redirect_to_internal_is_refused() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // Local server that answers every request with a redirect to an internal address.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{}/internal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    port
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        // First hop goes straight to the test server (no resolver, no URL check): only the
        // redirect policy is under test here.
        let client = reqwest::Client::builder().redirect(redirect_policy()).no_proxy().build().unwrap();
        let err = client.get(format!("http://127.0.0.1:{}/start", port)).send().await.unwrap_err();
        assert!(err.is_redirect(), "redirect to an internal address must be refused, got: {}", err);
    }

    #[tokio::test]
    async fn resolver_refuses_loopback_names() {
        let r = GuardedResolver;
        assert!(r.resolve("localhost".parse().unwrap()).await.is_err());
        assert!(r.resolve("postgres".parse().unwrap()).await.is_err());
    }
}
