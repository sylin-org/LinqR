//! Lock-striped LRU cache for compiled physical artifacts.

use crate::plan::PhysicalTemplate;
pub use crate::plan::PlanCompiler;
use std::any::TypeId;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

/// The default maximum number of artifact shapes retained by each cache.
const DEFAULT_CAPACITY: usize = 512;

/// Number of lock-striped shards when capacity is at least `SHARD_COUNT`.
const SHARD_COUNT: usize = 16;

/// A snapshot of one artifact cache. The counters are cumulative for this cache
/// instance, including lookups against a cache with zero capacity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArtifactCacheStats {
    /// Maximum number of retained artifact shapes.
    pub capacity: usize,
    /// Number of artifact shapes currently retained in the cache.
    pub entries: usize,
    /// Cumulative number of cache hits.
    pub hits: u64,
    /// Cumulative number of cache misses.
    pub misses: u64,
    /// Cumulative number of entries evicted to make room for new shapes.
    pub evictions: u64,
    /// Misses whose compiler returned an error.
    pub compile_failures: u64,
}

struct CacheEntry<A> {
    compiler: TypeId,
    hash: u64,
    template: Arc<PhysicalTemplate>,
    artifact: Arc<A>,
    last_used: AtomicU64,
}

struct ShardState<A> {
    /// Open-addressed / linear-bucketed entries per shard (typical shard size <= 32).
    /// Hash equality is checked first with a single `u64` comparison before structural `Eq`,
    /// and hashing itself is performed once outside the shard lock.
    entries: Vec<CacheEntry<A>>,
    capacity: usize,
}

impl<A> ShardState<A> {
    fn new(capacity: usize) -> Self {
        Self {
            entries: Vec::new(),
            capacity,
        }
    }

    fn find(&self, hash: u64, compiler: TypeId, tpl: &PhysicalTemplate) -> Option<&CacheEntry<A>> {
        self.entries
            .iter()
            .find(|e| e.hash == hash && e.compiler == compiler && *e.template == *tpl)
    }
}

fn hash_template(compiler: TypeId, tpl: &PhysicalTemplate) -> u64 {
    let mut hasher = DefaultHasher::new();
    compiler.hash(&mut hasher);
    tpl.hash(&mut hasher);
    hasher.finish()
}

/// Compiled artifacts keyed on compiler identity and the value-free template.
///
/// Uses lock-striped [`RwLock`] shards with [`AtomicU64`] recency/hit counters and
/// pre-computed template hashes outside the lock, so concurrent cache hits acquire
/// only a shared read lock with zero writer contention.
pub struct ArtifactCache<A> {
    capacity: usize,
    shards: OnceLock<Box<[RwLock<ShardState<A>>]>>,
    clock: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
    compile_failures: AtomicU64,
}

impl<A> ArtifactCache<A> {
    /// Creates an artifact cache with the default capacity.
    pub const fn new() -> Self {
        Self::with_capacity(DEFAULT_CAPACITY)
    }

