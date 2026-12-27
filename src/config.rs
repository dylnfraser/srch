use std::path::PathBuf;
use std::time::Duration;

use foldhash::{HashMap, HashMapExt};

#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Hard per-engine timeout for SERP fetches.
    pub engine_timeout: Duration,
    /// Minimum number of engines that must succeed before the soft grace timer starts.
    pub quorum_engines: usize,
    /// Minimum raw hits required before early cutoff is eligible.
    pub quorum_min_hits: usize,
    /// Extra grace period after quorum is reached to let nearly-done engines finish.
    pub grace_window: Duration,
    /// Maximum SERP response size in bytes (keeps parsing fast and bounded).
    pub max_serp_bytes: usize,
    /// In-memory cache TTL for per-engine results.
    pub cache_ttl: Duration,
    /// Maximum number of cached (engine, query) entries.
    pub cache_capacity: usize,
    /// Circuit breaker failure threshold before opening.
    pub circuit_failure_threshold: u32,
    /// Initial cooldown when circuit opens.
    pub circuit_cooldown: Duration,
    /// Optional custom User-Agent (disables UA rotation when set).
    pub user_agent: Option<String>,
    /// Optional outbound HTTP/SOCKS5 proxy URL (e.g. `socks5h://127.0.0.1:9050` for Tor).
    pub proxy: Option<String>,
    /// TCP + TLS connect timeout for upstream SERP engines.
    pub connect_timeout: Duration,
    /// Timeout for optional crwlr deep-fetch per URL.
    pub enrich_timeout: Duration,
    /// Block private/loopback/link-local targets during URL fetching (SSRF protection).
    pub enforce_ssrf: bool,
    /// Enable persistent L2 disk cache (`~/.cache/srch`) for sub-5ms repeat CLI queries.
    pub disk_cache: bool,
    /// Optional custom L2 disk cache directory.
    pub disk_cache_dir: Option<PathBuf>,
    /// Engine IDs disabled via config file.
    pub disabled_engines: Vec<String>,
    /// Per-engine weight overrides from `[weights]` section of config file.
    pub engine_weights: HashMap<String, f64>,
    /// Domains to exclude completely from fused results (suffix-matched, e.g. `quora.com`).
    pub block_domains: Vec<String>,
    /// Domains to boost in ranking (suffix-matched, e.g. `docs.rs`).
    pub boost_domains: Vec<String>,
    /// Per-IP rate limit (requests per minute) for `srch serve` (0 = unlimited).
    pub rate_limit_per_min: u32,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            engine_timeout: Duration::from_millis(1400),
            quorum_engines: 2,
            quorum_min_hits: 8,
            grace_window: Duration::from_millis(120),
            max_serp_bytes: 2 * 1024 * 1024, // 2 MiB cap for SERPs
            cache_ttl: Duration::from_secs(300),
            cache_capacity: 2048,
            circuit_failure_threshold: 3,
            circuit_cooldown: Duration::from_secs(60),
            user_agent: None,
            proxy: std::env::var("SRCH_PROXY")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            connect_timeout: Duration::from_millis(600),
            enrich_timeout: Duration::from_secs(4),
            enforce_ssrf: true,
            disk_cache: true,
            disk_cache_dir: None,
            disabled_engines: Vec::new(),
            engine_weights: HashMap::new(),
            block_domains: Vec::new(),
            boost_domains: Vec::new(),
            rate_limit_per_min: 60,
        }
    }
}

impl EngineConfig {
    /// Load default config and overlay `~/.config/srch/config.toml` (or `$SRCH_CONFIG`) if present.
    pub fn load() -> Self {
        let mut cfg = Self::default();
        if let Some(path) = default_config_path()
            && let Ok(content) = std::fs::read_to_string(&path)
        {
            cfg.apply_toml(&content);
        }
        cfg
    }

