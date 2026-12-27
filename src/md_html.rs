use std::fmt::Write as _;

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// Render Markdown into clean, XSS-safe, privacy-preserving semantic HTML elements:
/// - Raw HTML is escaped/stripped (prevents XSS from scraped pages)
/// - Only `http://`, `https://`, and `#` links are rendered as clickable `<a>` elements
/// - All external links include `rel="noopener noreferrer nofollow" referrerpolicy="no-referrer"`
/// - External images are rendered as text links (prevents tracking pixels & aligns with `CSP: default-src 'none'`)
pub fn render_markdown_to_safe_html(markdown: &str) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);

    let parser = Parser::new_ext(markdown, options);
    let mut out = String::with_capacity(markdown.len() + markdown.len() / 4);
    let mut in_table_head = false;
    let mut link_open_stack: Vec<bool> = Vec::new();
    let mut in_image = false;

    for event in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => out.push_str("<p>"),
                Tag::Heading { level, .. } => {
                    let tag_name = heading_tag(level);
                    let _ = write!(out, "<{tag_name}>");
                }
                Tag::BlockQuote(_) => out.push_str("<blockquote>"),
                Tag::CodeBlock(kind) => {
                    out.push_str("<pre><code");
                    if let CodeBlockKind::Fenced(lang) = kind {
                        let clean_lang: String = lang
                            .split_whitespace()
                            .next()
                            .unwrap_or("")
                            .chars()
                            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+'))
                            .collect();
                        if !clean_lang.is_empty() {
                            let _ = write!(out, " class=\"language-{clean_lang}\"");
                        }
                    }
                    out.push('>');
                }
                Tag::List(Some(start)) => {
                    if start == 1 {
                        out.push_str("<ol>");
                    } else {
                        let _ = write!(out, "<ol start=\"{start}\">");
                    }
                }
                Tag::List(None) => out.push_str("<ul>"),
                Tag::Item => out.push_str("<li>"),
                Tag::Emphasis => out.push_str("<em>"),
                Tag::Strong => out.push_str("<strong>"),
                Tag::Strikethrough => out.push_str("<del>"),
                Tag::Table(_) => out.push_str("<table>"),
                Tag::TableHead => {
                    in_table_head = true;
                    out.push_str("<thead><tr>");
                }
                Tag::TableRow => out.push_str("<tr>"),
                Tag::TableCell => {
                    if in_table_head {
                        out.push_str("<th>");
                    } else {
                        out.push_str("<td>");
                    }
                }
                Tag::Link { dest_url, .. } => {
                    if is_safe_href(&dest_url) {
                        out.push_str("<a href=\"");
                        write_escaped(&mut out, &dest_url);
                        out.push_str(
                            "\" rel=\"noopener noreferrer nofollow\" referrerpolicy=\"no-referrer\">",
                        );
                        link_open_stack.push(true);
                    } else {
                        link_open_stack.push(false);
                    }
                }
                Tag::Image { dest_url, .. } => {
                    in_image = true;
                    if is_safe_href(&dest_url) {
                        out.push_str("[<a href=\"");
                        write_escaped(&mut out, &dest_url);
                        out.push_str(
                            "\" rel=\"noopener noreferrer nofollow\" referrerpolicy=\"no-referrer\">Image: ",
                        );
                        link_open_stack.push(true);
                    } else {
                        out.push_str("[Image: ");
                        link_open_stack.push(false);
                    }
                }
                _ => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Paragraph => out.push_str("</p>\n"),
                TagEnd::Heading(level) => {
                    let tag_name = heading_tag(level);
                    let _ = writeln!(out, "</{tag_name}>");
                }
                TagEnd::BlockQuote(_) => out.push_str("</blockquote>\n"),
                TagEnd::CodeBlock => out.push_str("</code></pre>\n"),
                TagEnd::List(true) => out.push_str("</ol>\n"),
                TagEnd::List(false) => out.push_str("</ul>\n"),
                TagEnd::Item => out.push_str("</li>\n"),
                TagEnd::Emphasis => out.push_str("</em>"),
                TagEnd::Strong => out.push_str("</strong>"),
                TagEnd::Strikethrough => out.push_str("</del>"),
                TagEnd::Table => out.push_str("</tbody></table>\n"),
                TagEnd::TableHead => {
                    in_table_head = false;
                    out.push_str("</tr></thead><tbody>\n");
                }
                TagEnd::TableRow => out.push_str("</tr>\n"),
                TagEnd::TableCell => {
                    if in_table_head {
                        out.push_str("</th>");
                    } else {
                        out.push_str("</td>");
                    }
                }
                TagEnd::Link => {
                    if link_open_stack.pop().unwrap_or(false) {
                        out.push_str("</a>");
                    }
                }
                TagEnd::Image => {
                    in_image = false;
                    if link_open_stack.pop().unwrap_or(false) {
                        out.push_str("</a>]");
                    } else {
                        out.push(']');
                    }
                }
                _ => {}
            },
            Event::Text(text) => {
                write_escaped(&mut out, &text);
            }
            Event::Code(code) => {
                out.push_str("<code>");
                write_escaped(&mut out, &code);
                out.push_str("</code>");
            }
            Event::SoftBreak => {
                if !in_image {
                    out.push('\n');
                }
            }
            Event::HardBreak => out.push_str("<br>\n"),
            Event::Rule => out.push_str("<hr>\n"),
            Event::TaskListMarker(checked) => {
                if checked {
                    out.push_str("<input type=\"checkbox\" checked disabled> ");
                } else {
                    out.push_str("<input type=\"checkbox\" disabled> ");
                }
            }
            // Strip/ignore raw HTML from untrusted pages to prevent XSS.
            Event::Html(_) | Event::InlineHtml(_) => {}
            _ => {}
        }
    }

    out
}

#[inline]
fn heading_tag(level: HeadingLevel) -> &'static str {
    match level {
        HeadingLevel::H1 => "h1",
        HeadingLevel::H2 => "h2",
        HeadingLevel::H3 => "h3",
        HeadingLevel::H4 => "h4",
        HeadingLevel::H5 => "h5",
        HeadingLevel::H6 => "h6",
    }
}

#[inline]
fn is_safe_href(href: &str) -> bool {
    let trimmed = href.trim();
    trimmed.starts_with("https://")
        || trimmed.starts_with("http://")
        || trimmed.starts_with('#')
}

#[inline]
fn write_escaped(out: &mut String, input: &str) {
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_headings_lists_code_and_tables() {
        let md = "# Title\n\nHello **world** and `code`.\n\n- one\n- two\n\n```rust\nfn main() {}\n```\n\n| A | B |\n| - | - |\n| 1 | 2 |\n";
        let html = render_markdown_to_safe_html(md);
        assert!(html.contains("<h1>Title</h1>"));
        assert!(html.contains("<strong>world</strong>"));
        assert!(html.contains("<code>code</code>"));
        assert!(html.contains("<ul><li>one</li>"));
        assert!(html.contains("<pre><code class=\"language-rust\">fn main() {}\n</code></pre>"));
        assert!(html.contains("<table><thead><tr><th>A</th><th>B</th></tr></thead><tbody>"));
    }

    #[test]
    fn strips_raw_html_and_unsafe_javascript_links() {
        let md = "<script>alert(1)</script>\n\n[evil](javascript:alert(1)) [ok](https://rust-lang.org/)";
        let html = render_markdown_to_safe_html(md);
        assert!(!html.contains("<script>"));
        assert!(!html.contains("javascript:"));
        assert!(html.contains("href=\"https://rust-lang.org/\""));
        assert!(html.contains("referrerpolicy=\"no-referrer\""));
    }
}
