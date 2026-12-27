use reqwest::Client;
use serde::Deserialize;

use crate::engines::{BoxFuture, SearchEngine, fetch_capped_api_text};
use crate::error::{Result, SearchError};
use crate::types::{Category, SearchHit, SearchQuery};

pub struct OpenAlexEngine;

const CATEGORIES: &[Category] = &[Category::Reference];

#[derive(Deserialize)]
struct OpenAlexResponse {
    #[serde(default)]
    results: Vec<OpenAlexWork>,
}

#[derive(Deserialize)]
struct OpenAlexWork {
    id: String,
    #[serde(default)]
    doi: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    publication_year: Option<u32>,
    #[serde(default)]
    cited_by_count: Option<u64>,
    #[serde(default)]
    primary_location: Option<PrimaryLocation>,
}

#[derive(Deserialize)]
struct PrimaryLocation {
    landing_page_url: Option<String>,
}

impl SearchEngine for OpenAlexEngine {
    fn id(&self) -> &'static str {
        "openalex"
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
            let per_page = query.limit.clamp(5, 12).to_string();
            let req = client
                .get("https://api.openalex.org/works")
                .query(&[
                    ("search", query.text.as_str()),
                    ("page", page.as_str()),
                    ("per-page", per_page.as_str()),
                ]);

            let body = fetch_capped_api_text(self.id(), req, max_bytes).await?;
            let parsed: OpenAlexResponse =
                serde_json::from_str(&body).map_err(|e| SearchError::Parse {
                    engine: self.id(),
                    message: e.to_string(),
                })?;

            let mut hits = Vec::with_capacity(parsed.results.len());
            for work in parsed.results {
                let Some(title) = work.title.filter(|t| !t.trim().is_empty()) else {
                    continue;
                };
                let url = work
                    .primary_location
                    .and_then(|l| l.landing_page_url)
                    .or(work.doi)
                    .unwrap_or(work.id);

                let year = work
                    .publication_year
                    .map(|y| y.to_string())
                    .unwrap_or_else(|| "n.d.".to_string());
                let cites = work.cited_by_count.unwrap_or(0);
                let snippet = format!("OpenAlex paper ({year}, {cites} citations)");

                hits.push(SearchHit {
                    title,
                    url,
                    snippet,
                    engine: self.id().to_string(),
                    rank: hits.len() + 1,
                    published: work.publication_year.map(|y| y.to_string()),
                    thumbnail_url: None,
                });
            }

            Ok(hits)
        })
    }
}
