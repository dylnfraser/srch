use dom_query::Document;
use reqwest::Client;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE};

use crate::engines::{BoxFuture, SearchEngine, collapse_ws, fetch_capped_text, parse_html_adaptive};
use crate::error::Result;
use crate::types::{Category, SearchHit, SearchQuery, TimeRange};

pub struct DdgEngine;

const CATEGORIES: &[Category] = &[
    Category::General,
    Category::Tech,
    Category::Reference,
    Category::News,
];

impl SearchEngine for DdgEngine {
    fn id(&self) -> &'static str {
        "ddg"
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
            let mut params: Vec<(&str, &str)> = vec![("q", query.text.as_str())];
            let df = match query.time_range {
                TimeRange::Day => Some("d"),
                TimeRange::Week => Some("w"),
                TimeRange::Month => Some("m"),
                TimeRange::Year => Some("y"),
                TimeRange::Any => None,
            };
            if let Some(v) = df {
                params.push(("df", v));
            }
            let req = client
                .get("https://html.duckduckgo.com/html/")
                .query(&params)
                .header(ACCEPT, "text/html,application/xhtml+xml")
                .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9");

            let html = fetch_capped_text(self.id(), req, max_bytes).await?;
            let limit = query.limit.max(15);
            parse_html_adaptive(html, move |body| parse_ddg_html(body, limit)).await
        })
    }
}

pub fn parse_ddg_html(html: &str, max_hits: usize) -> Vec<SearchHit> {
    // Fast-path slice: jump directly to the results container when present.
    let slice = match html.find("id=\"links\"").or_else(|| html.find("class=\"results")) {
        Some(pos) => {
            let start = html[..pos].rfind('<').unwrap_or(pos);
            &html[start..]
        }
        None => html,
    };
    let doc = Document::from(slice);
    let mut hits = Vec::new();

    for result in doc.select(".result").iter() {
        if hits.len() >= max_hits {
            break;
        }
        let link = result.select("a.result__a").first();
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
        let snippet = collapse_ws(&result.select(".result__snippet").first().text());

        hits.push(SearchHit {
            title,
            url: href.to_string(),
            snippet,
            engine: "ddg".to_string(),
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
    fn parses_ddg_html_results() {
        let html = r#"
        <html><body>
          <div class="result">
            <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2F">Rust Programming Language</a>
            <a class="result__snippet">Fast and reliable systems programming language.</a>
          </div>
        </body></html>"#;

        let hits = parse_ddg_html(html, 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Rust Programming Language");
        assert!(hits[0].url.contains("rust-lang.org"));
        assert_eq!(hits[0].snippet, "Fast and reliable systems programming language.");
    }
}
