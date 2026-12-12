//! Fork: the node's Cache API store, behind `caches.default` and
//! `caches.open()` (`js/cache.js`). One in-memory map per process, bounded
//! by `CELLD_CACHE_MB` (0, the default, keeps upstream's always-miss cache);
//! the least recently used entry goes first. An entry belongs to one script
//! and one cache name, so a Worker never reads another's entries, and a
//! Dynamic Worker (`__loader:<id>`) has its own. The harness decides what is
//! cacheable and for how long; this module only keeps bytes until they
//! expire or are evicted. Nothing is shared between nodes, as Cloudflare's
//! cache is per data center.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::asyncrt;

pub const SIZE_VARIABLE: &str = "CELLD_CACHE_MB";
const MAX_MB: u64 = 16_384;

struct Entry {
    meta: Arc<str>,
    body: Arc<[u8]>,
    expires_ms: u64,
    tick: u64,
    size: u64,
}

struct Store {
    capacity: u64,
    bytes: u64,
    next_tick: u64,
    entries: HashMap<String, Entry>,
    order: BTreeMap<u64, String>,
}

static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
static STORED: AtomicU64 = AtomicU64::new(0);
static EVICTED: AtomicU64 = AtomicU64::new(0);

fn parse_mb(raw: Option<&str>) -> anyhow::Result<u64> {
    let Some(raw) = raw else {
        return Ok(0);
    };
    let mb: u64 = raw
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("{SIZE_VARIABLE} must be a whole number of MiB"))?;
    anyhow::ensure!(mb <= MAX_MB, "{SIZE_VARIABLE} must be at most {MAX_MB}");
    Ok(mb)
}

/// Checked at start with the other variables, so a bad value stops the node.
pub fn validate() -> anyhow::Result<()> {
    parse_mb(std::env::var(SIZE_VARIABLE).ok().as_deref()).map(|_| ())
}

fn store() -> &'static Mutex<Store> {
    static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
    STORE.get_or_init(|| {
        let mb = parse_mb(std::env::var(SIZE_VARIABLE).ok().as_deref()).unwrap_or(0);
        Mutex::new(Store::new(mb << 20))
    })
}

impl Store {
    fn new(capacity: u64) -> Self {
        Self {
            capacity,
            bytes: 0,
            next_tick: 0,
            entries: HashMap::new(),
            order: BTreeMap::new(),
        }
    }

    fn remove(&mut self, key: &str) -> bool {
        let Some(entry) = self.entries.remove(key) else {
            return false;
        };
        self.order.remove(&entry.tick);
        self.bytes -= entry.size;
        true
    }

    fn touch(&mut self, key: &str) {
        let tick = self.next_tick;
        self.next_tick += 1;
        if let Some(entry) = self.entries.get_mut(key) {
            self.order.remove(&entry.tick);
            entry.tick = tick;
            self.order.insert(tick, key.to_string());
        }
    }

    /// An entry larger than a quarter of the store is not kept, so one
    /// response cannot empty the cache of every other.
    fn put(&mut self, key: String, meta: &str, body: Vec<u8>, ttl_ms: u64, now: u64) -> bool {
        let size = (key.len() + meta.len() + body.len()) as u64;
        self.remove(&key);
        if ttl_ms == 0 || self.capacity == 0 || size > self.capacity / 4 {
            return false;
        }
        while self.bytes + size > self.capacity {
            let Some((_, oldest)) = self.order.pop_first() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest) {
                self.bytes -= entry.size;
                EVICTED.fetch_add(1, Ordering::Relaxed);
            }
        }
        let tick = self.next_tick;
        self.next_tick += 1;
        self.order.insert(tick, key.clone());
        self.bytes += size;
        self.entries.insert(
            key,
            Entry {
                meta: Arc::from(meta),
                body: Arc::from(body),
                expires_ms: now.saturating_add(ttl_ms),
                tick,
                size,
            },
        );
        true
    }

    fn get(&mut self, key: &str, now: u64) -> Option<(Arc<str>, Arc<[u8]>, u64)> {
        let entry = self.entries.get(key)?;
        if entry.expires_ms <= now {
            self.remove(key);
            return None;
        }
        let found = (
            entry.meta.clone(),
            entry.body.clone(),
            entry.expires_ms - now,
        );
        self.touch(key);
        Some(found)
    }
}

