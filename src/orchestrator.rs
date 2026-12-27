use std::sync::Arc;
use std::time::Instant;

use crwlr::fetch::AdaptiveFetcher;
use crwlr::fetch::http::HttpConfig;
use futures_util::stream::{FuturesUnordered, StreamExt};

use crate::cache::{
    CacheKey, CachedResponse, DiskCache, EngineCache, FlightState, ResponseCache, ResponseCacheKey,
};
use crate::config::{EngineConfig, default_cache_dir};
use crate::engines::{SearchEngine, default_engines};
use crate::enrich::enrich_hits;
use crate::error::{Result, SearchError};
use crate::health::{EngineHealthSnapshot, HealthTracker};
use crate::privacy::{DohResolver, build_search_client, sanitize_query};
use crate::ranker::fuse_results;
use crate::types::{EngineOutcome, EngineRunStatus, SearchHit, SearchQuery, SearchResponse};

#[derive(Debug, Clone, serde::Serialize)]
pub struct EngineInfo {
    pub id: String,
    pub weight: f64,
    pub primary: bool,
    pub categories: Vec<String>,
}

pub struct Metasearch {
    config: EngineConfig,
    search_client: reqwest::Client,
    doh_resolver: Option<Arc<DohResolver>>,
    fetcher: Arc<AdaptiveFetcher>,
    engines: Vec<Arc<dyn SearchEngine>>,
    response_cache: Arc<ResponseCache>,
    disk_cache: Option<Arc<DiskCache>>,
    cache: Arc<EngineCache>,
    health: Arc<HealthTracker>,
}

struct TaskResult {
    weight: f64,
    is_primary: bool,
    hits: Arc<Vec<SearchHit>>,
    outcome: EngineOutcome,
}

