use std::collections::hash_map::RandomState;
use std::fmt::Write as _;
use std::hash::BuildHasher;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Form, Path, Query, Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_TYPE, HOST, HeaderMap, HeaderName, HeaderValue, REFERRER_POLICY,
    RETRY_AFTER,
};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Json, Redirect, Response};
use axum::routing::get;
use foldhash::{HashMap, HashMapExt};
use serde::Deserialize;
use tower_http::compression::CompressionLayer;
use url::Url;

use crate::enrich::fetch_single_markdown;
use crate::md_html::render_markdown_to_safe_html;
use crate::orchestrator::Metasearch;
use crate::privacy::verify_public_url_dns_with;
use crate::types::{Category, EngineRunStatus, SearchQuery, SearchResponse, TimeRange};

const GEIST_WOFF2: &[u8] = include_bytes!("../assets/fonts/Geist-Variable.woff2");
const GEIST_PIXEL_WOFF2: &[u8] = include_bytes!("../assets/fonts/GeistPixel-Square.woff2");
const APP_JS: &[u8] = include_bytes!("../assets/app.js");

const ALL_CATEGORIES: &[Category] = &[
    Category::General,
    Category::News,
    Category::Images,
    Category::Tech,
    Category::Code,
    Category::Reference,
];

struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
}

/// Lightweight per-IP token-bucket rate limiter for `srch serve`.
pub struct IpRateLimiter {
    max_per_min: f64,
    burst: f64,
    buckets: Mutex<HashMap<IpAddr, TokenBucket>>,
}

impl IpRateLimiter {
    pub fn new(rate_limit_per_min: u32) -> Option<Self> {
        if rate_limit_per_min == 0 {
            return None;
        }
        let max_per_min = rate_limit_per_min as f64;
        let burst = (max_per_min / 2.0).clamp(30.0, 120.0);
        Some(Self {
            max_per_min,
            burst,
            buckets: Mutex::new(HashMap::with_capacity(64)),
        })
    }

    pub fn allow(&self, ip: IpAddr, cost: f64) -> bool {
        let now = Instant::now();
        let Ok(mut map) = self.buckets.lock() else {
            return true;
        };
        if map.len() > 4096 {
            map.retain(|_, b| now.duration_since(b.last_refill) < Duration::from_secs(120));
        }
        let bucket = map.entry(ip).or_insert_with(|| TokenBucket {
            tokens: self.burst,
            last_refill: now,
        });
        let elapsed_secs = now.duration_since(bucket.last_refill).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed_secs * (self.max_per_min / 60.0)).min(self.burst);
        bucket.last_refill = now;
        if bucket.tokens >= cost {
            bucket.tokens -= cost;
            true
        } else {
            false
        }
    }
}

struct StoredSearch {
    html: Bytes,
    expires_at: Instant,
}

/// Ephemeral in-memory PRG (Post-Redirect-Get) store holding pre-rendered HTML `Bytes`
/// keyed by opaque random tokens (~20ns Back/Reload, zero query text in URLs/history).
struct ResultStore {
    entries: RwLock<HashMap<String, StoredSearch>>,
    counter: AtomicU64,
}

impl ResultStore {
    fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::with_capacity(64)),
            counter: AtomicU64::new(1),
        }
    }

    fn insert(&self, html: Bytes, ttl: Duration) -> String {
        let seq = self.counter.fetch_add(1, Ordering::Relaxed);
        let h1 = RandomState::new().hash_one((seq, Instant::now()));
        let h2 = RandomState::new().hash_one((h1, seq.wrapping_mul(0x9e3779b97f4a7c15)));
        let token = format!("{h1:016x}{h2:016x}");

        if let Ok(mut map) = self.entries.write() {
            let now = Instant::now();
            if map.len() >= 256 {
                map.retain(|_, v| v.expires_at > now);
                if map.len() >= 256 {
                    map.clear();
                }
            }
            map.insert(
                token.clone(),
                StoredSearch {
                    html,
                    expires_at: now + ttl,
                },
            );
        }
        token
    }

    #[inline]
    fn get(&self, token: &str) -> Option<Bytes> {
        let now = Instant::now();
        let map = self.entries.read().ok()?;
        map.get(token)
            .filter(|v| v.expires_at > now)
            .map(|v| v.html.clone())
    }

    fn prune_expired(&self) {
        if let Ok(mut map) = self.entries.write() {
            let now = Instant::now();
            map.retain(|_, v| v.expires_at > now);
        }
    }
}

struct CachedImage {
    content_type: HeaderValue,
    bytes: Bytes,
    expires_at: Instant,
}

/// Bounded in-memory thumbnail cache for `/img` (max 128 images / 32 MiB, 10 min TTL).
struct ImageCache {
    entries: RwLock<HashMap<String, CachedImage>>,
    total_bytes: AtomicU64,
}

impl ImageCache {
    const MAX_ENTRIES: usize = 128;
    const MAX_TOTAL_BYTES: u64 = 32 * 1024 * 1024;

    fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::with_capacity(64)),
            total_bytes: AtomicU64::new(0),
        }
    }

    #[inline]
    fn get(&self, url: &str) -> Option<(HeaderValue, Bytes)> {
        let now = Instant::now();
        let map = self.entries.read().ok()?;
        let item = map.get(url).filter(|v| v.expires_at > now)?;
        Some((item.content_type.clone(), item.bytes.clone()))
    }

    fn insert(&self, url: String, content_type: HeaderValue, bytes: Bytes) {
        let size = bytes.len() as u64;
        if size > 2 * 1024 * 1024 {
            return; // Don't cache oversized images in memory.
        }
        if let Ok(mut map) = self.entries.write() {
            let now = Instant::now();
            if map.len() >= Self::MAX_ENTRIES
                || self.total_bytes.load(Ordering::Relaxed) + size > Self::MAX_TOTAL_BYTES
            {
                map.retain(|_, v| v.expires_at > now);
                let remaining: u64 = map.values().map(|v| v.bytes.len() as u64).sum();
                if map.len() >= Self::MAX_ENTRIES || remaining + size > Self::MAX_TOTAL_BYTES {
                    map.clear();
                    self.total_bytes.store(0, Ordering::Relaxed);
                } else {
                    self.total_bytes.store(remaining, Ordering::Relaxed);
                }
            }
            if let Some(old) = map.insert(
                url,
                CachedImage {
                    content_type,
                    bytes,
                    expires_at: now + Duration::from_secs(600),
                },
            ) {
                self.total_bytes
                    .fetch_sub(old.bytes.len() as u64, Ordering::Relaxed);
            }
            self.total_bytes.fetch_add(size, Ordering::Relaxed);
        }
    }

    fn prune_expired(&self) {
        if let Ok(mut map) = self.entries.write() {
            let now = Instant::now();
            map.retain(|_, v| v.expires_at > now);
            let remaining: u64 = map.values().map(|v| v.bytes.len() as u64).sum();
            self.total_bytes.store(remaining, Ordering::Relaxed);
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub metasearch: Arc<Metasearch>,
    pub enrich_timeout: Duration,
    pub rate_limiter: Option<Arc<IpRateLimiter>>,
}

#[derive(Clone)]
struct RouterState {
    app: AppState,
    results: Arc<ResultStore>,
    images: Arc<ImageCache>,
}

#[derive(Debug, Deserialize)]
pub struct SearchParams {
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub category: Category,
    #[serde(default)]
    pub time: TimeRange,
    #[serde(default = "default_page")]
    pub page: usize,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub fetch: usize,
    #[serde(default)]
    pub engines: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct FetchParams {
    pub url: String,
}

fn default_page() -> usize {
    1
}

fn default_limit() -> usize {
    20
}

pub fn build_router(state: AppState) -> Router {
    let results = Arc::new(ResultStore::new());
    let images = Arc::new(ImageCache::new());

    // Periodic 60s background RAM sweeper: actively wipes expired search pages
    // and cached thumbnails even when the server sits idle.
    let weak_results = Arc::downgrade(&results);
    let weak_images = Arc::downgrade(&images);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(60));
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let mut alive = false;
            if let Some(r) = weak_results.upgrade() {
                r.prune_expired();
                alive = true;
            }
            if let Some(i) = weak_images.upgrade() {
                i.prune_expired();
                alive = true;
            }
            if !alive {
                break;
            }
        }
    });

    let router_state = RouterState {
        app: state.clone(),
        results,
        images,
    };
    Router::new()
        .route("/", get(index_handler))
        .route(
            "/search",
            get(search_get_handler).post(search_post_handler),
        )
        .route("/s/{token}", get(stored_search_handler))
        .route("/fetch", get(fetch_markdown_handler))
        .route("/img", get(image_proxy_handler))
        .route("/fonts/geist.woff2", get(geist_font_handler))
        .route("/fonts/geist-pixel.woff2", get(geist_pixel_font_handler))
        .route("/app.js", get(app_js_handler))
        .route("/opensearch.xml", get(opensearch_handler))
        .route(
            "/api/search",
            get(search_api_get_handler).post(search_api_post_handler),
        )
        .route("/api/engines", get(engines_api_handler))
        .route("/api/fetch", get(fetch_api_handler))
        .route("/health", get(health_handler))
        .route("/robots.txt", get(robots_handler))
        .layer(CompressionLayer::new())
        .layer(DefaultBodyLimit::max(4096))
        .layer(middleware::from_fn_with_state(
            state,
            rate_limit_middleware,
        ))
        .layer(middleware::from_fn(privacy_headers))
        .with_state(router_state)
}

async fn geist_font_handler() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (CONTENT_TYPE, HeaderValue::from_static("font/woff2")),
            (
                CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            ),
        ],
        GEIST_WOFF2,
    )
}

async fn geist_pixel_font_handler() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (CONTENT_TYPE, HeaderValue::from_static("font/woff2")),
            (
                CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            ),
        ],
        GEIST_PIXEL_WOFF2,
    )
}

async fn app_js_handler() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (
                CONTENT_TYPE,
                HeaderValue::from_static("application/javascript; charset=utf-8"),
            ),
            (
                CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            ),
        ],
        APP_JS,
    )
}

async fn rate_limit_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if let Some(limiter) = &state.rate_limiter
        && let Some(ConnectInfo(addr)) = req.extensions().get::<ConnectInfo<SocketAddr>>()
        && !addr.ip().is_loopback()
    {
        let path = req.uri().path();
        let cost = if path == "/search"
            || path == "/api/search"
            || path == "/fetch"
            || path == "/api/fetch"
        {
            1.0
        } else if path == "/img" {
            0.1
        } else {
            0.0
        };
        if cost > 0.0 && !limiter.allow(addr.ip(), cost) {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [(RETRY_AFTER, HeaderValue::from_static("2"))],
                "Rate limit exceeded. Please retry shortly.",
            )
                .into_response();
        }
    }
    next.run(req).await
}

/// Apply strict SearXNG-style privacy & security headers to every response.
async fn privacy_headers(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let is_static = path.starts_with("/fonts/") || path == "/app.js";
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();

    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    if !is_static && !headers.contains_key(CACHE_CONTROL) {
        headers.insert(
            CACHE_CONTROL,
            HeaderValue::from_static("no-store, private"),
        );
    }
    headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(
            "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; font-src 'self'; img-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
        ),
    );
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    headers.insert(
        HeaderName::from_static("x-robots-tag"),
        HeaderValue::from_static("noindex, nofollow"),
    );
    headers.insert(
        HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static("camera=(), microphone=(), geolocation=(), interest-cohort=()"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-opener-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        HeaderName::from_static("x-dns-prefetch-control"),
        HeaderValue::from_static("off"),
    );

    resp
}

