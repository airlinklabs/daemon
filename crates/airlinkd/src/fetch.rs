//! Downloads on behalf of users. Only public addresses are reachable, checked for every connection.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            let o = a.octets();
            !(a.is_private()
                || a.is_loopback()
                || a.is_link_local()
                || a.is_broadcast()
                || a.is_documentation()
                || a.is_multicast()
                || a.is_unspecified()
                || o[0] == 0
                || o[0] >= 240
                || (o[0] == 100 && o[1] & 0xc0 == 64)
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 198 && o[1] & 0xfe == 18))
        }
        IpAddr::V6(a) => {
            if let Some(v4) = a.to_ipv4_mapped() {
                return is_public(v4.into());
            }
            let s = a.segments();
            // Only global unicast, without the ranges that embed or tunnel IPv4 addresses.
            s[0] & 0xe000 == 0x2000
                && !(s[0] == 0x2001 && s[1] < 0x200)
                && s[0] != 0x2002
                && !(s[0] == 0x2001 && s[1] == 0xdb8)
        }
    }
}
struct Public;
impl reqwest::dns::Resolve for Public {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let all: Vec<SocketAddr> =
                tokio::net::lookup_host((name.as_str(), 0)).await?.filter(|a| is_public(a.ip())).collect();
            if all.is_empty() {
                return Err("address_blocked".into());
            }
            Ok(Box::new(all.into_iter()) as reqwest::dns::Addrs)
        })
    }
}
pub fn allowed(u: &reqwest::Url) -> bool {
    if !matches!(u.scheme(), "http" | "https") || !u.username().is_empty() {
        return false;
    }
    match u.host_str().map(|h| h.trim_matches(['[', ']'])) {
        Some(h) => h.parse::<IpAddr>().map_or(!h.is_empty() && h != "localhost", is_public),
        None => false,
    }
}
/// The resolver filter also covers redirects and changing DNS answers, because the connection uses its result.
pub fn client(cfg: &crate::config::Config) -> anyhow::Result<reqwest::Client> {
    build(
        cfg,
        reqwest::redirect::Policy::custom(|a| {
            if a.previous().len() > 8 {
                a.error("too many redirects")
            } else if allowed(a.url()) {
                a.follow()
            } else {
                a.error("address_blocked")
            }
        }),
    )
}
/// Never follows redirects. Plugins use it, because their rights name single hosts.
pub fn strict(cfg: &crate::config::Config) -> anyhow::Result<reqwest::Client> {
    build(cfg, reqwest::redirect::Policy::none())
}
fn build(cfg: &crate::config::Config, policy: reqwest::redirect::Policy) -> anyhow::Result<reqwest::Client> {
    let b = reqwest::Client::builder()
        .tls_backend_preconfigured((*crate::link::tls(cfg)?).clone())
        .user_agent("airlinkd")
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .redirect(policy);
    Ok(match &cfg.limits.fetch_proxy {
        // The proxy resolves names itself, so blocking private addresses is then its job as well.
        Some(p) => b.proxy(reqwest::Proxy::all(p)?).build()?,
        None => b.no_proxy().dns_resolver(Arc::new(Public)).build()?,
    })
}
/// Name for a downloaded file, from the response header or the address.
pub fn name(r: &reqwest::Response) -> String {
    let header = r.headers().get("content-disposition").and_then(|v| v.to_str().ok()).and_then(|v| {
        v.split(';').find_map(|p| p.trim().strip_prefix("filename=").map(|n| n.trim_matches('"').to_owned()))
    });
    let n = header
        .or_else(|| r.url().path_segments().and_then(|mut s| s.next_back().map(str::to_owned)))
        .unwrap_or_default();
    let n: String = n
        .replace("%20", " ")
        .chars()
        .filter(|c| !c.is_control() && *c != '/' && *c != '\\')
        .take(200)
        .collect();
    if n.is_empty() || n == "." || n == ".." { "download".into() } else { n }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_addresses_are_blocked() {
        for a in [
            "127.0.0.1",
            "10.1.1.1",
            "169.254.169.254",
            "100.100.100.200",
            "192.168.0.1",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "2002:a00:1::",
        ] {
            assert!(!is_public(a.parse().unwrap()), "{a}");
        }
        for a in ["1.1.1.1", "2606:4700::1111"] {
            assert!(is_public(a.parse().unwrap()), "{a}");
        }
        for u in [
            "http://127.1/",
            "http://2130706433/",
            "http://[::1]/",
            "file:///etc/passwd",
            "http://localhost/",
            "http://user@1.1.1.1/",
        ] {
            assert!(!reqwest::Url::parse(u).is_ok_and(|u| allowed(&u)), "{u}");
        }
    }
    #[tokio::test]
    async fn names_with_private_addresses_do_not_resolve() {
        use reqwest::dns::Resolve;
        assert!(Public.resolve("localhost".parse().unwrap()).await.is_err());
    }
}
