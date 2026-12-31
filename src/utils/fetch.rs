//! Content fetching utilities

use anyhow::{bail, Context, Result};
use readability::extractor;
use reqwest::{redirect, Url};
use std::fmt;
use std::io::Cursor;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use tokio::task;

/// Maximum response body size accepted when fetching a URL (10 MiB)
pub const MAX_FETCH_BYTES: usize = 10 * 1024 * 1024;
/// Maximum number of redirects followed when fetching a URL
pub const MAX_REDIRECTS: usize = 5;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Environment variable that allows fetching private, loopback and link-local
/// addresses. Off by default; only enable it on a trusted network.
pub const ALLOW_PRIVATE_URLS_ENV: &str = "ALLOW_PRIVATE_URLS";

/// Error returned when a URL is refused by the fetch policy
#[derive(Debug)]
pub struct UrlNotAllowed(pub String);

impl fmt::Display for UrlNotAllowed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "URL not allowed: {}", self.0)
    }
}

impl std::error::Error for UrlNotAllowed {}

fn not_allowed(msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(UrlNotAllowed(msg.into()))
}

fn private_urls_allowed() -> bool {
    std::env::var(ALLOW_PRIVATE_URLS_ENV)
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

/// Returns true if the address is publicly routable.
///
/// Rejects loopback, private, link-local (including cloud metadata
/// endpoints such as 169.254.169.254), carrier-grade NAT, multicast,
/// broadcast, documentation, benchmarking and reserved ranges.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || o[0] == 0 // 0.0.0.0/8
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18.0.0/15
        || o[0] >= 240) // 240.0.0.0/4
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }
    let s = ip.segments();
    // NAT64 well-known prefix 64:ff9b::/96 embeds an IPv4 address
    if s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
        let v4 = Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
        return is_public_ipv4(v4);
    }
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || (s[0] & 0xfe00) == 0xfc00 // unique local fc00::/7
        || (s[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
        || (s[0] & 0xffc0) == 0xfec0 // site-local fec0::/10
        || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation 2001:db8::/32
        || s[0..6] == [0, 0, 0, 0, 0, 0]) // IPv4-compatible ::/96
}

/// Check that a URL may be fetched: http or https only, with a host.
pub fn validate_url(url: &str) -> Result<Url> {
    let parsed = Url::parse(url).map_err(|e| not_allowed(format!("invalid URL ({e})")))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(not_allowed(format!(
                "scheme '{other}' is not allowed; use http or https"
            )))
        }
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(not_allowed("URL must include a host"));
    }
    Ok(parsed)
}

fn bare_host(url: &Url) -> Result<String> {
    let host = url.host_str().context("URL must include a host")?;
    Ok(host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string())
}

/// Resolve the URL's host and return one address to connect to, after
/// checking that every resolved address is public (unless private
/// addresses are explicitly allowed).
async fn resolve_checked(url: &Url, allow_private: bool) -> Result<SocketAddr> {
    let host = bare_host(url)?;
    let port = url.port_or_known_default().context("URL has no port")?;

    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .with_context(|| format!("failed to resolve host '{host}'"))?
        .collect();
    let first = *addrs
        .first()
        .with_context(|| format!("host '{host}' did not resolve to any address"))?;
    if !allow_private {
        if let Some(addr) = addrs.iter().find(|a| !is_public_ip(a.ip())) {
            return Err(not_allowed(format!(
                "host '{host}' resolves to a non-public address ({}); set {ALLOW_PRIVATE_URLS_ENV}=true to allow it",
                addr.ip()
            )));
        }
    }
    Ok(first)
}

