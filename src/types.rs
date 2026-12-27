use std::fmt;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    #[default]
    General,
    News,
    Images,
    Tech,
    Code,
    Reference,
}

impl fmt::Display for Category {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Category::General => write!(f, "general"),
            Category::News => write!(f, "news"),
            Category::Images => write!(f, "images"),
            Category::Tech => write!(f, "tech"),
            Category::Code => write!(f, "code"),
            Category::Reference => write!(f, "reference"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimeRange {
    #[default]
    Any,
    Day,
    Week,
    Month,
    Year,
}

impl fmt::Display for TimeRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TimeRange::Any => write!(f, "any"),
            TimeRange::Day => write!(f, "day"),
            TimeRange::Week => write!(f, "week"),
            TimeRange::Month => write!(f, "month"),
            TimeRange::Year => write!(f, "year"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub text: String,
    pub category: Category,
    pub time_range: TimeRange,
    pub page: usize,
    pub limit: usize,
    pub engines: Option<Vec<String>>,
    pub fetch_top: usize,
}

impl SearchQuery {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            category: Category::General,
            time_range: TimeRange::Any,
            page: 1,
            limit: 20,
            engines: None,
            fetch_top: 0,
        }
    }

    pub fn normalized_text(&self) -> String {
        self.text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
    pub engine: String,
    pub rank: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FusedHit {
    pub title: String,
    pub url: String,
    pub canonical_url: String,
    pub snippet: String,
    pub score: f64,
    pub engines: Vec<String>,
    pub best_rank: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstantAnswer {
    pub kind: String,
    pub title: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EngineRunStatus {
    Ok,
    Timeout,
    CircuitOpen,
    RateLimited,
    Error { message: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineOutcome {
    pub engine: String,
    pub elapsed_ms: u64,
    pub hit_count: usize,
    pub cached: bool,
    pub status: EngineRunStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub query: String,
    pub category: Category,
    pub elapsed_ms: u64,
    pub early_cutoff: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instant_answer: Option<InstantAnswer>,
    pub hits: Vec<FusedHit>,
    pub engines: Vec<EngineOutcome>,
}
