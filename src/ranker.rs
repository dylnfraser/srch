use std::cmp::Ordering;
use std::sync::Arc;

use foldhash::{HashMap, HashMapExt};

use crate::canon::canonicalize_url;
use crate::types::{FusedHit, SearchHit};

const RRF_K: f64 = 60.0;

struct Candidate {
    title: String,
    url: String,
    canonical_url: String,
    host: String,
    snippet: String,
    score: f64,
    engines: Vec<String>,
    from_primary: bool,
    best_rank: usize,
    published: Option<String>,
    thumbnail_url: Option<String>,
}

#[inline]
fn is_primary_engine_id(id: &str) -> bool {
    matches!(id, "bing" | "ddg" | "brave" | "mojeek")
}

/// Deduplicate hits across engines by canonical URL and rank via weighted
/// Reciprocal Rank Fusion (RRF) with domain block/boost rules, lexical & freshness bonuses.
pub fn fuse_results(
    query: &str,
    batches: &[(f64, Arc<Vec<SearchHit>>)],
    limit: usize,
    block_domains: &[String],
    boost_domains: &[String],
) -> Vec<FusedHit> {
    let estimated: usize = batches.iter().map(|(_, h)| h.len()).sum();
    let mut merged: HashMap<String, Candidate> = HashMap::with_capacity(estimated);

    for (weight, hits) in batches {
        let w = weight.max(0.05);
        for hit in hits.iter() {
            let Some(canon) = canonicalize_url(&hit.url) else {
                continue;
            };
            if matches_domain_list(&canon.host, block_domains) {
                continue;
            }
            let rank = hit.rank.max(1);
            let rrf_delta = w / (RRF_K + rank as f64);

            match merged.get_mut(&canon.canonical) {
                Some(existing) => {
                    existing.score += rrf_delta;
                    if rank < existing.best_rank {
                        existing.best_rank = rank;
                    }
                    if !existing.engines.iter().any(|e| e == &hit.engine) {
                        existing.engines.push(hit.engine.clone());
                    }
                    if is_primary_engine_id(&hit.engine) {
                        existing.from_primary = true;
                    }
                    // Prefer HTTPS display URL over HTTP.
                    if existing.url.starts_with("http://") && canon.display.starts_with("https://")
                    {
                        existing.url = canon.display;
                    }
                    // Prefer cleaner/more informative snippet.
                    if hit.snippet.len() > existing.snippet.len() && existing.snippet.len() < 220 {
                        existing.snippet = hit.snippet.clone();
                    }
                    if existing.title.is_empty() && !hit.title.is_empty() {
                        existing.title = hit.title.clone();
                    }
                    if existing.published.is_none() && hit.published.is_some() {
                        existing.published = hit.published.clone();
                    }
                    if existing.thumbnail_url.is_none() && hit.thumbnail_url.is_some() {
                        existing.thumbnail_url = hit.thumbnail_url.clone();
                    }
                }
                None => {
                    merged.insert(
                        canon.canonical.clone(),
                        Candidate {
                            title: hit.title.clone(),
                            url: canon.display,
                            canonical_url: canon.canonical,
                            host: canon.host,
                            snippet: hit.snippet.clone(),
                            score: rrf_delta,
                            from_primary: is_primary_engine_id(&hit.engine),
                            engines: vec![hit.engine.clone()],
                            best_rank: rank,
                            published: hit.published.clone(),
                            thumbnail_url: hit.thumbnail_url.clone(),
                        },
                    );
                }
            }
        }
    }

    let mut query_terms: Vec<&str> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() >= 2 && !crate::orchestrator::is_stopword(t))
        .collect();
    if query_terms.is_empty() {
        query_terms = query
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| t.len() >= 2)
            .collect();
    }

    let mut ranked: Vec<Candidate> = merged
        .into_values()
        .map(|mut c| {
            // Multi-engine consensus bonus.
            if c.engines.len() > 1 {
                c.score += 0.004 * (c.engines.len() - 1) as f64;
            }
            // Zero-allocation ASCII case-insensitive word-boundary lexical scoring.
            if !query_terms.is_empty() {
                let title_url_matched = query_terms
                    .iter()
                    .filter(|term| {
                        crate::orchestrator::contains_word_term_ci(&c.title, term)
                            || crate::orchestrator::contains_word_term_ci(&c.canonical_url, term)
                    })
                    .count();
                let any_matched = query_terms
                    .iter()
                    .filter(|term| {
                        crate::orchestrator::contains_word_term_ci(&c.title, term)
                            || crate::orchestrator::contains_word_term_ci(&c.canonical_url, term)
                            || crate::orchestrator::contains_word_term_ci(&c.snippet, term)
                    })
                    .count();
                let coverage = any_matched as f64 / query_terms.len() as f64;
                // Only aggressively demote partial-term matches from supplemental engines
                // (e.g. MDN matching only "language" for "blood language"). Primary web engines
                // already rank on full-page text, not just short snippets.
                if !c.from_primary && query_terms.len() >= 2 && any_matched < query_terms.len() {
                    c.score *= 0.55 + 0.45 * coverage;
                }
                // Official site / docs boost when a distinctive query term matches the host itself
                // (e.g. "hyronic" -> docs.hyronic.dev, "tokio" -> tokio.rs).
                let host_matches = query_terms
                    .iter()
                    .any(|term| term.len() >= 4 && contains_ascii_ci(&c.host, term));
                if host_matches {
                    c.score += 0.006;
                }
                c.score += 0.006 * (title_url_matched as f64 / query_terms.len() as f64);
                c.score += 0.003 * coverage;
            }
            // User-configured domain boostlist.
            if matches_domain_list(&c.host, boost_domains) {
                c.score *= 1.35;
            }
            // Subtle freshness boost for recently published results (minutes/hours/few days old).
            if is_fresh_snippet(&c.snippet) {
                c.score += 0.0018;
            }
            // Minor HTTPS preference.
            if c.url.starts_with("https://") {
                c.score += 0.0002;
            }
            c
        })
        .collect();

    ranked.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.best_rank.cmp(&b.best_rank))
            .then_with(|| a.canonical_url.cmp(&b.canonical_url))
    });

    // Enforce per-host diversity using the already-parsed `host` (zero re-parsing).
    let mut host_counts: HashMap<String, usize> = HashMap::with_capacity(limit);
    let mut selected = Vec::with_capacity(limit.min(ranked.len()));
    let mut deferred = Vec::new();

    for c in ranked {
        let cap = if c.host.ends_with("wikipedia.org") {
            1
        } else {
            2
        };
        let count = host_counts.entry(c.host).or_insert(0);
        let hit = FusedHit {
            title: if c.title.is_empty() {
                c.url.clone()
            } else {
                c.title
            },
            url: c.url,
            canonical_url: c.canonical_url,
            snippet: c.snippet,
            score: c.score,
            engines: c.engines,
            best_rank: c.best_rank,
            published: c.published,
            thumbnail_url: c.thumbnail_url,
            markdown: None,
        };

        if *count < cap && selected.len() < limit {
            *count += 1;
            selected.push(hit);
        } else {
            deferred.push(hit);
        }
    }

    for hit in deferred {
        if selected.len() >= limit {
            break;
        }
        selected.push(hit);
    }

    selected
}

