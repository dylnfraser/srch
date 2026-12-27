use dom_query::Document;
use reqwest::Client;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE};

use crate::engines::{BoxFuture, SearchEngine, collapse_ws, fetch_capped_text, parse_html_adaptive};
use crate::error::Result;
use crate::types::{Category, SearchHit, SearchQuery, TimeRange};

pub struct BraveEngine;

const CATEGORIES: &[Category] = &[
    Category::General,
    Category::Tech,
    Category::Reference,
    Category::News,
];

impl SearchEngine for BraveEngine {
    fn id(&self) -> &'static str {
        "brave"
    }

    fn weight(&self) -> f64 {
        1.25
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
            let offset = query.page.saturating_sub(1).to_string();
            let mut params: Vec<(&str, &str)> = vec![
                ("q", query.text.as_str()),
                ("source", "web"),
                ("offset", offset.as_str()),
            ];
            let tf = match query.time_range {
                TimeRange::Day => Some("pd"),
                TimeRange::Week => Some("pw"),
                TimeRange::Month => Some("pm"),
                TimeRange::Year => Some("py"),
                TimeRange::Any => None,
            };
            if let Some(v) = tf {
                params.push(("tf", v));
            }
            let req = client
                .get("https://search.brave.com/search")
                .query(&params)
                .header(ACCEPT, "text/html,application/xhtml+xml")
                .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9");

            let html = fetch_capped_text(self.id(), req, max_bytes).await?;
            let limit = query.limit.max(15);
            parse_html_adaptive(html, move |body| parse_brave_html(body, limit)).await
        })
    }
}

pub fn parse_brave_html(html: &str, max_hits: usize) -> Vec<SearchHit> {
    let slice = match html.find("id=\"results\"").or_else(|| html.find("data-type=\"web\"")) {
        Some(pos) => {
            let start = html[..pos].rfind('<').unwrap_or(pos);
            &html[start..]
        }
        None => html,
    };
    let doc = Document::from(slice);
    let mut hits = Vec::new();

    for node in doc.select(r#"div.snippet[data-type="web"]"#).iter() {
        if hits.len() >= max_hits {
            break;
        }
        let link = node.select("a.heading-serpresult, a[href^='http']").first();
        if link.length() == 0 {
            continue;
        }
        let Some(href) = link.attr("href") else {
            continue;
        };
        let href_str = href.trim();
        if !href_str.starts_with("http://") && !href_str.starts_with("https://") {
            continue;
        }

        let title_node = node.select(".title, .search-snippet-title").first();
        let title = if title_node.length() > 0 {
            collapse_ws(&title_node.text())
        } else {
            collapse_ws(&link.text())
        };
        if title.is_empty() {
            continue;
        }

        let snippet_node = node
            .select(".snippet-description, .generic-snippet .content, .snippet-content")
            .first();
        let snippet = collapse_ws(&snippet_node.text());

        hits.push(SearchHit {
            title,
            url: href_str.to_string(),
            snippet,
            engine: "brave".to_string(),
            rank: hits.len() + 1,
            published: None,
            thumbnail_url: None,
        });
    }

    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_brave_html_results() {
        let html = r#"
        <html><body>
          <div class="snippet" data-type="web">
            <a class="heading-serpresult" href="https://tokio.rs/">
              <div class="title">Tokio - An asynchronous Rust runtime</div>
            </a>
            <div class="snippet-description">A runtime for writing reliable async apps.</div>
          </div>
        </body></html>"#;

        let hits = parse_brave_html(html, 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Tokio - An asynchronous Rust runtime");
        assert_eq!(hits[0].url, "https://tokio.rs/");
        assert_eq!(hits[0].snippet, "A runtime for writing reliable async apps.");
    }
}
