pub mod archwiki;
pub mod arxiv;
pub mod bing;
pub mod bing_news;
pub mod brave;
pub mod code;
pub mod crates_io;
pub mod crossref;
pub mod custom;
pub mod ddg;
pub mod github;
pub mod hn;
pub mod images;
pub mod mdn;
pub mod mojeek;
pub mod npm;
pub mod openalex;
pub mod stackoverflow;
pub mod wikipedia;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use reqwest::{Client, RequestBuilder, StatusCode};

use crate::error::{Result, SearchError};
use crate::types::{Category, SearchHit, SearchQuery};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait SearchEngine: Send + Sync {
    fn id(&self) -> &'static str;
    fn weight(&self) -> f64;
    fn categories(&self) -> &'static [Category];

    /// Primary web engines must contribute before early cutoff can drop stragglers.
    /// Supplemental engines (e.g. Wikipedia, HN) enrich results without cutting off web engines.
    fn is_primary(&self) -> bool {
        true
    }

    fn weight_for(&self, _category: Category) -> f64 {
        self.weight()
    }

    fn supports(&self, category: Category) -> bool {
        self.categories().contains(&category)
    }

    fn search<'a>(
        &'a self,
        client: &'a Client,
        query: &'a SearchQuery,
        max_bytes: usize,
    ) -> BoxFuture<'a, Result<Vec<SearchHit>>>;
}

/// Build the default set of keyless search engines.
pub fn default_engines() -> Vec<Arc<dyn SearchEngine>> {
    vec![
        // Primary web engines
        Arc::new(bing::BingEngine),
        Arc::new(ddg::DdgEngine),
        Arc::new(brave::BraveEngine),
        Arc::new(mojeek::MojeekEngine),
        // Supplemental general, news & tech engines
        Arc::new(bing_news::BingNewsEngine),
        Arc::new(wikipedia::WikipediaEngine),
        Arc::new(hn::HnEngine),
        Arc::new(github::GitHubEngine),
        Arc::new(stackoverflow::StackOverflowEngine),
        Arc::new(mdn::MdnEngine),
        Arc::new(crates_io::CratesIoEngine),
        Arc::new(npm::NpmEngine),
        Arc::new(archwiki::ArchWikiEngine),
        Arc::new(code::DocsRsEngine),
        Arc::new(code::PkgGoEngine),
        Arc::new(code::RubyGemsEngine),
        // Reference / academic engines
        Arc::new(openalex::OpenAlexEngine),
        Arc::new(arxiv::ArxivEngine),
        Arc::new(crossref::CrossrefEngine),
        // Image engines (proxied through /img in Web UI)
        Arc::new(images::OpenverseImagesEngine),
        Arc::new(images::WikimediaImagesEngine),
    ]
}

/// Execute a single non-retrying request with a hard byte cap, neutral rotating
/// browser User-Agent, and rate-limit detection (for HTML SERP engines).
pub async fn fetch_capped_text(
    engine: &'static str,
    req: RequestBuilder,
    max_bytes: usize,
) -> Result<String> {
    fetch_capped_with_ua(engine, req, crate::privacy::next_user_agent(), max_bytes).await
}

/// Execute a single non-retrying request with a clean API client User-Agent
/// (for public JSON/MediaWiki APIs that reject spoofed browser UAs).
pub async fn fetch_capped_api_text(
    engine: &'static str,
    req: RequestBuilder,
    max_bytes: usize,
) -> Result<String> {
    fetch_capped_with_ua(engine, req, "srch/0.1 (+https://github.com/dylnfraser/srch)", max_bytes)
        .await
}

async fn fetch_capped_with_ua(
    engine: &'static str,
    req: RequestBuilder,
    user_agent: &str,
    max_bytes: usize,
) -> Result<String> {
    let mut resp = req
        .header(reqwest::header::USER_AGENT, user_agent)
        .send()
        .await
        .map_err(|source| SearchError::Http { engine, source })?;
    let status = resp.status();

    if status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::FORBIDDEN
        || status == StatusCode::ACCEPTED
    {
        return Err(SearchError::RateLimited {
            engine,
            status: status.as_u16(),
        });
    }

    if !status.is_success() {
        return Err(SearchError::HttpStatus {
            engine,
            status: status.as_u16(),
        });
    }

    if let Some(len) = resp.content_length()
        && len as usize > max_bytes
    {
        return Err(SearchError::ResponseTooLarge { engine, max_bytes });
    }

    let cap = resp
        .content_length()
        .map(|l| (l as usize).min(max_bytes))
        .unwrap_or(16 * 1024);
    let mut buf = Vec::with_capacity(cap);

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|source| SearchError::Http { engine, source })?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(SearchError::ResponseTooLarge { engine, max_bytes });
        }
        buf.extend_from_slice(&chunk);
    }

    Ok(match String::from_utf8(buf) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

/// Collapse runs of ASCII/Unicode whitespace into single spaces.
pub fn collapse_ws(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(512));
    for (i, word) in input.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Fast single-pass HTML tag stripper for small JSON API snippets (e.g. MediaWiki).
pub fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    decode_basic_entities(&collapse_ws(&out))
}

/// Single-pass HTML entity decoder (zero extra intermediate allocations).
pub fn decode_basic_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'&' {
            let rest = &input[i..];
            if let Some((ch, len)) = match_entity(rest) {
                out.push(ch);
                i += len;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[inline]
fn match_entity(s: &str) -> Option<(char, usize)> {
    if s.starts_with("&amp;") {
        Some(('&', 5))
    } else if s.starts_with("&quot;") {
        Some(('"', 6))
    } else if s.starts_with("&#34;") {
        Some(('"', 5))
    } else if s.starts_with("&#039;") {
        Some(('\'', 6))
    } else if s.starts_with("&#39;") {
        Some(('\'', 5))
    } else if s.starts_with("&apos;") {
        Some(('\'', 6))
    } else if s.starts_with("&lt;") {
        Some(('<', 4))
    } else if s.starts_with("&gt;") {
        Some(('>', 4))
    } else {
        None
    }
}

/// Parse HTML on a blocking thread only when payload is large (> 128 KiB);
/// for small SERPs, inline parsing avoids thread-hop latency.
pub async fn parse_html_adaptive<F, T>(html: String, f: F) -> Result<T>
where
    F: FnOnce(&str) -> T + Send + 'static,
    T: Send + 'static,
{
    if html.len() > 128 * 1024 {
        tokio::task::spawn_blocking(move || f(&html))
            .await
            .map_err(|e| SearchError::Parse {
                engine: "html",
                message: e.to_string(),
            })
    } else {
        Ok(f(&html))
    }
}