    /// Sets the maximum number of retained shapes. Zero skips retention.
    pub const fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            shards: OnceLock::new(),
            clock: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            compile_failures: AtomicU64::new(0),
        }
    }

    fn init_shards(&self) -> &[RwLock<ShardState<A>>] {
        self.shards.get_or_init(|| {
            if self.capacity == 0 {
                return Vec::new().into_boxed_slice();
            }
            let n = if self.capacity >= SHARD_COUNT {
                SHARD_COUNT
            } else {
                1
            };
            let base = self.capacity / n;
            let rem = self.capacity % n;
            (0..n)
                .map(|i| RwLock::new(ShardState::new(base + usize::from(i < rem))))
                .collect::<Vec<_>>()
                .into_boxed_slice()
        })
    }

    /// Returns the retained shape count and cumulative lookup activity.
    pub fn stats(&self) -> ArtifactCacheStats {
        let entries = self.shards.get().map_or(0, |shards| {
            shards
                .iter()
                .map(|s| {
                    s.read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .entries
                        .len()
                })
                .sum()
        });
        ArtifactCacheStats {
            capacity: self.capacity,
            entries,
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            compile_failures: self.compile_failures.load(Ordering::Relaxed),
        }
    }

    /// Returns the artifact and whether it was present when looked up. A miss
    /// compiles outside the lock, so concurrent misses can compile the same shape.
    /// All callers use the already-retained artifact if another caller inserts it first.
    pub fn get_or_compile<C: PlanCompiler<Artifact = A> + 'static>(
        &self,
        tpl: &PhysicalTemplate,
    ) -> Result<(Arc<A>, bool), C::Refusal> {
        if self.capacity == 0 {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return match C::compile(tpl) {
                Ok(compiled) => Ok((Arc::new(compiled), false)),
                Err(refusal) => {
                    self.compile_failures.fetch_add(1, Ordering::Relaxed);
                    Err(refusal)
                }
            };
        }

        // Compute structural hash once outside all locks.
        let compiler = TypeId::of::<C>();
        let hash = hash_template(compiler, tpl);
        let shards = self.init_shards();
        let shard = &shards[(hash as usize) % shards.len()];

        // Fast path: shared read lock only.
        {
            let guard = shard
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = guard.find(hash, compiler, tpl) {
                let tick = self.clock.fetch_add(1, Ordering::Relaxed) + 1;
                entry.last_used.store(tick, Ordering::Relaxed);
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok((Arc::clone(&entry.artifact), true));
            }
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        let compiled = match C::compile(tpl) {
            Ok(compiled) => Arc::new(compiled),
            Err(refusal) => {
                self.compile_failures.fetch_add(1, Ordering::Relaxed);
                return Err(refusal);
            }
        };

        let mut guard = shard
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.find(hash, compiler, tpl) {
            return Ok((Arc::clone(&entry.artifact), false));
        }
        if guard.entries.len() == guard.capacity
            && let Some((oldest_idx, _)) = guard
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| entry.last_used.load(Ordering::Relaxed))
        {
            guard.entries.swap_remove(oldest_idx);
            self.evictions.fetch_add(1, Ordering::Relaxed);
        }
        let tick = self.clock.fetch_add(1, Ordering::Relaxed) + 1;
        guard.entries.push(CacheEntry {
            compiler,
            hash,
            template: Arc::new(tpl.clone()),
            artifact: Arc::clone(&compiled),
            last_used: AtomicU64::new(tick),
        });
        Ok((compiled, false))
    }
}

