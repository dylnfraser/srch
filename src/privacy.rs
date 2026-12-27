use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use foldhash::{HashMap, HashMapExt};
use reqwest::Client;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{ACCEPT_LANGUAGE, HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;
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

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::OnceLock;

static SESSION_UA: OnceLock<&'static str> = OnceLock::new();

/// Pick a single neutral desktop browser User-Agent per process session.
/// Keeping the UA consistent across a reused HTTP/2 TLS connection avoids
/// triggering Bing's WAF decoy SERPs while still avoiding a custom fingerprint.
#[inline]
pub fn next_user_agent() -> &'static str {
    SESSION_UA.get_or_init(|| {
        let idx = (RandomState::new().hash_one(std::process::id()) as usize) % USER_AGENTS.len();
        USER_AGENTS[idx]
    })
}

/// Build a dedicated, privacy-hardened, speed-tuned HTTP client for SERP fan-out:
/// - In-memory async DNS cache (`hickory-dns`)
/// - Persistent HTTP/2 keep-alive connections (`pool_max_idle_per_host(64)`)
/// - Fast connect timeout (`600ms`) + `tcp_nodelay(true)`
/// - Zero cookie storage
/// - Optional SOCKS5 / HTTP proxy (e.g. Tor)
pub fn build_search_client(config: &EngineConfig) -> Result<(Client, Option<Arc<DohResolver>>)> {
    let ua = config
        .user_agent
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(USER_AGENTS[0]);

    let mut default_headers = HeaderMap::new();
    default_headers.insert(HeaderName::from_static("sec-gpc"), HeaderValue::from_static("1"));
    default_headers.insert(
        ACCEPT_LANGUAGE,
        HeaderValue::from_static("en-US,en;q=0.5"),
    );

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

    let doh_resolver = if config.doh && config.proxy.is_none() {
        DohResolver::new().ok().map(Arc::new)
    } else {
        None
    };

    if let Some(ref resolver) = doh_resolver {
        builder = builder.dns_resolver(Arc::clone(resolver));
    }

    if let Some(proxy_url) = &config.proxy {
        let proxy = reqwest::Proxy::all(proxy_url).map_err(|source| SearchError::Http {
            engine: "proxy-init",
            source,
        })?;
        builder = builder.proxy(proxy);
    }

    let client = builder.build().map_err(|source| SearchError::Http {
        engine: "client-init",
        source,
    })?;
    Ok((client, doh_resolver))
}

#[derive(Deserialize)]
struct DohResponse {
    #[serde(rename = "Answer", default)]
    answer: Vec<DohAnswer>,
}

#[derive(Deserialize)]
struct DohAnswer {
    #[serde(rename = "type")]
    rr_type: u16,
    #[serde(rename = "TTL", default)]
    ttl: u64,
    data: String,
}

struct DohCacheEntry {
    ips: Vec<IpAddr>,
    expires_at: Instant,
}

/// Zero-dependency encrypted DNS-over-HTTPS (DoH) resolver connecting directly to
/// `https://1.1.1.1/dns-query` over HTTP/2 TLS (zero plaintext UDP port 53 queries)
/// with an in-memory TTL cache.
pub struct DohResolver {
    client: Client,
    cache: Arc<RwLock<HashMap<String, DohCacheEntry>>>,
}

impl DohResolver {
    pub fn new() -> Result<Self> {
        let client = Client::builder()
            .connect_timeout(Duration::from_millis(500))
            .timeout(Duration::from_millis(1000))
            .tcp_nodelay(true)
            .http2_keep_alive_interval(Some(Duration::from_secs(20)))
            .http2_keep_alive_while_idle(true)
            .build()
            .map_err(|source| SearchError::Http {
                engine: "doh-init",
                source,
            })?;
        Ok(Self {
            client,
            cache: Arc::new(RwLock::new(HashMap::with_capacity(64))),
        })
    }