async fn robots_handler() -> &'static str {
    "User-agent: *\nDisallow: /\n"
}

async fn index_handler() -> Html<String> {
    Html(render_page("", Category::General, TimeRange::Any, 0, None, 1))
}

async fn search_get_handler(
    State(state): State<RouterState>,
    Query(params): Query<SearchParams>,
) -> Html<String> {
    let fetch_top = params.fetch.min(5);
    let page = params.page.max(1);
    if params.q.trim().is_empty() {
        return Html(render_page(
            "",
            params.category,
            params.time,
            fetch_top,
            None,
            page,
        ));
    }

    let query = build_query(&params);
    let response = state.app.metasearch.search(&query).await;
    Html(render_page(
        &params.q,
        params.category,
        params.time,
        fetch_top,
        Some(&response),
        page,
    ))
}

/// Post-Redirect-Get handler: runs search, stores results under an ephemeral opaque token,
/// and returns 303 See Other to `/s/<token>` so Back/Reload never trigger `ERR_CACHE_MISS`
/// while keeping the query completely out of URLs and browser history.
async fn search_post_handler(
    State(state): State<RouterState>,
    Form(params): Form<SearchParams>,
) -> Redirect {
    let fetch_top = params.fetch.min(5);
    let page = params.page.max(1);
    if params.q.trim().is_empty() {
        return Redirect::to("/");
    }

    let query = build_query(&params);
    let response = state.app.metasearch.search(&query).await;
    let html = render_page(
        &params.q,
        params.category,
        params.time,
        fetch_top,
        Some(&response),
        page,
    );
    let token = state
        .results
        .insert(Bytes::from(html), Duration::from_secs(600));
    Redirect::to(&format!("/s/{token}"))
}

async fn stored_search_handler(
    State(state): State<RouterState>,
    Path(token): Path<String>,
) -> Response {
    let Some(html_bytes) = state.results.get(&token) else {
        return Redirect::to("/").into_response();
    };
    (
        StatusCode::OK,
        [
            (
                CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (
                CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=300"),
            ),
        ],
        html_bytes,
    )
        .into_response()
}

async fn opensearch_handler(headers: HeaderMap) -> impl IntoResponse {
    let host = headers
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .unwrap_or("127.0.0.1:8080");
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .filter(|s| matches!(*s, "http" | "https"))
        .unwrap_or("http");

    let mut xml = String::with_capacity(512);
    xml.push_str(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
        <OpenSearchDescription xmlns=\"http://a9.com/-/spec/opensearch/1.1/\">\n\
          <ShortName>srch</ShortName>\n\
          <Description>Fast, privacy-focused Rust metasearch engine</Description>\n\
          <InputEncoding>UTF-8</InputEncoding>\n\
          <Url type=\"text/html\" method=\"get\" template=\"",
    );
    write_escaped(&mut xml, scheme);
    xml.push_str("://");
    write_escaped(&mut xml, host);
    xml.push_str(
        "/search?q={searchTerms}\"/>\n\
          <Url type=\"application/json\" method=\"get\" template=\"",
    );
    write_escaped(&mut xml, scheme);
    xml.push_str("://");
    write_escaped(&mut xml, host);
    xml.push_str(
        "/api/search?q={searchTerms}\"/>\n\
        </OpenSearchDescription>\n",
    );

    (
        StatusCode::OK,
        [(
            CONTENT_TYPE,
            HeaderValue::from_static("application/opensearchdescription+xml; charset=utf-8"),
        )],
        xml,
    )
}

async fn search_api_get_handler(
    State(state): State<RouterState>,
    Query(params): Query<SearchParams>,
) -> Response {
    execute_api_search(state, params).await
}

async fn search_api_post_handler(
    State(state): State<RouterState>,
    Json(params): Json<SearchParams>,
) -> Response {
    execute_api_search(state, params).await
}

async fn execute_api_search(state: RouterState, params: SearchParams) -> Response {
    if params.q.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            [(CONTENT_TYPE, HeaderValue::from_static("application/json"))],
            r#"{"error":"missing required query parameter 'q'"}"#,
        )
            .into_response();
    }

    let fmt = params
        .format
        .as_deref()
        .unwrap_or("json")
        .to_ascii_lowercase();
    let query = build_query(&params);
    let cached = state.app.metasearch.search_cached(&query).await;

    match fmt.as_str() {
        "rss" => {
            let rss = render_rss(&cached.response);
            (
                StatusCode::OK,
                [(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/rss+xml; charset=utf-8"),
                )],
                rss,
            )
                .into_response()
        }
        "csv" => {
            let csv = render_csv(&cached.response);
            (
                StatusCode::OK,
                [(
                    CONTENT_TYPE,
                    HeaderValue::from_static("text/csv; charset=utf-8"),
                )],
                csv,
            )
                .into_response()
        }
        _ => (
            StatusCode::OK,
            [(CONTENT_TYPE, HeaderValue::from_static("application/json"))],
            cached.json_bytes(),
        )
            .into_response(),
    }
}

async fn engines_api_handler(State(state): State<RouterState>) -> impl IntoResponse {
    Json(state.app.metasearch.engines_info())
}

async fn fetch_api_handler(
    State(state): State<RouterState>,
    Query(params): Query<FetchParams>,
) -> Response {
    let Ok(url) = Url::parse(&params.url) else {
        return (
            StatusCode::BAD_REQUEST,
            [(CONTENT_TYPE, HeaderValue::from_static("application/json"))],
            r#"{"error":"invalid url"}"#,
        )
            .into_response();
    };
    if !verify_public_url_dns_with(&url, state.app.metasearch.doh_resolver().map(Arc::as_ref))
        .await
    {
        return (
            StatusCode::BAD_REQUEST,
            [(CONTENT_TYPE, HeaderValue::from_static("application/json"))],
            r#"{"error":"blocked non-public url"}"#,
        )
            .into_response();
    }
    match fetch_single_markdown(
        state.app.metasearch.fetcher(),
        &url,
        state.app.enrich_timeout,
    )
    .await
    {
        Some(markdown) => {
            let html = render_markdown_to_safe_html(&markdown);
            Json(serde_json::json!({
                "url": url.as_str(),
                "markdown": markdown,
                "html": html,
            }))
            .into_response()
        }
        None => (
            StatusCode::BAD_GATEWAY,
            [(CONTENT_TYPE, HeaderValue::from_static("application/json"))],
            r#"{"error":"failed to extract readable content"}"#,
        )
            .into_response(),
    }
}

