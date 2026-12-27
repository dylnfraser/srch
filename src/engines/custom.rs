use dom_query::Document;
use reqwest::Client;

use crate::config::{CustomEngineConfig, CustomEngineFormat};
use crate::engines::{
    BoxFuture, SearchEngine, collapse_ws, decode_basic_entities, fetch_capped_text,
};
use crate::error::{Result, SearchError};
use crate::types::{Category, SearchHit, SearchQuery};

/// User-defined RSS, Atom, or JSON search engine loaded from `[[engine]]` in `config.toml`.
pub struct CustomEngine {
    id: &'static str,
    url_template: String,
    format: CustomEngineFormat,
    categories: &'static [Category],
    weight: f64,
}

impl CustomEngine {
    pub fn from_config(cfg: CustomEngineConfig) -> Self {
        let id: &'static str = Box::leak(cfg.id.into_boxed_str());
        let categories: &'static [Category] = Box::leak(vec![cfg.category].into_boxed_slice());
        Self {
            id,
            url_template: cfg.url_template,
            format: cfg.format,
            categories,
            weight: cfg.weight,
        }
    }
}

impl SearchEngine for CustomEngine {
    fn id(&self) -> &'static str {
        self.id
    }

    fn weight(&self) -> f64 {
        self.weight
    }

    fn is_primary(&self) -> bool {
        false
    }

    fn categories(&self) -> &'static [Category] {
        self.categories
    }

    fn search<'a>(
        &'a self,
        client: &'a Client,
        query: &'a SearchQuery,
        max_bytes: usize,
    ) -> BoxFuture<'a, Result<Vec<SearchHit>>> {
        Box::pin(async move {
            let encoded_q: String =
                url::form_urlencoded::byte_serialize(query.text.as_bytes()).collect();
            let url = self.url_template.replace("{query}", &encoded_q);
            let req = client.get(&url);
            let body = fetch_capped_text(self.id, req, max_bytes).await?;
            let max_hits = query.limit.clamp(5, 20);

            match self.format {
                CustomEngineFormat::Rss => Ok(parse_rss(self.id, &body, max_hits)),
                CustomEngineFormat::Atom => Ok(parse_atom(self.id, &body, max_hits)),
                CustomEngineFormat::Json => parse_generic_json(self.id, &body, max_hits),
            }
        })
    }
}

fn parse_rss(engine_id: &str, xml: &str, max_hits: usize) -> Vec<SearchHit> {
    let mut hits = Vec::new();
    let mut rest = xml;
    while hits.len() < max_hits {
        let Some(start) = rest.find("<item") else {
            break;
        };
        let Some(gt) = rest[start..].find('>') else {
            break;
        };
        let after = &rest[start + gt + 1..];
        let Some(end) = after.find("</item>") else {
            break;
        };
        let block = &after[..end];
        rest = &after[end + 7..];

        let title = extract_tag(block, "title");
        let url = extract_tag(block, "link");
        if title.is_empty() || url.is_empty() {
            continue;
        }
        let desc = extract_tag(block, "description");
        let snippet = if desc.contains('<') {
            collapse_ws(&Document::from(desc.as_str()).text())
        } else {
            desc
        };
        let pub_date = extract_tag(block, "pubDate");
        hits.push(SearchHit {
            title,
            url,
            snippet,
            engine: engine_id.to_string(),
            rank: hits.len() + 1,
            published: if pub_date.is_empty() { None } else { Some(pub_date) },
            thumbnail_url: None,
        });
    }
    hits
}

fn parse_atom(engine_id: &str, xml: &str, max_hits: usize) -> Vec<SearchHit> {
    let doc = Document::from(xml);
    let mut hits = Vec::new();
    for entry in doc.select("entry").iter() {
        if hits.len() >= max_hits {
            break;
        }
        let title = collapse_ws(&entry.select("title").first().text());
        let url = entry
            .select("link[href]")
            .first()
            .attr("href")
            .map(|s| s.to_string())
            .unwrap_or_else(|| collapse_ws(&entry.select("id").first().text()));
        if title.is_empty() || url.is_empty() {
            continue;
        }
        let snippet = collapse_ws(&entry.select("summary, content").first().text());
        let published = {
            let p = collapse_ws(&entry.select("published, updated").first().text());
            if p.is_empty() { None } else { Some(p) }
        };
        hits.push(SearchHit {
            title,
            url,
            snippet,
            engine: engine_id.to_string(),
            rank: hits.len() + 1,
            published,
            thumbnail_url: None,
        });
    }
    hits
}

fn parse_generic_json(engine_id: &'static str, body: &str, max_hits: usize) -> Result<Vec<SearchHit>> {
    let val: serde_json::Value = serde_json::from_str(body).map_err(|e| SearchError::Parse {
        engine: engine_id,
        message: e.to_string(),
    })?;

    let items = if let Some(arr) = val.as_array() {
        arr.as_slice()
    } else if let Some(arr) = val
        .get("results")
        .or_else(|| val.get("items"))
        .or_else(|| val.get("hits"))
        .or_else(|| val.get("data"))
        .and_then(|v| v.as_array())
    {
        arr.as_slice()
    } else {
        return Ok(Vec::new());
    };

    let mut hits = Vec::new();
    for item in items.iter().take(max_hits) {
        let title = item
            .get("title")
            .or_else(|| item.get("name"))
            .and_then(|v| v.as_str())
            .map(collapse_ws)
            .unwrap_or_default();
        let url = item
            .get("url")
            .or_else(|| item.get("link"))
            .or_else(|| item.get("html_url"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if title.is_empty() || url.is_empty() {
            continue;
        }
        let snippet = item
            .get("snippet")
            .or_else(|| item.get("description"))
            .or_else(|| item.get("summary"))
            .and_then(|v| v.as_str())
            .map(collapse_ws)
            .unwrap_or_default();
        let published = item
            .get("published")
            .or_else(|| item.get("date"))
            .or_else(|| item.get("created_at"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        hits.push(SearchHit {
            title,
            url,
            snippet,
            engine: engine_id.to_string(),
            rank: hits.len() + 1,
            published,
            thumbnail_url: None,
        });
    }
    Ok(hits)
}

fn extract_tag(block: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let Some(s) = block.find(&open) else {
        return String::new();
    };
    let after = &block[s + open.len()..];
    let Some(e) = after.find(&close) else {
        return String::new();
    };
    let raw = after[..e].trim();
    let stripped = raw
        .strip_prefix("<![CDATA[")
        .and_then(|v| v.strip_suffix("]]>"))
        .unwrap_or(raw);
    decode_basic_entities(&collapse_ws(stripped))
}
