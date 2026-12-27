use reqwest::Client;
use serde::Deserialize;

use crate::engines::{BoxFuture, SearchEngine, collapse_ws, fetch_capped_text};
use crate::error::{Result, SearchError};
use crate::types::{Category, SearchHit, SearchQuery};

pub struct CrossrefEngine;

const CATEGORIES: &[Category] = &[Category::Reference];

#[derive(Deserialize)]
struct CrossrefResponse {
    message: Option<CrossrefMessage>,
}

#[derive(Deserialize)]
struct CrossrefMessage {
    #[serde(default)]
    items: Vec<CrossrefWork>,
}

#[derive(Deserialize)]
struct CrossrefWork {
    #[serde(rename = "URL")]
    url: Option<String>,
    #[serde(rename = "DOI")]
    doi: Option<String>,
    #[serde(default)]
    title: Vec<String>,
    #[serde(default)]
    publisher: Option<String>,
    #[serde(rename = "is-referenced-by-count", default)]
    citations: Option<u64>,
}

impl SearchEngine for CrossrefEngine {
    fn id(&self) -> &'static str {
        "crossref"
    }

    fn weight(&self) -> f64 {
        0.9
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
            let offset = (query.page.saturating_sub(1) * 10).to_string();
            let rows = query.limit.clamp(5, 10).to_string();
            let req = client
                .get("https://api.crossref.org/works")
                .query(&[
                    ("query", query.text.as_str()),
                    ("rows", rows.as_str()),
                    ("offset", offset.as_str()),
                ]);

            let body = fetch_capped_text(self.id(), req, max_bytes).await?;
            let parsed: CrossrefResponse =
                serde_json::from_str(&body).map_err(|e| SearchError::Parse {
                    engine: self.id(),
                    message: e.to_string(),
                })?;

            let items = parsed.message.map(|m| m.items).unwrap_or_default();
            let mut hits = Vec::with_capacity(items.len());
            for work in items {
                let Some(raw_title) = work.title.into_iter().next() else {
                    continue;
                };
                let title = collapse_ws(&raw_title);
                if title.is_empty() {
                    continue;
                }
                let url = work
                    .url
                    .or_else(|| work.doi.map(|d| format!("https://doi.org/{d}")));
                let Some(url) = url else {
                    continue;
                };

                let publisher = work.publisher.as_deref().unwrap_or("Crossref");
                let cites = work.citations.unwrap_or(0);
                let snippet = format!("{publisher} ({cites} citations)");

                hits.push(SearchHit {
                    title,
                    url,
                    snippet,
                    engine: self.id().to_string(),
                    rank: hits.len() + 1,
                    published: None,
                    thumbnail_url: None,
                });
            }

            Ok(hits)
        })
    }
}