    /// Zero-dependency TOML-subset parser supporting top-level keys, string arrays, and `[weights]`.
    pub fn apply_toml(&mut self, content: &str) {
        let mut in_weights = false;

        for raw_line in content.lines() {
            let line = strip_toml_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                let section = line[1..line.len() - 1].trim();
                in_weights = section.eq_ignore_ascii_case("weights");
                continue;
            }

            let Some((raw_key, raw_val)) = line.split_once('=') else {
                continue;
            };
            let key = raw_key.trim();
            let val = raw_val.trim();

            if in_weights {
                if let Ok(w) = val.parse::<f64>()
                    && w > 0.0
                {
                    self.engine_weights.insert(key.to_ascii_lowercase(), w);
                }
                continue;
            }

            match key {
                "timeout_ms" => {
                    if let Ok(ms) = val.parse::<u64>() {
                        self.engine_timeout = Duration::from_millis(ms.max(100));
                    }
                }
                "grace_ms" => {
                    if let Ok(ms) = val.parse::<u64>() {
                        self.grace_window = Duration::from_millis(ms);
                    }
                }
                "connect_timeout_ms" => {
                    if let Ok(ms) = val.parse::<u64>() {
                        self.connect_timeout = Duration::from_millis(ms.max(100));
                    }
                }
                "cache_ttl_secs" => {
                    if let Ok(s) = val.parse::<u64>() {
                        self.cache_ttl = Duration::from_secs(s);
                    }
                }
                "disk_cache" => {
                    if let Ok(b) = val.parse::<bool>() {
                        self.disk_cache = b;
                    }
                }
                "rate_limit_per_min" => {
                    if let Ok(n) = val.parse::<u32>() {
                        self.rate_limit_per_min = n;
                    }
                }
                "proxy" => {
                    let s = unquote(val);
                    if !s.is_empty() && self.proxy.is_none() {
                        self.proxy = Some(s);
                    }
                }
                "user_agent" => {
                    let s = unquote(val);
                    if !s.is_empty() {
                        self.user_agent = Some(s);
                    }
                }
                "disabled_engines" => {
                    self.disabled_engines = parse_string_array(val);
                }
                "block_domains" => {
                    self.block_domains = parse_string_array(val);
                }
                "boost_domains" => {
                    self.boost_domains = parse_string_array(val);
                }
                _ => {}
            }
        }
    }
}

pub fn default_config_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("SRCH_CONFIG") {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg).join("srch").join("config.toml"));
    }
    std::env::var("HOME")
        .ok()
        .map(|h| PathBuf::from(h).join(".config").join("srch").join("config.toml"))
}

pub fn default_cache_dir() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg).join("srch"));
    }
    std::env::var("HOME")
        .ok()
        .map(|h| PathBuf::from(h).join(".cache").join("srch"))
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (i, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..i],
            _ => {}
        }
    }
    line
}

fn unquote(val: &str) -> String {
    let trimmed = val.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

fn parse_string_array(val: &str) -> Vec<String> {
    let trimmed = val.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    inner
        .split(',')
        .map(unquote)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_config_toml_overrides() {
        let toml = r#"
            # Sample srch config
            timeout_ms = 900
            grace_ms = 80
            disk_cache = false
            rate_limit_per_min = 120
            proxy = "socks5h://127.0.0.1:9050"
            disabled_engines = ["mojeek", "crossref"]

            [weights]
            bing = 1.5
            ddg = 1.3
        "#;

        let mut cfg = EngineConfig {
            proxy: None,
            ..Default::default()
        };
        cfg.apply_toml(toml);
        assert_eq!(cfg.engine_timeout, Duration::from_millis(900));
        assert_eq!(cfg.grace_window, Duration::from_millis(80));
        assert!(!cfg.disk_cache);
        assert_eq!(cfg.rate_limit_per_min, 120);
        assert_eq!(cfg.proxy.as_deref(), Some("socks5h://127.0.0.1:9050"));
        assert_eq!(cfg.disabled_engines, vec!["mojeek", "crossref"]);
        assert_eq!(cfg.engine_weights.get("bing").copied(), Some(1.5));
        assert_eq!(cfg.engine_weights.get("ddg").copied(), Some(1.3));
    }
}
