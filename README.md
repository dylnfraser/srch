# srch

A fast, privacy-focused, single-binary Rust metasearch engine powered by [`crwlr`](https://github.com/dylnfraser/crwlr).

- **Speed-first**: In-memory async DNS caching (`hickory-dns`), persistent HTTP/2 connection pooling with startup pre-warming, HTML slice-before-parse, lock-free circuit breakers, L0 pre-serialized JSON + L1 singleflight + L2 persistent disk cache (`~/.cache/srch`), adaptive quorum early cutoff, `--stream` NDJSON output, `mimalloc`, and `foldhash` Reciprocal Rank Fusion (RRF).
- **Privacy & Security (SearXNG-style)**:
  - **POST-by-default web search & pagination** so queries never appear in URLs, browser history, or access logs.
  - Strict security headers on every response (`Referrer-Policy: no-referrer`, strict `Content-Security-Policy`, `Cache-Control: no-store, private`, `X-Frame-Options: DENY`, `Cross-Origin-Opener-Policy`, `Cross-Origin-Resource-Policy`, `X-DNS-Prefetch-Control: off`, `X-Robots-Tag: noindex, nofollow`, `Permissions-Policy`).
  - **DNS-rebinding SSRF protection** on `/fetch` and `--fetch`, 4 KiB POST body limit, and **per-IP token-bucket rate limiting** on `srch serve`.
  - Zero cookies, rotating neutral desktop User-Agents, `Sec-GPC: 1`, ClearURLs-style tracking-parameter stripping on outbound URLs, `rel="noopener noreferrer nofollow" referrerpolicy="no-referrer"` on all external links, and optional SOCKS5/Tor proxy support (`--proxy` / `SRCH_PROXY`).
- **15 Keyless Engines**: No API keys required across `general`, `tech`, and `reference` categories.
- **Built-in `crwlr` Markdown Extraction**: Extract clean Readability Markdown for the top $N$ results (`--fetch N` / web UI) or any single URL (`/fetch?url=...`).

## Engines

| Category | Engines |
| --- | --- |
| `general` | `bing`, `ddg`, `brave`, `mojeek`, `bing_news`, `wikipedia`, `hn` |
| `news` | `bing`, `ddg`, `brave`, `bing_news`, `hn` (date-sorted) |
| `images` | `openverse`, `wikimedia_images` (proxied via `/img`) |
| `tech` | `bing`, `ddg`, `brave`, `github`, `stackoverflow`, `hn`, `mdn`, `crates`, `npm`, `archwiki` |
| `code` | `github`, `stackoverflow`, `mdn`, `crates`, `npm`, `docs_rs`, `pkg_go`, `rubygems` |
| `reference` | `bing`, `ddg`, `brave`, `wikipedia`, `archwiki`, `openalex`, `arxiv`, `crossref` |

## Build

```bash
# Pure-HTTP release binary (recommended, ~6 MB)
cargo build --release

# Optional: include crwlr's headless Chrome fallback for JS-heavy --fetch pages
cargo build --release --features browser
```

## CLI Usage

```bash
# Search (alias: q) with optional category and freshness filter
srch search "rust async runtime" --stats
srch q "tokio select" -c tech -n 10
srch q "blood language" -c news --time week

# Extract clean Markdown for the top 2 results via crwlr
srch q "rust borrowing" --fetch 2

# Stream deduplicated hits as NDJSON the instant each engine responds
srch q "rust async" --stream

# Filter specific engines, bypass L2 disk cache, or output JSON
srch q "attention transformer" -c reference -e openalex,arxiv,wikipedia --no-cache --json

# Route all upstream search traffic through Tor / SOCKS5 proxy
srch --proxy socks5h://127.0.0.1:9050 q "privacy search"

# Fetch clean Markdown for a single URL
srch fetch https://doc.rust-lang.org/book/

# Launch interactive Terminal UI (with built-in crwlr Markdown reader)
srch tui "rust async"

# Run microbenchmarks
cargo bench

# List all configured keyless engines
srch engines
```

## Web UI & API Server

Start the local server (pre-warms Tier-1 DNS + TLS + HTTP/2 connections on startup):

```bash
srch serve --host 127.0.0.1 --port 8080
```

Endpoints:
- `GET /` — Minimal dark/light HTML search UI (`POST /search` by default, zero JS, instant answers)
- `POST /search` / `GET /search` — Server-rendered HTML results (web, news, proxied images, tech, code, reference)
- `GET /opensearch.xml` — OpenSearch descriptor for adding `srch` as a browser search engine (no suggestions endpoint)
- `GET /fetch?url=...` — On-demand `crwlr` Markdown-to-HTML reader (SSRF-protected)
- `GET /img?url=...` — SSRF-protected raster image proxy (prevents IP/referrer leaks to image hosts)
- `GET` / `POST /api/search` — Search API (`q`, `category`, `time`, `page`, `limit`, `fetch`, `engines`, `format=json|rss|csv`)
- `GET /api/engines` — List all configured engines, categories, and weights (JSON)
- `GET /api/fetch?url=...` — Extract Markdown + safe HTML for a public URL (JSON, SSRF-protected)
- `GET /health` — Per-engine circuit breaker & EWMA latency snapshot (JSON)
- `GET /robots.txt` — Disallows all crawlers

### Docker

```bash
docker build -t srch .
docker run --rm -p 8080:8080 srch
```

### Configuration (`~/.config/srch/config.toml`)

Optional TOML config file (override path with `SRCH_CONFIG`):

```toml
timeout_ms = 1400
grace_ms = 120
connect_timeout_ms = 600
cache_ttl_secs = 300
disk_cache = true
rate_limit_per_min = 60
# proxy = "socks5h://127.0.0.1:9050"
disabled_engines = []
block_domains = ["quora.com", "pinterest.com"]
boost_domains = ["docs.rs", "doc.rust-lang.org"]

[weights]
bing = 1.25
ddg = 1.20

# Optional custom user-defined engines (rss | atom | json)
# [[engine]]
# id = "myblog"
# url = "https://example.com/search.rss?q={query}"
# format = "rss"
# category = "general"
# weight = 1.0
```

### Environment Variables & Flags

| Flag / Env Var | Default | Description |
| --- | --- | --- |
| `--proxy` / `SRCH_PROXY` | *(none)* | Outbound HTTP or SOCKS5 proxy (e.g. `socks5h://127.0.0.1:9050` for Tor) |
| `--no-doh` | `false` | Disable encrypted DNS-over-HTTPS (enabled by default with OS DNS fallback) |
| `SRCH_CONFIG` | `~/.config/srch/config.toml` | Path to optional TOML config file |
| `-t, --timeout-ms` | `1400` | Hard per-engine timeout in milliseconds |
| `--stream` | `false` | Stream deduplicated hits as NDJSON as each engine responds |
| `--no-cache` | `false` | Bypass persistent L2 disk cache (`~/.cache/srch`) |
| `--rate-limit` | `60` | Per-IP requests/min for `srch serve` (`0` = unlimited) |
| `--no-prewarm` | `false` | Disable startup HTTP/2 pre-warming on `srch serve` |
| `RUST_LOG` | `srch=warn,crwlr=warn` | Tracing log filter |
