//! Bounded thread-safe prepared decode cache with epoch invalidation.

use crate::{Codec, CodecError, DecodedQuery, Span};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    /// Canonical entity name, or empty string `""` for full-command `decode_command_hot`.
    entity: String,
    input: String,
    scope: Option<String>,
    epoch: u64,
}

#[derive(Default)]
struct CacheState {
    // Do not let a decode already in flight refill a cleared cache.
    generation: u64,
    entries: HashMap<CacheKey, Arc<DecodedQuery>>,
    order: VecDeque<CacheKey>,
}

/// Telemetry snapshot returned by [`HotCodecCache::stats`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HotCodecStats {
    /// Cached commands accepted by the requested operation.
    pub hits: u64,
    /// Lookups that required decoding, including rejected input.
    /// A rejected `parse_hot` / `parse_command_hot` cache hit increments neither `hits` nor `misses`.
    pub misses: u64,
    pub evictions: u64,
    pub entries: usize,
    pub capacity: usize,
    pub entities: usize,
    pub clauses: usize,
    pub hit_rate: f64,
}

/// Hot in-memory prepared decode cache wrapping an immutable [`Arc<Codec>`].
///
/// Entries are keyed by `(canonical_entity, scope, epoch, input)`. Calls without
/// a [scope](Self::scoped) have a separate key even from an empty scope. Bumping `epoch`
/// (for instance when host policy rotates) immediately bypasses stale entries
/// without needing a global lock pause. A `Codec` built with
/// `CodecBuilder::questions` freezes its offered fields at build time, so
/// rebuild the `Codec`/`Console` when column grants change.
pub struct HotCodecCache {
    codec: Arc<Codec>,
    capacity: usize,
    state: RwLock<CacheState>,
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
}

/// Borrowed view of a shared cache, partitioned by caller-defined scope and epoch.
/// This does not grant access or change the immutable codec's field catalog.
#[derive(Clone, Copy)]
pub struct ScopedCodecCache<'a> {
    cache: &'a HotCodecCache,
    scope_key: &'a str,
    epoch: u64,
}

impl ScopedCodecCache<'_> {
    /// Decode clauses for one entity, retaining registered host clauses.
    pub fn decode_for(&self, entity: &str, input: &str) -> Result<Arc<DecodedQuery>, CodecError> {
        self.cache
            .lookup_or_decode(Some(entity), input, Some(self.scope_key), self.epoch, false)
    }

    /// Decode a full command, retaining registered host clauses.
    pub fn decode(&self, input: &str) -> Result<Arc<DecodedQuery>, CodecError> {
        self.cache
            .lookup_or_decode(None, input, Some(self.scope_key), self.epoch, false)
    }

    /// Accept only relational clauses, including on cache hits.
    pub fn parse_for(&self, entity: &str, input: &str) -> Result<Arc<DecodedQuery>, CodecError> {
        self.cache
            .lookup_or_decode(Some(entity), input, Some(self.scope_key), self.epoch, true)
    }

    /// Accept only a relational command, including on cache hits.
    pub fn parse(&self, input: &str) -> Result<Arc<DecodedQuery>, CodecError> {
        self.cache
            .lookup_or_decode(None, input, Some(self.scope_key), self.epoch, true)
    }
}

impl HotCodecCache {
    /// Bind an opaque, non-secret partition key and the current policy/schema
    /// revision for this request. Never reuse a revision for different grants.
    /// All views share this cache's capacity, eviction order and counters.
    pub fn scoped<'a>(&'a self, scope_key: &'a str, epoch: u64) -> ScopedCodecCache<'a> {
        ScopedCodecCache {
            cache: self,
            scope_key,
            epoch,
        }
    }

    /// Recommended default cache capacity.
    pub const DEFAULT_CAPACITY: usize = 256;

    /// Wraps a [`Codec`] in a new bounded [`HotCodecCache`].
    pub fn new(codec: Codec, capacity: usize) -> Self {
        Self::from_arc(Arc::new(codec), capacity)
    }

