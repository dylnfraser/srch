use foldhash::HashMap;
use reqwest::Client;
use serde::Deserialize;

use crate::engines::{BoxFuture, SearchEngine, collapse_ws, fetch_capped_api_text};
use crate::error::{Result, SearchError};
use crate::types::{Category, SearchHit, SearchQuery};

const CATEGORIES: &[Category] = &[Category::Images];

pub struct OpenverseImagesEngine;

#[derive(Deserialize)]
struct OpenverseResponse {
    #[serde(default)]
    results: Vec<OpenverseItem>,
}

#[derive(Deserialize)]
struct OpenverseItem {
    #[serde(default)]
    title: Option<String>,
    url: String,
    #[serde(default)]
    foreign_landing_url: Option<String>,
    #[serde(default)]
    thumbnail: Option<String>,
    #[serde(default)]
    creator: Option<String>,
    #[serde(default)]
    license: Option<String>,
}

impl SearchEngine for OpenverseImagesEngine {
    fn id(&self) -> &'static str {
        "openverse"
    }

    fn weight(&self) -> f64 {
        1.2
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
            let page_size = query.limit.clamp(8, 20).to_string();
            let req = client
                .get("https://api.openverse.org/v1/images/")
                .query(&[
                    ("q", query.text.as_str()),
                    ("page", page.as_str()),
                    ("page_size", page_size.as_str()),
                ]);

            let body = fetch_capped_api_text(self.id(), req, max_bytes).await?;
            let parsed: OpenverseResponse =
                serde_json::from_str(&body).map_err(|e| SearchError::Parse {
                    engine: self.id(),
                    message: e.to_string(),
                })?;

            let hits = parsed
                .results
                .into_iter()
                .enumerate()
                .map(|(idx, item)| {
                    let title = item
                        .title
                        .as_deref()
                        .map(collapse_ws)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "Image".to_string());
                    let page_url = item.foreign_landing_url.unwrap_or_else(|| item.url.clone());
                    let thumb = item.thumbnail.unwrap_or(item.url);
                    let creator = item.creator.as_deref().unwrap_or("Unknown");
                    let license = item.license.as_deref().unwrap_or("CC");
                    SearchHit {
                        title,
                        url: page_url,
                        snippet: format!("By {creator} ({license})"),
                        engine: self.id().to_string(),
                        rank: idx + 1,
                        published: None,
                        thumbnail_url: Some(thumb),
                    }
                })
                .collect();

            Ok(hits)
        })
    }
}

pub struct WikimediaImagesEngine;

#[derive(Deserialize)]
struct CommonsResponse {
    query: Option<CommonsQuery>,
}

#[derive(Deserialize)]
struct CommonsQuery {
    #[serde(default)]
    pages: HashMap<String, CommonsPage>,
}

#[derive(Deserialize)]
struct CommonsPage {
    #[serde(default)]
    title: String,
    #[serde(default)]
    index: usize,
    #[serde(default)]
    imageinfo: Vec<CommonsImageInfo>,
}

#[derive(Deserialize)]
struct CommonsImageInfo {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    thumburl: Option<String>,
    #[serde(default)]
    descriptionurl: Option<String>,
    #[serde(default)]
    mime: Option<String>,
}

impl SearchEngine for WikimediaImagesEngine {
    fn id(&self) -> &'static str {
        "wikimedia_images"
    }

    fn weight(&self) -> f64 {
        1.1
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
            let limit = query.limit.clamp(8, 20).to_string();
            let offset = (query.page.saturating_sub(1) * 15).to_string();
            let req = client
                .get("https://commons.wikimedia.org/w/api.php")
                .query(&[
                    ("action", "query"),
                    ("generator", "search"),
                    ("gsrnamespace", "6"),
                    ("gsrsearch", query.text.as_str()),
                    ("gsrlimit", limit.as_str()),
                    ("gsroffset", offset.as_str()),
                    ("prop", "imageinfo"),
                    ("iiprop", "url|mime"),
                    ("iiurlwidth", "400"),
                    ("format", "json"),
                ]);

            let body = fetch_capped_api_text(self.id(), req, max_bytes).await?;
            let parsed: CommonsResponse =
                serde_json::from_str(&body).map_err(|e| SearchError::Parse {
                    engine: self.id(),
                    message: e.to_string(),
                })?;

            let mut pages: Vec<CommonsPage> = parsed
                .query
                .map(|q| q.pages.into_values().collect())
                .unwrap_or_default();
            pages.sort_by_key(|p| p.index);

            let mut hits = Vec::with_capacity(pages.len());
            for page in pages {
                let Some(info) = page.imageinfo.into_iter().next() else {
                    continue;
                };
                if let Some(mime) = &info.mime
                    && !mime.starts_with("image/")
                {
                    continue;
                }
                let Some(thumb) = info.thumburl.or(info.url.clone()) else {
                    continue;
                };
                let page_url = info
                    .descriptionurl
                    .or(info.url)
                    .unwrap_or_else(|| thumb.clone());
                let title = page
                    .title
                    .strip_prefix("File:")
                    .unwrap_or(&page.title)
                    .to_string();

                hits.push(SearchHit {
                    title,
                    url: page_url,
                    snippet: "Wikimedia Commons".to_string(),
                    engine: self.id().to_string(),
                    rank: hits.len() + 1,
                    published: None,
                    thumbnail_url: Some(thumb),
                });
            }

            Ok(hits)
        })
    }
}
