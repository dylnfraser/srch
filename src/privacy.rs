use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use reqwest::Client;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use url::{Host, Url};

use crate::config::EngineConfig;
use crate::error::{Result, SearchError};

/// Neutral, common desktop browser User-Agents rotated across upstream requests
/// to avoid exposing a unique client fingerprint.
const USER_AGENTS: &[&str] = &[
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:133.0) Gecko/20100101 Firefox/133.0",
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:133.0) Gecko/20100101 Firefox/133.0",
    "Mozilla/5.0 (X11; Linux x86_64; rv:133.0) Gecko/20100101 Firefox/133.0",
];

static UA_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Pick a neutral User-Agent from the rotation pool (lock-free).
#[inline]
pub fn next_user_agent() -> &'static str {
    let idx = UA_COUNTER.fetch_add(1, Ordering::Relaxed) % USER_AGENTS.len();
    USER_AGENTS[idx]
}

/// Build a dedicated, privacy-hardened, speed-tuned HTTP client for SERP fan-out:
/// - In-memory async DNS cache (`hickory-dns`)
/// - Persistent HTTP/2 keep-alive connections (`pool_max_idle_per_host(64)`)
/// - Fast connect timeout (`600ms`) + `tcp_nodelay(true)`
/// - Zero cookie storage
/// - Optional SOCKS5 / HTTP proxy (e.g. Tor)
pub fn build_search_client(config: &EngineConfig) -> Result<Client> {
    let ua = config
        .user_agent
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(USER_AGENTS[0]);

    let mut default_headers = HeaderMap::new();
    default_headers.insert(HeaderName::from_static("sec-gpc"), HeaderValue::from_static("1"));

    let mut builder = Client::builder()
        .user_agent(ua)
        .default_headers(default_headers)
        .connect_timeout(config.connect_timeout)
        .timeout(config.engine_timeout)
        .redirect(reqwest::redirect::Policy::limited(5))
        .tcp_nodelay(true)
        .pool_max_idle_per_host(64)
        .pool_idle_timeout(Duration::from_secs(90))
        .http2_adaptive_window(true)
        .http2_keep_alive_interval(Some(Duration::from_secs(20)))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .http2_keep_alive_while_idle(true);

    if let Some(proxy_url) = &config.proxy {
        let proxy = reqwest::Proxy::all(proxy_url).map_err(|source| SearchError::Http {
            engine: "proxy-init",
            source,
        })?;
        builder = builder.proxy(proxy);
    }

    builder.build().map_err(|source| SearchError::Http {
        engine: "client-init",
        source,
    })
}

/// ClearURLs-style tracking query parameter check used during canonicalization.
#[inline]
pub fn is_tracking_query_param(key: &str) -> bool {
    if key.len() >= 4 && key[..4].eq_ignore_ascii_case("utm_") {
        return true;
    }
    matches!(
        key.to_ascii_lowercase().as_str(),
        "fbclid"
            | "gclid"
            | "dclid"
            | "gbraid"
            | "wbraid"
            | "msclkid"
            | "yclid"
            | "mc_cid"
            | "mc_eid"
            | "igshid"
            | "si"
            | "srsltid"
            | "ved"
            | "usg"
            | "ref"
            | "ref_src"
            | "ref_url"
            | "spm"
            | "scm"
            | "_ga"
            | "_gl"
            | "hsctatracking"
            | "mkt_tok"
            | "vero_id"
            | "oly_enc_id"
            | "oly_anon_id"
            | "rb_clickid"
            | "trk"
            | "trackingid"
    )
}

/// Sanitize user search queries: strip ASCII control characters and cap to 512 bytes.
pub fn sanitize_query(raw: &str) -> String {
    const MAX_QUERY_BYTES: usize = 512;
    let mut out = String::with_capacity(raw.len().min(MAX_QUERY_BYTES));
    for ch in raw.chars() {
        if ch.is_control() {
            if ch == '\t' || ch == '\n' || ch == '\r' {
                out.push(' ');
            }
            continue;
        }
        if out.len() + ch.len_utf8() > MAX_QUERY_BYTES {
            break;
        }
        out.push(ch);
    }
    out
}

/// SSRF guard: returns `true` only for public HTTP(S) URLs, rejecting loopback,
/// RFC1918 private, link-local, CGNAT, ULA, multicast, and `.local`/`.internal` hosts.
pub fn is_safe_public_url(url: &Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host() else {
        return false;
    };
    match host {
        Host::Ipv4(ip) => is_public_ipv4(ip),
        Host::Ipv6(ip) => is_public_ipv6(ip),
        Host::Domain(domain) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if lower.is_empty()
                || lower == "localhost"
                || lower.ends_with(".localhost")
                || lower.ends_with(".local")
                || lower.ends_with(".internal")
                || lower.ends_with(".home.arpa")
            {
                return false;
            }
            if let Ok(ip) = lower.parse::<IpAddr>() {
                return match ip {
                    IpAddr::V4(v4) => is_public_ipv4(v4),
                    IpAddr::V6(v6) => is_public_ipv6(v6),
                };
            }
            true
        }
    }
}

/// Async DNS-rebinding SSRF guard: checks URL syntax/host first, then resolves DNS
/// and ensures EVERY returned IP address is a public routable address.
pub async fn verify_public_url_dns(url: &Url) -> bool {
    if !is_safe_public_url(url) {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let port = url.port_or_known_default().unwrap_or(443);

    // If host is already an IP literal, `is_safe_public_url` already validated it.
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }

    let Ok(Ok(addrs)) = tokio::time::timeout(
        Duration::from_millis(800),
        tokio::net::lookup_host((host, port)),
    )
    .await
    else {
        return false;
    };

    let mut found_any = false;
    for addr in addrs {
        found_any = true;
        let ok = match addr.ip() {
            IpAddr::V4(v4) => is_public_ipv4(v4),
            IpAddr::V6(v6) => is_public_ipv6(v6),
        };
        if !ok {
            return false;
        }
    }
    found_any
}

#[inline]
fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64; // 100.64.0.0/10
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_cgnat)
}

#[inline]
fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }
    let seg0 = ip.segments()[0];
    let is_ula = (seg0 & 0xfe00) == 0xfc00; // fc00::/7
    let is_link_local = (seg0 & 0xffc0) == 0xfe80; // fe80::/10
    !(ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || is_ula || is_link_local)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssrf_guard_blocks_private_and_local_targets() {
        assert!(!is_safe_public_url(&Url::parse("http://127.0.0.1:8080/health").unwrap()));
        assert!(!is_safe_public_url(&Url::parse("http://localhost/admin").unwrap()));
        assert!(!is_safe_public_url(&Url::parse("http://169.254.169.254/latest/meta-data/").unwrap()));
        assert!(!is_safe_public_url(&Url::parse("http://10.0.0.1/").unwrap()));
        assert!(!is_safe_public_url(&Url::parse("http://192.168.1.1/").unwrap()));
        assert!(!is_safe_public_url(&Url::parse("http://[::1]/").unwrap()));
        assert!(!is_safe_public_url(&Url::parse("http://printer.local/").unwrap()));
        assert!(!is_safe_public_url(&Url::parse("file:///etc/passwd").unwrap()));
        assert!(is_safe_public_url(&Url::parse("https://www.rust-lang.org/").unwrap()));
    }
}
