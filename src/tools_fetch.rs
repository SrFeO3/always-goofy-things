//! Tools: `fetch_web`.
//!
//! Fetches an http/https URL in-process, rejecting private and local
//! destinations at entry and on every redirect hop with DNS results pinned,
//! then returns HTML stripped to text (capped at 20 KB).

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use anyhow::{Result, anyhow};
use regex::Regex;
use reqwest::redirect;
use serde_json::json;
use url::Host;

/// Cap on the raw response body read before HTML stripping (memory bound).
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum redirect hops followed.
const MAX_REDIRECTS: usize = 5;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) async fn execute_fetch_web(args: &serde_json::Value) -> Result<serde_json::Value> {
    let url = args["url"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] url is required"))?;
    let url = crate::secret::mask_registered(url);
    let target =
        reqwest::Url::parse(&url).map_err(|_| anyhow!("[INVALID_URL] Malformed URL: {}", url))?;
    validate_url_sync(&target)?;
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .redirect(redirect_policy())
        .dns_resolver(ValidatingDns)
        .build()
        .map_err(|e| {
            anyhow!(
                "[NETWORK_REQUEST_FAILED] Failed to build HTTP client: {}",
                e
            )
        })?;
    let mut response = client
        .get(target.clone())
        .send()
        .await
        .map_err(|e| send_error(&target, &e))?;

    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("text/html")
        .to_string();
    let (body, _) = read_body_capped(&mut response, MAX_RESPONSE_BYTES, &content_type)
        .await
        .map_err(|e| {
            anyhow!(
                "[NETWORK_REQUEST_FAILED] Failed to read response from '{}': {}",
                target,
                e
            )
        })?;

    let clean_text = strip_html_tags(&body);
    let truncated_content = if clean_text.len() > 20480 {
        // Walk back to a valid UTF-8 char boundary
        let mut end = 20000;
        while !clean_text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}... [Output truncated]", &clean_text[..end])
    } else {
        clean_text
    };

    Ok(json!({
        "url": url,
        "title": "Web Page Content", // Placeholder as full HTML parsing is heavy
        "content": truncated_content,
        "content_type": content_type
    }))
}

fn send_error(url: &reqwest::Url, error: &reqwest::Error) -> anyhow::Error {
    let mut source = std::error::Error::source(error);
    while let Some(err) = source {
        let text = err.to_string();
        if text.contains("[SECURITY_VIOLATION]") || text.contains("[NETWORK_REQUEST_FAILED]") {
            return anyhow!("{text}");
        }
        source = err.source();
    }
    anyhow!(
        "[NETWORK_REQUEST_FAILED] Failed to send request to '{}': {}",
        url,
        error
    )
}

fn redirect_policy() -> redirect::Policy {
    redirect::Policy::custom(|attempt| {
        if attempt.previous().len() > MAX_REDIRECTS {
            return attempt.error(io::Error::other("too many redirects"));
        }
        let target = attempt.url();
        if let Err(error) = validate_url_sync(target) {
            return attempt.error(io::Error::other(error.to_string()));
        }
        if let Some(previous) = attempt.previous().last()
            && previous.scheme() == "https"
            && target.scheme() == "http"
        {
            return attempt.error(io::Error::other(
                "[SECURITY_VIOLATION] Refusing redirect from https to http.",
            ));
        }
        attempt.follow()
    })
}

fn dns_error(message: String) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(io::Error::other(message))
}

/// Custom DNS resolver: validates every resolved address and uses the checked
/// addresses directly, preventing DNS rebinding on initial requests/redirects.
struct ValidatingDns;

impl reqwest::dns::Resolve for ValidatingDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let mut addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 80))
                .await
                .map_err(|e| {
                    dns_error(format!(
                        "[NETWORK_REQUEST_FAILED] DNS resolution failed for '{}': {}",
                        host, e
                    ))
                })?
                .collect();
            if addrs.is_empty() {
                return Err(dns_error(format!(
                    "[NETWORK_REQUEST_FAILED] DNS resolution returned no addresses for '{}'.",
                    host
                )));
            }
            for addr in &mut addrs {
                if is_blocked_ip(&addr.ip()) {
                    return Err(dns_error(format!(
                        "[SECURITY_VIOLATION] '{}' resolves to a private/local address.",
                        host
                    )));
                }
                // reqwest replaces port 0 with the URL's scheme default port.
                addr.set_port(0);
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Scheme and host-level SSRF checks without DNS.
fn validate_url_sync(url: &reqwest::Url) -> Result<()> {
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(anyhow!(
            "[INVALID_URL] Invalid scheme '{}'. Only http/https allowed.",
            url.scheme()
        ));
    }
    // Use the typed host (url::Host), not host_str(): the url crate stores
    // IPv6 hosts in bracketed canonical form ("[::ffff:7f00:1]"), which
    // IpAddr cannot parse and which is_ip_literal_form misses.
    let host = url
        .host()
        .ok_or_else(|| anyhow!("[INVALID_URL] Missing host: {}", url))?;
    match host {
        Host::Ipv4(v4) => reject_blocked_ip(&IpAddr::V4(v4))?,
        Host::Ipv6(v6) => reject_blocked_ip(&IpAddr::V6(v6))?,
        Host::Domain(domain) => {
            // Decimal / octal / hex / short IP notations that IpAddr cannot parse
            // (e.g. 2130706433, 0177.0.0.1, 0x7f.0.0.1, 127.1) all resolve to
            // loopback or private addresses; reject them outright.
            if is_ip_literal_form(domain) {
                return Err(anyhow!(
                    "[SECURITY_VIOLATION] IP literal host is not allowed: {}",
                    domain
                ));
            }
        }
    }
    Ok(())
}

