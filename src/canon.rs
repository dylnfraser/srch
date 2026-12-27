use url::Url;

use crate::privacy::is_tracking_query_param;

/// Unwrap common search-engine redirect URLs (such as DuckDuckGo's `/l/?uddg=...`)
/// and normalize protocol-relative URLs.
pub fn unwrap_redirect_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let with_scheme = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else if trimmed.starts_with("/l/?") {
        format!("https://duckduckgo.com{trimmed}")
    } else {
        trimmed.to_string()
    };

    if let Ok(parsed) = Url::parse(&with_scheme)
        && let Some(host) = parsed.host_str()
    {
        // DuckDuckGo redirect: //duckduckgo.com/l/?uddg=<url>
        if host.ends_with("duckduckgo.com") && parsed.path().starts_with("/l/") {
            for (k, v) in parsed.query_pairs() {
                if k == "uddg" && !v.is_empty() {
                    return v.into_owned();
                }
            }
        }

        // Bing redirect: https://www.bing.com/ck/a?...&u=a1<base64url>
        if host.ends_with("bing.com") && parsed.path().starts_with("/ck/a") {
            for (k, v) in parsed.query_pairs() {
                if k == "u"
                    && let Some(encoded) = v.strip_prefix("a1")
                    && let Some(decoded) = decode_base64url(encoded)
                    && (decoded.starts_with("http://") || decoded.starts_with("https://"))
                {
                    return decoded;
                }
            }
        }

        // Bing News RSS redirect: http://www.bing.com/news/apiclick.aspx?...&url=<url>
        if host.ends_with("bing.com") && parsed.path().starts_with("/news/apiclick") {
            for (k, v) in parsed.query_pairs() {
                if k == "url"
                    && (v.starts_with("http://") || v.starts_with("https://"))
                {
                    return v.into_owned();
                }
            }
        }
    }

    with_scheme
}

/// Zero-dependency base64url decoder for Bing's `u=a1...` redirect parameter.
fn decode_base64url(input: &str) -> Option<String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;

    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1u32 << bits) - 1;
        }
    }

    String::from_utf8(out).ok()
}

pub struct CanonicalUrl {
    pub display: String,
    pub canonical: String,
    pub host: String,
}

/// Returns `(display_url, canonical_dedup_key, host)` in a single URL parse pass using
/// `crwlr::normalize::normalize_url` plus metasearch canonicalization and tracking-param stripping.
pub fn canonicalize_url(raw: &str) -> Option<CanonicalUrl> {
    let unwrapped = unwrap_redirect_url(raw);
    let parsed = Url::parse(&unwrapped).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }

    let mut normalized = crwlr::normalize::normalize_url(&parsed);

    // Strip ClearURLs-style tracking query parameters from BOTH display and canonical URLs
    // so outbound links never carry tracking tokens.
    if normalized.query().is_some() {
        let kept: Vec<(String, String)> = normalized
            .query_pairs()
            .filter(|(k, _)| !is_tracking_query_param(k))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();

        if kept.is_empty() {
            normalized.set_query(None);
        } else {
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in kept {
                ser.append_pair(&k, &v);
            }
            let encoded = ser.finish();
            normalized.set_query(Some(&encoded));
        }
    }

    // Normalize mobile Wikipedia hosts (`en.m.wikipedia.org` -> `en.wikipedia.org`)
    // for both display and deduplication across engines.
    if let Some(host) = normalized.host_str()
        && let Some(prefix) = host.strip_suffix(".m.wikipedia.org")
        && !prefix.is_empty()
    {
        let desktop = format!("{prefix}.wikipedia.org");
        let _ = normalized.set_host(Some(&desktop));
    }

    let display_url = normalized.as_str().to_string();
    let mut canon = normalized;

    // Fold http -> https for deduplication.
    if canon.scheme() == "http" {
        let _ = canon.set_scheme("https");
    }

    // Strip leading "www." for deduplication.
    if let Some(host) = canon.host_str()
        && let Some(stripped) = host.strip_prefix("www.")
        && !stripped.is_empty()
    {
        let owned = stripped.to_string();
        let _ = canon.set_host(Some(&owned));
    }

    let host = canon.host_str().unwrap_or("").to_string();
    Some(CanonicalUrl {
        display: display_url,
        canonical: canon.as_str().to_string(),
        host,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwraps_ddg_redirect() {
        let raw = "//duckduckgo.com/l/?uddg=https%3A%2F%2Fwww.rust-lang.org%2F&rut=abc";
        let c = canonicalize_url(raw).unwrap();
        assert_eq!(c.display, "https://www.rust-lang.org/");
        assert_eq!(c.canonical, "https://rust-lang.org/");
        assert_eq!(c.host, "rust-lang.org");
    }

    #[test]
    fn unwraps_bing_redirect() {
        // "https://www.rust-lang.org/" in base64url is "aHR0cHM6Ly93d3cucnVzdC1sYW5nLm9yZy8"
        let raw = "https://www.bing.com/ck/a?!&&p=abc&u=a1aHR0cHM6Ly93d3cucnVzdC1sYW5nLm9yZy8&ntb=1";
        let c = canonicalize_url(raw).unwrap();
        assert_eq!(c.display, "https://www.rust-lang.org/");
        assert_eq!(c.canonical, "https://rust-lang.org/");
    }

    #[test]
    fn folds_http_www_and_tracking_params() {
        let c1 = canonicalize_url("http://www.example.com/docs/?utm_source=x&ref=hn#top").unwrap();
        let c2 = canonicalize_url("https://example.com/docs").unwrap();
        assert_eq!(c1.canonical, c2.canonical);
        assert_eq!(c1.canonical, "https://example.com/docs");
    }
}