    /// Resolve a hostname to IP addresses via encrypted DoH (`1.1.1.1`) with in-memory TTL
    /// caching and automatic fallback to OS DNS if DoH is unreachable.
    pub async fn resolve_ips(&self, raw_host: &str) -> std::result::Result<Vec<IpAddr>, std::io::Error> {
        let host = raw_host.to_ascii_lowercase();

        // Fast path: in-memory TTL cache hit (~30ns).
        if let Ok(guard) = self.cache.read()
            && let Some(entry) = guard.get(&host)
            && entry.expires_at > Instant::now()
        {
            return Ok(entry.ips.clone());
        }

        // Try encrypted DoH first.
        if let Ok(resp) = self
            .client
            .get("https://1.1.1.1/dns-query")
            .query(&[("name", host.as_str()), ("type", "A")])
            .header(reqwest::header::ACCEPT, "application/dns-json")
            .send()
            .await
            && let Ok(parsed) = resp.json::<DohResponse>().await
        {
            let mut ips = Vec::new();
            let mut min_ttl = 300u64;
            for ans in parsed.answer {
                if (ans.rr_type == 1 || ans.rr_type == 28)
                    && let Ok(ip) = ans.data.parse::<IpAddr>()
                {
                    ips.push(ip);
                    if ans.ttl > 0 {
                        min_ttl = min_ttl.min(ans.ttl);
                    }
                }
            }
            if !ips.is_empty() {
                let ttl = Duration::from_secs(min_ttl.clamp(30, 600));
                if let Ok(mut guard) = self.cache.write() {
                    if guard.len() > 512 {
                        let now = Instant::now();
                        guard.retain(|_, v| v.expires_at > now);
                    }
                    guard.insert(
                        host,
                        DohCacheEntry {
                            ips: ips.clone(),
                            expires_at: Instant::now() + ttl,
                        },
                    );
                }
                return Ok(ips);
            }
        }

        // Fallback to OS resolver if DoH is blocked or offline (e.g. captive portal / LAN).
        let addrs = tokio::time::timeout(
            Duration::from_millis(800),
            tokio::net::lookup_host((host.as_str(), 0)),
        )
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "DNS lookup timed out"))??;

        let ips: Vec<IpAddr> = addrs.map(|a| a.ip()).collect();
        if ips.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("no DNS records for {host}"),
            ));
        }
        Ok(ips)
    }
}

impl Resolve for DohResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let client = self.client.clone();
        let cache = Arc::clone(&self.cache);

        Box::pin(async move {
            let resolver = DohResolver { client, cache };
            let ips = resolver
                .resolve_ips(&host)
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let addrs: Vec<SocketAddr> = ips.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect();
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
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
            | "msockid"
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

/// Async DNS-rebinding SSRF guard using OS DNS.
pub async fn verify_public_url_dns(url: &Url) -> bool {
    verify_public_url_dns_with(url, None).await
}

/// Async DNS-rebinding SSRF guard: uses encrypted `DohResolver` when provided (with OS fallback)
/// and ensures EVERY returned IP address is a public routable address.
pub async fn verify_public_url_dns_with(url: &Url, doh: Option<&DohResolver>) -> bool {
    if !is_safe_public_url(url) {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };

    // If host is already an IP literal, `is_safe_public_url` already validated it.
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }

    let ips: Vec<IpAddr> = if let Some(resolver) = doh {
        match resolver.resolve_ips(host).await {
            Ok(ips) => ips,
            Err(_) => return false,
        }
    } else {
        let port = url.port_or_known_default().unwrap_or(443);
        let Ok(Ok(addrs)) = tokio::time::timeout(
            Duration::from_millis(800),
            tokio::net::lookup_host((host, port)),
        )
        .await
        else {
            return false;
        };
        addrs.map(|a| a.ip()).collect()
    };

    if ips.is_empty() {
        return false;
    }
    ips.into_iter().all(|ip| match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    })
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
