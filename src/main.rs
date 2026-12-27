use std::io::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};
use foldhash::{HashSet, HashSetExt};
use mimalloc::MiMalloc;
use tracing_subscriber::EnvFilter;
use url::Url;

use srch::canon::canonicalize_url;
use srch::config::EngineConfig;
use srch::engines::default_engines;
use srch::enrich::fetch_single_markdown;
use srch::orchestrator::Metasearch;
use srch::types::{Category, EngineRunStatus, SearchQuery, TimeRange};
use srch::web::{AppState, IpRateLimiter, build_router};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[derive(Debug, Parser)]
#[command(name = "srch", version, about = "Fast Rust metasearch engine powered by crwlr")]
struct Cli {
    /// Increase log verbosity (-v, -vv)
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,

    /// Optional outbound proxy URL (e.g. socks5h://127.0.0.1:9050 for Tor)
    #[arg(long, env = "SRCH_PROXY", global = true)]
    proxy: Option<String>,

    /// Disable encrypted DNS-over-HTTPS (use OS resolver instead)
    #[arg(long, global = true)]
    no_doh: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run a metasearch query from the CLI
    #[command(alias = "q")]
    Search {
        /// Search query terms
        #[arg(required = true)]
        query: Vec<String>,

        /// Search category
        #[arg(short, long, value_enum, default_value_t = Category::General)]
        category: Category,

        /// Freshness / time range filter
        #[arg(long, value_enum, default_value_t = TimeRange::Any)]
        time: TimeRange,

        /// Maximum number of fused results
        #[arg(short = 'n', long, default_value_t = 15)]
        limit: usize,

        /// Result page (1-indexed)
        #[arg(short, long, default_value_t = 1)]
        page: usize,

        /// Comma-separated list of engines to query (e.g. ddg,brave,wikipedia,hn)
        #[arg(short, long, value_delimiter = ',')]
        engines: Option<Vec<String>>,

        /// Extract clean Markdown for the top N results via crwlr
        #[arg(short, long, default_value_t = 0)]
        fetch: usize,

        /// Hard per-engine timeout in milliseconds (overrides config.toml)
        #[arg(short, long)]
        timeout_ms: Option<u64>,

        /// Output JSON instead of human-readable text
        #[arg(long)]
        json: bool,

        /// Stream deduplicated hits as NDJSON the instant each engine responds
        #[arg(long)]
        stream: bool,

        /// Bypass persistent L2 disk cache
        #[arg(long)]
        no_cache: bool,

        /// Print per-engine timing and status diagnostics to stderr
        #[arg(long)]
        stats: bool,
    },

    /// Start the minimal unstyled Web UI + JSON API server
    Serve {
        /// Host address to bind
        #[arg(long, default_value = "127.0.0.1")]
        host: String,

        /// Port to listen on
        #[arg(short, long, default_value_t = 8080)]
        port: u16,

        /// Hard per-engine timeout in milliseconds (overrides config.toml)
        #[arg(short, long)]
        timeout_ms: Option<u64>,

        /// Per-IP rate limit in requests per minute (0 = unlimited, overrides config.toml)
        #[arg(long)]
        rate_limit: Option<u32>,

        /// Skip background connection/TLS pre-warming on startup
        #[arg(long)]
        no_prewarm: bool,
    },

    /// Extract clean Markdown for a single URL using crwlr
    Fetch {
        /// URL to fetch and convert to Markdown
        url: String,

        /// Timeout in milliseconds
        #[arg(short, long, default_value_t = 5000)]
        timeout_ms: u64,
    },

    /// Launch the interactive keyboard-driven Terminal UI
    #[cfg(feature = "tui")]
    Tui {
        /// Optional initial search query
        query: Vec<String>,

        /// Initial search category
        #[arg(short, long, value_enum, default_value_t = Category::General)]
        category: Category,
    },

    /// List available keyless search engines
    Engines,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    init_tracing(cli.verbose);