fn render_rss(resp: &SearchResponse) -> String {
    let mut out = String::with_capacity(2048);
    out.push_str(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
        <rss version=\"2.0\"><channel><title>",
    );
    write_escaped(&mut out, &resp.query);
    out.push_str(" - srch</title><description>srch metasearch results</description>");
    for hit in &resp.hits {
        out.push_str("<item><title>");
        write_escaped(&mut out, &hit.title);
        out.push_str("</title><link>");
        write_escaped(&mut out, &hit.url);
        out.push_str("</link><description>");
        write_escaped(&mut out, &hit.snippet);
        out.push_str("</description></item>");
    }
    out.push_str("</channel></rss>\n");
    out
}

fn render_csv(resp: &SearchResponse) -> String {
    let mut out = String::with_capacity(1024);
    out.push_str("rank,title,url,snippet,engines,score\n");
    for (i, hit) in resp.hits.iter().enumerate() {
        let _ = writeln!(
            out,
            "{},{},{},{},{},{:.4}",
            i + 1,
            csv_cell(&hit.title),
            csv_cell(&hit.url),
            csv_cell(&hit.snippet),
            csv_cell(&hit.engines.join("|")),
            hit.score
        );
    }
    out
}

fn csv_cell(s: &str) -> String {
    let escaped = s.replace('"', "\"\"");
    format!("\"{escaped}\"")
}

async fn fetch_markdown_handler(
    State(state): State<RouterState>,
    Query(params): Query<FetchParams>,
) -> impl IntoResponse {
    let Ok(url) = Url::parse(&params.url) else {
        return (
            StatusCode::BAD_REQUEST,
            Html(render_simple_error("Invalid URL.")),
        );
    };

    if !verify_public_url_dns_with(&url, state.app.metasearch.doh_resolver().map(Arc::as_ref)).await {
        return (
            StatusCode::BAD_REQUEST,
            Html(render_simple_error(
                "Blocked: only public HTTP(S) URLs are allowed.",
            )),
        );
    }

    match fetch_single_markdown(
        state.app.metasearch.fetcher(),
        &url,
        state.app.enrich_timeout,
    )
    .await
    {
        Some(md) => {
            let rendered_html = render_markdown_to_safe_html(&md);
            let mut body = String::with_capacity(rendered_html.len() + STYLE_SHEET.len() + 512);
            body.push_str(
                "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
                <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
                <meta name=\"referrer\" content=\"no-referrer\">\
                <meta name=\"robots\" content=\"noindex, nofollow\"><title>",
            );
            write_escaped(&mut body, url.as_str());
            body.push_str(" — srch</title>");
            body.push_str(STYLE_SHEET);
            body.push_str(
                "</head><body><div class=\"wrap reader\"><header class=\"rhead\">\
                <a class=\"brand\" href=\"/\">srch</a>\
                <a class=\"pill\" href=\"",
            );
            write_escaped(&mut body, url.as_str());
            body.push_str(
                "\" rel=\"noopener noreferrer nofollow\" referrerpolicy=\"no-referrer\">original ↗</a>\
                </header><p class=\"url\">",
            );
            write_escaped(&mut body, url.as_str());
            body.push_str("</p><article class=\"prose\">");
            body.push_str(&rendered_html);
            body.push_str("</article></div></body></html>");
            (StatusCode::OK, Html(body))
        }
        None => {
            let mut msg = String::from("Could not extract readable content from ");
            msg.push_str(url.as_str());
            (StatusCode::BAD_GATEWAY, Html(render_simple_error(&msg)))
        }
    }
}

fn render_simple_error(msg: &str) -> String {
    let mut out = String::with_capacity(STYLE_SHEET.len() + msg.len() + 256);
    out.push_str(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
        <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>srch</title>",
    );
    out.push_str(STYLE_SHEET);
    out.push_str(
        "</head><body><div class=\"wrap reader\"><header class=\"rhead\">\
        <a class=\"brand\" href=\"/\">srch</a></header><p>",
    );
    write_escaped(&mut out, msg);
    out.push_str("</p></div></body></html>");
    out
}

