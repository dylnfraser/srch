use dom_query::Document;
use reqwest::Client;

use crate::engines::{BoxFuture, SearchEngine, collapse_ws, fetch_capped_text};
use crate::error::Result;
use crate::types::{Category, SearchHit, SearchQuery};

pub struct ArxivEngine;

const CATEGORIES: &[Category] = &[Category::Reference];

impl SearchEngine for ArxivEngine {
    fn id(&self) -> &'static str {
        "arxiv"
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
            let start = (query.page.saturating_sub(1) * 10).to_string();
            let max_results = query.limit.clamp(5, 12).to_string();
            let search_query = format!("all:{}", query.text);
            let req = client
                .get("https://export.arxiv.org/api/query")
                .query(&[
                    ("search_query", search_query.as_str()),
                    ("start", start.as_str()),
                    ("max_results", max_results.as_str()),
                ]);

            let xml = fetch_capped_text(self.id(), req, max_bytes).await?;
            Ok(parse_arxiv_atom(&xml))
        })
    }
}

pub fn parse_arxiv_atom(xml: &str) -> Vec<SearchHit> {
    let doc = Document::from(xml);
    let mut hits = Vec::new();

    for entry in doc.select("entry").iter() {
        let url = collapse_ws(&entry.select("id").first().text());
        let title = collapse_ws(&entry.select("title").first().text());
        if url.is_empty() || title.is_empty() {
            continue;
        }
        let summary = collapse_ws(&entry.select("summary").first().text());
        let snippet = if summary.len() > 260 {
            let mut end = 260;
            while !summary.is_char_boundary(end) && end > 0 {
                end -= 1;
            }
            format!("{}...", &summary[..end])
        } else {
            summary
        };
        let published = {
            let p = collapse_ws(&entry.select("published").first().text());
            if p.is_empty() { None } else { Some(p) }
        };

        hits.push(SearchHit {
            title,
            url,
            snippet,
            engine: "arxiv".to_string(),
            rank: hits.len() + 1,
            published,
            thumbnail_url: None,
        });
    }

    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_arxiv_atom_entries() {
        let xml = r#"<feed><entry>
            <id>https://arxiv.org/abs/1706.03762</id>
            <title>Attention Is All You Need</title>
            <summary>The dominant sequence transduction models are based on complex recurrent networks.</summary>
            <published>2017-06-12T17:57:34Z</published>
        </entry></feed>"#;

        let hits = parse_arxiv_atom(xml);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Attention Is All You Need");
        assert_eq!(hits[0].url, "https://arxiv.org/abs/1706.03762");
    }
}