fn reject_blocked_ip(ip: &IpAddr) -> Result<()> {
    if is_blocked_ip(ip) {
        return Err(anyhow!(
            "[SECURITY_VIOLATION] Access to private/local network is forbidden."
        ));
    }
    Ok(())
}

fn is_blocked_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(*v4),
        IpAddr::V6(v6) => {
            // IPv4-mapped and IPv4-compatible IPv6 addresses must be checked
            // as IPv4: they are neither loopback nor ULA in v6 terms but
            // connect to the embedded IPv4 address.
            if let Some(v4) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
                return is_blocked_v4(v4);
            }
            let first = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || (first & 0xfe00) == 0xfc00 // fc00::/7 unique local
                || (first & 0xffc0) == 0xfe80 // fe80::/10 link local
                || (first & 0xffc0) == 0xfec0 // fec0::/10 site local
                || (first & 0xff00) == 0xff00 // ff00::/8 multicast
        }
    }
}

fn is_blocked_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10 shared
        || (o[0] == 192 && o[1] == 0 && (o[2] == 0 || o[2] == 2)) // reserved / documentation
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18.0.0/15 benchmarking
        || (o[0] == 198 && o[1] == 51 && o[2] == 100) // documentation
        || (o[0] == 203 && o[1] == 0 && o[2] == 113) // documentation
        || o[0] >= 240 // reserved / broadcast
}

async fn read_body_capped(
    response: &mut reqwest::Response,
    limit: usize,
    content_type: &str,
) -> std::result::Result<(String, bool), reqwest::Error> {
    let mut bytes = Vec::new();
    let mut truncated = false;
    loop {
        let Some(chunk) = response.chunk().await? else {
            break;
        };
        let remaining = limit.saturating_sub(bytes.len());
        if chunk.len() > remaining {
            bytes.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((
        crate::tools::decode_http_body(&bytes, content_type),
        truncated,
    ))
}

/// True when the host looks like an IP literal in an unusual notation that
/// `IpAddr` cannot parse (decimal / octal / hex / short form). Note that this
/// also matches short all-hex hostnames (rare, and rejected by design).
fn is_ip_literal_form(host: &str) -> bool {
    !host.is_empty()
        && host.split('.').all(|seg| {
            !seg.is_empty()
                && seg
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() || c == 'x' || c == 'X')
        })
}

pub(crate) fn strip_html_tags(html: &str) -> String {
    // 1. Remove non-content blocks entirely
    let html = Regex::new(r"(?is)<script.*?>.*?</script>")
        .unwrap()
        .replace_all(html, "");
    let html = Regex::new(r"(?is)<style.*?>.*?</style>")
        .unwrap()
        .replace_all(&html, "");
    let html = Regex::new(r"(?is)<head.*?>.*?</head>")
        .unwrap()
        .replace_all(&html, "");
    let html = Regex::new(r"(?is)<nav.*?>.*?</nav>")
        .unwrap()
        .replace_all(&html, "");
    let html = Regex::new(r"(?is)<footer.*?>.*?</footer>")
        .unwrap()
        .replace_all(&html, "");

    // 2. Convert links to Markdown: [text](url)
    // Using a simple regex to capture href and inner text
    let html = Regex::new(r#"(?i)<a\s+[^>]*href=["']([^"']*)["'][^>]*>(.*?)</a>"#)
        .unwrap()
        .replace_all(&html, "[$2]($1)");

    // 3. Convert structural blocks to newlines to preserve readability
    let html = Regex::new(r"(?i)<(p|div|br|h[1-6]|li|tr)[^>]*>")
        .unwrap()
        .replace_all(&html, "\n");

    // 4. Strip all remaining tags
    let text = Regex::new(r"<[^>]*>").unwrap().replace_all(&html, "");

    // 5. Decode basic entities and normalize whitespace
    let text = text
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    let space_re = Regex::new(r"\n\s*\n+").unwrap();
    let text = space_re.replace_all(&text, "\n\n");

    text.trim().to_string()
}
