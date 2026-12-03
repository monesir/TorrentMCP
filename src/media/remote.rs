//! Public HTTPS sources, with address validation on every DNS connection.
use crate::SearchError;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::{io, net::IpAddr, sync::Arc, time::Duration};

fn public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v) => {
            let [a, b, c, _] = v.octets();
            !v.is_private()
                && !v.is_loopback()
                && !v.is_link_local()
                && !v.is_unspecified()
                && !v.is_documentation()
                && !v.is_multicast()
                && a != 0
                && a < 224
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 198 && (18..=19).contains(&b))
                && !(a == 192 && b == 0 && c == 0)
                && !(a == 192 && b == 88 && c == 99)
        }
        IpAddr::V6(v) => {
            // Allow ordinary global unicast only; excludes mapped IPv4, ULA,
            // translation, link-local and transition mechanisms such as Teredo.
            let s = v.segments();
            (s[0] & 0xe000) == 0x2000
                && s[0] != 0x2002
                && !(s[0] == 0x2001 && (s[1] < 0x200 || s[1] == 0xdb8))
                && !(s[0] == 0x3fff && s[1] <= 0x0fff)
        }
    }
}

pub(super) fn validate(uri: &str, size: Option<u64>) -> Result<(), SearchError> {
    let invalid = || {
        SearchError::InvalidRequest("Remote media requires a public HTTPS URL without credentials or fragments and a valid size (<=16 TiB)".into())
    };
    let url = url::Url::parse(uri).map_err(|_| invalid())?;
    if uri.len() > 16384
        || uri.chars().any(char::is_control)
        || url.scheme() != "https"
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || size.is_some_and(|s| s == 0 || s > 16 * 1024u64.pow(4))
    {
        return Err(invalid());
    }
    let ip = match url.host() {
        Some(url::Host::Ipv4(v)) => Some(IpAddr::V4(v)),
        Some(url::Host::Ipv6(v)) => Some(IpAddr::V6(v)),
        _ => None,
    };
    if ip.is_some_and(|v| !public(v)) {
        return Err(invalid());
    }
    Ok(())
}

struct PublicResolver;
impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|v| public(v.ip()))
                .collect();
            if addresses.is_empty() {
                return Err(io::Error::other("Remote media hostname has no public address").into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

pub(super) fn client() -> Result<reqwest::Client, SearchError> {
    reqwest::Client::builder()
        .no_proxy()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .no_gzip()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .dns_resolver(Arc::new(PublicResolver))
        .build()
        .map_err(|_| SearchError::Runtime("Cannot initialize HTTPS media reader".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn blocks_local_and_reserved_sources_including_mapped_addresses() {
        for host in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "192.0.0.1",
            "198.18.0.1",
            "240.1.1.1",
            "[::1]",
            "[::ffff:127.0.0.1]",
            "[2001:db8::1]",
        ] {
            assert!(
                validate(&format!("https://{host}/file"), None).is_err(),
                "{host}"
            );
        }
        assert!(validate("https://example.org/file?token=private", None).is_ok());
        assert!(validate("https://user:secret@example.org/file", None).is_err());
        assert!(validate("http://example.org/file", None).is_err());
        assert!(validate("https://example.org/file#part", None).is_err());
    }
    #[tokio::test]
    async fn resolving_localhost_cannot_bypass_url_validation() {
        let response = client().unwrap().get("https://localhost/file").send().await;
        assert!(response.is_err());
    }
}