impl Metasearch {
    pub fn new(config: EngineConfig) -> Result<Self> {
        let mut engines: Vec<Arc<dyn SearchEngine>> = default_engines()
            .into_iter()
            .filter(|e| {
                !config
                    .disabled_engines
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(e.id()))
            })
            .collect();
        for custom in &config.custom_engines {
            engines.push(Arc::new(crate::engines::custom::CustomEngine::from_config(
                custom.clone(),
            )));
        }
        Self::with_engines(config, engines)
    }

    pub fn with_engines(
        config: EngineConfig,
        engines: Vec<Arc<dyn SearchEngine>>,
    ) -> Result<Self> {
        let (search_client, doh_resolver) = build_search_client(&config)?;
        let http_cfg = HttpConfig {
            user_agent: config.user_agent.clone(),
            headers: Vec::new(),
            disable_proxy: false,
        };
        let fetcher = Arc::new(AdaptiveFetcher::with_http_config(&http_cfg)?);
        let engine_ids: Vec<&'static str> = engines.iter().map(|e| e.id()).collect();
        let health = Arc::new(HealthTracker::new(
            &engine_ids,
            config.circuit_failure_threshold,
            config.circuit_cooldown,
        ));
        let response_cache = Arc::new(ResponseCache::new(
            config.cache_ttl,
            (config.cache_capacity / 2).max(128),
        ));
        let disk_cache = if config.disk_cache {
            config
                .disk_cache_dir
                .clone()
                .or_else(default_cache_dir)
                .and_then(|dir| DiskCache::new(dir, config.cache_ttl))
                .map(Arc::new)
        } else {
            None
        };
        let cache = Arc::new(EngineCache::new(config.cache_ttl, config.cache_capacity));

        Ok(Self {
            config,
            search_client,
            doh_resolver,
            fetcher,
            engines,
            response_cache,
            disk_cache,
            cache,
            health,
        })
    }

    /// Pre-warm DNS cache, TCP sockets, and HTTP/2 TLS sessions for Tier-1 engines
    /// in the background so the very first user query skips handshake overhead.
    pub fn prewarm(&self) {
        const WARM_URLS: &[&str] = &[
            "https://www.bing.com/",
            "https://html.duckduckgo.com/",
            "https://search.brave.com/",
            "https://en.wikipedia.org/",
            "https://hn.algolia.com/",
        ];
        for &url in WARM_URLS {
            let client = self.search_client.clone();
            tokio::spawn(async move {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_millis(1200),
                    client.head(url).send(),
                )
                .await;
            });
        }
    }

    pub fn fetcher(&self) -> &Arc<AdaptiveFetcher> {
        &self.fetcher
    }

    pub fn search_client(&self) -> &reqwest::Client {
        &self.search_client
    }

    pub fn doh_resolver(&self) -> Option<&Arc<DohResolver>> {
        self.doh_resolver.as_ref()
    }

    pub fn engine_ids(&self) -> Vec<&'static str> {
        self.engines.iter().map(|e| e.id()).collect()
    }

    pub fn engines_info(&self) -> Vec<EngineInfo> {
        self.engines
            .iter()
            .map(|e| EngineInfo {
                id: e.id().to_string(),
                weight: self
                    .config
                    .engine_weights
                    .get(e.id())
                    .copied()
                    .unwrap_or_else(|| e.weight()),
                primary: e.is_primary(),
                categories: e.categories().iter().map(ToString::to_string).collect(),
            })
            .collect()
    }

    pub fn health_snapshot(&self) -> Vec<EngineHealthSnapshot> {
        self.health.snapshot()
    }

    pub async fn shutdown(&self) {
        self.fetcher.shutdown().await;
    }

    pub async fn search(&self, query: &SearchQuery) -> Arc<SearchResponse> {
        self.search_cached(query).await.response.clone()
    }

    /// Execute search returning `Arc<CachedResponse>` (with lazily pre-serialized JSON `Bytes`).
    pub async fn search_cached(&self, query: &SearchQuery) -> Arc<CachedResponse> {
        self.search_inner(query, None::<fn(&EngineOutcome, &[SearchHit])>)
            .await
    }

    /// Execute search while streaming each engine's hits to `on_engine` the moment it finishes.
    pub async fn search_stream<F>(&self, query: &SearchQuery, on_engine: F) -> Arc<SearchResponse>
    where
        F: FnMut(&EngineOutcome, &[SearchHit]),
    {
        self.search_inner(query, Some(on_engine))
            .await
            .response
            .clone()
    }

    async fn search_inner<F>(
        &self,
        query: &SearchQuery,
        mut on_engine: Option<F>,
    ) -> Arc<CachedResponse>
    where
        F: FnMut(&EngineOutcome, &[SearchHit]),
    {
        let started = Instant::now();
        let clean_text = sanitize_query(&query.text);
        let mut clean_query = query.clone();
        clean_query.text = clean_text;
        clean_query.page = clean_query.page.clamp(1, 20);
        clean_query.limit = clean_query.limit.clamp(1, 50);

        let normalized_q = clean_query.normalized_text();
        if normalized_q.is_empty() {
            return Arc::new(CachedResponse::new(Arc::new(SearchResponse {
                query: clean_query.text,
                category: clean_query.category,
                elapsed_ms: 0,
                early_cutoff: false,
                instant_answer: None,
                hits: Vec::new(),
                engines: Vec::new(),
            })));
        }

        let instant_answer = crate::instant::evaluate(&clean_query.text);

        let resp_key = ResponseCacheKey {
            query: normalized_q.clone(),
            category: clean_query.category,
            time_range: clean_query.time_range,
            page: clean_query.page,
            limit: clean_query.limit,
            engines: clean_query.engines.clone(),
            fetch_top: clean_query.fetch_top,
        };

        // Skip L0/L2 response cache only when caller wants live per-engine streaming callbacks.
        if on_engine.is_none() {
            // L0 in-memory cache (< 50µs, zero deep-clone, pre-serialized JSON).
            if let Some(cached) = self.response_cache.get(&resp_key) {
                return cached;
            }
            // L2 persistent disk cache (< 1-2ms across cold CLI invocations).
            if let Some(disk) = &self.disk_cache
                && let Some(cached) = disk.get(&resp_key)
            {
                self.response_cache.insert(resp_key, Arc::clone(&cached));
                return cached;
            }
        }

        let query = &clean_query;

        let selected: Vec<Arc<dyn SearchEngine>> = self
            .engines
            .iter()
            .filter(|e| match &query.engines {
                Some(filter) if !filter.is_empty() => {
                    filter.iter().any(|name| name.eq_ignore_ascii_case(e.id()))
                }
                _ => e.supports(query.category),
            })
            .cloned()
            .collect();

        let mut outcomes: Vec<EngineOutcome> = Vec::with_capacity(selected.len());
        let mut batches: Vec<(f64, Arc<Vec<SearchHit>>)> = Vec::with_capacity(selected.len());
        let mut in_flight = FuturesUnordered::new();
        let mut scheduled_primary = 0usize;

        for engine in selected {
            let engine_id = engine.id();
            if self.health.is_circuit_open(engine_id) {
                outcomes.push(EngineOutcome {
                    engine: engine_id.to_string(),
                    elapsed_ms: 0,
                    hit_count: 0,
                    cached: false,
                    status: EngineRunStatus::CircuitOpen,
                });
                continue;
            }

            if engine.is_primary() {
                scheduled_primary += 1;
            }

            let weight_override = self.config.engine_weights.get(engine_id).copied();
            let client = self.search_client.clone();
            let cache = Arc::clone(&self.cache);
            let health = Arc::clone(&self.health);
            let q = query.clone();
            let norm_q = normalized_q.clone();
            let timeout = self.config.engine_timeout;
            let max_bytes = self.config.max_serp_bytes;

            in_flight.push(async move {
                run_single_engine(
                    engine,
                    weight_override,
                    client,
                    cache,
                    health,
                    q,
                    norm_q,
                    timeout,
                    max_bytes,
                )
                .await
            });
        }

        let mut ok_engines = 0usize;
        let mut ok_primary_engines = 0usize;
        let mut total_raw_hits = 0usize;
        let mut grace_deadline: Option<tokio::time::Instant> = None;
        let mut early_cutoff = false;

        let quorum_engines = self.config.quorum_engines;
        let quorum_min_hits = self.config.quorum_min_hits;
        let grace_window = self.config.grace_window;
        // Require up to 2 primary web engines (e.g. Bing + DDG) before early cutoff
        // can abort slower primaries; avoids Bing+Wikipedia alone cutting off DDG.
        let required_primary = scheduled_primary.min(2);

        loop {
            if in_flight.is_empty() {
                break;
            }

            let next_result = match grace_deadline {
                Some(deadline) => {
                    tokio::select! {
                        biased;
                        res = in_flight.next() => res,
                        _ = tokio::time::sleep_until(deadline) => {
                            early_cutoff = true;
                            break;
                        }
                    }
                }
                None => in_flight.next().await,
            };

            let Some(task_res) = next_result else {
                break;
            };

            if let Some(cb) = on_engine.as_mut() {
                cb(&task_res.outcome, &task_res.hits);
            }

            if matches!(task_res.outcome.status, EngineRunStatus::Ok) && task_res.outcome.hit_count > 0
            {
                ok_engines += 1;
                if task_res.is_primary && task_res.outcome.hit_count >= 2 {
                    ok_primary_engines += 1;
                }
                total_raw_hits += task_res.outcome.hit_count;
                batches.push((task_res.weight, task_res.hits));
            }
            outcomes.push(task_res.outcome);

            let primary_satisfied = ok_primary_engines >= required_primary;
            if !in_flight.is_empty()
                && primary_satisfied
                && ok_engines >= quorum_engines
                && total_raw_hits >= quorum_min_hits
            {
                let window = if ok_engines >= 3 && total_raw_hits >= 15 {
                    grace_window.min(std::time::Duration::from_millis(35))
                } else {
                    grace_window
                };
                let candidate_deadline = tokio::time::Instant::now() + window;
                grace_deadline = Some(match grace_deadline {
                    Some(existing) => existing.min(candidate_deadline),
                    None => candidate_deadline,
                });
            }
        }

        // Drop remaining slow futures immediately on early cutoff.
        drop(in_flight);

        let mut hits = fuse_results(
            &query.text,
            &batches,
            query.limit,
            &self.config.block_domains,
            &self.config.boost_domains,
        );

        if query.fetch_top > 0 && !hits.is_empty() {
            enrich_hits(
                &self.fetcher,
                &mut hits,
                query.fetch_top,
                self.config.enrich_timeout,
                self.config.enforce_ssrf,
                self.doh_resolver.clone(),
            )
            .await;
        }

        outcomes.sort_by_key(|a| a.elapsed_ms);

        let response = Arc::new(SearchResponse {
            query: query.text.clone(),
            category: query.category,
            elapsed_ms: started.elapsed().as_millis() as u64,
            early_cutoff,
            instant_answer,
            hits,
            engines: outcomes,
        });

        let live_cached = Arc::new(CachedResponse::new(Arc::clone(&response)));

        if !response.hits.is_empty() {
            let mut l0_copy = (*response).clone();
            l0_copy.elapsed_ms = 0;
            for eng in &mut l0_copy.engines {
                eng.cached = true;
                eng.elapsed_ms = 0;
            }
            let l0_entry = Arc::new(CachedResponse::new(Arc::new(l0_copy)));
            self.response_cache
                .insert(resp_key.clone(), Arc::clone(&l0_entry));
            if let Some(disk) = &self.disk_cache {
                disk.insert(&resp_key, &l0_entry);
            }
        }

        live_cached
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_single_engine(
    engine: Arc<dyn SearchEngine>,
    weight_override: Option<f64>,
    client: reqwest::Client,
    cache: Arc<EngineCache>,
    health: Arc<HealthTracker>,
    query: SearchQuery,
    normalized_q: String,
    timeout: std::time::Duration,
    max_bytes: usize,
) -> TaskResult {
    let started = Instant::now();
    let engine_id = engine.id();
    let weight = weight_override.unwrap_or_else(|| engine.weight_for(query.category));
    let is_primary = engine.is_primary();
    let cache_key = CacheKey {
        engine: engine_id.to_string(),
        query: normalized_q,
        time_range: query.time_range,
        page: query.page,
    };

    match cache.try_begin_flight(&cache_key) {
        FlightState::Cached(hits) => TaskResult {
            weight,
            is_primary,
            outcome: EngineOutcome {
                engine: engine_id.to_string(),
                elapsed_ms: started.elapsed().as_millis() as u64,
                hit_count: hits.len(),
                cached: true,
                status: EngineRunStatus::Ok,
            },
            hits,
        },
        FlightState::Wait(notify) => {
            let _ = tokio::time::timeout(timeout, notify.notified()).await;
            if let Some(hits) = cache.get(&cache_key) {
                return TaskResult {
                    weight,
                    is_primary,
                    outcome: EngineOutcome {
                        engine: engine_id.to_string(),
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        hit_count: hits.len(),
                        cached: true,
                        status: EngineRunStatus::Ok,
                    },
                    hits,
                };
            }
            TaskResult {
                weight,
                is_primary,
                hits: Arc::new(Vec::new()),
                outcome: EngineOutcome {
                    engine: engine_id.to_string(),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    hit_count: 0,
                    cached: false,
                    status: EngineRunStatus::Timeout,
                },
            }
        }
        FlightState::Leader(notify) => {
            let res = tokio::time::timeout(timeout, engine.search(&client, &query, max_bytes)).await;
            let elapsed = started.elapsed();

            let task_res = match res {
                Ok(Ok(hits)) => {
                    if is_decoy_batch(&query.text, &hits) {
                        health.record_failure(engine_id, false);
                        TaskResult {
                            weight,
                            is_primary,
                            hits: Arc::new(Vec::new()),
                            outcome: EngineOutcome {
                                engine: engine_id.to_string(),
                                elapsed_ms: elapsed.as_millis() as u64,
                                hit_count: 0,
                                cached: false,
                                status: EngineRunStatus::RateLimited,
                            },
                        }
                    } else {
                        let count = hits.len();
                        if count > 0 {
                            health.record_success(engine_id, elapsed);
                        } else {
                            health.record_failure(engine_id, false);
                        }
                        let arc_hits = cache.insert(cache_key.clone(), hits);
                        TaskResult {
                            weight,
                            is_primary,
                            hits: arc_hits,
                            outcome: EngineOutcome {
                                engine: engine_id.to_string(),
                                elapsed_ms: elapsed.as_millis() as u64,
                                hit_count: count,
                                cached: false,
                                status: EngineRunStatus::Ok,
                            },
                        }
                    }
                }
                Ok(Err(SearchError::RateLimited { .. })) => {
                    health.record_failure(engine_id, true);
                    TaskResult {
                        weight,
                        is_primary,
                        hits: Arc::new(Vec::new()),
                        outcome: EngineOutcome {
                            engine: engine_id.to_string(),
                            elapsed_ms: elapsed.as_millis() as u64,
                            hit_count: 0,
                            cached: false,
                            status: EngineRunStatus::RateLimited,
                        },
                    }
                }
                Ok(Err(err)) => {
                    health.record_failure(engine_id, false);
                    TaskResult {
                        weight,
                        is_primary,
                        hits: Arc::new(Vec::new()),
                        outcome: EngineOutcome {
                            engine: engine_id.to_string(),
                            elapsed_ms: elapsed.as_millis() as u64,
                            hit_count: 0,
                            cached: false,
                            status: EngineRunStatus::Error {
                                message: err.to_string(),
                            },
                        },
                    }
                }
                Err(_) => {
                    health.record_failure(engine_id, false);
                    TaskResult {
                        weight,
                        is_primary,
                        hits: Arc::new(Vec::new()),
                        outcome: EngineOutcome {
                            engine: engine_id.to_string(),
                            elapsed_ms: elapsed.as_millis() as u64,
                            hit_count: 0,
                            cached: false,
                            status: EngineRunStatus::Timeout,
                        },
                    }
                }
            };

            cache.finish_flight(&cache_key, &notify);
            task_res
        }
    }
}

/// Detect poisoned/decoy SERPs (e.g. Bing returning unrelated "WhatsApp Web" or
/// first-word-truncated "Dissociative Identity Disorder" results with HTTP 200 when its
/// WAF triggers). Uses stopword-filtered content terms with ASCII word-boundary matching
/// so partial substrings like `"heal"` inside `"health"` do not mask a decoy batch.
fn is_decoy_batch(query: &str, hits: &[SearchHit]) -> bool {
    if hits.len() < 3 || crate::instant::evaluate(query).is_some() {
        return false;
    }
    let terms: Vec<&str> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() >= 3 && !is_stopword(t))
        .collect();
    if terms.is_empty() {
        return false;
    }

    let mut matching_hits = 0usize;
    let mut max_terms_in_one_hit = 0usize;
    let mut matched_term_mask = vec![false; terms.len()];

    for h in hits {
        let mut hit_terms = 0usize;
        for (idx, t) in terms.iter().enumerate() {
            if contains_word_term_ci(&h.title, t)
                || contains_word_term_ci(&h.url, t)
                || contains_word_term_ci(&h.snippet, t)
            {
                hit_terms += 1;
                matched_term_mask[idx] = true;
            }
        }
        if hit_terms > 0 {
            matching_hits += 1;
            if hit_terms > max_terms_in_one_hit {
                max_terms_in_one_hit = hit_terms;
            }
        }
    }

    if matching_hits == 0 {
        return true;
    }
    if terms.len() >= 2 && matching_hits == 1 && max_terms_in_one_hit == 1 {
        return true;
    }
    let distinct_terms = matched_term_mask.into_iter().filter(|&b| b).count();
    terms.len() >= 3 && distinct_terms <= 1
}

