use reqwest::Client;
use serde::Deserialize;

use crate::engines::{BoxFuture, SearchEngine, fetch_capped_api_text, strip_html_tags};
use crate::error::{Result, SearchError};
use crate::types::{Category, SearchHit, SearchQuery};

pub struct ArchWikiEngine;

const CATEGORIES: &[Category] = &[Category::Tech, Category::Reference];

#[derive(Deserialize)]
struct ArchWikiResponse {
    query: Option<ArchWikiQuery>,
}

#[derive(Deserialize)]
struct ArchWikiQuery {
    #[serde(default)]
    search: Vec<ArchWikiItem>,
}

#[derive(Deserialize)]
struct ArchWikiItem {
    title: String,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    timestamp: Option<String>,
}

impl SearchEngine for ArchWikiEngine {
    fn id(&self) -> &'static str {
        "archwiki"
    }

    fn weight(&self) -> f64 {
        0.95
    }

    fn is_primary(&self) -> bool {
        false
    }

    fn categories(&self) -> &'static [Category] {
        CATEGORIES
    }

    fn search<'a>(
        &'a self,
        client: &'a Client,
        query: &'a SearchQuery,
        max_bytes: usize,
    ) -> BoxFuture<'a, Result<Vec<SearchHit>>> {
        Box::pin(async move {
            let limit = query.limit.clamp(4, 10).to_string();
            let offset = (query.page.saturating_sub(1) * 10).to_string();
            let req = client
                .get("https://wiki.archlinux.org/api.php")
                .header(reqwest::header::ACCEPT, "application/json")
                .query(&[
                    ("action", "query"),
                    ("list", "search"),
                    ("srsearch", query.text.as_str()),
                    ("srlimit", limit.as_str()),
                    ("sroffset", offset.as_str()),
                    ("format", "json"),
                    ("utf8", "1"),
                ]);

            let body = fetch_capped_api_text(self.id(), req, max_bytes).await?;
            let parsed: ArchWikiResponse =
                serde_json::from_str(&body).map_err(|e| SearchError::Parse {
                    engine: self.id(),
                    message: e.to_string(),
                })?;

            let items = parsed.query.map(|q| q.search).unwrap_or_default();
            let hits = items
                .into_iter()
                .enumerate()
                .map(|(idx, item)| {
                    let slug = item.title.replace(' ', "_");
                    let url = url::Url::parse("https://wiki.archlinux.org/title/")
                        .and_then(|base| base.join(&slug))
                        .map(|u| u.to_string())
                        .unwrap_or_else(|_| format!("https://wiki.archlinux.org/title/{slug}"));
                    SearchHit {
                        title: format!("{} - ArchWiki", item.title),
                        url,
                        snippet: strip_html_tags(&item.snippet),
                        engine: self.id().to_string(),
                        rank: idx + 1,
                        published: item.timestamp,
                        thumbnail_url: None,
                    }
                })
                .collect();

            Ok(hits)
        })
    }
}
