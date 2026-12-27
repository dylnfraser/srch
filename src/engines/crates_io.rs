use reqwest::Client;
use serde::Deserialize;

use crate::engines::{BoxFuture, SearchEngine, collapse_ws, fetch_capped_text};
use crate::error::{Result, SearchError};
use crate::types::{Category, SearchHit, SearchQuery};

pub struct CratesIoEngine;

const CATEGORIES: &[Category] = &[Category::Tech, Category::Code];

#[derive(Deserialize)]
struct CratesResponse {
    #[serde(default)]
    crates: Vec<CrateItem>,
}

#[derive(Deserialize)]
struct CrateItem {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    max_stable_version: Option<String>,
    #[serde(default)]
    downloads: Option<u64>,
    #[serde(default)]
    updated_at: Option<String>,
}

impl SearchEngine for CratesIoEngine {
    fn id(&self) -> &'static str {
        "crates"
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
            let page = query.page.max(1).to_string();
            let per_page = query.limit.clamp(5, 12).to_string();
            let req = client
                .get("https://crates.io/api/v1/crates")
                .query(&[
                    ("q", query.text.as_str()),
                    ("page", page.as_str()),
                    ("per_page", per_page.as_str()),
                ]);

            let body = fetch_capped_text(self.id(), req, max_bytes).await?;
            let parsed: CratesResponse =
                serde_json::from_str(&body).map_err(|e| SearchError::Parse {
                    engine: self.id(),
                    message: e.to_string(),
                })?;

            let hits = parsed
                .crates
                .into_iter()
                .enumerate()
                .map(|(idx, c)| {
                    let ver = c.max_stable_version.as_deref().unwrap_or("latest");
                    let dl = c.downloads.unwrap_or(0);
                    let desc = c
                        .description
                        .as_deref()
                        .map(collapse_ws)
                        .unwrap_or_default();
                    let snippet = if desc.is_empty() {
                        format!("Rust crate v{ver} ({dl} downloads)")
                    } else {
                        format!("{desc} [v{ver}, {dl} downloads]")
                    };
                    SearchHit {
                        title: format!("{} - crates.io", c.name),
                        url: format!("https://crates.io/crates/{}", c.name),
                        snippet,
                        engine: self.id().to_string(),
                        rank: idx + 1,
                        published: c.updated_at,
                        thumbnail_url: None,
                    }
                })
                .collect();

            Ok(hits)
        })
    }
}
