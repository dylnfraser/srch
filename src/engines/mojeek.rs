use dom_query::Document;
use reqwest::Client;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE};

use crate::engines::{BoxFuture, SearchEngine, collapse_ws, fetch_capped_text, parse_html_adaptive};
use crate::error::Result;
use crate::types::{Category, SearchHit, SearchQuery};

pub struct MojeekEngine;

const CATEGORIES: &[Category] = &[Category::General];

impl SearchEngine for MojeekEngine {
    fn id(&self) -> &'static str {
        "mojeek"
    }

    fn weight(&self) -> f64 {
        1.0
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
            let start = (query.page.saturating_sub(1) * 10 + 1).to_string();
            let req = client
                .get("https://www.mojeek.com/search")
                .query(&[("q", query.text.as_str()), ("s", start.as_str())])
                .header(ACCEPT, "text/html,application/xhtml+xml")
                .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9");

            let html = fetch_capped_text(self.id(), req, max_bytes).await?;
            let limit = query.limit.max(15);
            parse_html_adaptive(html, move |body| parse_mojeek_html(body, limit)).await
        })
    }
}

pub fn parse_mojeek_html(html: &str, max_hits: usize) -> Vec<SearchHit> {
    let slice = match html.find("results-standard") {
        Some(pos) => {
            let start = html[..pos].rfind('<').unwrap_or(pos);
            &html[start..]
        }
        None => html,
    };
    let doc = Document::from(slice);
    let mut hits = Vec::new();

    for item in doc.select("ul.results-standard > li").iter() {
        if hits.len() >= max_hits {
            break;
        }
        let link = item.select("a.title").first();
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
        let snippet = collapse_ws(&item.select("p.s").first().text());

        hits.push(SearchHit {
            title,
            url: href.to_string(),
            snippet,
            engine: "mojeek".to_string(),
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
    fn parses_mojeek_html_results() {
        let html = r#"
        <html><body>
          <ul class="results-standard">
            <li>
              <a class="title" href="https://example.org/rust">Example Rust Guide</a>
              <p class="s">Independent search snippet text.</p>
            </li>
          </ul>
        </body></html>"#;

        let hits = parse_mojeek_html(html, 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Example Rust Guide");
        assert_eq!(hits[0].url, "https://example.org/rust");
        assert_eq!(hits[0].snippet, "Independent search snippet text.");
    }
}
