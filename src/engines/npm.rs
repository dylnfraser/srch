use reqwest::Client;
use serde::Deserialize;

use crate::engines::{BoxFuture, SearchEngine, collapse_ws, fetch_capped_text};
use crate::error::{Result, SearchError};
use crate::types::{Category, SearchHit, SearchQuery};

pub struct NpmEngine;

const CATEGORIES: &[Category] = &[Category::Tech, Category::Code];

#[derive(Deserialize)]
struct NpmResponse {
    #[serde(default)]
    objects: Vec<NpmObject>,
}

#[derive(Deserialize)]
struct NpmObject {
    package: NpmPackage,
}

#[derive(Deserialize)]
struct NpmPackage {
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    links: Option<NpmLinks>,
}

#[derive(Deserialize)]
struct NpmLinks {
    npm: Option<String>,
}

impl SearchEngine for NpmEngine {
    fn id(&self) -> &'static str {
        "npm"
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
            let from = (query.page.saturating_sub(1) * 10).to_string();
            let size = query.limit.clamp(5, 12).to_string();
            let req = client
                .get("https://registry.npmjs.org/-/v1/search")
                .query(&[
                    ("text", query.text.as_str()),
                    ("size", size.as_str()),
                    ("from", from.as_str()),
                ]);

            let body = fetch_capped_text(self.id(), req, max_bytes).await?;
            let parsed: NpmResponse =
                serde_json::from_str(&body).map_err(|e| SearchError::Parse {
                    engine: self.id(),
                    message: e.to_string(),
                })?;

            let hits = parsed
                .objects
                .into_iter()
                .enumerate()
                .map(|(idx, obj)| {
                    let pkg = obj.package;
                    let url = pkg
                        .links
                        .and_then(|l| l.npm)
                        .unwrap_or_else(|| format!("https://www.npmjs.com/package/{}", pkg.name));
                    let desc = pkg
                        .description
                        .as_deref()
                        .map(collapse_ws)
                        .unwrap_or_default();
                    let snippet = if desc.is_empty() {
                        format!("npm package v{}", pkg.version)
                    } else {
                        format!("{desc} [v{}]", pkg.version)
                    };
                    SearchHit {
                        title: format!("{} - npm", pkg.name),
                        url,
                        snippet,
                        engine: self.id().to_string(),
                        rank: idx + 1,
                        published: pkg.date,
                        thumbnail_url: None,
                    }
                })
                .collect();

            Ok(hits)
        })
    }
}
