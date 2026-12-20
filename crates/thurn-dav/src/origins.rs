//! Credential destinations come from configuration and built-in service endpoints.
use anyhow::{Result, ensure};
use std::collections::HashSet;
use url::{Origin, Url};

/// Plaintext is only for local bridges and fixtures. Never trust a remote
/// hostname just because DNS happens to resolve it to a loopback address.
pub fn loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
        || host.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
            .and_then(|s| s.parse::<std::net::Ipv6Addr>().ok()).is_some_and(|ip| ip.is_loopback())
}

/// Shared by all HTTP-based account services. Check the parsed URL so the
/// destination is the same one that the HTTP client will actually use.
pub fn require_https(url: &Url) -> Result<()> {
    ensure!(
        url.host().is_some() && url.username().is_empty() && url.password().is_none(),
        "Use a server URL with a host and no embedded credentials"
    );
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && url.host_str().is_some_and(loopback_host)),
        "Use HTTPS for remote servers. HTTP is allowed only on loopback addresses."
    );
    Ok(())
}

#[derive(Debug)]
pub(crate) struct UnapprovedOrigin(Origin);

impl std::fmt::Display for UnapprovedOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "DAV origin {} is not approved. Add it to allowed_origins in this service’s settings to allow access.",
            self.0.ascii_serialization()
        )
    }
}

impl std::error::Error for UnapprovedOrigin {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowedOrigins {
    exact: HashSet<Origin>,
    icloud_service: Option<&'static str>,
}

pub fn approved_origin(value: &str) -> Result<Origin> {
    ensure!(
        value.split_once("://").is_some() && !value.contains('\\'),
        "Expected an absolute DAV origin"
    );
    let url = Url::parse(value)?;
    require_https(&url)?;
    ensure!(
        !url.host_str().unwrap_or_default().contains('*')
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none(),
        "An allowed DAV origin must contain only a scheme, host and optional port"
    );
    Ok(url.origin())
}

impl AllowedOrigins {
    pub fn new(base: &Url, extra: &[String]) -> Result<Self> {
        require_https(base)?;
        let mut exact = HashSet::from([base.origin()]);
        for value in extra {
            let origin = approved_origin(value)?;
            ensure!(base.scheme() != "https" || matches!(&origin, Origin::Tuple(s, ..) if s == "https"),
                "An HTTPS DAV server cannot share credentials with an HTTP server");
            exact.insert(origin);
        }
        let mut icloud_service = None;
        if base.scheme() == "https" && base.port_or_known_default() == Some(443) {
            let host = base.host_str().unwrap_or_default();
            for hosts in [
                ["caldav.fastmail.com", "us-caldav.fastmail.com", "eu-caldav.fastmail.com"],
                ["carddav.fastmail.com", "us-carddav.fastmail.com", "eu-carddav.fastmail.com"],
            ] {
                if hosts.contains(&host) {
                    for h in hosts {
                        exact.insert(Url::parse(&format!("https://{h}"))?.origin());
                    }
                }
            }
            for service in ["caldav.icloud.com", "contacts.icloud.com", "carddav.icloud.com"] {
                if host == service || numbered_host(host, service) {
                    icloud_service = Some(service);
                    exact.insert(Url::parse(&format!("https://{service}"))?.origin());
                }
            }
        }
        Ok(Self { exact, icloud_service })
    }

    pub(crate) fn check(&self, url: &Url) -> Result<()> {
        let origin = url.origin();
        let shard = self.icloud_service.is_some_and(|service| {
            url.scheme() == "https"
                && url.port_or_known_default() == Some(443)
                && numbered_host(url.host_str().unwrap_or_default(), service)
        });
        ensure!(
            url.username().is_empty() && url.password().is_none(),
            "DAV URLs cannot contain credentials"
        );
        if !(self.exact.contains(&origin) || shard) {
            return Err(UnapprovedOrigin(origin).into());
        }
        Ok(())
    }
}

pub(super) fn numbered_host(host: &str, service: &str) -> bool {
    host.strip_suffix(service)
        .and_then(|p| p.strip_suffix('-'))
        .and_then(|p| p.strip_prefix('p'))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_requires_a_loopback_destination() {
        for url in ["http://localhost:8080", "http://127.0.0.2", "http://[::1]:8000"] {
            assert!(crate::server_url(url).is_ok(), "{url}");
            assert!(approved_origin(url).is_ok(), "{url}");
        }
        for url in ["http://dav.example.org", "http://localhost.example.org", "http://192.168.1.1",
                    "http://0.0.0.0", "http://[::]", "http://localhost@dav.example.org", "ftp://localhost"] {
            assert!(crate::server_url(url).is_err(), "{url}");
            assert!(approved_origin(url).is_err(), "{url}");
            assert!(AllowedOrigins::new(&Url::parse(url).unwrap(), &[]).is_err(), "{url}");
        }
        let base = Url::parse("https://dav.example.org").unwrap();
        assert!(AllowedOrigins::new(&base, &["http://localhost:8000".into()]).is_err());
    }

    #[test]
    fn provider_origins_are_service_specific() {
        let contacts = AllowedOrigins::new(&Url::parse("https://contacts.icloud.com/").unwrap(), &[]).unwrap();
        assert!(contacts.check(&Url::parse("https://p123-contacts.icloud.com/a").unwrap()).is_ok());
        assert!(contacts.check(&Url::parse("https://p123-caldav.icloud.com/a").unwrap()).is_err());
        let base = Url::parse("https://caldav.icloud.com/").unwrap();
        let scope = AllowedOrigins::new(&base, &["https://carddav.fastmail.com".into()]).unwrap();
        let allows = |url| scope.check(&Url::parse(url).unwrap()).is_ok();
        assert!(allows("https://p02-caldav.icloud.com/a"));
        assert!(!allows("https://p02-contacts.icloud.com/a"));
        assert!(!allows("https://p02-caldav.icloud.com.other.test/a"));
        assert!(!allows("https://p02-caldav.icloud.com:8443/a"));
        assert!(!allows("http://p02-caldav.icloud.com/a"));
        assert!(!allows("https://eu-carddav.fastmail.com/a"));
        assert!(!allows("https://user@caldav.icloud.com/a"));
        for entry in ["https://*.example.test", "https://dav.example.test/path", "ftp://dav.example.test"] {
            assert!(approved_origin(entry).is_err());
        }
    }
}
