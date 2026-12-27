use dom_query::Document;
use reqwest::Client;

use crate::engines::{
    BoxFuture, SearchEngine, collapse_ws, decode_basic_entities, fetch_capped_text,
};
use crate::error::Result;
use crate::types::{Category, SearchHit, SearchQuery, TimeRange};

pub struct BingNewsEngine;

const CATEGORIES: &[Category] = &[Category::General, Category::News];

impl SearchEngine for BingNewsEngine {
    fn id(&self) -> &'static str {
        "bing_news"
    }

    fn weight(&self) -> f64 {
        0.90
    }

    fn is_primary(&self) -> bool {
        false
    }

    fn weight_for(&self, category: Category) -> f64 {
        match category {
            Category::News => 1.30,
            _ => 0.90,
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
            let mut params: Vec<(&str, &str)> = vec![
                ("q", query.text.as_str()),
                ("format", "rss"),
                ("mkt", "en-US"),
            ];
            let interval = match query.time_range {
                TimeRange::Day => Some("interval=\"4\""),
                TimeRange::Week => Some("interval=\"7\""),
                TimeRange::Month => Some("interval=\"9\""),
                TimeRange::Any | TimeRange::Year => None,
            };
            if let Some(qft) = interval {
                params.push(("qft", qft));
            }

            let req = client
                .get("https://www.bing.com/news/search")
                .query(&params);

            let xml = fetch_capped_text(self.id(), req, max_bytes).await?;
            let max_hits = if query.category == Category::News {
                query.limit.clamp(5, 15)
            } else {
                4
            };
            Ok(parse_bing_news_rss(&xml, max_hits))
        })
    }
}

pub fn parse_bing_news_rss(xml: &str, max_hits: usize) -> Vec<SearchHit> {
    // Parse `<item>` blocks cleanly via XML slicing (fast & preserves `<link>` text which HTML parsers void).
    let mut hits = Vec::new();
    let mut rest = xml;

    while hits.len() < max_hits {
        let Some(start) = rest.find("<item>") else {
            break;
        };
        let after_start = &rest[start + 6..];
        let Some(end) = after_start.find("</item>") else {
            break;
        };
        let block = &after_start[..end];
        rest = &after_start[end + 7..];

        let title = extract_xml_tag(block, "title");
        let url = extract_xml_tag(block, "link");
        if title.is_empty() || url.is_empty() {
            continue;
        }
        let desc_raw = extract_xml_tag(block, "description");
        let snippet = if desc_raw.contains('<') {
            collapse_ws(&Document::from(desc_raw.as_str()).text())
        } else {
            desc_raw
        };
        let pub_date = extract_xml_tag(block, "pubDate");

        hits.push(SearchHit {
            title,
            url,
            snippet,
            engine: "bing_news".to_string(),
            rank: hits.len() + 1,
            published: if pub_date.is_empty() {
                None
            } else {
                Some(pub_date)
            },
            thumbnail_url: None,
        });
    }

    hits
}

fn extract_xml_tag(block: &str, tag: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bing_news_rss_items() {
        let xml = r#"<rss><channel><item>
            <title>New Blood Language Released</title>
            <link>http://www.bing.com/news/apiclick.aspx?url=https%3A%2F%2Fexample.com%2Fblood&amp;c=1</link>
            <description>Fast systems language unveiled.</description>
            <pubDate>Sat, 26 Dec 2026 12:00:00 GMT</pubDate>
        </item></channel></rss>"#;

        let hits = parse_bing_news_rss(xml, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "New Blood Language Released");
        assert!(hits[0].url.contains("example.com"));
        assert_eq!(hits[0].published.as_deref(), Some("Sat, 26 Dec 2026 12:00:00 GMT"));
    }
}
