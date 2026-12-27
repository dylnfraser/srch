use reqwest::Client;
use serde::Deserialize;

use crate::engines::{BoxFuture, SearchEngine, collapse_ws, fetch_capped_text};
use crate::error::{Result, SearchError};
use crate::types::{Category, SearchHit, SearchQuery};

pub struct MdnEngine;

const CATEGORIES: &[Category] = &[Category::Tech, Category::Code];

#[derive(Deserialize)]
struct MdnResponse {
    #[serde(default)]
    documents: Vec<MdnDoc>,
}

#[derive(Deserialize)]
struct MdnDoc {
    title: String,
    mdn_url: String,
    #[serde(default)]
    summary: String,
}

impl SearchEngine for MdnEngine {
    fn id(&self) -> &'static str {
        "mdn"
    }

    fn weight(&self) -> f64 {
        1.0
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
            let size = query.limit.clamp(5, 12).to_string();
            let req = client
                .get("https://developer.mozilla.org/api/v1/search")
                .query(&[
                    ("q", query.text.as_str()),
                    ("page", page.as_str()),
                    ("size", size.as_str()),
                ]);

            let body = fetch_capped_text(self.id(), req, max_bytes).await?;
            let parsed: MdnResponse =
                serde_json::from_str(&body).map_err(|e| SearchError::Parse {
                    engine: self.id(),
                    message: e.to_string(),
                })?;

            let hits = parsed
                .documents
                .into_iter()
                .enumerate()
                .map(|(idx, doc)| {
                    let url = if doc.mdn_url.starts_with("http") {
                        doc.mdn_url
                    } else {
                        format!("https://developer.mozilla.org{}", doc.mdn_url)
                    };
                    SearchHit {
                        title: format!("{} - MDN Web Docs", doc.title),
                        url,
                        snippet: collapse_ws(&doc.summary),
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