/// SSRF-safe image proxy so browsers never leak IP/referrer to external image hosts.
async fn image_proxy_handler(
    State(state): State<RouterState>,
    Query(params): Query<FetchParams>,
) -> Response {
    const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;

    let Ok(url) = Url::parse(&params.url) else {
        return (StatusCode::BAD_REQUEST, "Invalid image URL").into_response();
    };
    if let Some((ct, cached_bytes)) = state.images.get(url.as_str()) {
        return (
            StatusCode::OK,
            [
                (CONTENT_TYPE, ct),
                (
                    CACHE_CONTROL,
                    HeaderValue::from_static("private, max-age=300"),
                ),
            ],
            cached_bytes,
        )
            .into_response();
    }
    if !verify_public_url_dns_with(&url, state.app.metasearch.doh_resolver().map(Arc::as_ref)).await {
        return (StatusCode::BAD_REQUEST, "Blocked URL").into_response();
    }

    let url_key = url.as_str().to_string();
    let req = state
        .app
        .metasearch
        .search_client()
        .get(url)
        .header(
            reqwest::header::USER_AGENT,
            crate::privacy::next_user_agent(),
        )
        .header(
            reqwest::header::ACCEPT,
            "image/avif,image/webp,image/*,*/*;q=0.5",
        );

    let Ok(Ok(mut resp)) = tokio::time::timeout(Duration::from_secs(4), req.send()).await else {
        return (StatusCode::BAD_GATEWAY, "Upstream image failed").into_response();
    };
    if !resp.status().is_success() {
        return (StatusCode::BAD_GATEWAY, "Upstream image status error").into_response();
    }

    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .unwrap_or_default();

    // Allow raster images only (block SVG to prevent embedded script XSS).
    if !content_type.starts_with("image/") || content_type == "image/svg+xml" {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Not a supported raster image",
        )
            .into_response();
    }

    if let Some(len) = resp.content_length()
        && len as usize > MAX_IMAGE_BYTES
    {
        return (StatusCode::PAYLOAD_TOO_LARGE, "Image too large").into_response();
    }

    let mut buf = Vec::with_capacity(
        resp.content_length()
            .map(|l| (l as usize).min(MAX_IMAGE_BYTES))
            .unwrap_or(32 * 1024),
    );
    while let Ok(Some(chunk)) = resp.chunk().await {
        if buf.len().saturating_add(chunk.len()) > MAX_IMAGE_BYTES {
            return (StatusCode::PAYLOAD_TOO_LARGE, "Image too large").into_response();
        }
        buf.extend_from_slice(&chunk);
    }

    let ct_header = HeaderValue::from_str(&content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let bytes = Bytes::from(buf);
    state
        .images
        .insert(url_key, ct_header.clone(), bytes.clone());
    (
        StatusCode::OK,
        [
            (CONTENT_TYPE, ct_header),
            (
                CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=300"),
            ),
        ],
        bytes,
    )
        .into_response()
}

async fn health_handler(State(state): State<RouterState>) -> impl IntoResponse {
    Json(state.app.metasearch.health_snapshot())
}

fn build_query(params: &SearchParams) -> SearchQuery {
    let engines = params.engines.as_deref().and_then(|raw| {
        let list: Vec<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
        if list.is_empty() { None } else { Some(list) }
    });

    SearchQuery {
        text: params.q.clone(),
        category: params.category,
        time_range: params.time,
        page: params.page.max(1),
        limit: params.limit.clamp(1, 50),
        engines,
        fetch_top: params.fetch.min(5),
    }
}