pub(crate) fn is_stopword(term: &str) -> bool {
    let lower = term.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "the" | "and" | "for" | "are" | "but" | "not" | "you" | "all" | "can" | "had"
            | "her" | "was" | "one" | "our" | "out" | "did" | "does" | "how" | "what"
            | "why" | "who" | "when" | "where" | "with" | "from" | "that" | "this"
            | "have" | "has" | "been" | "will" | "would" | "could" | "should" | "about"
            | "into" | "more" | "some" | "than" | "them" | "then" | "there" | "these"
            | "they" | "very" | "just" | "your" | "which" | "their" | "also" | "after"
            | "most" | "made" | "over" | "such" | "its" | "his" | "she" | "him" | "get"
            | "got" | "too" | "any" | "may" | "now" | "way" | "use" | "new" | "own"
    )
}

/// ASCII case-insensitive word-boundary match with safe inflection/possessive handling:
/// - `"heal"` matches `"heal"`, `"heals"`, `"healed"`, `"healing"`, `"healer"`, but NOT `"health"`.
/// - `"uros"` matches `"uro"`, `"uro's"`, `"uros"`.
/// - `"arm"` matches `"arm"`, `"arms"`, but NOT `"harm"` or `"pharma"`.
#[inline]
pub(crate) fn contains_word_term_ci(haystack: &str, needle: &str) -> bool {
    if contains_word_ci(haystack, needle) {
        return true;
    }
    // Handle possessive/plural query terms like "uros" -> "uro" / "uro's".
    if needle.len() >= 4
        && (needle.ends_with('s') || needle.ends_with('S'))
        && contains_word_ci(haystack, &needle[..needle.len() - 1])
    {
        return true;
    }
    false
}

