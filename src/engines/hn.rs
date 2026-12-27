use reqwest::Client;
use serde::Deserialize;

use crate::engines::{BoxFuture, SearchEngine, fetch_capped_text};
use crate::error::{Result, SearchError};
use crate::types::{Category, SearchHit, SearchQuery};

pub struct HnEngine;

const CATEGORIES: &[Category] = &[Category::General, Category::Tech];

#[derive(Deserialize)]
struct HnResponse {
    #[serde(default)]
    hits: Vec<HnItem>,
}

#[derive(Deserialize)]
struct HnItem {
    #[serde(rename = "objectID")]
    object_id: String,
    title: Option<String>,
    url: Option<String>,
    points: Option<u64>,
    num_comments: Option<u64>,
    created_at: Option<String>,
}

impl SearchEngine for HnEngine {
    fn id(&self) -> &'static str {
        "hn"
    }

    fn weight(&self) -> f64 {
        0.70
    }

    fn is_primary(&self) -> bool {
        false
    }

    fn weight_for(&self, category: Category) -> f64 {
        match category {
            Category::Tech => 1.0,
            _ => 0.70,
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
            let page = query.page.saturating_sub(1).to_string();
            let per_page = if query.category == Category::Tech {
                query.limit.clamp(5, 15)
            } else {
                5
            }
            .to_string();
            let req = client.get("https://hn.algolia.com/api/v1/search").query(&[
                ("query", query.text.as_str()),
                ("tags", "story"),
                ("page", page.as_str()),
                ("hitsPerPage", per_page.as_str()),
            ]);

            let body = fetch_capped_text(self.id(), req, max_bytes).await?;
            let parsed: HnResponse =
                serde_json::from_str(&body).map_err(|e| SearchError::Parse {
                    engine: self.id(),
                    message: e.to_string(),
                })?;

            let mut hits = Vec::with_capacity(parsed.hits.len());
            for item in parsed.hits {
                let Some(title) = item.title.filter(|t| !t.trim().is_empty()) else {
                    continue;
                };
                let url = item
                    .url
                    .filter(|u| !u.trim().is_empty())
                    .unwrap_or_else(|| {
                        format!("https://news.ycombinator.com/item?id={}", item.object_id)
                    });
                let pts = item.points.unwrap_or(0);
                let comments = item.num_comments.unwrap_or(0);
                let snippet = format!(
                    "Hacker News ({pts} points, {comments} comments) - https://news.ycombinator.com/item?id={}",
                    item.object_id
                );

                hits.push(SearchHit {
                    title,
                    url,
                    snippet,
                    engine: self.id().to_string(),
                    rank: hits.len() + 1,
                    published: item.created_at,
                });
            }

            Ok(hits)
        })
    }
}