/// Fetch a URL's body, following up to `MAX_REDIRECTS` redirects. Every hop
/// is validated and connected to the address that was checked, and the body
/// is capped at `MAX_FETCH_BYTES`.
async fn fetch_body(url: Url, allow_private: bool) -> Result<(Url, Vec<u8>)> {
    let mut current = url;
    for _ in 0..=MAX_REDIRECTS {
        let addr = resolve_checked(&current, allow_private).await?;
        let client = reqwest::Client::builder()
            .redirect(redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .resolve(&bare_host(&current)?, addr)
            .build()?;

        let mut response = client.get(current.clone()).send().await?;

        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .context("redirect without a Location header")?;
            let next = current
                .join(location)
                .context("invalid redirect location")?;
            current = validate_url(next.as_str())?;
            continue;
        }
        if !response.status().is_success() {
            bail!("unexpected HTTP status {}", response.status());
        }
        if response
            .content_length()
            .is_some_and(|len| len > MAX_FETCH_BYTES as u64)
        {
            bail!("response body exceeds {MAX_FETCH_BYTES} bytes");
        }

        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > MAX_FETCH_BYTES {
                bail!("response body exceeds {MAX_FETCH_BYTES} bytes");
            }
            body.extend_from_slice(&chunk);
        }
        return Ok((current, body));
    }
    bail!("too many redirects (limit {MAX_REDIRECTS})")
}

/// Fetch content from a URL
///
/// Only http and https URLs are accepted. Hosts that resolve to private,
/// loopback, link-local or other non-public addresses are refused unless
/// `ALLOW_PRIVATE_URLS=true` is set. Responses are limited to
/// `MAX_FETCH_BYTES` and `MAX_REDIRECTS` redirects. The text is extracted
/// with the readability library.
///
/// Returns an error wrapping [`UrlNotAllowed`] if the URL is refused, and
/// the string "Failed to scrape content" if fetching or extraction fails.
pub async fn fetch_content(url: String) -> Result<String> {
    let parsed = validate_url(&url)?;

    let (final_url, body) = match fetch_body(parsed, private_urls_allowed()).await {
        Ok(result) => result,
        Err(e) if e.is::<UrlNotAllowed>() => return Err(e),
        Err(_) => return Ok(String::from("Failed to scrape content")),
    };

    task::spawn_blocking(move || {
        extractor::extract(&mut Cursor::new(body), &final_url)
            .map(|product| product.content)
            .unwrap_or_else(|_| String::from("Failed to scrape content"))
    })
    .await
    .context("Failed to fetch content")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_http_schemes() {
        for url in [
            "file:///etc/passwd",
            "ftp://example.com/x",
            "gopher://example.com/",
        ] {
            let err = validate_url(url).unwrap_err();
            assert!(err.is::<UrlNotAllowed>(), "{url} should be rejected");
        }
        assert!(validate_url("https://example.com/page").is_ok());
        assert!(validate_url("http://example.com/page").is_ok());
    }

    #[test]
    fn classifies_non_public_addresses() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "::1",
            "::",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::a9fe:a9fe",
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(!is_public_ip(ip), "{ip} should not be public");
        }
        for ip in ["93.184.216.34", "1.1.1.1", "2606:4700:4700::1111"] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(is_public_ip(ip), "{ip} should be public");
        }
    }

    #[tokio::test]
    async fn refuses_loopback_and_link_local_hosts() {
        for url in [
            "http://127.0.0.1:8081/v1/process",
            "http://localhost/",
            "http://169.254.169.254/latest/",
            "http://[::1]/",
        ] {
            let parsed = validate_url(url).unwrap();
            let err = resolve_checked(&parsed, false).await.unwrap_err();
            assert!(err.is::<UrlNotAllowed>(), "{url}: {err}");
        }
    }

    #[tokio::test]
    async fn fetch_content_errors_for_disallowed_urls() {
        for url in ["file:///etc/passwd", "http://127.0.0.1:1/"] {
            let err = fetch_content(url.to_string()).await.unwrap_err();
            assert!(err.is::<UrlNotAllowed>(), "{url}: {err}");
        }
    }

    #[tokio::test]
    async fn private_addresses_allowed_when_opted_in() {
        let parsed = validate_url("http://127.0.0.1:8081/").unwrap();
        assert!(resolve_checked(&parsed, true).await.is_ok());
    }
}
