use dom_query::Document;
use reqwest::Client;
use serde::Deserialize;

use crate::engines::{
    BoxFuture, SearchEngine, collapse_ws, fetch_capped_text, parse_html_adaptive,
};
use crate::error::{Result, SearchError};
use crate::types::{Category, SearchHit, SearchQuery};

const CODE_CATS: &[Category] = &[Category::Code];

pub struct DocsRsEngine;

impl SearchEngine for DocsRsEngine {
    fn id(&self) -> &'static str {
        "docs_rs"
    }

    fn weight(&self) -> f64 {
        1.15
    }

    fn is_primary(&self) -> bool {
        false
    }

    fn categories(&self) -> &'static [Category] {
        CODE_CATS
    }

    fn search<'a>(
        &'a self,
        client: &'a Client,
        query: &'a SearchQuery,
        max_bytes: usize,
    ) -> BoxFuture<'a, Result<Vec<SearchHit>>> {
        Box::pin(async move {
            let req = client
                .get("https://docs.rs/releases/search")
                .query(&[("query", query.text.as_str())]);
            let html = fetch_capped_text(self.id(), req, max_bytes).await?;
            let max_hits = query.limit.clamp(5, 15);
            parse_html_adaptive(html, move |body| parse_docs_rs(body, max_hits)).await
        })
    }
}

fn parse_docs_rs(html: &str, max_hits: usize) -> Vec<SearchHit> {
    let doc = Document::from(html);
    let mut hits = Vec::new();
    for item in doc.select("a.release").iter() {
        if hits.len() >= max_hits {
            break;
        }
        let Some(href) = item.attr("href") else {
            continue;
        };
        let name = collapse_ws(&item.select(".name").first().text());
        if name.is_empty() {
            continue;
        }
        let desc = collapse_ws(&item.select(".description").first().text());
        let url = if href.starts_with("http") {
            href.to_string()
        } else {
            format!("https://docs.rs{href}")
        };
        hits.push(SearchHit {
            title: format!("{name} - docs.rs"),
            url,
            snippet: desc,
            engine: "docs_rs".to_string(),
            rank: hits.len() + 1,
            published: None,
            thumbnail_url: None,
        });
    }
    hits
}

pub struct PkgGoEngine;

impl SearchEngine for PkgGoEngine {
    fn id(&self) -> &'static str {
        "pkg_go"
    }

    fn weight(&self) -> f64 {
        1.05
    }

    fn is_primary(&self) -> bool {
        false
    }

    fn categories(&self) -> &'static [Category] {
        CODE_CATS
    }

    fn search<'a>(
        &'a self,
        client: &'a Client,
        query: &'a SearchQuery,
        max_bytes: usize,
    ) -> BoxFuture<'a, Result<Vec<SearchHit>>> {
        Box::pin(async move {
            let req = client
                .get("https://pkg.go.dev/search")
                .query(&[("q", query.text.as_str())]);
            let html = fetch_capped_text(self.id(), req, max_bytes).await?;
            let max_hits = query.limit.clamp(5, 15);
            parse_html_adaptive(html, move |body| parse_pkg_go(body, max_hits)).await
        })
    }
}

fn parse_pkg_go(html: &str, max_hits: usize) -> Vec<SearchHit> {
    let slice = match html.find("SearchSnippet") {
        Some(pos) => &html[html[..pos].rfind('<').unwrap_or(pos)..],
        None => html,
    };
    let doc = Document::from(slice);
    let mut hits = Vec::new();
    for item in doc.select("div.SearchSnippet").iter() {
        if hits.len() >= max_hits {
            break;
        }
        let link = item.select("h2 a[href]").first();
        if link.length() == 0 {
            continue;
        }
        let Some(href) = link.attr("href") else {
            continue;
        };
        let title = collapse_ws(&link.text());
        if title.is_empty() {
            continue;
        }
        let snippet = collapse_ws(&item.select("p.SearchSnippet-synopsis").first().text());
        let url = if href.starts_with("http") {
            href.to_string()
        } else {
            format!("https://pkg.go.dev{href}")
        };
        hits.push(SearchHit {
            title: format!("{title} - pkg.go.dev"),
            url,
            snippet,
            engine: "pkg_go".to_string(),
            rank: hits.len() + 1,
            published: None,
            thumbnail_url: None,
        });
    }
    hits
}

pub struct RubyGemsEngine;

#[derive(Deserialize)]
struct GemItem {
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    info: Option<String>,
    #[serde(default)]
    project_uri: Option<String>,
    #[serde(default)]
    downloads: Option<u64>,
}

impl SearchEngine for RubyGemsEngine {
    fn id(&self) -> &'static str {
        "rubygems"
    }

    fn weight(&self) -> f64 {
        0.9
    }

    fn is_primary(&self) -> bool {
        false
    }

    fn categories(&self) -> &'static [Category] {
        CODE_CATS
    }

    fn search<'a>(
        &'a self,
        client: &'a Client,
        query: &'a SearchQuery,
        max_bytes: usize,
    ) -> BoxFuture<'a, Result<Vec<SearchHit>>> {
        Box::pin(async move {
            let page = query.page.max(1).to_string();
            let req = client
                .get("https://rubygems.org/api/v1/search.json")
                .query(&[("query", query.text.as_str()), ("page", page.as_str())]);
            let body = fetch_capped_text(self.id(), req, max_bytes).await?;
            let items: Vec<GemItem> =
                serde_json::from_str(&body).map_err(|e| SearchError::Parse {
                    engine: self.id(),
                    message: e.to_string(),
                })?;

            let max_hits = query.limit.clamp(5, 12);
            let hits = items
                .into_iter()
                .take(max_hits)
                .enumerate()
                .map(|(idx, gem)| {
                    let url = gem
                        .project_uri
                        .unwrap_or_else(|| format!("https://rubygems.org/gems/{}", gem.name));
                    let info = gem.info.as_deref().map(collapse_ws).unwrap_or_default();
                    let dl = gem.downloads.unwrap_or(0);
                    let snippet = if info.is_empty() {
                        format!("Ruby gem v{} ({dl} downloads)", gem.version)
                    } else {
                        format!("{info} [v{}, {dl} downloads]", gem.version)
                    };
                    SearchHit {
                        title: format!("{} - RubyGems", gem.name),
                        url,
                        snippet,
                        engine: self.id().to_string(),
                        rank: idx + 1,
                        published: None,
                        thumbnail_url: None,
                    }
                })
                .collect();
            Ok(hits)
        })
    }
}