impl<A> Default for ArtifactCache<A> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{Fetch, LogicalPlan, TerminalDemand, lower_to_physical};
    use linqr::Queryable;
    use linqr_fixture::Product;
    use std::io;

    #[test]
    fn compiler_identity_separates_equal_artifact_types() {
        struct CompilerA;
        struct CompilerB;
        impl PlanCompiler for CompilerA {
            type Artifact = String;
            type Refusal = io::Error;
            fn compile(_: &PhysicalTemplate) -> Result<String, io::Error> {
                Ok("A".into())
            }
        }
        impl PlanCompiler for CompilerB {
            type Artifact = String;
            type Refusal = io::Error;
            fn compile(_: &PhysicalTemplate) -> Result<String, io::Error> {
                Ok("B".into())
            }
        }
        let tpl = template(&Product::plan(), Fetch::All);
        let cache = ArtifactCache::new();
        for hit in [false, true] {
            let (a, h) = cache.get_or_compile::<CompilerA>(&tpl).unwrap();
            assert_eq!((a.as_str(), h), ("A", hit));
            let (b, h) = cache.get_or_compile::<CompilerB>(&tpl).unwrap();
            assert_eq!((b.as_str(), h), ("B", hit));
        }
    }

    struct Compiler;

    impl PlanCompiler for Compiler {
        type Artifact = TerminalDemand;
        type Refusal = io::Error;

        fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal> {
            match &template.demand {
                TerminalDemand::Exists => Err(io::Error::other("refused shape")),
                demand => Ok(demand.clone()),
            }
        }
    }

    fn template(plan: &LogicalPlan<Product>, fetch: Fetch) -> PhysicalTemplate {
        lower_to_physical(None, plan, fetch).unwrap().0
    }

    #[test]
    fn retention_and_metrics_track_hits_evictions_and_compile_failures() {
        let cache = ArtifactCache::with_capacity(2);
        let rows = template(&Product::plan(), Fetch::All);
        let count = template(Product::plan().count().plan(), Fetch::All);
        let first = template(&Product::plan(), Fetch::First);
        let exists = template(Product::plan().exists().plan(), Fetch::All);

        let (retained_rows, hit) = cache.get_or_compile::<Compiler>(&rows).unwrap();
        assert!(!hit);
        let (old_count, _) = cache.get_or_compile::<Compiler>(&count).unwrap();
        let (recent_rows, hit) = cache.get_or_compile::<Compiler>(&rows).unwrap();
        assert!(hit && Arc::ptr_eq(&retained_rows, &recent_rows));

        assert!(cache.get_or_compile::<Compiler>(&exists).is_err());
        assert_eq!(
            cache.stats(),
            ArtifactCacheStats {
                capacity: 2,
                entries: 2,
                hits: 1,
                misses: 3,
                evictions: 0,
                compile_failures: 1,
            }
        );

        let (_, hit) = cache.get_or_compile::<Compiler>(&first).unwrap();
        assert!(!hit);
        assert!(cache.get_or_compile::<Compiler>(&rows).unwrap().1);
        let (new_count, hit) = cache.get_or_compile::<Compiler>(&count).unwrap();
        assert!(!hit && !Arc::ptr_eq(&old_count, &new_count));
        assert_eq!(*old_count, TerminalDemand::Count);
        assert_eq!(
            cache.stats(),
            ArtifactCacheStats {
                capacity: 2,
                entries: 2,
                hits: 2,
                misses: 5,
                evictions: 2,
                compile_failures: 1,
            }
        );
    }

    #[test]
    fn zero_capacity_records_every_lookup_without_retaining_artifacts() {
        let cache = ArtifactCache::with_capacity(0);
        let tpl = template(Product::plan().count().plan(), Fetch::All);
        for _ in 0..2 {
            assert!(!cache.get_or_compile::<Compiler>(&tpl).unwrap().1);
        }
        assert_eq!(
            cache.stats(),
            ArtifactCacheStats {
                misses: 2,
                ..Default::default()
            }
        );
    }

    #[test]
    fn sharded_cache_handles_16_concurrent_readers_with_exact_metrics() {
        let cache = Arc::new(ArtifactCache::with_capacity(64));
        let templates = Arc::new(vec![
            template(&Product::plan(), Fetch::All),
            template(Product::plan().count().plan(), Fetch::All),
            template(&Product::plan(), Fetch::First),
        ]);
        // Warm all 3 templates once.
        for tpl in templates.iter() {
            let (_, hit) = cache.get_or_compile::<Compiler>(tpl).unwrap();
            assert!(!hit);
        }
        let mut handles = Vec::new();
        for _ in 0..16 {
            let cache = Arc::clone(&cache);
            let templates = Arc::clone(&templates);
            handles.push(std::thread::spawn(move || {
                for _ in 0..100 {
                    for tpl in templates.iter() {
                        let (_, hit) = cache.get_or_compile::<Compiler>(tpl).unwrap();
                        assert!(hit);
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let stats = cache.stats();
        assert_eq!(stats.entries, 3);
        assert_eq!(stats.misses, 3);
        assert_eq!(stats.hits, 16 * 100 * 3);
        assert_eq!(stats.evictions, 0);
    }
}
