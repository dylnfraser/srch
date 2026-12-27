use reqwest::Client;
use serde::Deserialize;

use crate::engines::{BoxFuture, SearchEngine, decode_basic_entities, fetch_capped_text};
use crate::error::{Result, SearchError};
use crate::types::{Category, SearchHit, SearchQuery};

pub struct StackOverflowEngine;

const CATEGORIES: &[Category] = &[Category::Tech, Category::Code];

#[derive(Deserialize)]
struct SeResponse {
    #[serde(default)]
    items: Vec<SeQuestion>,
}

#[derive(Deserialize)]
struct SeQuestion {
    title: String,
    link: String,
    score: Option<i64>,
    answer_count: Option<u64>,
    #[serde(default)]
    tags: Vec<String>,
}

impl SearchEngine for StackOverflowEngine {
    fn id(&self) -> &'static str {
        "stackoverflow"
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
            let pagesize = query.limit.clamp(5, 15).to_string();
            let req = client
                .get("https://api.stackexchange.com/2.3/search/advanced")
                .query(&[
                    ("order", "desc"),
                    ("sort", "relevance"),
                    ("q", query.text.as_str()),
                    ("site", "stackoverflow"),
                    ("page", page.as_str()),
                    ("pagesize", pagesize.as_str()),
                ]);

            let body = fetch_capped_text(self.id(), req, max_bytes).await?;
            let parsed: SeResponse =
                serde_json::from_str(&body).map_err(|e| SearchError::Parse {
                    engine: self.id(),
                    message: e.to_string(),
                })?;

            let hits = parsed
                .items
                .into_iter()
                .enumerate()
                .map(|(idx, q)| {
                    let score = q.score.unwrap_or(0);
                    let answers = q.answer_count.unwrap_or(0);
                    let tags = if q.tags.is_empty() {
                        String::new()
                    } else {
                        format!(" [{}]", q.tags.join(", "))
                    };
                    SearchHit {
                        title: decode_basic_entities(&q.title),
                        url: q.link,
                        snippet: format!("Stack Overflow: score {score}, {answers} answers{tags}"),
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
