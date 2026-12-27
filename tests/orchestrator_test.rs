use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use srch::config::EngineConfig;
use srch::engines::{BoxFuture, SearchEngine};
use srch::error::{Result, SearchError};
use srch::orchestrator::Metasearch;
use srch::types::{Category, EngineRunStatus, SearchHit, SearchQuery};

struct MockEngine {
    id: &'static str,
    delay: Duration,
    hits: Vec<SearchHit>,
    fail_rate_limit: bool,
}

const ALL_CATS: &[Category] = &[Category::General];

impl SearchEngine for MockEngine {
    fn id(&self) -> &'static str {
        self.id
    }

    fn weight(&self) -> f64 {
        1.0
    }

    fn categories(&self) -> &'static [Category] {
        ALL_CATS
    }

    fn search<'a>(
        &'a self,
        _client: &'a Client,
        _query: &'a SearchQuery,
        _max_bytes: usize,
    ) -> BoxFuture<'a, Result<Vec<SearchHit>>> {
        Box::pin(async move {
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            if self.fail_rate_limit {
                return Err(SearchError::RateLimited {
                    engine: self.id,
                    status: 429,
                });
            }
            Ok(self.hits.clone())
        })
    }
}

fn make_hit(engine: &str, rank: usize, title: &str, url: &str) -> SearchHit {
    SearchHit {
        title: title.to_string(),
        url: url.to_string(),
        snippet: format!("Snippet from {engine} for {title}"),
        engine: engine.to_string(),
        rank,
        published: None,
        thumbnail_url: None,
    }
}

#[tokio::test]
async fn early_cutoff_drops_slow_straggler_and_caches_fast_engines() {
    let fast_a = Arc::new(MockEngine {
        id: "fast_a",
        delay: Duration::from_millis(10),
        hits: vec![
            make_hit("fast_a", 1, "Shared Rust", "https://rust-lang.org/"),
            make_hit("fast_a", 2, "Only A", "https://a.example.com/1"),
        ],
        fail_rate_limit: false,
    });
    let fast_b = Arc::new(MockEngine {
        id: "fast_b",
        delay: Duration::from_millis(15),
        hits: vec![
            make_hit("fast_b", 1, "Shared Rust", "http://www.rust-lang.org/?utm_source=test"),
            make_hit("fast_b", 2, "Only B", "https://b.example.com/1"),
        ],
        fail_rate_limit: false,
    });
    let slow = Arc::new(MockEngine {
        id: "slow",
        delay: Duration::from_secs(2),
        hits: vec![make_hit("slow", 1, "Too Slow", "https://slow.example.com/")],
        fail_rate_limit: false,
    });

    let cfg = EngineConfig {
        engine_timeout: Duration::from_secs(3),
        quorum_engines: 2,
        quorum_min_hits: 2,
        grace_window: Duration::from_millis(50),
        disk_cache: false,
        ..Default::default()
    };

    let ms = Metasearch::with_engines(cfg, vec![fast_a, fast_b, slow]).unwrap();
    let query = SearchQuery::new("rust");

    let resp = ms.search(&query).await;
    assert!(resp.early_cutoff, "expected early cutoff to drop slow straggler");
    assert!(resp.elapsed_ms < 500, "elapsed {}ms was too slow", resp.elapsed_ms);
    assert_eq!(resp.hits.len(), 3);
    assert_eq!(resp.hits[0].canonical_url, "https://rust-lang.org/");
    assert_eq!(resp.hits[0].engines.len(), 2);

    // Repeat query should hit cache for fast_a and fast_b immediately.
    let cached_resp = ms.search(&query).await;
    assert!(
        cached_resp
            .engines
            .iter()
            .filter(|e| e.engine == "fast_a" || e.engine == "fast_b")
            .all(|e| e.cached),
        "expected fast engines to serve from cache"
    );
}

#[tokio::test]
async fn circuit_breaker_opens_immediately_on_rate_limit() {
    let limited = Arc::new(MockEngine {
        id: "limited",
        delay: Duration::ZERO,
        hits: vec![],
        fail_rate_limit: true,
    });

    let cfg = EngineConfig {
        circuit_cooldown: Duration::from_secs(30),
        disk_cache: false,
        ..Default::default()
    };

    let ms = Metasearch::with_engines(cfg, vec![limited]).unwrap();
    let q1 = SearchQuery::new("first");
    let r1 = ms.search(&q1).await;
    assert!(matches!(r1.engines[0].status, EngineRunStatus::RateLimited));

    let q2 = SearchQuery::new("second");
    let r2 = ms.search(&q2).await;
    assert!(matches!(r2.engines[0].status, EngineRunStatus::CircuitOpen));
}

#[tokio::test]
async fn enriches_top_result_with_crwlr_markdown() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/article"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<!doctype html><html><head><title>Rust Speed</title></head>
            <body><article><h1>Rust Speed</h1><p>Zero-cost abstractions make metasearch fast and efficient.</p></article></body></html>"#,
            "text/html; charset=utf-8",
        ))
        .mount(&server)
        .await;

    let article_url = format!("{}/article", server.uri());
    let eng = Arc::new(MockEngine {
        id: "mock",
        delay: Duration::ZERO,
        hits: vec![make_hit("mock", 1, "Rust Speed", &article_url)],
        fail_rate_limit: false,
    });

    let cfg = EngineConfig {
        enforce_ssrf: false, // wiremock binds 127.0.0.1 in tests
        disk_cache: false,
        ..Default::default()
    };
    let ms = Metasearch::with_engines(cfg, vec![eng]).unwrap();
    let mut query = SearchQuery::new("rust speed");
    query.fetch_top = 1;

    let resp = ms.search(&query).await;
    assert_eq!(resp.hits.len(), 1);
    let md = resp.hits[0]
        .markdown
        .as_deref()
        .expect("expected crwlr markdown to be populated");
    assert!(md.contains("Zero-cost abstractions"), "markdown was: {md}");
}
