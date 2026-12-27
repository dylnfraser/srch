use thiserror::Error;

#[derive(Debug, Error)]
pub enum SearchError {
    #[error("HTTP error for engine '{engine}': {source}")]
    Http {
        engine: &'static str,
        #[source]
        source: reqwest::Error,
    },

    #[error("HTTP {status} from engine '{engine}'")]
    HttpStatus { engine: &'static str, status: u16 },

    #[error("rate limited or blocked by engine '{engine}' (HTTP {status})")]
    RateLimited { engine: &'static str, status: u16 },

    #[error("response from engine '{engine}' exceeded {max_bytes} bytes")]
    ResponseTooLarge {
        engine: &'static str,
        max_bytes: usize,
    },

    #[error("parse error for engine '{engine}': {message}")]
    Parse {
        engine: &'static str,
        message: String,
    },

    #[error("engine '{engine}' timed out after {timeout_ms}ms")]
    Timeout {
        engine: &'static str,
        timeout_ms: u64,
    },

    #[error("crwlr error: {0}")]
    Crwlr(#[from] crwlr::error::ScrapeError),
}

pub type Result<T> = std::result::Result<T, SearchError>;
