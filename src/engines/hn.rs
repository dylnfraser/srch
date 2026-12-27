use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::Client;
use serde::Deserialize;

use crate::engines::{BoxFuture, SearchEngine, fetch_capped_text};
use crate::error::{Result, SearchError};
use crate::types::{Category, SearchHit, SearchQuery, TimeRange};

pub struct HnEngine;

const CATEGORIES: &[Category] = &[Category::General, Category::Tech, Category::News];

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
            Category::Tech | Category::News => 1.0,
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
            let per_page = if matches!(query.category, Category::Tech | Category::News) {
                query.limit.clamp(5, 15)
            } else {
                5
            }
            .to_string();

            let use_by_date =
                query.category == Category::News || query.time_range != TimeRange::Any;
            let endpoint = if use_by_date {
                "https://hn.algolia.com/api/v1/search_by_date"
            } else {
                "https://hn.algolia.com/api/v1/search"
            };

            let numeric_filter = hn_time_filter(query.time_range);
            let mut params: Vec<(&str, &str)> = vec![
                ("query", query.text.as_str()),
                ("tags", "story"),
                ("page", page.as_str()),
                ("hitsPerPage", per_page.as_str()),
            ];
            if let Some(ref nf) = numeric_filter {
                params.push(("numericFilters", nf.as_str()));
            }

            let req = client.get(endpoint).query(&params);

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
                    thumbnail_url: None,
                });
            }

            Ok(hits)
        })
    }
}

fn hn_time_filter(range: TimeRange) -> Option<String> {
    let secs: u64 = match range {
        TimeRange::Any => return None,
        TimeRange::Day => 86_400,
        TimeRange::Week => 7 * 86_400,
        TimeRange::Month => 30 * 86_400,
        TimeRange::Year => 365 * 86_400,
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(format!("created_at_i>{}", now.saturating_sub(secs)))
}
