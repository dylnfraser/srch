use std::fmt::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Form, Query, Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_TYPE, HeaderName, HeaderValue, REFERRER_POLICY, RETRY_AFTER,
};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::get;
use foldhash::{HashMap, HashMapExt};
use serde::Deserialize;
use url::Url;

use crate::enrich::fetch_single_markdown;
use crate::md_html::render_markdown_to_safe_html;
use crate::orchestrator::Metasearch;
use crate::privacy::verify_public_url_dns;
use crate::types::{Category, EngineRunStatus, SearchQuery, SearchResponse, TimeRange};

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
        let burst = (max_per_min / 3.0).clamp(10.0, 40.0);
        Some(Self {
            max_per_min,
            burst,
            buckets: Mutex::new(HashMap::with_capacity(64)),
        })
    }

    pub fn allow(&self, ip: IpAddr) -> bool {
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
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub metasearch: Arc<Metasearch>,
    pub enrich_timeout: Duration,
    pub rate_limiter: Option<Arc<IpRateLimiter>>,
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
    let limiter_state = state.clone();
    Router::new()
        .route("/", get(index_handler))
        .route(
            "/search",
            get(search_get_handler).post(search_post_handler),
        )
        .route("/fetch", get(fetch_markdown_handler))
        .route("/img", get(image_proxy_handler))
        .route("/api/search", get(search_json_handler))
        .route("/health", get(health_handler))
        .route("/robots.txt", get(robots_handler))
        .layer(DefaultBodyLimit::max(4096))
        .layer(middleware::from_fn_with_state(
            limiter_state,
            rate_limit_middleware,
        ))
        .layer(middleware::from_fn(privacy_headers))
        .with_state(state)
}

async fn rate_limit_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if let Some(limiter) = &state.rate_limiter
        && let Some(ConnectInfo(addr)) = req.extensions().get::<ConnectInfo<SocketAddr>>()
        && !limiter.allow(addr.ip())
    {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(RETRY_AFTER, HeaderValue::from_static("2"))],
            "Rate limit exceeded. Please retry shortly.",
        )
            .into_response();
    }
    next.run(req).await
}

/// Apply strict SearXNG-style privacy & security headers to every response.
async fn privacy_headers(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();

    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-store, private"),
    );
    headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; img-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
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
    State(state): State<AppState>,
    Query(params): Query<SearchParams>,
) -> Html<String> {
    execute_html_search(state, params).await
}

async fn search_post_handler(
    State(state): State<AppState>,
    Form(params): Form<SearchParams>,
) -> Html<String> {
    execute_html_search(state, params).await
}

async fn execute_html_search(state: AppState, params: SearchParams) -> Html<String> {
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
    let response = state.metasearch.search(&query).await;
    Html(render_page(
        &params.q,
        params.category,
        params.time,
        fetch_top,
        Some(&response),
        page,
    ))
}

async fn search_json_handler(
    State(state): State<AppState>,
    Query(params): Query<SearchParams>,
) -> impl IntoResponse {
    let query = build_query(&params);
    let cached = state.metasearch.search_cached(&query).await;
    (
        [(CONTENT_TYPE, HeaderValue::from_static("application/json"))],
        cached.json_bytes(),
    )
}