/// Lightweight inline stylesheet inspired by Kagi, semicentric.co, and dyln.fr,
/// using self-hosted Geist + Geist Pixel WOFF2 fonts in neutral dark gray / white.
const STYLE_SHEET: &str = "<style>\
@font-face{font-family:'Geist';src:url('/fonts/geist.woff2') format('woff2');font-weight:100 900;font-display:swap}\
@font-face{font-family:'Geist Pixel';src:url('/fonts/geist-pixel.woff2') format('woff2');font-weight:400;font-display:swap}\
:root{color-scheme:light dark;--bg:#fff;--surf:#f5f5f5;--fg:#111;--mut:#666;--rule:#e5e5e5;--acc:#111;--acc-bg:rgba(0,0,0,.06)}\
@media(prefers-color-scheme:dark){:root{--bg:#111;--surf:#1a1a1a;--fg:#f5f5f5;--mut:#999;--rule:#2a2a2a;--acc:#fff;--acc-bg:rgba(255,255,255,.08)}}\
*{box-sizing:border-box}\
html,body{overflow-x:hidden}\
body{margin:0;background:var(--bg);color:var(--fg);font:14.5px/1.6 'Geist',system-ui,-apple-system,sans-serif;letter-spacing:-.011em;-webkit-font-smoothing:antialiased}\
a{color:var(--fg);text-decoration:none}a:hover{text-decoration:underline}\
.px{font-family:'Geist Pixel',ui-monospace,monospace;letter-spacing:.02em}\
.brand{font-family:'Geist Pixel',ui-monospace,monospace;font-size:1.3rem;color:var(--fg);letter-spacing:.04em;flex-shrink:0}\
.brand:hover{text-decoration:none;opacity:.75}\
.wrap{max-width:48rem;margin:0 auto;padding:0 1.15rem}\
.home{min-height:62vh;display:flex;flex-direction:column;justify-content:center;align-items:center;text-align:center;gap:1rem;padding:1.5rem 1.15rem 3.5rem}\
.home .brand{font-size:2.35rem}\
.home .sub{color:var(--mut);font-size:.82rem;margin:-.45rem 0 .2rem}\
.home form.search{flex:0 0 auto;width:100%;max-width:36rem;justify-content:center}\
.home .meta{text-wrap:balance;max-width:34rem}\
.top{border-bottom:1px solid var(--rule);padding:.85rem 0 0;background:var(--bg)}\
.top-row{display:flex;align-items:center;gap:.8rem;flex-wrap:wrap}\
form.search{display:flex;gap:.45rem;align-items:center;flex-wrap:wrap;min-width:0}\
.top-row form.search{flex:1}\
.qbox{display:flex;flex:1 1 16rem;min-width:0;height:2.35rem;border:1px solid var(--rule);border-radius:6px;background:var(--surf);overflow:hidden}\
.qbox:focus-within{border-color:var(--acc);box-shadow:0 0 0 2px var(--acc-bg)}\
input[type=search]{flex:1;min-width:0;height:100%;border:0;background:transparent;color:var(--fg);font:inherit;font-size:16px;padding:0 .75rem;outline:none}\
.qbox button{display:inline-flex;align-items:center;justify-content:center;border:0;border-left:1px solid var(--rule);background:transparent;color:var(--fg);height:100%;padding:0 .85rem;cursor:pointer;font-size:.82rem;line-height:1;flex-shrink:0}\
.qbox button:hover{background:var(--acc-bg)}\
.controls{display:flex;gap:.4rem;align-items:center;flex-shrink:0}\
.sel{position:relative;display:inline-flex;align-items:center}\
.sel::after{content:'';position:absolute;right:.65rem;top:50%;width:5px;height:5px;border-right:1.5px solid var(--mut);border-bottom:1.5px solid var(--mut);transform:translateY(-65%) rotate(45deg);pointer-events:none}\
select{font:inherit;font-size:.82rem;height:2.35rem;line-height:normal;padding:0 1.85rem 0 .65rem;border:1px solid var(--rule);border-radius:6px;background:var(--surf);color:var(--fg);margin:0;outline:none;vertical-align:middle;appearance:none;-webkit-appearance:none;cursor:pointer}\
select:focus,.pager button:focus-visible{outline:none;border-color:var(--acc);box-shadow:0 0 0 2px var(--acc-bg)}\
a:focus-visible,summary:focus-visible,.tabs button:focus-visible,.qbox button:focus-visible{outline:1px solid var(--acc);outline-offset:2px}\
.tabs{display:flex;gap:.15rem;margin-top:.65rem;overflow-x:auto;scrollbar-width:none;-webkit-overflow-scrolling:touch}\
.tabs::-webkit-scrollbar{display:none}\
.tabs form{margin:0;flex-shrink:0}\
.tabs button{border:0;border-bottom:2px solid transparent;background:transparent;color:var(--mut);padding:.45rem .65rem;cursor:pointer;font-size:.78rem;white-space:nowrap}\
.tabs button:hover{color:var(--fg)}\
.tabs button.active{color:var(--fg);border-bottom-color:var(--acc)}\
main.wrap{padding-top:1.15rem;padding-bottom:1.25rem}\
.meta{color:var(--mut);font-size:.78rem;margin:0 0 .85rem;line-height:1.5;overflow-wrap:anywhere}\
.meta-bar{display:flex;flex-wrap:wrap;align-items:baseline;gap:.5rem;margin:0 0 .9rem}\
.meta-bar .meta{margin:0}\
.eng-toggle{margin:0;border:0;padding:0;background:transparent}\
.eng-toggle summary{font-size:.74rem;color:var(--mut);list-style:none}\
.eng-toggle summary::-webkit-details-marker{display:none}\
.eng-toggle summary:hover{color:var(--fg)}\
.eng-toggle p{margin:.35rem 0 0}\
.instant{background:var(--surf);border:1px solid var(--rule);border-left:2px solid var(--acc);border-radius:6px;padding:.75rem 1rem;margin:0 0 1.15rem;overflow-wrap:anywhere}\
.instant .px{font-size:.72rem;color:var(--mut);text-transform:uppercase}\
.instant strong{display:block;font-size:1.18rem;font-weight:600;margin-top:.2rem}\
ul.results{list-style:none;padding:0;margin:0;display:flex;flex-direction:column;gap:1.25rem}\
.hit{min-width:0;padding-left:.65rem;margin-left:-.65rem;border-left:2px solid transparent;transition:border-color .1s ease}\
.hit.kb-sel{border-left-color:var(--acc)}\
.img-card.kb-sel{border-color:var(--acc);box-shadow:0 0 0 2px var(--acc-bg)}\
.hit-host{font-size:.78rem;color:var(--mut);display:flex;flex-wrap:nowrap;justify-content:space-between;gap:.5rem;align-items:center;margin-bottom:.2rem;min-width:0}\
.hit-url{overflow:hidden;text-overflow:ellipsis;white-space:nowrap;min-width:0;flex:1}\
.hit-badges{display:inline-flex;gap:.3rem;align-items:center;flex-shrink:0;margin-left:auto}\
.hit h3{margin:0 0 .22rem;font-size:1.03rem;font-weight:550;line-height:1.35;overflow-wrap:anywhere}\
.hit h3 a{text-decoration:underline;text-decoration-color:var(--rule);text-underline-offset:3px}\
.hit h3 a:hover{text-decoration-color:var(--fg)}\
.hit p{margin:0;color:var(--mut);font-size:.9rem;line-height:1.55;overflow-wrap:anywhere}\
.tag{font-size:.69rem;padding:.05rem .35rem;border:1px solid var(--rule);border-radius:3px;color:var(--mut)}\
.pill{font-size:.73rem;padding:.12rem .45rem;border:1px solid var(--rule);border-radius:4px;color:var(--mut)}\
.pill:hover{border-color:var(--acc);color:var(--fg);text-decoration:none}\
.images{display:grid;grid-template-columns:repeat(auto-fill,minmax(145px,1fr));gap:.75rem;margin:.5rem 0 1rem}\
.img-card{border:1px solid var(--rule);border-radius:6px;padding:.4rem;background:var(--surf);display:flex;flex-direction:column;gap:.35rem;color:var(--fg);min-width:0}\
.img-card:hover{border-color:var(--acc);text-decoration:none}\
.img-card img{width:100%;height:135px;object-fit:cover;border-radius:4px;background:var(--bg)}\
.img-card span{font-size:.78rem;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}\
details{margin-top:.55rem;border:1px solid var(--rule);border-radius:5px;padding:.45rem .7rem;background:var(--surf)}\
summary{cursor:pointer;font-size:.8rem;color:var(--mut)}\
.pager{display:flex;gap:.5rem;align-items:center;margin:1.5rem 0 0}\
.pager form{margin:0}.pager button{border:1px solid var(--rule);border-radius:5px;background:var(--surf);color:var(--fg);padding:.35rem .7rem;cursor:pointer;font-size:.8rem}\
.pager button:hover{border-color:var(--acc)}\
.foot{border-top:1px solid var(--rule);padding:1rem 0 2rem;margin-top:.25rem;color:var(--mut);font-size:.76rem;display:flex;justify-content:space-between;align-items:center;flex-wrap:wrap;gap:.5rem}\
.foot a{color:var(--mut)}.foot a:hover{color:var(--fg)}\
.reader{max-width:44rem;padding-top:1.25rem;padding-bottom:3rem}\
.rhead{display:flex;justify-content:space-between;align-items:center;gap:.75rem;padding-bottom:.75rem;border-bottom:1px solid var(--rule);margin-bottom:.75rem}\
.url{font-size:.78rem;color:var(--mut);word-break:break-all;margin:0 0 1rem}\
.prose{overflow-wrap:anywhere}\
.prose h1,.prose h2,.prose h3{margin:1.35rem 0 .45rem;font-weight:600;line-height:1.3}\
.prose h1{font-size:1.4rem}.prose h2{font-size:1.15rem}.prose h3{font-size:1.02rem}\
.prose p,.prose ul,.prose ol,.prose blockquote{margin:.65rem 0}\
.prose a{text-decoration:underline;text-decoration-color:var(--rule);text-underline-offset:3px}\
.prose a:hover{text-decoration-color:var(--fg)}\
.prose blockquote{border-left:2px solid var(--rule);padding-left:.85rem;color:var(--mut)}\
.prose pre{overflow-x:auto;padding:.75rem .9rem;background:var(--surf);border:1px solid var(--rule);border-radius:6px}\
.prose code{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:.88em}\
.prose table{border-collapse:collapse;width:100%;margin:.85rem 0;font-size:.86rem;display:block;overflow-x:auto}\
.prose th,.prose td{border:1px solid var(--rule);padding:.4rem .55rem;text-align:left}\
.kb-hint{display:none}\
@media(min-width:601px){.kb-hint{display:inline}}\
@media(max-width:600px){\
.top-row{flex-direction:column;align-items:stretch;gap:.55rem}\
.qbox{flex:0 0 auto;width:100%}\
.controls{width:100%}.controls .sel{flex:1}.controls select{width:100%}\
select{font-size:16px}\
.home form.search{flex-direction:column;align-items:stretch}\
.home form.search .sel,.home form.search select{width:100%}\
.foot{flex-direction:column;align-items:flex-start}\
}\
</style>";

