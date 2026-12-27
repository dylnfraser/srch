use std::sync::Arc;
use std::time::Duration;

use crwlr::extract::extract_page;
use crwlr::fetch::AdaptiveFetcher;
use crwlr::markdown::html_to_markdown_body;
use crwlr::types::{ExtractOptions, FetchMode};
use tokio::task::JoinSet;
use url::Url;

use crate::privacy::{DohResolver, verify_public_url_dns_with};
use crate::types::FusedHit;

/// Concurrently fetch and extract clean Markdown for the top `count` fused hits
/// using `crwlr`'s Readability + Markdown pipeline, bounded by `per_url_timeout`.
pub async fn enrich_hits(
    fetcher: &Arc<AdaptiveFetcher>,
    hits: &mut [FusedHit],
    count: usize,
    per_url_timeout: Duration,
    enforce_ssrf: bool,
    doh: Option<Arc<DohResolver>>,
) {
    let target_count = count.min(hits.len());
    if target_count == 0 {
        return;
    }

    let mut tasks = JoinSet::new();

    for (idx, hit) in hits.iter().take(target_count).enumerate() {
        let Ok(url) = Url::parse(&hit.url) else {
            continue;
        };
        let fetcher = Arc::clone(fetcher);
        let doh = doh.clone();
        tasks.spawn(async move {
            if enforce_ssrf && !verify_public_url_dns_with(&url, doh.as_deref()).await {
                return (idx, None);
            }
            let md = fetch_single_markdown(&fetcher, &url, per_url_timeout).await;
            (idx, md)
        });
    }

    while let Some(joined) = tasks.join_next().await {
        if let Ok((idx, Some(md))) = joined {
            hits[idx].markdown = Some(md);
        }
    }
}

/// Fetch a single URL and convert its main content to Markdown using `crwlr`.
pub async fn fetch_single_markdown(
    fetcher: &AdaptiveFetcher,
    url: &Url,
    timeout: Duration,
) -> Option<String> {
    let fetched = match tokio::time::timeout(timeout, fetcher.fetch(url, FetchMode::Auto, None)).await
    {
        Ok(Ok(res)) if !res.html.is_empty() => res,
        Ok(Ok(_)) => return None,
        Ok(Err(err)) => {
            tracing::debug!("crwlr enrich failed for {url}: {err}");
            return None;
        }
        Err(_) => {
            tracing::debug!("crwlr enrich timed out for {url}");
            return None;
        }
    };

    let html = fetched.html;
    let final_url = fetched.final_url;

    tokio::task::spawn_blocking(move || {
        let opts = ExtractOptions {
            main_only: true,
            selector: None,
            collect_links: false,
            collect_images: false,
        };
        let extracted = extract_page(&html, &final_url, &opts).ok()?;
        let md = html_to_markdown_body(&extracted).ok()?;
        if md.trim().is_empty() {
            None
        } else {
            Some(md)
        }
    })
    .await
    .ok()
    .flatten()
}
