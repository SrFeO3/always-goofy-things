//! Tools: `fetch_web`.
//!
//! Fetches an http/https URL in-process, rejecting private and local
//! destinations at entry and on every redirect hop, then returns HTML stripped
//! to text (capped at 20 KB).

use std::net::IpAddr;
use std::time::Duration;

use anyhow::{Result, anyhow};
use regex::Regex;
use reqwest::redirect;
use serde_json::json;

pub(crate) async fn execute_fetch_web(args: &serde_json::Value) -> Result<serde_json::Value> {
    let url = args["url"]
        .as_str()
        .ok_or_else(|| anyhow!("[MISSING_PARAMETER] url is required"))?;
    validate_url_deep(url).await?;

    // Re-validate every redirect hop instead of following blindly.
    // Policy::none() is not used because docs.rs crate links redirect to
    // the latest version (https://docs.rs/<crate> -> /<crate>/latest/<crate>/).
    let redirect_policy = redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.stop(); // hop cap
        }
        let target = attempt.url();
        if let Some(prev) = attempt.previous().last()
            && prev.scheme() == "https"
            && target.scheme() == "http"
        {
            return attempt.stop(); // no https -> http downgrade
        }
        match validate_url_sync(target) {
            Ok(()) => attempt.follow(),
            Err(_) => attempt.stop(),
        }
    });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(redirect_policy)
        .build()
        .map_err(|e| {
            anyhow!(
                "[NETWORK_REQUEST_FAILED] Failed to build HTTP client: {}",
                e
            )
        })?;

    let res = client.get(url).send().await.map_err(|e| {
        anyhow!(
            "[NETWORK_REQUEST_FAILED] Failed to send request to '{}': {}",
            url,
            e
        )
    })?;
    let content_type = res
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("text/html")
        .to_string();
    let body = res.text().await.map_err(|e| {
        anyhow!(
            "[NETWORK_REQUEST_FAILED] Failed to read response from '{}': {}",
            url,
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

/// Scheme and host-level SSRF checks without DNS. Used at entry and for each
/// redirect hop.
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
        url::Host::Ipv4(v4) => reject_blocked_ip(&IpAddr::V4(v4))?,
        url::Host::Ipv6(v6) => reject_blocked_ip(&IpAddr::V6(v6))?,
        url::Host::Domain(domain) => {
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

/// validate_url_sync plus a DNS pre-resolution check (DNS rebinding mitigation;
/// a full fix requires a network namespace / proxy).
async fn validate_url_deep(url: &str) -> Result<()> {
    let parsed =
        reqwest::Url::parse(url).map_err(|_| anyhow!("[INVALID_URL] Malformed URL: {}", url))?;
    validate_url_sync(&parsed)?;

    // Literal hosts (IPv4, IPv6, and mapped IPv6) were fully checked by
    // validate_url_sync; only domain names need a DNS pre-resolution check.
    let url::Host::Domain(domain) = parsed
        .host()
        .ok_or_else(|| anyhow!("[INVALID_URL] Missing host: {}", url))?
    else {
        return Ok(());
    };
    let port = parsed
        .port()
        .unwrap_or(if parsed.scheme() == "https" { 443 } else { 80 });
    let addrs = tokio::net::lookup_host((domain, port)).await.map_err(|e| {
        anyhow!(
            "[NETWORK_REQUEST_FAILED] DNS resolution failed for '{}': {}",
            domain,
            e
        )
    })?;
    for addr in addrs {
        if is_blocked_ip(&addr.ip()) {
            return Err(anyhow!(
                "[SECURITY_VIOLATION] '{}' resolves to a private/local address.",
                domain
            ));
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
        IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
        }
        IpAddr::V6(v6) => {
            // IPv4-mapped IPv6 (::ffff:127.0.0.1 etc.) must be checked as IPv4:
            // it is neither loopback nor ULA in v6 terms but connects to the
            // mapped IPv4 address.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_unspecified();
            }
            v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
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