fn render_page(
    query: &str,
    category: Category,
    time_range: TimeRange,
    fetch_top: usize,
    response: Option<&SearchResponse>,
    page: usize,
) -> String {
    let mut out = String::with_capacity(10240);

    out.push_str(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
        <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
        <meta name=\"referrer\" content=\"no-referrer\">\
        <meta name=\"robots\" content=\"noindex, nofollow\">\
        <link rel=\"search\" type=\"application/opensearchdescription+xml\" title=\"srch\" href=\"/opensearch.xml\"><title>",
    );
    if query.is_empty() {
        out.push_str("srch");
    } else {
        write_escaped(&mut out, query);
        out.push_str(" — srch");
    }
    out.push_str("</title>");
    out.push_str(STYLE_SHEET);
    out.push_str("<script src=\"/app.js\" defer></script></head><body>");

    // Centered Kagi/semicentric-style home view when no query has been submitted.
    let Some(resp) = response else {
        out.push_str(
            "<div class=\"home\">\
            <a class=\"brand\" href=\"/\">srch</a>\
            <p class=\"sub px\">fast · private · keyless</p>\
            <form class=\"search\" action=\"/search\" method=\"post\" autocomplete=\"off\">\
            <div class=\"qbox\">\
            <input type=\"search\" name=\"q\" placeholder=\"Search the web...\" autofocus>\
            <button class=\"px\" type=\"submit\">search</button>\
            </div>\
            <span class=\"sel\"><select name=\"category\" aria-label=\"Category\">",
        );
        for &cat in ALL_CATEGORIES {
            let sel = if cat == category { " selected" } else { "" };
            let _ = write!(out, "<option value=\"{cat}\"{sel}>{cat}</option>");
        }
        out.push_str(
            "</select></span></form>\
            <p class=\"meta px\">post search · proxied images · zero tracking · <a href=\"/health\">health</a></p>\
            </div></body></html>",
        );
        return out;
    };

    // Compact results header + Kagi-style POST category tabs.
    out.push_str(
        "<header class=\"top\"><div class=\"wrap\">\
        <div class=\"top-row\">\
        <a class=\"brand\" href=\"/\">srch</a>\
        <form class=\"search\" action=\"/search\" method=\"post\" autocomplete=\"off\">\
        <input type=\"hidden\" name=\"category\" value=\"",
    );
    let _ = write!(out, "{category}\">");
    out.push_str("<div class=\"qbox\"><input type=\"search\" name=\"q\" value=\"");
    write_escaped(&mut out, query);
    out.push_str(
        "\" placeholder=\"Search...\">\
        <button class=\"px\" type=\"submit\">go</button></div>\
        <div class=\"controls\"><span class=\"sel\"><select name=\"time\" aria-label=\"Time range\">",
    );
    for (t, label) in [
        (TimeRange::Any, "any time"),
        (TimeRange::Day, "past 24h"),
        (TimeRange::Week, "past week"),
        (TimeRange::Month, "past month"),
        (TimeRange::Year, "past year"),
    ] {
        let sel = if t == time_range { " selected" } else { "" };
        let _ = write!(out, "<option value=\"{t}\"{sel}>{label}</option>");
    }
    let _ = write!(
        out,
        "</select></span></div></form></div><nav class=\"tabs\">"
    );

    for &cat in ALL_CATEGORIES {
        let active = if cat == category { " class=\"px active\"" } else { " class=\"px\"" };
        out.push_str("<form action=\"/search\" method=\"post\"><input type=\"hidden\" name=\"q\" value=\"");
        write_escaped(&mut out, query);
        let _ = write!(
            out,
            "\"><input type=\"hidden\" name=\"category\" value=\"{cat}\">\
            <input type=\"hidden\" name=\"time\" value=\"{time_range}\">\
            <input type=\"hidden\" name=\"fetch\" value=\"{fetch_top}\">\
            <button type=\"submit\"{active}>{cat}</button></form>"
        );
    }
    out.push_str("</nav></div></header><main class=\"wrap\">");

    if let Some(ans) = &resp.instant_answer {
        out.push_str("<aside class=\"instant\"><span class=\"px\">");
        write_escaped(&mut out, &ans.kind);
        out.push_str(" · ");
        write_escaped(&mut out, &ans.title);
        out.push_str("</span><strong>");
        write_escaped(&mut out, &ans.value);
        out.push_str("</strong></aside>");
    }

    let cutoff_note = if resp.early_cutoff { " · cutoff" } else { "" };
    let _ = write!(
        out,
        "<div class=\"meta-bar\"><p class=\"meta px\">{} results · {}ms{cutoff_note}</p>",
        resp.hits.len(),
        resp.elapsed_ms
    );
    if !resp.engines.is_empty() {
        out.push_str("<details class=\"eng-toggle\"><summary class=\"px\">[engines]</summary><p class=\"meta px\">");
        for (i, eng) in resp.engines.iter().enumerate() {
            if i > 0 {
                out.push_str(" · ");
            }
            write_escaped(&mut out, &eng.engine);
            match &eng.status {
                EngineRunStatus::Ok => {
                    if eng.cached {
                        let _ = write!(out, " {} (cached)", eng.hit_count);
                    } else {
                        let _ = write!(out, " {} ({}ms)", eng.hit_count, eng.elapsed_ms);
                    }
                }
                EngineRunStatus::Timeout => out.push_str(" timeout"),
                EngineRunStatus::CircuitOpen => out.push_str(" open"),
                EngineRunStatus::RateLimited => out.push_str(" 429"),
                EngineRunStatus::Error { .. } => out.push_str(" err"),
            }
        }
        out.push_str("</p></details>");
    }
    out.push_str("</div>");

    if resp.hits.is_empty() {
        out.push_str("<p class=\"meta\">No results found.</p>");
    } else if category == Category::Images {
        out.push_str("<div class=\"images\">");
        for hit in &resp.hits {
            let thumb = hit.thumbnail_url.as_deref().unwrap_or(&hit.url);
            let encoded_thumb: String =
                url::form_urlencoded::byte_serialize(thumb.as_bytes()).collect();
            out.push_str("<a class=\"img-card\" href=\"");
            write_escaped(&mut out, &hit.url);
            out.push_str(
                "\" rel=\"noopener noreferrer nofollow\" referrerpolicy=\"no-referrer\">\
                <img src=\"/img?url=",
            );
            out.push_str(&encoded_thumb);
            out.push_str("\" alt=\"");
            write_escaped(&mut out, &hit.title);
            out.push_str("\" loading=\"lazy\"><span>");
            write_escaped(&mut out, &hit.title);
            out.push_str("</span></a>");
        }
        out.push_str("</div>");
    } else {
        out.push_str("<ul class=\"results\">");
        for hit in &resp.hits {
            let encoded_url: String =
                url::form_urlencoded::byte_serialize(hit.url.as_bytes()).collect();
            out.push_str("<li class=\"hit\"><div class=\"hit-host\"><span class=\"hit-url\">");
            write_escaped(&mut out, &hit.url);
            let _ = write!(
                out,
                "</span><span class=\"hit-badges\">\
                <a class=\"pill px\" href=\"/fetch?url={encoded_url}\">reader</a></span></div>\
                <h3><a href=\""
            );
            write_escaped(&mut out, &hit.url);
            out.push_str("\" rel=\"noopener noreferrer nofollow\" referrerpolicy=\"no-referrer\">");
            write_escaped(&mut out, &hit.title);
            out.push_str("</a></h3>");

            if !hit.snippet.is_empty() {
                out.push_str("<p>");
                write_escaped(&mut out, &hit.snippet);
                out.push_str("</p>");
            }

            if let Some(md) = &hit.markdown {
                let rendered = render_markdown_to_safe_html(md);
                let _ = write!(
                    out,
                    "<details><summary class=\"px\">extracted page ({} chars)</summary><article class=\"prose\">",
                    md.len()
                );
                out.push_str(&rendered);
                out.push_str("</article></details>");
            }

            out.push_str("</li>");
        }
        out.push_str("</ul>");
    }

    // POST-based pagination keeps queries out of URLs and browser history.
    out.push_str("<nav class=\"pager\">");
    if page > 1 {
        write_page_form(&mut out, query, category, time_range, page - 1, fetch_top, "← prev", "prev");
    }
    let _ = write!(out, "<span class=\"meta px\" style=\"margin:0\">page {page}</span>");
    write_page_form(&mut out, query, category, time_range, page + 1, fetch_top, "next →", "next");
    out.push_str("</nav></main><footer class=\"wrap\"><div class=\"foot px\">\
        <span>post search · proxied images · zero tracking<span class=\"kb-hint\"> · / search · j/k nav · r reader · 1-6 tabs</span></span>\
        <a href=\"/health\">engine health</a>\
        </div></footer></body></html>");
    out
}

#[allow(clippy::too_many_arguments)]
fn write_page_form(
    out: &mut String,
    query: &str,
    category: Category,
    time_range: TimeRange,
    target_page: usize,
    fetch_top: usize,
    label: &str,
    nav: &str,
) {
    out.push_str("<form action=\"/search\" method=\"post\"><input type=\"hidden\" name=\"q\" value=\"");
    write_escaped(out, query);
    let _ = write!(
        out,
        "\"><input type=\"hidden\" name=\"category\" value=\"{category}\">\
        <input type=\"hidden\" name=\"time\" value=\"{time_range}\">\
        <input type=\"hidden\" name=\"page\" value=\"{target_page}\">\
        <input type=\"hidden\" name=\"fetch\" value=\"{fetch_top}\">\
        <button class=\"px\" type=\"submit\" data-nav=\"{nav}\">{label}</button></form>"
    );
}

/// Zero-allocation HTML escaper writing directly into `out`.
#[inline]
fn write_escaped(out: &mut String, input: &str) {
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
}
