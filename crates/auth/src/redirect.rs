use std::net::IpAddr;

use url::{Host, Url};

/// RFC 8252 distinguishes apps that run on a server from apps installed on a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplicationType {
    Web,
    Native,
}

impl ApplicationType {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::Native => "native",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "web" => Some(Self::Web),
            "native" => Some(Self::Native),
            _ => None,
        }
    }
}

const MAX_LEN: usize = 2000;

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
        _ => false,
    }
}

/// Checks a redirect URI against the OAuth 2.1 security BCP and RFC 8252: absolute, no fragment,
/// no credentials, no wildcards; `https` anywhere, plain `http` only on a loopback IP literal;
/// and for native apps also private-use schemes, which must be reverse domain names.
pub fn validate(uri: &str, application_type: ApplicationType) -> Result<Url, &'static str> {
    if uri.len() > MAX_LEN {
        return Err("redirect URIs are limited to 2000 characters");
    }
    let url = Url::parse(uri).map_err(|_| "a redirect URI must be an absolute URI")?;
    if url.fragment().is_some() {
        return Err("a redirect URI cannot have a fragment");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("a redirect URI cannot carry credentials");
    }
    if uri.contains('*') {
        return Err("redirect URIs cannot use wildcards");
    }
    match url.scheme() {
        "https" if url.host().is_some() => Ok(url),
        "http" if is_loopback(&url) => Ok(url),
        "http" => Err("plain http is allowed only on a loopback IP literal such as 127.0.0.1"),
        scheme
            if application_type == ApplicationType::Native
                && scheme.contains('.')
                && url.host().is_none() =>
        {
            Ok(url)
        }
        _ if application_type == ApplicationType::Native => Err(
            "native apps redirect to https, a loopback IP literal or a reverse-domain scheme like com.example.app",
        ),
        _ => Err("web apps redirect to https or a loopback IP literal"),
    }
}

/// Whether `requested` may stand for `registered`: byte for byte, except that a loopback
/// redirect may use any port, since native apps pick a free one at runtime (RFC 8252 §7.3).
#[must_use]
pub fn matches(registered: &str, requested: &str) -> bool {
    if registered == requested {
        return true;
    }
    let (Ok(registered), Ok(mut requested)) = (Url::parse(registered), Url::parse(requested))
    else {
        return false;
    };
    if registered.scheme() != "http" || !is_loopback(&registered) || !is_loopback(&requested) {
        return false;
    }
    if requested.set_port(registered.port()).is_err() {
        return false;
    }
    requested == registered
}

#[cfg(test)]
mod tests {
    use super::*;

    use ApplicationType::{Native, Web};

    #[test]
    fn accepts_safe_redirects() {
        for uri in [
            "https://app.example/callback",
            "https://app.example/callback?source=fantasma",
            "http://127.0.0.1:8765/callback",
            "http://[::1]/callback",
        ] {
            assert!(validate(uri, Web).is_ok(), "{uri}");
            assert!(validate(uri, Native).is_ok(), "{uri}");
        }
        assert!(validate("com.example.fanta:/oauth", Native).is_ok());
    }

    #[test]
    fn refuses_unsafe_redirects() {
        for (uri, kind) in [
            ("/callback", Web),
            ("https://app.example/callback#frag", Web),
            ("https://user:pass@app.example/cb", Web),
            ("https://*.app.example/cb", Web),
            ("http://app.example/callback", Web),
            ("http://localhost/callback", Web),
            ("com.example.fanta:/oauth", Web),
            ("javascript:alert(1)", Native),
            ("data:text/html,hi", Native),
            ("fanta:/oauth", Native),
            ("com.example.fanta://host/oauth", Native),
            ("ftp://app.example/cb", Native),
        ] {
            assert!(validate(uri, kind).is_err(), "{uri} for {kind:?}");
        }
        let long = format!("https://app.example/{}", "a".repeat(MAX_LEN));
        assert!(validate(&long, Web).is_err());
    }

    #[test]
    fn matches_exactly_or_on_any_loopback_port() {
        assert!(matches("https://app.example/cb", "https://app.example/cb"));
        assert!(!matches(
            "https://app.example/cb",
            "https://app.example/cb/"
        ));
        assert!(!matches(
            "https://app.example/cb",
            "https://app.example:8443/cb"
        ));
        assert!(matches("http://127.0.0.1/cb", "http://127.0.0.1:49152/cb"));
        assert!(matches(
            "http://127.0.0.1:8000/cb",
            "http://127.0.0.1:49152/cb"
        ));
        assert!(matches("http://[::1]/cb", "http://[::1]:5000/cb"));
        assert!(!matches(
            "http://127.0.0.1/cb",
            "http://127.0.0.1:5000/other"
        ));
        assert!(!matches("http://127.0.0.1/cb", "http://[::1]:5000/cb"));
        assert!(!matches("http://127.0.0.1/cb", "not a url"));
    }

    #[test]
    fn names_application_types() {
        for kind in [Web, Native] {
            assert_eq!(ApplicationType::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(ApplicationType::parse("desktop"), None);
    }
}