async fn fetch_markdown_handler(
    State(state): State<AppState>,
    Query(params): Query<FetchParams>,
) -> impl IntoResponse {
    let Ok(url) = Url::parse(&params.url) else {
        return (
            StatusCode::BAD_REQUEST,
            Html(
                "<!doctype html><html><body><p>Invalid URL.</p><p><a href=\"/\">Back</a></p></body></html>"
                    .to_string(),
            ),
        );
    };

    if !verify_public_url_dns(&url).await {
        return (
            StatusCode::BAD_REQUEST,
            Html(
                "<!doctype html><html><body><p>Blocked: only public HTTP(S) URLs are allowed.</p><p><a href=\"/\">Back</a></p></body></html>"
                    .to_string(),
            ),
        );
    }

    match fetch_single_markdown(state.metasearch.fetcher(), &url, state.enrich_timeout).await {
        Some(md) => {
            let rendered_html = render_markdown_to_safe_html(&md);
            let mut body = String::with_capacity(rendered_html.len() + MINIMAL_CSS.len() + 512);
            body.push_str(
                "<!doctype html><html><head><meta charset=\"utf-8\">\
                <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
                <meta name=\"referrer\" content=\"no-referrer\">\
                <meta name=\"robots\" content=\"noindex, nofollow\"><title>",
            );
            write_escaped(&mut body, url.as_str());
            body.push_str("</title>");
            body.push_str(MINIMAL_CSS);
            body.push_str("</head><body><nav><p><a href=\"/\">srch</a> | <a href=\"");
            write_escaped(&mut body, url.as_str());
            body.push_str(
                "\" rel=\"noopener noreferrer nofollow\" referrerpolicy=\"no-referrer\">Original page</a></p></nav><hr><article>",
            );
            body.push_str(&rendered_html);
            body.push_str("</article></body></html>");
            (StatusCode::OK, Html(body))
        }
        None => {
            let mut body = String::with_capacity(256);
            body.push_str(
                "<!doctype html><html><head><meta charset=\"utf-8\"><title>Fetch failed</title></head><body>\
                <p><a href=\"/\">srch</a></p><p>Could not extract Markdown from <a href=\"",
            );
            write_escaped(&mut body, url.as_str());
            body.push_str("\" rel=\"noopener noreferrer nofollow\" referrerpolicy=\"no-referrer\">");
            write_escaped(&mut body, url.as_str());
            body.push_str("</a>.</p></body></html>");
            (StatusCode::BAD_GATEWAY, Html(body))
        }
    }
}

/// SSRF-safe image proxy so browsers never leak IP/referrer to external image hosts.
async fn image_proxy_handler(
    State(state): State<AppState>,
    Query(params): Query<FetchParams>,
) -> Response {
    const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;

    let Ok(url) = Url::parse(&params.url) else {
        return (StatusCode::BAD_REQUEST, "Invalid image URL").into_response();
    };
    if !verify_public_url_dns(&url).await {
        return (StatusCode::BAD_REQUEST, "Blocked URL").into_response();
    }

    let req = state
        .metasearch
        .search_client()
        .get(url)
        .header(
            reqwest::header::USER_AGENT,
            crate::privacy::next_user_agent(),
        )
        .header(reqwest::header::ACCEPT, "image/avif,image/webp,image/*,*/*;q=0.5");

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
        return (StatusCode::UNSUPPORTED_MEDIA_TYPE, "Not a supported raster image").into_response();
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
    (
        StatusCode::OK,
        [
            (CONTENT_TYPE, ct_header),
            (CACHE_CONTROL, HeaderValue::from_static("private, max-age=300")),
        ],
        buf,
    )
        .into_response()
}

