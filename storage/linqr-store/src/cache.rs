use crate::plan::PhysicalTemplate;
pub use crate::plan::PlanCompiler;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// The default maximum number of artifact shapes retained by each cache.
const DEFAULT_CAPACITY: usize = 256;

/// A snapshot of one artifact cache. The counters are cumulative for this cache
/// instance, including lookups against a cache with zero capacity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArtifactCacheStats {
    pub capacity: usize,
    pub entries: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    /// Misses whose compiler returned an error.
    pub compile_failures: u64,
}

struct CacheEntry<A> {
    artifact: Arc<A>,
    last_used: u64,
}

struct CacheState<A> {
    entries: HashMap<Arc<PhysicalTemplate>, CacheEntry<A>>,
    stats: ArtifactCacheStats,
    clock: u64,
}

impl<A> Default for CacheState<A> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            stats: ArtifactCacheStats::default(),
            clock: 0,
        }
    }
}

/// Compiled artifacts keyed on the value-free template. Each instance retains
/// up to its configured number of shapes and evicts the least recently used
/// shape when a new one would exceed the capacity.
pub struct ArtifactCache<A> {
    capacity: usize,
    state: OnceLock<Mutex<CacheState<A>>>,
}

impl<A> ArtifactCache<A> {
    pub const fn new() -> Self {
        Self::with_capacity(DEFAULT_CAPACITY)
    }

    /// Sets the maximum number of retained shapes. Zero skips retention.
    pub const fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            state: OnceLock::new(),
        }
    }

    /// Returns the retained shape count and cumulative lookup activity.
    pub fn stats(&self) -> ArtifactCacheStats {
        let mut stats = ArtifactCacheStats {
            capacity: self.capacity,
            ..Default::default()
        };
        if let Some(state) = self.state.get() {
            let state = state.lock().unwrap();
            stats = ArtifactCacheStats {
                capacity: self.capacity,
                entries: state.entries.len(),
                ..state.stats
            };
        }
        stats
    }

    /// Returns the artifact and whether it was present when looked up. A miss
    /// compiles outside the lock, so concurrent misses can compile the same shape.
    /// All callers use the already-retained artifact if another caller inserts it first.
    pub fn get_or_compile<C: PlanCompiler<Artifact = A>>(
        &self,
        tpl: &PhysicalTemplate,
    ) -> Result<(Arc<A>, bool), C::Refusal> {
        let state = self.state.get_or_init(Default::default);
        {
            let mut state = state.lock().unwrap();
            state.clock += 1;
            let last_used = state.clock;
            if let Some(entry) = state.entries.get_mut(tpl) {
                entry.last_used = last_used;
                let artifact = entry.artifact.clone();
                state.stats.hits += 1;
                return Ok((artifact, true));
            }
            state.stats.misses += 1;
        }

        let compiled = match C::compile(tpl) {
            Ok(compiled) => Arc::new(compiled),
            Err(refusal) => {
                state.lock().unwrap().stats.compile_failures += 1;
                return Err(refusal);
            }
        };
        if self.capacity == 0 {
            return Ok((compiled, false));
        }

        let mut state = state.lock().unwrap();
        if let Some(entry) = state.entries.get(tpl) {
            return Ok((entry.artifact.clone(), false));
        }
        if state.entries.len() == self.capacity {
            let oldest = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(tpl, _)| tpl.clone())
                .expect("a full cache with positive capacity has entries");
            state.entries.remove(&oldest);
            state.stats.evictions += 1;
        }
        state.clock += 1;
        let last_used = state.clock;
        state.entries.insert(
            Arc::new(tpl.clone()),
            CacheEntry {
                artifact: compiled.clone(),
                last_used,
            },
        );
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
    use crate::plan::{lower_to_physical, Fetch, LogicalPlan, TerminalDemand};
    use linqr::Queryable;
    use linqr_fixture::Product;
    use std::io;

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
}
