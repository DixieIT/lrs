//! The parts of an `http://` or `https://` URL the client needs.

use sdk::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scheme {
    Http,
    Https,
}

impl Scheme {
    fn default_port(self) -> u16 {
        match self {
            Scheme::Http => 80,
            Scheme::Https => 443,
        }
    }

    fn text(self) -> &'static str {
        match self {
            Scheme::Http => "http",
            Scheme::Https => "https",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub scheme: Scheme,
    /// Without the brackets of an IPv6 literal.
    pub host: String,
    pub port: u16,
    /// Path and query, starting with `/`. A fragment is never sent.
    pub path: String,
}

impl Target {
    pub fn parse(url: &str) -> Result<Self> {
        let (scheme, rest) = if let Some(rest) = url.strip_prefix("http://") {
            (Scheme::Http, rest)
        } else if let Some(rest) = url.strip_prefix("https://") {
            (Scheme::Https, rest)
        } else {
            return Err(Error::InvalidInput(format!("unsupported URL {url}")));
        };
        let rest = rest.split_once('#').map_or(rest, |(before, _)| before);
        let cut = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, tail) = rest.split_at(cut);
        if authority.contains('@') {
            return Err(Error::InvalidInput("credentials in a URL are not supported".into()));
        }
        let path = if tail.is_empty() {
            "/".to_string()
        } else if tail.starts_with('/') {
            tail.to_string()
        } else {
            format!("/{tail}")
        };
        let (host, port) = split_host_port(authority, scheme)?;
        Ok(Self { scheme, host, port, path })
    }

    /// The `Host` header value: the port is left out when it is the default.
    pub fn authority(&self) -> String {
        let host = self.bracketed();
        if self.port == self.scheme.default_port() {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    /// `host:port`, as a CONNECT request names its target.
    pub fn socket_authority(&self) -> String {
        format!("{}:{}", self.bracketed(), self.port)
    }

    /// The whole URL, as a request through an HTTP proxy names it.
    pub fn absolute(&self) -> String {
        format!("{}://{}{}", self.scheme.text(), self.authority(), self.path)
    }

    fn bracketed(&self) -> String {
        if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() }
    }
}

fn split_host_port(authority: &str, scheme: Scheme) -> Result<(String, u16)> {
    let bad = || Error::InvalidInput(format!("bad host in URL: {authority}"));
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (host, after) = v6.split_once(']').ok_or_else(bad)?;
        match after {
            "" => (host, None),
            _ => (host, Some(after.strip_prefix(':').ok_or_else(bad)?)),
        }
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return Err(bad());
    }
    let port = match port {
        None | Some("") => scheme.default_port(),
        Some(text) => text.parse::<u16>().map_err(|_| bad())?,
    };
    Ok((host.to_string(), port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_ports_and_paths() {
        let t = Target::parse("https://api.example.com/v1/models?x=1#frag").unwrap();
        assert_eq!((t.scheme, t.host.as_str(), t.port, t.path.as_str()), (Scheme::Https, "api.example.com", 443, "/v1/models?x=1"));
        assert_eq!(t.authority(), "api.example.com");
        let t = Target::parse("http://127.0.0.1:8080").unwrap();
        assert_eq!((t.port, t.path.as_str(), t.authority()), (8080, "/", "127.0.0.1:8080".to_string()));
        let t = Target::parse("http://h?q=1").unwrap();
        assert_eq!(t.path, "/?q=1");
    }

    #[test]
    fn ipv6_literals_are_bracketed_in_authorities() {
        let t = Target::parse("http://[::1]:9000/p").unwrap();
        assert_eq!(t.host, "::1");
        assert_eq!(t.socket_authority(), "[::1]:9000");
        assert_eq!(t.absolute(), "http://[::1]:9000/p");
    }

    #[test]
    fn bad_urls_are_invalid_input() {
        for url in ["ftp://x/", "example.com", "https:///path", "http://u:p@h/", "http://h:notaport/"] {
            assert!(matches!(Target::parse(url), Err(Error::InvalidInput(_))), "{url}");
        }
    }
}