async fn health_handler(State(state): State<AppState>) -> impl IntoResponse {
    Json(state.metasearch.health_snapshot())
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

const MINIMAL_CSS: &str = "<style>\
:root{color-scheme:light dark;--bg:#fff;--fg:#111;--mut:#555;--brd:#ddd;--card:#f6f6f7;--lnk:#0969da}\
@media(prefers-color-scheme:dark){:root{--bg:#0f1115;--fg:#e6e8ec;--mut:#9aa1ad;--brd:#262b36;--card:#171a21;--lnk:#6cb6ff}}\
*{box-sizing:border-box}body{margin:0 auto;max-width:52rem;padding:1rem 1.25rem;font:15px/1.55 system-ui,-apple-system,sans-serif;background:var(--bg);color:var(--fg)}\
a{color:var(--lnk);text-decoration:none}a:hover{text-decoration:underline}\
h1{margin:0 0 .75rem;font-size:1.35rem}h1 a{color:var(--fg)}\
form.search{display:flex;flex-wrap:wrap;gap:.45rem;align-items:center;margin-bottom:1rem}\
input,select,button{font:inherit;padding:.4rem .55rem;border:1px solid var(--brd);border-radius:4px;background:var(--card);color:var(--fg)}\
input[type=search]{flex:1 1 18rem;min-width:12rem}button{cursor:pointer}\
.meta{color:var(--mut);font-size:.85rem;margin:.25rem 0 .75rem}\
.instant{background:var(--card);border:1px solid var(--brd);border-radius:6px;padding:.75rem 1rem;margin:0 0 1rem}\
.instant strong{font-size:1.15rem;display:block;margin-top:.2rem}\
ol.results{padding-left:1.35rem;margin:0}ol.results li{margin-bottom:1rem}\
ol.results h3{margin:0 0 .15rem;font-size:1.05rem;font-weight:600}\
ol.results p{margin:.3rem 0 0;color:var(--fg)}\
.url{color:var(--mut);font-size:.82rem;word-break:break-all}\
.images{display:grid;grid-template-columns:repeat(auto-fill,minmax(170px,1fr));gap:.75rem;margin:1rem 0}\
.img-card{border:1px solid var(--brd);border-radius:6px;padding:.45rem;background:var(--card);display:flex;flex-direction:column;gap:.35rem}\
.img-card img{width:100%;height:140px;object-fit:cover;border-radius:4px;background:var(--bg)}\
.img-card span{font-size:.8rem;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}\
pre{overflow-x:auto;padding:.75rem;background:var(--card);border:1px solid var(--brd);border-radius:4px}\
code{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:.9em}\
table{border-collapse:collapse;width:100%;margin:.75rem 0}th,td{border:1px solid var(--brd);padding:.35rem .5rem;text-align:left}\
nav.pager{display:flex;gap:.5rem;align-items:center;margin:1.25rem 0}nav.pager form{display:inline}\
hr{border:0;border-top:1px solid var(--brd);margin:1.25rem 0}\
</style>";

fn render_page(
    query: &str,
    category: Category,
    time_range: TimeRange,
    fetch_top: usize,
    response: Option<&SearchResponse>,
    page: usize,
) -> String {
    let mut out = String::with_capacity(8192);

    out.push_str(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
        <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
        <meta name=\"referrer\" content=\"no-referrer\">\
        <meta name=\"robots\" content=\"noindex, nofollow\"><title>",
    );
    if query.is_empty() {
        out.push_str("srch");
    } else {
        write_escaped(&mut out, query);
        out.push_str(" - srch");
    }
    out.push_str("</title>");
    out.push_str(MINIMAL_CSS);
    out.push_str(
        "</head><body>\
        <h1><a href=\"/\">srch</a></h1>\
        <form class=\"search\" action=\"/search\" method=\"post\" autocomplete=\"off\">\
        <input type=\"search\" name=\"q\" value=\"",
    );
    write_escaped(&mut out, query);
    let _ = write!(
        out,
        "\" placeholder=\"Search...\" autofocus>\
        <select name=\"category\">\
        <option value=\"general\"{sel_gen}>general</option>\
        <option value=\"news\"{sel_news}>news</option>\
        <option value=\"images\"{sel_img}>images</option>\
        <option value=\"tech\"{sel_tech}>tech</option>\
        <option value=\"reference\"{sel_ref}>reference</option>\
        </select>\
        <select name=\"time\">\
        <option value=\"any\"{t_any}>any time</option>\
        <option value=\"day\"{t_day}>past 24h</option>\
        <option value=\"week\"{t_week}>past week</option>\
        <option value=\"month\"{t_month}>past month</option>\
        <option value=\"year\"{t_year}>past year</option>\
        </select>\
        <label class=\"meta\">Fetch <input type=\"number\" name=\"fetch\" min=\"0\" max=\"5\" value=\"{fetch_top}\" size=\"2\"> md</label>\
        <button type=\"submit\">Search</button>\
        </form>",
        sel_gen = if category == Category::General { " selected" } else { "" },
        sel_news = if category == Category::News { " selected" } else { "" },
        sel_img = if category == Category::Images { " selected" } else { "" },
        sel_tech = if category == Category::Tech { " selected" } else { "" },
        sel_ref = if category == Category::Reference { " selected" } else { "" },
        t_any = if time_range == TimeRange::Any { " selected" } else { "" },
        t_day = if time_range == TimeRange::Day { " selected" } else { "" },
        t_week = if time_range == TimeRange::Week { " selected" } else { "" },
        t_month = if time_range == TimeRange::Month { " selected" } else { "" },
        t_year = if time_range == TimeRange::Year { " selected" } else { "" },
    );

    if let Some(resp) = response {
        if let Some(ans) = &resp.instant_answer {
            out.push_str("<aside class=\"instant\"><small>");
            write_escaped(&mut out, &ans.kind);
            out.push_str(" — ");
            write_escaped(&mut out, &ans.title);
            out.push_str("</small><strong>");
            write_escaped(&mut out, &ans.value);
            out.push_str("</strong></aside>");
        }

        let cutoff_note = if resp.early_cutoff {
            " (early cutoff)"
        } else {
            ""
        };
        let _ = write!(
            out,
            "<p class=\"meta\"><strong>{}</strong> results in <strong>{} ms</strong>{cutoff_note}</p>",
            resp.hits.len(),
            resp.elapsed_ms
        );

        if !resp.engines.is_empty() {
            out.push_str("<p class=\"meta\">Engines: ");
            for (i, eng) in resp.engines.iter().enumerate() {
                if i > 0 {
                    out.push_str(" | ");
                }
                write_escaped(&mut out, &eng.engine);
                out.push_str(" (");
                match &eng.status {
                    EngineRunStatus::Ok => {
                        if eng.cached {
                            let _ = write!(out, "{} hits, {}ms, cached", eng.hit_count, eng.elapsed_ms);
                        } else {
                            let _ = write!(out, "{} hits, {}ms", eng.hit_count, eng.elapsed_ms);
                        }
                    }
                    EngineRunStatus::Timeout => {
                        let _ = write!(out, "timeout, {}ms", eng.elapsed_ms);
                    }
                    EngineRunStatus::CircuitOpen => out.push_str("circuit open"),
                    EngineRunStatus::RateLimited => {
                        let _ = write!(out, "rate limited, {}ms", eng.elapsed_ms);
                    }
                    EngineRunStatus::Error { .. } => {
                        let _ = write!(out, "error, {}ms", eng.elapsed_ms);
                    }
                }
                out.push(')');
            }
            out.push_str("</p>");
        }

        if resp.hits.is_empty() {
            out.push_str("<p>No results found.</p>");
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
            out.push_str("<ol class=\"results\">");
            for hit in &resp.hits {
                out.push_str("<li><h3><a href=\"");
                write_escaped(&mut out, &hit.url);
                out.push_str("\" rel=\"noopener noreferrer nofollow\" referrerpolicy=\"no-referrer\">");
                write_escaped(&mut out, &hit.title);
                out.push_str("</a></h3><div class=\"url\">");
                write_escaped(&mut out, &hit.url);
                out.push_str(" — [");
                for (i, eng) in hit.engines.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_escaped(&mut out, eng);
                }
                let encoded_url: String =
                    url::form_urlencoded::byte_serialize(hit.url.as_bytes()).collect();
                let _ = write!(
                    out,
                    "] (score {:.4}) | <a href=\"/fetch?url={encoded_url}\">reader</a></div>",
                    hit.score
                );

                if !hit.snippet.is_empty() {
                    out.push_str("<p>");
                    write_escaped(&mut out, &hit.snippet);
                    out.push_str("</p>");
                }

                if let Some(md) = &hit.markdown {
                    let rendered = render_markdown_to_safe_html(md);
                    let _ = write!(
                        out,
                        "<details><summary>Extracted Page ({} chars)</summary><article>",
                        md.len()
                    );
                    out.push_str(&rendered);
                    out.push_str("</article></details>");
                }

                out.push_str("</li>");
            }
            out.push_str("</ol>");
        }

        // POST-based pagination keeps queries out of URLs and browser history.
        out.push_str("<nav class=\"pager\">");
        if page > 1 {
            write_page_form(&mut out, query, category, time_range, page - 1, fetch_top, "Previous");
        }
        let _ = write!(out, "<span>Page {page}</span>");
        write_page_form(&mut out, query, category, time_range, page + 1, fetch_top, "Next");
        out.push_str("</nav>");
    }

    out.push_str(
        "<hr><p class=\"meta\">Privacy: POST search, proxied images, no cookies, no referrers, tracking params stripped | \
        <a href=\"/health\">Engine Health (JSON)</a></p></body></html>",
    );
    out
}

fn write_page_form(
    out: &mut String,
    query: &str,
    category: Category,
    time_range: TimeRange,
    target_page: usize,
    fetch_top: usize,
    label: &str,
) {
    out.push_str("<form action=\"/search\" method=\"post\"><input type=\"hidden\" name=\"q\" value=\"");
    write_escaped(out, query);
    let _ = write!(
        out,
        "\"><input type=\"hidden\" name=\"category\" value=\"{category}\">\
        <input type=\"hidden\" name=\"time\" value=\"{time_range}\">\
        <input type=\"hidden\" name=\"page\" value=\"{target_page}\">\
        <input type=\"hidden\" name=\"fetch\" value=\"{fetch_top}\">\
        <button type=\"submit\">{label}</button></form>"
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
