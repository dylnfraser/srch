use reqwest::Client;
use serde::Deserialize;

use crate::engines::{BoxFuture, SearchEngine, fetch_capped_text, strip_html_tags};
use crate::error::{Result, SearchError};
use crate::types::{Category, SearchHit, SearchQuery};

pub struct WikipediaEngine;

const CATEGORIES: &[Category] = &[Category::General, Category::Reference];

#[derive(Deserialize)]
struct WikiResponse {
    query: Option<WikiQuery>,
}

#[derive(Deserialize)]
struct WikiQuery {
    #[serde(default)]
    search: Vec<WikiItem>,
}

#[derive(Deserialize)]
struct WikiItem {
    title: String,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    timestamp: Option<String>,
}

impl SearchEngine for WikipediaEngine {
    fn id(&self) -> &'static str {
        "wikipedia"
    }

    fn weight(&self) -> f64 {
        0.75
    }

    fn is_primary(&self) -> bool {
        false
    }

    fn weight_for(&self, category: Category) -> f64 {
        match category {
            Category::Reference => 1.15,
            _ => 0.75,
        }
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
            let max_wiki = if query.category == Category::Reference {
                query.limit.clamp(5, 15)
            } else {
                3
            };
            let limit = max_wiki.to_string();
            let offset = (query.page.saturating_sub(1) * 10).to_string();
            let req = client.get("https://en.wikipedia.org/w/api.php").query(&[
                ("action", "query"),
                ("list", "search"),
                ("srsearch", query.text.as_str()),
                ("srlimit", limit.as_str()),
                ("sroffset", offset.as_str()),
                ("format", "json"),
                ("utf8", "1"),
            ]);

            let body = fetch_capped_text(self.id(), req, max_bytes).await?;
            let parsed: WikiResponse =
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
                    let url = url::Url::parse("https://en.wikipedia.org/wiki/")
                        .and_then(|base| base.join(&slug))
                        .map(|u| u.to_string())
                        .unwrap_or_else(|_| format!("https://en.wikipedia.org/wiki/{slug}"));
                    SearchHit {
                        title: format!("{} - Wikipedia", item.title),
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
