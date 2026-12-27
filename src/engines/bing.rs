use dom_query::Document;
use reqwest::Client;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE};

use crate::engines::{BoxFuture, SearchEngine, collapse_ws, fetch_capped_text, parse_html_adaptive};
use crate::error::Result;
use crate::types::{Category, SearchHit, SearchQuery, TimeRange};

pub struct BingEngine;

const CATEGORIES: &[Category] = &[
    Category::General,
    Category::Tech,
    Category::Reference,
    Category::News,
];

impl SearchEngine for BingEngine {
    fn id(&self) -> &'static str {
        "bing"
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
            let first = (query.page.saturating_sub(1) * 10 + 1).to_string();
            let mut params: Vec<(&str, &str)> = vec![
                ("q", query.text.as_str()),
                ("first", first.as_str()),
                ("count", "15"),
            ];
            let freshness = match query.time_range {
                TimeRange::Day => Some("ex1:\"ez1\""),
                TimeRange::Week => Some("ex1:\"ez2\""),
                TimeRange::Month => Some("ex1:\"ez3\""),
                TimeRange::Any | TimeRange::Year => None,
            };
            if let Some(f) = freshness {
                params.push(("filters", f));
            }
            let req = client
                .get("https://www.bing.com/search")
                .query(&params)
                .header(ACCEPT, "text/html,application/xhtml+xml")
                .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9");

            let html = fetch_capped_text(self.id(), req, max_bytes).await?;
            let limit = query.limit.max(15);
            parse_html_adaptive(html, move |body| parse_bing_html(body, limit)).await
        })
    }
}

pub fn parse_bing_html(html: &str, max_hits: usize) -> Vec<SearchHit> {
    // Fast-path slice: skip <head>, CSS, scripts, and header by starting at `#b_results`.
    let slice = match html.find("id=\"b_results\"").or_else(|| html.find("id='b_results'")) {
        Some(pos) => {
            let start = html[..pos].rfind('<').unwrap_or(pos);
            let rest = &html[start..];
            // Stop before footer/sidebar if present.
            if let Some(end) = rest.find("<footer") {
                &rest[..end]
            } else {
                rest
            }
        }
        None => html,
    };

    let doc = Document::from(slice);
    let mut hits = Vec::new();

    for item in doc.select("li.b_algo").iter() {
        if hits.len() >= max_hits {
            break;
        }
        let link = item.select("h2 a[href]").first();
        if link.length() == 0 {
            continue;
        }
        let Some(href) = link.attr("href") else {
            continue;
        };
        let title = collapse_ws(&link.text());
        if title.is_empty() {
            continue;
        }
        let snippet_node = item
            .select(".b_caption p, .b_algoSlug, p.b_lineclamp2, p.b_lineclamp3, p.b_lineclamp4")
            .first();
        let snippet = collapse_ws(&snippet_node.text());

        hits.push(SearchHit {
            title,
            url: href.to_string(),
            snippet,
            engine: "bing".to_string(),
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
    fn parses_bing_algo_results() {
        let html = r#"
        <html><body>
          <ol id="b_results">
            <li class="b_algo">
              <h2><a href="https://www.rust-lang.org/">Rust Programming Language</a></h2>
              <div class="b_caption"><p>A language empowering everyone to build reliable software.</p></div>
            </li>
          </ol>
        </body></html>"#;

        let hits = parse_bing_html(html, 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Rust Programming Language");
        assert_eq!(hits[0].url, "https://www.rust-lang.org/");
        assert!(hits[0].snippet.contains("reliable software"));
    }
}