#[inline]
fn matches_domain_list(host: &str, domains: &[String]) -> bool {
    domains.iter().any(|d| {
        let d = d.trim_start_matches('.');
        host.eq_ignore_ascii_case(d)
            || (host.len() > d.len()
                && host.as_bytes()[host.len() - d.len() - 1] == b'.'
                && host[host.len() - d.len()..].eq_ignore_ascii_case(d))
    })
}

#[inline]
fn is_fresh_snippet(snippet: &str) -> bool {
    let head = if snippet.len() > 40 {
        let mut end = 40;
        while !snippet.is_char_boundary(end) && end > 0 {
            end -= 1;
        }
        &snippet[..end]
    } else {
        snippet
    };
    contains_ascii_ci(head, "minute")
        || contains_ascii_ci(head, "hour")
        || contains_ascii_ci(head, "1 day ago")
        || contains_ascii_ci(head, "2 days ago")
        || contains_ascii_ci(head, "3 days ago")
}

#[inline]
fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if nb.len() > hb.len() {
        return false;
    }
    hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(engine: &str, rank: usize, title: &str, url: &str, snippet: &str) -> SearchHit {
        SearchHit {
            title: title.to_string(),
            url: url.to_string(),
            snippet: snippet.to_string(),
            engine: engine.to_string(),
            rank,
            published: None,
            thumbnail_url: None,
        }
    }

    #[test]
    fn deduplicates_and_boosts_multi_engine_consensus() {
        let batch_a = Arc::new(vec![
            hit("ddg", 1, "Only A", "https://only-a.example/page", "A"),
            hit(
                "ddg",
                2,
                "Rust Lang",
                "http://www.rust-lang.org/?utm_source=ddg",
                "Systems language",
            ),
        ]);
        let batch_b = Arc::new(vec![
            hit("mojeek", 1, "Only B", "https://only-b.example/page", "B"),
            hit(
                "mojeek",
                2,
                "Rust Programming Language",
                "https://rust-lang.org/",
                "A language empowering everyone to build reliable and efficient software.",
            ),
        ]);

        let fused = fuse_results("rust", &[(1.0, batch_a), (1.0, batch_b)], 10, &[], &[]);
        assert_eq!(fused.len(), 3);
        assert_eq!(fused[0].canonical_url, "https://rust-lang.org/");
        assert_eq!(fused[0].engines.len(), 2);
        assert_eq!(fused[0].url, "https://rust-lang.org/");
        assert!(fused[0].snippet.contains("reliable and efficient"));
    }

    #[test]
    fn applies_block_and_boost_domain_rules() {
        let batch = Arc::new(vec![
            hit("bing", 1, "Spam", "https://www.quora.com/q", "quora"),
            hit("bing", 2, "Normal", "https://example.com/a", "example"),
            hit("bing", 3, "Docs", "https://doc.rust-lang.org/std", "rust std"),
        ]);
        let fused = fuse_results(
            "rust",
            &[(1.0, batch)],
            10,
            &["quora.com".to_string()],
            &["rust-lang.org".to_string()],
        );
        assert_eq!(fused.len(), 2);
        assert_eq!(fused[0].canonical_url, "https://doc.rust-lang.org/std");
    }
}
