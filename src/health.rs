use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use foldhash::{HashMap, HashMapExt};
use serde::Serialize;

const MAX_COOLDOWN_MS: u64 = 300_000; // 5 minutes

struct EngineMetrics {
    consecutive_failures: AtomicU32,
    open_until_ms: AtomicU64,
    ewma_latency_us: AtomicU64,
    total_ok: AtomicU64,
    total_err: AtomicU64,
}

impl EngineMetrics {
    fn new() -> Self {
        Self {
            consecutive_failures: AtomicU32::new(0),
            open_until_ms: AtomicU64::new(0),
            ewma_latency_us: AtomicU64::new(0),
            total_ok: AtomicU64::new(0),
            total_err: AtomicU64::new(0),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct EngineHealthSnapshot {
    pub engine: String,
    pub circuit_open: bool,
    pub ewma_ms: f64,
    pub total_ok: u64,
    pub total_err: u64,
    pub consecutive_failures: u32,
}

/// Lock-free per-engine circuit breaker and EWMA latency tracker.
pub struct HealthTracker {
    started_at: Instant,
    failure_threshold: u32,
    base_cooldown_ms: u64,
    engines: HashMap<&'static str, EngineMetrics>,
}

impl HealthTracker {
    pub fn new(engine_ids: &[&'static str], failure_threshold: u32, base_cooldown: Duration) -> Self {
        let mut engines = HashMap::with_capacity(engine_ids.len());
        for &id in engine_ids {
            engines.insert(id, EngineMetrics::new());
        }
        Self {
            started_at: Instant::now(),
            failure_threshold: failure_threshold.max(1),
            base_cooldown_ms: base_cooldown.as_millis() as u64,
            engines,
        }
    }

    #[inline]
    fn now_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    #[inline]
    pub fn is_circuit_open(&self, engine: &str) -> bool {
        let Some(m) = self.engines.get(engine) else {
            return false;
        };
        let open_until = m.open_until_ms.load(Ordering::Relaxed);
        open_until > 0 && self.now_ms() < open_until
    }

    pub fn record_success(&self, engine: &str, elapsed: Duration) {
        let Some(m) = self.engines.get(engine) else {
            return;
        };
        m.consecutive_failures.store(0, Ordering::Relaxed);
        m.open_until_ms.store(0, Ordering::Relaxed);
        m.total_ok.fetch_add(1, Ordering::Relaxed);

        let sample_us = elapsed.as_micros() as u64;
        let prev = m.ewma_latency_us.load(Ordering::Relaxed);
        let next = if prev == 0 {
            sample_us
        } else {
            (prev * 7 + sample_us * 3) / 10
        };
        m.ewma_latency_us.store(next, Ordering::Relaxed);
    }

    pub fn record_failure(&self, engine: &str, immediate_trip: bool) {
        let Some(m) = self.engines.get(engine) else {
            return;
        };
        m.total_err.fetch_add(1, Ordering::Relaxed);
        let fails = m.consecutive_failures.fetch_add(1, Ordering::Relaxed) + 1;

        if immediate_trip || fails >= self.failure_threshold {
            let shift = fails.saturating_sub(self.failure_threshold).min(3);
            let cooldown = self
                .base_cooldown_ms
                .saturating_mul(1u64 << shift)
                .min(MAX_COOLDOWN_MS);
            m.open_until_ms
                .store(self.now_ms().saturating_add(cooldown), Ordering::Relaxed);
        }
    }

    pub fn snapshot(&self) -> Vec<EngineHealthSnapshot> {
        let now = self.now_ms();
        let mut out: Vec<EngineHealthSnapshot> = self
            .engines
            .iter()
            .map(|(id, m)| {
                let open_until = m.open_until_ms.load(Ordering::Relaxed);
                EngineHealthSnapshot {
                    engine: (*id).to_string(),
                    circuit_open: open_until > 0 && now < open_until,
                    ewma_ms: m.ewma_latency_us.load(Ordering::Relaxed) as f64 / 1000.0,
                    total_ok: m.total_ok.load(Ordering::Relaxed),
                    total_err: m.total_err.load(Ordering::Relaxed),
                    consecutive_failures: m.consecutive_failures.load(Ordering::Relaxed),
                }
            })
            .collect();
        out.sort_by(|a, b| a.engine.cmp(&b.engine));
        out
    }
}