#[inline]
fn contains_word_ci(haystack: &str, needle: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() || nb.len() > hb.len() {
        return false;
    }
    let last = hb.len() - nb.len();
    for i in 0..=last {
        if i > 0 && hb[i - 1].is_ascii_alphanumeric() {
            continue;
        }
        if !hb[i..i + nb.len()].eq_ignore_ascii_case(nb) {
            continue;
        }
        let after = &hb[i + nb.len()..];
        if after.is_empty() || !after[0].is_ascii_alphanumeric() {
            return true;
        }
        // Allow common English inflections directly following the stem without matching
        // unrelated words (e.g. "heal" -> "healed"/"healing"/"heals", NOT "health").
        if has_inflection_suffix(after) {
            return true;
        }
    }
    false
}

#[inline]
fn has_inflection_suffix(after: &[u8]) -> bool {
    const SUFFIXES: &[&[u8]] = &[b"s", b"es", b"ed", b"ing", b"er", b"ers"];
    for &suf in SUFFIXES {
        if after.len() >= suf.len()
            && after[..suf.len()].eq_ignore_ascii_case(suf)
            && (after.len() == suf.len() || !after[suf.len()].is_ascii_alphanumeric())
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(title: &str, url: &str, snippet: &str) -> SearchHit {
        SearchHit {
            title: title.into(),
            url: url.into(),
            snippet: snippet.into(),
            engine: "bing".into(),
            rank: 1,
            published: None,
            thumbnail_url: None,
        }
    }

    #[test]
    fn rejects_bing_whatsapp_decoy_serp() {
        let decoy = vec![
            mk("WhatsApp Web", "https://web.whatsapp.com/", "Log in to WhatsApp Web"),
            mk("Download WhatsApp for iPad", "https://www.whatsapp.com/download/ipad", "Stay close"),
            mk("Use WhatsApp on iPad", "https://www.ghacks.net/whatsapp", "WhatsApp on iPad"),
        ];
        assert!(is_decoy_batch("hyronic minecraft survival setup", &decoy));

        let real = vec![
            mk("Hyronic Minecraft Server", "https://planetminecraft.com/server/hyronic", "Hyronic Survival"),
            mk("Welcome - Hyronic Docs", "https://docs.hyronic.dev/", "Hyronic Studios"),
            mk("Hyronic Setup", "https://voxel.shop/hyronic", "Minecraft setup"),
        ];
        assert!(!is_decoy_batch("hyronic minecraft survival setup", &real));
    }

    #[test]
    fn rejects_bing_first_word_did_decoy_even_with_health_substring() {
        let decoy = vec![
            mk(
                "Dissociative Identity Disorder (DID): Symptoms & Treatment",
                "https://my.clevelandclinic.org/health/diseases/9792-dissociative-identity-disorder",
                "Dissociative identity disorder (DID) is a mental health condition",
            ),
            mk(
                "DID Definition & Meaning - Merriam-Webster",
                "https://www.merriam-webster.com/dictionary/did",
                "The meaning of DID is past tense of do.",
            ),
            mk(
                "Dissociative Identity Disorder (Multiple Personality Disorder)",
                "https://www.webmd.com/mental-health/dissociative-identity-disorder",
                "Learn about dissociative identity disorder (DID).",
            ),
        ];
        assert!(is_decoy_batch("did yuta heal uros arm jjk", &decoy));

        let real = vec![
            mk(
                "Is Uro still missing her left arm? : r/Jujutsushi",
                "https://www.reddit.com/r/Jujutsushi/comments/12anr9w/is_uro_still_missing_her_left_arm",
                "Uro talked with yuta not even 30 minutes after her injury",
            ),
            mk(
                "Why Did Yuta Cut Off Inumaki's Arm in JJK?",
                "https://epicstream.com/article/why-did-yuta-cut-off-inumaki-arm-jjk",
                "Yuta might be pretending that he can't heal Inumaki's severed arm",
            ),
            mk(
                "Yuta Okkotsu vs. Takako Uro - Jujutsu Kaisen Wiki",
                "https://jujutsu-kaisen.fandom.com/wiki/Yuta_Okkotsu_vs._Takako_Uro",
                "Three-way battle fought by Yuta Okkotsu",
            ),
        ];
        assert!(!is_decoy_batch("did yuta heal uros arm jjk", &real));
    }

    #[test]
    fn rejects_bing_three_word_first_word_truncation_decoys() {
        let async_decoy = vec![
            mk("Async | Make videos like you have a team", "https://async.com/", "Create videos with Async"),
            mk("AI Video Editor | Async - Podcastle", "https://async.com/products/video-editor", "Edit videos"),
            mk("Async Pricing", "https://async.com/pricing", "Async plans"),
        ];
        assert!(is_decoy_batch("\"async fn\" rust trait", &async_decoy));

        let cafe_decoy = vec![
            mk("Café - Wikipedia", "https://en.wikipedia.org/wiki/Caf%C3%A9", "A café is a coffeehouse"),
            mk("Café Appliances", "https://www.cafeappliances.com/", "Kitchen appliances"),
            mk("5 Best Cafés in Derry", "https://www.tripadvisor.com/cafes", "Top cafés"),
        ];
        assert!(is_decoy_batch("café espresso recipe", &cafe_decoy));
    }
}
