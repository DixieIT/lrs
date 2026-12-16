//! Proxy settings from the environment: `HTTP_PROXY` / `HTTPS_PROXY` and the
//! `NO_PROXY` list. Lowercase variants are read when the upper-case ones are
//! unset.

use crate::url::{Scheme, Target};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

/// Where to send a request for a proxy: its address, and the value of its
/// `Proxy-Authorization` header when the proxy URL names credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyAddr {
    pub host: String,
    pub port: u16,
    pub authorization: Option<String>,
}

impl ProxyAddr {
    /// `[http://][user:pass@]host[:port]`. Anything else is no proxy.
    pub fn parse(url: &str) -> Option<Self> {
        let url = url.trim().trim_end_matches('/');
        let rest = url
            .strip_prefix("http://")
            .or_else(|| url.strip_prefix("https://"))
            .unwrap_or(url);
        let (userinfo, hostport) = match rest.rsplit_once('@') {
            Some((userinfo, hostport)) => (Some(userinfo), hostport),
            None => (None, rest),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((host, port)) => (host, port.parse::<u16>().ok()?),
            None => (hostport, 80),
        };
        if host.is_empty() {
            return None;
        }
        Some(Self {
            host: host.to_string(),
            port,
            authorization: userinfo.map(|u| format!("Basic {}", STANDARD.encode(u))),
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Proxies {
    pub http: Option<ProxyAddr>,
    pub https: Option<ProxyAddr>,
    /// Lowercase host suffixes; `*` matches every host.
    pub no_proxy: Vec<String>,
}

impl Proxies {
    /// Reads the variables through `var`, so the environment is the caller's.
    pub fn from_env(var: impl Fn(&str) -> Option<String>) -> Self {
        let get = |upper: &str, lower: &str| {
            var(upper).or_else(|| var(lower)).filter(|v| !v.trim().is_empty())
        };
        Self {
            http: get("HTTP_PROXY", "http_proxy").and_then(|v| ProxyAddr::parse(&v)),
            https: get("HTTPS_PROXY", "https_proxy").and_then(|v| ProxyAddr::parse(&v)),
            no_proxy: get("NO_PROXY", "no_proxy")
                .map(|list| list.split(',').map(normalize).filter(|e| !e.is_empty()).collect())
                .unwrap_or_default(),
        }
    }

    /// The proxy a request to `target` goes through, `None` for a direct one.
    pub fn route(&self, target: &Target) -> Option<&ProxyAddr> {
        if self.bypasses(&target.host) {
            return None;
        }
        match target.scheme {
            Scheme::Http => self.http.as_ref(),
            Scheme::Https => self.https.as_ref(),
        }
    }

    fn bypasses(&self, host: &str) -> bool {
        let host = host.to_ascii_lowercase();
        self.no_proxy
            .iter()
            .any(|entry| entry == "*" || host == *entry || host.ends_with(&format!(".{entry}")))
    }
}

/// `.example.com`, `*.example.com` and `example.com` all mean the same suffix.
fn normalize(entry: &str) -> String {
    let entry = entry.trim().to_ascii_lowercase();
    if entry == "*" {
        return entry;
    }
    entry.trim_start_matches("*.").trim_start_matches('.').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: Vec<(String, String)> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |key: &str| map.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    fn target(url: &str) -> Target {
        Target::parse(url).unwrap()
    }

    #[test]
    fn proxy_urls_carry_address_and_basic_credentials() {
        let p = ProxyAddr::parse("http://user:pass@proxy.local:3128/").unwrap();
        assert_eq!((p.host.as_str(), p.port), ("proxy.local", 3128));
        assert_eq!(p.authorization.as_deref(), Some("Basic dXNlcjpwYXNz"));
        let p = ProxyAddr::parse("proxy").unwrap();
        assert_eq!((p.port, p.authorization), (80, None));
        assert!(ProxyAddr::parse("http://:3128").is_none());
    }

    #[test]
    fn each_scheme_takes_its_own_proxy() {
        let p = Proxies::from_env(env(&[("HTTP_PROXY", "http://h:1"), ("https_proxy", "http://s:2")]));
        assert_eq!(p.route(&target("http://a.test/")).map(|p| p.port), Some(1));
        assert_eq!(p.route(&target("https://a.test/")).map(|p| p.port), Some(2));
        let none = Proxies::from_env(env(&[]));
        assert!(none.route(&target("https://a.test/")).is_none());
    }

    #[test]
    fn no_proxy_matches_host_suffixes() {
        let p = Proxies::from_env(env(&[
            ("HTTP_PROXY", "http://h:1"),
            ("NO_PROXY", "localhost, .internal.example, *.corp"),
        ]));
        assert!(p.route(&target("http://localhost/")).is_none());
        assert!(p.route(&target("http://a.internal.example/")).is_none());
        assert!(p.route(&target("http://internal.example/")).is_none());
        assert!(p.route(&target("http://x.corp/")).is_none());
        assert!(p.route(&target("http://notlocalhost/")).is_some(), "a suffix must end at a dot");
        assert!(p.route(&target("http://internal.example.org/")).is_some());
    }

    #[test]
    fn star_bypasses_everything() {
        let p = Proxies::from_env(env(&[("HTTPS_PROXY", "http://h:1"), ("NO_PROXY", "*")]));
        assert!(p.route(&target("https://anything.test/")).is_none());
    }
}