fn key(script: &str, cache: &str, url: &str) -> String {
    format!("{script}\n{cache}\n{url}")
}

/// Whether the node keeps a cache at all.
pub fn enabled() -> bool {
    store().lock().unwrap().capacity > 0
}

pub fn put(script: &str, cache: &str, url: &str, meta: &str, body: Vec<u8>, ttl_ms: u64) -> bool {
    let stored = store().lock().unwrap().put(
        key(script, cache, url),
        meta,
        body,
        ttl_ms,
        asyncrt::mono_ms(),
    );
    if stored {
        STORED.fetch_add(1, Ordering::Relaxed);
    }
    stored
}

/// The entry's metadata, its body and its remaining lifetime in ms.
pub fn get(script: &str, cache: &str, url: &str) -> Option<(Arc<str>, Arc<[u8]>, u64)> {
    let found = store()
        .lock()
        .unwrap()
        .get(&key(script, cache, url), asyncrt::mono_ms());
    if found.is_some() {
        HITS.fetch_add(1, Ordering::Relaxed);
    } else {
        MISSES.fetch_add(1, Ordering::Relaxed);
    }
    found
}

pub fn delete(script: &str, cache: &str, url: &str) -> bool {
    let mut store = store().lock().unwrap();
    let key = key(script, cache, url);
    let live = store
        .entries
        .get(&key)
        .is_some_and(|entry| entry.expires_ms > asyncrt::mono_ms());
    store.remove(&key) && live
}

/// For `/state`.
pub fn state_json() -> serde_json::Value {
    let store = store().lock().unwrap();
    serde_json::json!({
        "capacity_bytes": store.capacity,
        "bytes": store.bytes,
        "entries": store.entries.len(),
        "hits": HITS.load(Ordering::Relaxed),
        "misses": MISSES.load(Ordering::Relaxed),
        "stored": STORED.load(Ordering::Relaxed),
        "evicted": EVICTED.load(Ordering::Relaxed),
    })
}

#[cfg(test)]
mod tests {
    use super::{parse_mb, Store};

    #[test]
    fn size_setting() {
        assert_eq!(parse_mb(None).unwrap(), 0);
        assert_eq!(parse_mb(Some("64")).unwrap(), 64);
        assert!(parse_mb(Some("x")).is_err());
        assert!(parse_mb(Some("99999")).is_err());
    }

    #[test]
    fn expiry_eviction_and_bounds() {
        let mut store = Store::new(1000);
        // Off, zero lifetime and oversized entries are not kept.
        assert!(!Store::new(0).put("a".into(), "", vec![1], 10, 0));
        assert!(!store.put("a".into(), "", vec![1], 0, 0));
        assert!(!store.put("big".into(), "", vec![0; 251], 10, 0));
        // An entry lives until its lifetime ends.
        assert!(store.put("a".into(), "m", vec![0; 200], 100, 0));
        assert_eq!(store.get("a", 99).unwrap().2, 1);
        assert!(store.get("a", 100).is_none());
        assert_eq!(store.bytes, 0);
        // The least recently used entry goes first.
        assert!(store.put("a".into(), "", vec![0; 240], 1000, 0));
        assert!(store.put("b".into(), "", vec![0; 240], 1000, 0));
        assert!(store.put("c".into(), "", vec![0; 240], 1000, 0));
        assert!(store.put("d".into(), "", vec![0; 240], 1000, 0));
        assert!(store.get("a", 1).is_some());
        assert!(store.put("e".into(), "", vec![0; 240], 1000, 0));
        assert!(store.get("a", 1).is_some());
        assert!(store.get("b", 1).is_none());
        assert!(store.bytes <= 1000);
        // A put replaces the entry under its key.
        assert!(store.put("a".into(), "new", vec![], 1000, 0));
        assert_eq!(&*store.get("a", 1).unwrap().0, "new");
        assert!(store.remove("a"));
        assert!(!store.remove("a"));
    }
}