    /// Wraps an existing [`Arc<Codec>`] in a new bounded [`HotCodecCache`].
    pub fn from_arc(codec: Arc<Codec>, capacity: usize) -> Self {
        Self {
            codec,
            capacity,
            state: RwLock::new(CacheState::default()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        }
    }

    /// Returns a reference to the underlying immutable [`Codec`].
    pub fn codec(&self) -> &Codec {
        &self.codec
    }

    /// Returns a cloned [`Arc<Codec>`] handle.
    pub fn codec_arc(&self) -> Arc<Codec> {
        Arc::clone(&self.codec)
    }

    /// Parse a cached relational query for an entity, rejecting host clauses on hits too.
    pub fn parse_hot(
        &self,
        entity: &str,
        input: &str,
        epoch: u64,
    ) -> Result<Arc<DecodedQuery>, CodecError> {
        self.lookup_or_decode(Some(entity), input, None, epoch, true)
    }

    /// Parse a cached relational command including its entity name.
    pub fn parse_command_hot(
        &self,
        input: &str,
        epoch: u64,
    ) -> Result<Arc<DecodedQuery>, CodecError> {
        self.lookup_or_decode(None, input, None, epoch, true)
    }

    /// Decodes a query targeting `entity` (canonical name or alias) under the
    /// given `epoch`, returning a cached `Arc<DecodedQuery>` on hit.
    pub fn decode_hot(
        &self,
        entity: &str,
        input: &str,
        epoch: u64,
    ) -> Result<Arc<DecodedQuery>, CodecError> {
        self.lookup_or_decode(Some(entity), input, None, epoch, false)
    }

    /// Decodes a full command string (first token = entity name/alias) under
    /// the given `epoch`, returning a cached `Arc<DecodedQuery>` on hit.
    pub fn decode_command_hot(
        &self,
        input: &str,
        epoch: u64,
    ) -> Result<Arc<DecodedQuery>, CodecError> {
        self.lookup_or_decode(None, input, None, epoch, false)
    }

    fn lookup_or_decode(
        &self,
        entity: Option<&str>,
        input: &str,
        scope: Option<&str>,
        epoch: u64,
        require_relational: bool,
    ) -> Result<Arc<DecodedQuery>, CodecError> {
        let entry = entity
            .map(|name| self.codec.resolve_entity_entry(name, Span::new(0, 0)))
            .transpose()
            .inspect_err(|_| {
                self.misses.fetch_add(1, Ordering::Relaxed);
            })?;
        let key = CacheKey {
            entity: entry.map(|e| e.name.clone()).unwrap_or_default(),
            input: input.to_owned(),
            scope: scope.map(str::to_owned),
            epoch,
        };
        let generation = if self.capacity > 0 {
            let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = guard.entries.get(&key) {
                if require_relational {
                    hit.require_relational(input.len())?;
                }
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(Arc::clone(hit));
            }
            guard.generation
        } else {
            0
        };

        self.misses.fetch_add(1, Ordering::Relaxed);
        let decoded = match entry {
            Some(entry) => self.codec.decode_entry(entry, input)?,
            None => self.codec.decode(input)?,
        };
        if require_relational {
            decoded.require_relational(input.len())?;
        }
        Ok(self.insert(key, Arc::new(decoded), generation))
    }

    /// Clears all cached entries without resetting telemetry counters.
    pub fn clear(&self) {
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        guard.generation = guard.generation.wrapping_add(1);
        guard.entries.clear();
        guard.order.clear();
    }

    /// Returns a snapshot of cache hit/miss/eviction telemetry and dialect counts.
    pub fn stats(&self) -> HotCodecStats {
        let hits = self.hits.load(Ordering::Relaxed);
        let misses = self.misses.load(Ordering::Relaxed);
        let evictions = self.evictions.load(Ordering::Relaxed);
        let entries = self
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len();
        let total = hits + misses;
        let hit_rate = if total == 0 {
            0.0
        } else {
            hits as f64 / total as f64
        };
        HotCodecStats {
            hits,
            misses,
            evictions,
            entries,
            capacity: self.capacity,
            entities: self.codec.entity_count(),
            clauses: self.codec.clause_count(),
            hit_rate,
        }
    }

    fn insert(
        &self,
        key: CacheKey,
        value: Arc<DecodedQuery>,
        generation: u64,
    ) -> Arc<DecodedQuery> {
        if self.capacity == 0 {
            return value;
        }
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        if guard.generation != generation {
            return value;
        }
        if let Some(hit) = guard.entries.get(&key) {
            return Arc::clone(hit);
        }
        while guard.entries.len() >= self.capacity {
            if let Some(oldest) = guard.order.pop_front() {
                if guard.entries.remove(&oldest).is_some() {
                    self.evictions.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                break;
            }
        }
        guard.order.push_back(key.clone());
        guard.entries.insert(key, Arc::clone(&value));
        value
    }
}
