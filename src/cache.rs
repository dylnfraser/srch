use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime};

use axum::body::Bytes;
use foldhash::{HashMap, HashMapExt};
use tokio::sync::Notify;

use crate::types::{Category, SearchHit, SearchResponse, TimeRange};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CacheKey {
    pub engine: String,
    pub query: String,
    pub time_range: TimeRange,
    pub page: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResponseCacheKey {
    pub query: String,
    pub category: Category,
    pub time_range: TimeRange,
    pub page: usize,
    pub limit: usize,
    pub engines: Option<Vec<String>>,
    pub fetch_top: usize,
}

impl ResponseCacheKey {
    /// Deterministic 64-bit FNV-1a key hash for cross-process L2 disk cache filenames.
    pub fn stable_hex_hash(&self) -> String {
        let mut h: u64 = 0xcbf29ce484222325;
        let mut feed = |bytes: &[u8]| {
            for &b in bytes {
                h ^= b as u64;
                h = h.wrapping_mul(0x100000001b3);
            }
            h ^= 0xff;
            h = h.wrapping_mul(0x100000001b3);
        };

        feed(self.query.as_bytes());
        feed(&[self.category as u8, self.time_range as u8]);
        feed(&self.page.to_le_bytes());
        feed(&self.limit.to_le_bytes());
        feed(&self.fetch_top.to_le_bytes());
        if let Some(engines) = &self.engines {
            for e in engines {
                feed(e.as_bytes());
            }
        }
        format!("{h:016x}")
    }
}

/// Cached fused response with lazily pre-serialized JSON `Bytes` (O(1) ref-counted clone).
pub struct CachedResponse {
    pub response: Arc<SearchResponse>,
    json_bytes: OnceLock<Bytes>,
}

impl CachedResponse {
    pub fn new(response: Arc<SearchResponse>) -> Self {
        Self {
            response,
            json_bytes: OnceLock::new(),
        }
    }

    pub fn from_json_bytes(response: Arc<SearchResponse>, bytes: Bytes) -> Self {
        let cell = OnceLock::new();
        let _ = cell.set(bytes);
        Self {
            response,
            json_bytes: cell,
        }
    }

    /// Returns pre-serialized JSON bytes, serializing at most once across all readers.
    pub fn json_bytes(&self) -> Bytes {
        self.json_bytes
            .get_or_init(|| {
                let vec = serde_json::to_vec(self.response.as_ref()).unwrap_or_default();
                Bytes::from(vec)
            })
            .clone()
    }
}

struct ResponseCacheEntry {
    cached: Arc<CachedResponse>,
    expires_at: Instant,
}

/// Ultra-fast L0 cache for complete fused responses using `std::sync::RwLock`
/// and `Arc<CachedResponse>` (zero async lock overhead, zero JSON re-serialization).
pub struct ResponseCache {
    ttl: Duration,
    capacity: usize,
    entries: RwLock<HashMap<ResponseCacheKey, ResponseCacheEntry>>,
}

impl ResponseCache {
    pub fn new(ttl: Duration, capacity: usize) -> Self {
        Self {
            ttl,
            capacity: capacity.max(32),
            entries: RwLock::new(HashMap::with_capacity(capacity.min(256))),
        }
    }

    #[inline]
    pub fn get(&self, key: &ResponseCacheKey) -> Option<Arc<CachedResponse>> {
        let now = Instant::now();
        let guard = self.entries.read().ok()?;
        guard
            .get(key)
            .filter(|e| e.expires_at > now)
            .map(|e| Arc::clone(&e.cached))
    }

    pub fn insert(&self, key: ResponseCacheKey, cached: Arc<CachedResponse>) {
        let now = Instant::now();
        let Ok(mut guard) = self.entries.write() else {
            return;
        };
        if guard.len() >= self.capacity {
            guard.retain(|_, v| v.expires_at > now);
            if guard.len() >= self.capacity {
                guard.clear();
            }
        }
        guard.insert(
            key,
            ResponseCacheEntry {
                cached,
                expires_at: now + self.ttl,
            },
        );
    }
}

/// Lightweight persistent L2 disk cache (`~/.cache/srch/<hash>.json`) for sub-5ms repeat CLI queries.
pub struct DiskCache {
    dir: PathBuf,
    ttl: Duration,
}

impl DiskCache {
    pub fn new(dir: PathBuf, ttl: Duration) -> Option<Self> {
        if ttl.is_zero() {
            return None;
        }
        std::fs::create_dir_all(&dir).ok()?;
        Some(Self { dir, ttl })
    }

    fn path_for(&self, key: &ResponseCacheKey) -> PathBuf {
        self.dir.join(format!("{}.json", key.stable_hex_hash()))
    }

    pub fn get(&self, key: &ResponseCacheKey) -> Option<Arc<CachedResponse>> {
        let path = self.path_for(key);
        let meta = std::fs::metadata(&path).ok()?;
        let modified = meta.modified().ok()?;
        let age = SystemTime::now().duration_since(modified).ok()?;
        if age > self.ttl {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        let raw = std::fs::read(&path).ok()?;
        let resp: SearchResponse = serde_json::from_slice(&raw).ok()?;
        Some(Arc::new(CachedResponse::from_json_bytes(
            Arc::new(resp),
            Bytes::from(raw),
        )))
    }

    pub fn insert(&self, key: &ResponseCacheKey, cached: &CachedResponse) {
        let path = self.path_for(key);
        let tmp = self.dir.join(format!(
            ".{}.{}.tmp",
            key.stable_hex_hash(),
            std::process::id()
        ));
        let bytes = cached.json_bytes();
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

struct CacheEntry {
    hits: Arc<Vec<SearchHit>>,
    inserted_at: Instant,
    expires_at: Instant,
}

/// Fast in-memory TTL cache with singleflight request coalescing using `std::sync::RwLock`.
pub struct EngineCache {
    ttl: Duration,
    capacity: usize,
    entries: RwLock<HashMap<CacheKey, CacheEntry>>,
    in_flight: Mutex<HashMap<CacheKey, Arc<Notify>>>,
}

impl EngineCache {
    pub fn new(ttl: Duration, capacity: usize) -> Self {
        Self {
            ttl,
            capacity: capacity.max(64),
            entries: RwLock::new(HashMap::with_capacity(capacity.min(512))),
            in_flight: Mutex::new(HashMap::new()),
        }
    }

    #[inline]
    pub fn get(&self, key: &CacheKey) -> Option<Arc<Vec<SearchHit>>> {
        let now = Instant::now();
        let guard = self.entries.read().ok()?;
        guard
            .get(key)
            .filter(|e| e.expires_at > now)
            .map(|e| Arc::clone(&e.hits))
    }

    pub fn insert(&self, key: CacheKey, hits: Vec<SearchHit>) -> Arc<Vec<SearchHit>> {
        let now = Instant::now();
        let arc_hits = Arc::new(hits);
        let entry = CacheEntry {
            hits: Arc::clone(&arc_hits),
            inserted_at: now,
            expires_at: now + self.ttl,
        };

        if let Ok(mut guard) = self.entries.write() {
            if guard.len() >= self.capacity {
                guard.retain(|_, v| v.expires_at > now);
                if guard.len() >= self.capacity {
                    let mut oldest: Vec<(CacheKey, Instant)> = guard
                        .iter()
                        .map(|(k, v)| (k.clone(), v.inserted_at))
                        .collect();
                    oldest.sort_by_key(|(_, ts)| *ts);
                    let to_remove = (self.capacity / 10).max(1);
                    for (k, _) in oldest.into_iter().take(to_remove) {
                        guard.remove(&k);
                    }
                }
            }
            guard.insert(key, entry);
        }
        arc_hits
    }

    pub fn try_begin_flight(&self, key: &CacheKey) -> FlightState {
        if let Some(hits) = self.get(key) {
            return FlightState::Cached(hits);
        }

        let mut map = self.in_flight.lock().expect("in_flight mutex poisoned");
        if let Some(hits) = self.get(key) {
            return FlightState::Cached(hits);
        }

        if let Some(notify) = map.get(key) {
            FlightState::Wait(Arc::clone(notify))
        } else {
            let notify = Arc::new(Notify::new());
            map.insert(key.clone(), Arc::clone(&notify));
            FlightState::Leader(notify)
        }
    }

    pub fn finish_flight(&self, key: &CacheKey, notify: &Notify) {
        if let Ok(mut map) = self.in_flight.lock() {
            map.remove(key);
        }
        notify.notify_waiters();
    }
}

pub enum FlightState {
    Cached(Arc<Vec<SearchHit>>),
    Leader(Arc<Notify>),
    Wait(Arc<Notify>),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn caches_and_expires_entries() {
        let cache = EngineCache::new(Duration::from_millis(50), 16);
        let key = CacheKey {
            engine: "ddg".into(),
            query: "rust".into(),
            time_range: TimeRange::Any,
            page: 1,
        };
        assert!(cache.get(&key).is_none());
        cache.insert(key.clone(), vec![]);
        assert!(cache.get(&key).is_some());
        tokio::time::sleep(Duration::from_millis(70)).await;
        assert!(cache.get(&key).is_none());
    }
}
