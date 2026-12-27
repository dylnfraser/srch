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
            "default-src 'none'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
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
            let mut body = String::with_capacity(rendered_html.len() + 512);
            body.push_str(
                "<!doctype html><html><head><meta charset=\"utf-8\">\
                <meta name=\"referrer\" content=\"no-referrer\">\
                <meta name=\"robots\" content=\"noindex, nofollow\"><title>",
            );
            write_escaped(&mut body, url.as_str());
            body.push_str("</title></head><body><nav><p><a href=\"/\">srch</a> | <a href=\"");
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
        <meta name=\"referrer\" content=\"no-referrer\">\
        <meta name=\"robots\" content=\"noindex, nofollow\"><title>",
    );
    if query.is_empty() {
        out.push_str("srch");
    } else {
        write_escaped(&mut out, query);
        out.push_str(" - srch");
    }
    out.push_str(
        "</title></head><body>\
        <h1><a href=\"/\">srch</a></h1>\
        <form action=\"/search\" method=\"post\" autocomplete=\"off\">\
        <input type=\"search\" name=\"q\" value=\"",
    );
    write_escaped(&mut out, query);
    let _ = write!(
        out,
        "\" placeholder=\"Search...\" size=\"50\" autofocus> \
        <select name=\"category\">\
        <option value=\"general\"{sel_gen}>general</option>\
        <option value=\"news\"{sel_news}>news</option>\
        <option value=\"tech\"{sel_tech}>tech</option>\
        <option value=\"reference\"{sel_ref}>reference</option>\
        </select> \
        <select name=\"time\">\
        <option value=\"any\"{t_any}>any time</option>\
        <option value=\"day\"{t_day}>past 24h</option>\
        <option value=\"week\"{t_week}>past week</option>\
        <option value=\"month\"{t_month}>past month</option>\
        <option value=\"year\"{t_year}>past year</option>\
        </select> \
        <label>Fetch top <input type=\"number\" name=\"fetch\" min=\"0\" max=\"5\" value=\"{fetch_top}\" size=\"2\"> md</label> \
        <button type=\"submit\">Search</button>\
        </form>",
        sel_gen = if category == Category::General { " selected" } else { "" },
        sel_news = if category == Category::News { " selected" } else { "" },
        sel_tech = if category == Category::Tech { " selected" } else { "" },
        sel_ref = if category == Category::Reference { " selected" } else { "" },
        t_any = if time_range == TimeRange::Any { " selected" } else { "" },
        t_day = if time_range == TimeRange::Day { " selected" } else { "" },
        t_week = if time_range == TimeRange::Week { " selected" } else { "" },
        t_month = if time_range == TimeRange::Month { " selected" } else { "" },
        t_year = if time_range == TimeRange::Year { " selected" } else { "" },
    );

    if let Some(resp) = response {
        let cutoff_note = if resp.early_cutoff {
            " (early cutoff)"
        } else {
            ""
        };
        let _ = write!(
            out,
            "<p><strong>{}</strong> results in <strong>{} ms</strong>{cutoff_note}</p>",
            resp.hits.len(),
            resp.elapsed_ms
        );

        if !resp.engines.is_empty() {
            out.push_str("<p><small>Engines: ");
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
            out.push_str("</small></p>");
        }

        if resp.hits.is_empty() {
            out.push_str("<p>No results found.</p>");
        } else {
            out.push_str("<ol>");
            for hit in &resp.hits {
                out.push_str("<li><h3><a href=\"");
                write_escaped(&mut out, &hit.url);
                out.push_str("\" rel=\"noopener noreferrer nofollow\" referrerpolicy=\"no-referrer\">");
                write_escaped(&mut out, &hit.title);
                out.push_str("</a></h3><div><small>");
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
                    "] (score {:.4}) | <a href=\"/fetch?url={encoded_url}\">markdown</a></small></div>",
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
        out.push_str("<nav>");
        if page > 1 {
            write_page_form(&mut out, query, category, time_range, page - 1, fetch_top, "Previous");
        }
        let _ = write!(out, " <span>Page {page}</span> ");
        write_page_form(&mut out, query, category, time_range, page + 1, fetch_top, "Next");
        out.push_str("</nav>");
    }

    out.push_str(
        "<hr><p><small>Privacy: POST search, no cookies, no referrers, tracking params stripped | \
        <a href=\"/health\">Engine Health (JSON)</a></small></p></body></html>",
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
