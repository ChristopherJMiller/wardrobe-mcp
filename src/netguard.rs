//! Fetches of URLs a model chose reach only the public internet.
//!
//! Every name is resolved through [`PublicResolver`], which drops private, loopback, link-local,
//! shared (CGNAT), multicast and reserved addresses. Literal IP hosts, which skip the resolver,
//! are checked by [`check_url`], on the first request and on every redirect. Only http and https
//! on their default ports are allowed. (In the cluster a NetworkPolicy fences the pod as well.)

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::{Host, Url};

pub const MAX_REDIRECTS: usize = 5;

/// Whether `ip` is an ordinary public unicast address.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let s = v6.segments();
            !(v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // unique local
                || (s[0] & 0xffc0) == 0xfe80 // link-local
                || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
                || (s[0] == 0x0064 && s[1] == 0xff9b) // NAT64
                || (s[0] == 0x2002) // 6to4, which embeds any IPv4 address
                || s[..6] == [0, 0, 0, 0, 0, 0]) // IPv4-compatible
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10, shared address space
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24, protocol assignments
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18.0.0/15, benchmarking
        || o[0] >= 240) // reserved
}

/// Whether a URL may be fetched: http(s), default port, and no non-public literal address.
/// With `allow_loopback`, 127.0.0.1 and ::1 pass too: for tests only, never from configuration.
pub fn check_url(url: &Url, allow_loopback: bool) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "only http and https URLs can be fetched, not {}:",
            url.scheme()
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URLs with credentials are not fetched".into());
    }
    let ip = match url.host() {
        None => return Err("the URL has no host".into()),
        Some(Host::Domain(_)) => None,
        Some(Host::Ipv4(v4)) => Some(IpAddr::V4(v4)),
        Some(Host::Ipv6(v6)) => Some(IpAddr::V6(v6)),
    };
    if let Some(ip) = ip {
        if !(is_public(ip) || (allow_loopback && ip.is_loopback())) {
            return Err("the URL points at a private or reserved address".into());
        }
    }
    if url.port().is_some() && !(allow_loopback && ip.is_some_and(|i| i.is_loopback())) {
        return Err("only the default http and https ports are allowed".into());
    }
    Ok(())
}

/// Resolves names to their public addresses only.
#[derive(Debug, Clone, Default)]
pub struct PublicResolver {
    allow_loopback: bool,
}

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let allow_loopback = self.allow_loopback;
        let host = name.as_str().to_string();
        Box::pin(async move {
            let all: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let ok: Vec<SocketAddr> = all
                .into_iter()
                .filter(|a| is_public(a.ip()) || (allow_loopback && a.ip().is_loopback()))
                .collect();
            if ok.is_empty() {
                return Err(format!("{host} has no public address").into());
            }
            let addrs: Addrs = Box::new(ok.into_iter());
            Ok(addrs)
        })
    }
}

/// An HTTP client for model-chosen URLs.
pub fn client(user_agent: &str, timeout: Duration, allow_loopback: bool) -> reqwest::Client {
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        match check_url(attempt.url(), allow_loopback) {
            Ok(()) => attempt.follow(),
            Err(e) => attempt.error(format!("redirect refused: {e}")),
        }
    });
    reqwest::Client::builder()
        .user_agent(user_agent)
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        .redirect(policy)
        .dns_resolver(Arc::new(PublicResolver { allow_loopback }))
        .build()
        .expect("static HTTP client settings")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_addresses() {
        for s in ["1.1.1.1", "142.250.72.14", "2606:4700:4700::1111"] {
            assert!(is_public(s.parse().unwrap()), "{s}");
        }
        for s in [
            "127.0.0.1",
            "10.96.0.1",
            "172.16.0.1",
            "192.168.0.1",
            "169.254.169.254",
            "100.100.100.100",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "240.0.0.1",
            "198.18.0.1",
            "192.0.0.8",
            "::1",
            "::",
            "fd00::1",
            "fe80::1",
            "ff02::1",
            "::ffff:192.168.0.1",
            "::ffff:127.0.0.1",
            "64:ff9b::a00:1",
            "2002:c0a8:1::1",
            "2001:db8::1",
            "::192.168.0.1",
        ] {
            assert!(!is_public(s.parse().unwrap()), "{s}");
        }
    }

    #[test]
    fn urls() {
        let ok = |s: &str| check_url(&Url::parse(s).unwrap(), false);
        assert!(ok("https://image.example.com/a.jpg?w=400").is_ok());
        assert!(ok("http://93.184.216.34/a.jpg").is_ok());
        assert!(ok("file:///etc/passwd").is_err());
        assert!(ok("https://user:pw@example.com/").is_err());
        assert!(ok("http://127.0.0.1/").is_err());
        assert!(ok("http://[::1]/").is_err());
        assert!(ok("http://169.254.169.254/latest/meta-data/").is_err());
        assert!(ok("http://10.96.0.10/").is_err());
        assert!(ok("https://example.com:8443/").is_err());
        assert!(ok("http://2130706433/").is_err()); // 127.0.0.1 as a number
        assert!(check_url(&Url::parse("http://127.0.0.1:9999/x").unwrap(), true).is_ok());
    }
}