    match cli.command {
        Command::Search {
            query,
            category,
            time,
            limit,
            page,
            engines,
            fetch,
            timeout_ms,
            json,
            stream,
            no_cache,
            stats,
        } => {
            let mut cfg = EngineConfig::load();
            if let Some(ms) = timeout_ms {
                cfg.engine_timeout = Duration::from_millis(ms);
            }
            if let Some(proxy) = cli.proxy {
                cfg.proxy = Some(proxy);
            }
            if cli.no_doh {
                cfg.doh = false;
            }
            if no_cache {
                cfg.disk_cache = false;
            }
            let ms = Metasearch::new(cfg)?;
            let q = SearchQuery {
                text: query.join(" "),
                category,
                time_range: time,
                page: page.max(1),
                limit: limit.max(1),
                engines,
                fetch_top: fetch,
            };

            if stream {
                let mut seen: HashSet<String> = HashSet::new();
                let mut stdout = std::io::stdout().lock();
                let resp = ms
                    .search_stream(&q, |_outcome, hits| {
                        for hit in hits {
                            let Some(canon) = canonicalize_url(&hit.url) else {
                                continue;
                            };
                            if seen.insert(canon.canonical) {
                                let mut clean = hit.clone();
                                clean.url = canon.display;
                                if let Ok(line) = serde_json::to_string(&clean) {
                                    let _ = writeln!(stdout, "{line}");
                                }
                            }
                        }
                        let _ = stdout.flush();
                    })
                    .await;
                ms.shutdown().await;
                if stats {
                    print_stats(&resp);
                }
                return Ok(());
            }

            let resp = ms.search(&q).await;
            ms.shutdown().await;

            if json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                if let Some(ans) = &resp.instant_answer {
                    println!("[{}] {} = {}\n", ans.kind, ans.title, ans.value);
                }
                for (i, hit) in resp.hits.iter().enumerate() {
                    println!("{}. {}", i + 1, hit.title);
                    println!(
                        "   {} [{}] (score {:.4})",
                        hit.url,
                        hit.engines.join(", "),
                        hit.score
                    );
                    if !hit.snippet.is_empty() {
                        println!("   {}", hit.snippet);
                    }
                    if let Some(md) = &hit.markdown {
                        println!("   --- markdown ({} chars) ---", md.len());
                        println!("{md}");
                    }
                    println!();
                }

                if stats || resp.hits.is_empty() {
                    print_stats(&resp);
                }
            }
        }

        Command::Serve {
            host,
            port,
            timeout_ms,
            rate_limit,
            no_prewarm,
        } => {
            let mut cfg = EngineConfig::load();
            if let Some(ms) = timeout_ms {
                cfg.engine_timeout = Duration::from_millis(ms);
            }
            if let Some(proxy) = cli.proxy {
                cfg.proxy = Some(proxy);
            }
            if cli.no_doh {
                cfg.doh = false;
            }
            // Zero-disk-trace server mode: rely on 25ns in-memory L0/L1 cache,
            // never writing plaintext queries/results to disk.
            cfg.disk_cache = false;
            if let Some(rl) = rate_limit {
                cfg.rate_limit_per_min = rl;
            }
            let enrich_timeout = cfg.enrich_timeout;
            let rate_limiter = IpRateLimiter::new(cfg.rate_limit_per_min).map(Arc::new);
            let metasearch = Arc::new(Metasearch::new(cfg)?);
            if !no_prewarm {
                metasearch.prewarm();
            }
            let state = AppState {
                metasearch: Arc::clone(&metasearch),
                enrich_timeout,
                rate_limiter,
            };

            let app = build_router(state);
            let addr: SocketAddr = format!("{host}:{port}").parse()?;
            let listener = tokio::net::TcpListener::bind(addr).await?;
            eprintln!("srch listening on http://{addr}");

            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown_signal())
            .await?;
            metasearch.shutdown().await;
        }

        Command::Fetch { url, timeout_ms } => {
            let parsed = Url::parse(&url)?;
            let ms = Metasearch::new(EngineConfig::default())?;
            let md = fetch_single_markdown(
                ms.fetcher(),
                &parsed,
                Duration::from_millis(timeout_ms),
            )
            .await;
            ms.shutdown().await;

            match md {
                Some(content) => print!("{content}"),
                None => anyhow::bail!("failed to extract Markdown from {parsed}"),
            }
        }

        #[cfg(feature = "tui")]
        Command::Tui { query, category } => {
            let mut cfg = EngineConfig::load();
            if let Some(proxy) = cli.proxy {
                cfg.proxy = Some(proxy);
            }
            let enrich_timeout = cfg.enrich_timeout;
            let ms = Arc::new(Metasearch::new(cfg)?);
            let initial = if query.is_empty() {
                None
            } else {
                Some(query.join(" "))
            };
            srch::tui::run_tui(Arc::clone(&ms), initial, category, enrich_timeout).await?;
            ms.shutdown().await;
        }

        Command::Engines => {
            for eng in default_engines() {
                let cats: Vec<String> = eng.categories().iter().map(ToString::to_string).collect();
                println!(
                    "{:14} weight={:.2}  categories={}",
                    eng.id(),
                    eng.weight(),
                    cats.join(",")
                );
            }
        }
    }

    Ok(())
}

fn print_stats(resp: &srch::types::SearchResponse) {
    eprintln!(
        "{} results in {}ms{}",
        resp.hits.len(),
        resp.elapsed_ms,
        if resp.early_cutoff {
            " (early cutoff)"
        } else {
            ""
        }
    );
    for eng in &resp.engines {
        let status = match &eng.status {
            EngineRunStatus::Ok => format!("ok ({} hits)", eng.hit_count),
            EngineRunStatus::Timeout => "timeout".to_string(),
            EngineRunStatus::CircuitOpen => "circuit-open".to_string(),
            EngineRunStatus::RateLimited => "rate-limited".to_string(),
            EngineRunStatus::Error { message } => format!("error: {message}"),
        };
        eprintln!("  - {:14} {:4}ms  {}", eng.engine, eng.elapsed_ms, status);
    }
}

fn init_tracing(verbosity: u8) {
    let default_level = match verbosity {
        0 => "srch=warn,crwlr=warn",
        1 => "srch=info,crwlr=warn",
        _ => "srch=debug,crwlr=info",
    };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
