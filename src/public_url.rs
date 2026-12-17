//! The externally visible base URL of the registry (`--public-url`).
//!
//! This is the origin that gets advertised to clients: it is written into
//! the index' `config.json` (`dl` / `api`) and rendered in the `/me` cargo
//! config snippet. It is deliberately decoupled from the socket address the
//! server binds to, so deployments behind TLS, a DNS name, or a reverse
//! proxy can hand out correct URLs (see issue #46).

use std::fmt;
use std::net::SocketAddr;
use std::str::FromStr;

use anyhow::{anyhow, bail, Result};
use reqwest::Url;

/// A validated `scheme://host[:port]` origin with no trailing slash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicUrl(String);

impl PublicUrl {
    /// Derive the default public URL from the server's socket address:
    /// `https://<addr>` when TLS is enabled, `http://<addr>` otherwise.
    ///
    /// The address is rendered verbatim (no URL normalization, e.g. a
    /// default port is kept), so the non-TLS default is byte-for-byte the
    /// value previously written to `config.json`.
    pub fn from_socket_addr(addr: &SocketAddr, tls: bool) -> Self {
        let scheme = if tls { "https" } else { "http" };
        PublicUrl(format!("{}://{}", scheme, addr))
    }

    /// The origin as a string, e.g. `https://crates.example.org`.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<SocketAddr> for PublicUrl {
    /// Plain-HTTP public URL for `addr` (the historical behavior).
    fn from(addr: SocketAddr) -> Self {
        PublicUrl::from_socket_addr(&addr, false)
    }
}

impl fmt::Display for PublicUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for PublicUrl {
    type Err = anyhow::Error;

    /// Parse and validate a user-supplied public URL.
    ///
    /// Only `http`/`https` origins are accepted: a host is required, and
    /// credentials, a path (other than `/`), a query, or a fragment are
    /// rejected, and a domain host may only contain `[A-Za-z0-9.-]`, so the
    /// value is safe to embed in the `/me` HTML/TOML snippet and in
    /// `config.json`. The value is normalized through URL serialization
    /// (lowercased host, default port dropped, trailing slash stripped).
    fn from_str(s: &str) -> Result<Self> {
        let url = Url::parse(s.trim()).map_err(|e| anyhow!("invalid public URL {:?}: {}", s, e))?;
        match url.scheme() {
            "http" | "https" => {}
            other => bail!(
                "invalid public URL {:?}: scheme must be http or https, got {:?}",
                s,
                other
            ),
        }
        let host = url.host_str().unwrap_or_default();
        // The WHATWG URL parser accepts characters such as `"`, `&`, `{` and
        // `}` in domain hosts. Those would break the TOML snippet on `/me`,
        // be decoded as HTML entities, or be substituted by cargo's
        // `{crate}`/`{version}` templating in `dl`, so only allow plain DNS
        // name / IPv4 characters (IDNA output is ASCII). IPv6 hosts are
        // re-serialized by the parser as `[hex:...]` and are safe as-is.
        let is_ipv6 = host.starts_with('[') && host.ends_with(']');
        if host.is_empty()
            || (!is_ipv6
                && !host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.'))
        {
            bail!(
                "invalid public URL {:?}: host must be an IP address or a DNS name",
                s
            );
        }
        if !url.username().is_empty() || url.password().is_some() {
            bail!("invalid public URL {:?}: must not contain credentials", s);
        }
        if url.path() != "/" && !url.path().is_empty() {
            bail!(
                "invalid public URL {:?}: must be an origin (scheme://host[:port]) without a path",
                s
            );
        }
        if url.query().is_some() || url.fragment().is_some() {
            bail!(
                "invalid public URL {:?}: must not contain a query or fragment",
                s
            );
        }
        let serialized = url.as_str().trim_end_matches('/').to_string();
        Ok(PublicUrl(serialized))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_http_without_tls() {
        let addr: SocketAddr = "192.168.0.1:9999".parse().unwrap();
        assert_eq!(
            PublicUrl::from_socket_addr(&addr, false).as_str(),
            "http://192.168.0.1:9999"
        );
        assert_eq!(PublicUrl::from(addr).as_str(), "http://192.168.0.1:9999");
    }

    #[test]
    fn default_is_https_with_tls() {
        let addr: SocketAddr = "10.0.0.1:443".parse().unwrap();
        assert_eq!(
            PublicUrl::from_socket_addr(&addr, true).as_str(),
            "https://10.0.0.1:443"
        );
    }

    #[test]
    fn default_ipv6() {
        let addr: SocketAddr = "[::1]:5000".parse().unwrap();
        assert_eq!(PublicUrl::from(addr).as_str(), "http://[::1]:5000");
    }

    #[test]
    fn parses_hostname_origin() {
        let url: PublicUrl = "https://crates.example.org".parse().unwrap();
        assert_eq!(url.as_str(), "https://crates.example.org");
    }

    #[test]
    fn strips_trailing_slash_and_keeps_port() {
        let url: PublicUrl = "https://crates.example.org:8443/".parse().unwrap();
        assert_eq!(url.as_str(), "https://crates.example.org:8443");
    }

    #[test]
    fn normalizes_case_and_default_port() {
        let url: PublicUrl = "HTTPS://Crates.Example.ORG:443/".parse().unwrap();
        assert_eq!(url.as_str(), "https://crates.example.org");
    }

    #[test]
    fn accepts_ip_hosts() {
        let v4: PublicUrl = "http://10.0.0.1:8080".parse().unwrap();
        assert_eq!(v4.as_str(), "http://10.0.0.1:8080");
        let v6: PublicUrl = "https://[::1]:8443".parse().unwrap();
        assert_eq!(v6.as_str(), "https://[::1]:8443");
    }

    #[test]
    fn rejects_invalid_values() {
        for bad in [
            "crates.example.org",
            "ftp://crates.example.org",
            "https://user:pw@crates.example.org",
            "https://crates.example.org/registry",
            "https://crates.example.org/?q=1",
            "https://crates.example.org/#frag",
            "https://exa<mple.org",
            "https://exa\"mple.org",
            "https://exa&mple.org",
            "https://{crate}.org",
            "not a url",
        ] {
            assert!(bad.parse::<PublicUrl>().is_err(), "accepted {:?}", bad);
        }
    }
}
