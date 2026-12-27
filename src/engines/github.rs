use reqwest::Client;
use reqwest::header::ACCEPT;
use serde::Deserialize;

use crate::engines::{BoxFuture, SearchEngine, fetch_capped_text};
use crate::error::{Result, SearchError};
use crate::types::{Category, SearchHit, SearchQuery};

pub struct GitHubEngine;

const CATEGORIES: &[Category] = &[Category::Tech, Category::Code];

#[derive(Deserialize)]
struct GhResponse {
    #[serde(default)]
    items: Vec<GhRepo>,
}

#[derive(Deserialize)]
struct GhRepo {
    full_name: String,
    html_url: String,
    description: Option<String>,
    stargazers_count: Option<u64>,
    language: Option<String>,
    updated_at: Option<String>,
}

impl SearchEngine for GitHubEngine {
    fn id(&self) -> &'static str {
        "github"
    }

    fn weight(&self) -> f64 {
        1.05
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
            let per_page = query.limit.clamp(5, 15).to_string();
            let req = client
                .get("https://api.github.com/search/repositories")
                .query(&[
                    ("q", query.text.as_str()),
                    ("page", page.as_str()),
                    ("per_page", per_page.as_str()),
                ])
                .header(ACCEPT, "application/vnd.github+json");

            let body = fetch_capped_text(self.id(), req, max_bytes).await?;
            let parsed: GhResponse =
                serde_json::from_str(&body).map_err(|e| SearchError::Parse {
                    engine: self.id(),
                    message: e.to_string(),
                })?;

            let hits = parsed
                .items
                .into_iter()
                .enumerate()
                .map(|(idx, repo)| {
                    let stars = repo.stargazers_count.unwrap_or(0);
                    let lang = repo.language.as_deref().unwrap_or("Unknown");
                    let desc = repo.description.unwrap_or_default();
                    let snippet = if desc.is_empty() {
                        format!("[{lang} | {stars} stars]")
                    } else {
                        format!("{desc} [{lang} | {stars} stars]")
                    };
                    SearchHit {
                        title: repo.full_name,
                        url: repo.html_url,
                        snippet,
                        engine: self.id().to_string(),
                        rank: idx + 1,
                        published: repo.updated_at,
                        thumbnail_url: None,
                    }
                })
                .collect();

            Ok(hits)
        })
    }
}
