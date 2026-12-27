use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

use srch::cache::{CachedResponse, ResponseCache, ResponseCacheKey};
use srch::canon::canonicalize_url;
use srch::engines::bing::parse_bing_html;
use srch::instant::evaluate as eval_instant;
use srch::md_html::render_markdown_to_safe_html;
use srch::ranker::fuse_results;
use srch::types::{Category, SearchHit, SearchResponse, TimeRange};

fn bench<F: FnMut()>(name: &str, iters: u64, mut f: F) {
    // Warmup
    for _ in 0..(iters / 10).max(10) {
        f();
    }
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    let elapsed = start.elapsed();
    let ns_per_op = elapsed.as_nanos() as f64 / iters as f64;
    let ops_per_sec = 1_000_000_000.0 / ns_per_op;
    println!(
        "{name:34} {:>10.1} ns/op  ({:>10.0} ops/s)",
        ns_per_op, ops_per_sec
    );
}

fn main() {
    println!("srch hot-path microbenchmarks");
    println!("----------------------------------------------------------------");

    // 1. URL canonicalization (Bing base64url + tracking params)
    let bing_redirect =
        "https://www.bing.com/ck/a?!&&p=abc&u=a1aHR0cHM6Ly93d3cucnVzdC1sYW5nLm9yZy8_dXRtX3NvdXJjZT10ZXN0&ntb=1";
    bench("canon::canonicalize_url (bing)", 50_000, || {
        black_box(canonicalize_url(black_box(bing_redirect)));
    });

    // 2. HTML slice-before-parse on ~120KB realistic Bing HTML
    let padding = "<script>var x = 'padding_noise_for_benchmark';</script>\n".repeat(1500);
    let results_html: String = (1..=10)
        .map(|i| {
            format!(
                r#"<li class="b_algo"><h2><a href="https://example{i}.com/rust">Rust Result {i}</a></h2><div class="b_caption"><p>Fast systems programming snippet {i}.</p></div></li>"#
            )
        })
        .collect();
    let full_bing_html = format!(
        "<!doctype html><html><head>{padding}</head><body><ol id=\"b_results\">{results_html}</ol><footer>{padding}</footer></body></html>"
    );
    bench("bing::parse_bing_html (120KB)", 1_000, || {
        black_box(parse_bing_html(black_box(&full_bing_html), 10));
    });

    // 3. RRF fusion across 50 hits from 5 engines with block/boost rules
    let batches: Vec<(f64, Arc<Vec<SearchHit>>)> = ["bing", "ddg", "brave", "wikipedia", "hn"]
        .iter()
        .map(|eng| {
            let hits: Vec<SearchHit> = (1..=10)
                .map(|r| SearchHit {
                    title: format!("Rust Guide {r}"),
                    url: format!("https://site{}.example.com/rust/{}", r % 7, r),
                    snippet: "2 hours ago · Fast memory-safe systems programming language.".into(),
                    engine: (*eng).to_string(),
                    rank: r,
                    published: None,
                    thumbnail_url: None,
                })
                .collect();
            (1.1, Arc::new(hits))
        })
        .collect();
    let block = vec!["quora.com".to_string()];
    let boost = vec!["site1.example.com".to_string()];
    bench("ranker::fuse_results (50 hits)", 10_000, || {
        black_box(fuse_results(
            black_box("rust programming"),
            black_box(&batches),
            20,
            &block,
            &boost,
        ));
    });

    // 4. Instant answer evaluator
    bench("instant::evaluate (math)", 100_000, || {
        black_box(eval_instant(black_box("(24 * 365) + 2^10")));
    });
    bench("instant::evaluate (conversion)", 100_000, || {
        black_box(eval_instant(black_box("100 km to mi")));
    });

    // 5. Safe Markdown -> HTML rendering
    let sample_md = "# Rust Metasearch\n\nFast **zero-cost** search with `crwlr`.\n\n- Speed\n- Privacy\n\n```rust\nfn main() { println!(\"fast\"); }\n```\n\n| A | B |\n| - | - |\n| 1 | 2 |\n";
    bench("md_html::render_safe_html", 10_000, || {
        black_box(render_markdown_to_safe_html(black_box(sample_md)));
    });

    // 6. L0 ResponseCache lookup + pre-serialized Bytes
    let cache = ResponseCache::new(Duration::from_secs(300), 256);
    let key = ResponseCacheKey {
        query: "rust".into(),
        category: Category::General,
        time_range: TimeRange::Any,
        page: 1,
        limit: 20,
        engines: None,
        fetch_top: 0,
    };
    let entry = Arc::new(CachedResponse::new(Arc::new(SearchResponse {
        query: "rust".into(),
        category: Category::General,
        elapsed_ms: 0,
        early_cutoff: false,
        instant_answer: None,
        hits: Vec::new(),
        engines: Vec::new(),
    })));
    let _ = entry.json_bytes();
    cache.insert(key.clone(), entry);
    bench("cache::ResponseCache::get+json", 200_000, || {
        if let Some(hit) = cache.get(black_box(&key)) {
            black_box(hit.json_bytes());
        }
    });
}
