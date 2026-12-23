//! Complete keyed snapshot reconciliation and signal-driven keyed subscriptions.
//!
//! Unlike rolling [`Feed::changes`](crate::Feed::changes) (append-only arrival streams) and
//! whole-answer [`Changes`](crate::Changes) (scalar/aggregate answer comparisons),
//! [`KeyedChanges`] compares successive *complete* keyed answers and emits:
//!
//! 1. One [`KeyedChange::Baseline`] (in ascending key order, including an empty baseline), then
//! 2. Zero or more atomic [`KeyedChange::Batch`] items, each carrying `Delta::Exited` entries
//!    first in ascending key order followed by `Delta::Entered` and `Delta::Modified` entries in
//!    ascending key order.
//!
//! Unchanged refreshes are suppressed after validating capacity, key uniqueness, and optional
//! monotonic revision numbers. Incomplete, duplicate-key, overflowing, stale-revision, or failed
//! refreshes terminate with a single [`KeyedError`] and never emit partial deltas or false exits.

use crate::changes::{Deliveries, RefreshPolicy, SignalRefresh, transition};
use futures_core::Stream;
use futures_util::TryFutureExt;
use linqr::exec::{AllOp, ExecAsync};
use linqr::ir::{Delta, LogicalStage};
use linqr::prelude::*;
use linqr::query::StagedMode;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt;
use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::task::{Context, Poll};

/// One authoritative, complete keyed snapshot returned by a source refresh within the caller's
/// scope.
///
/// Constructing a `CompleteSnapshot` is the **host's assertion** that `rows` contains every
/// matching row visible under the active scope and projection—never a truncated page, partial
/// subtree, or capped prefix. Partial reads cannot establish deletions because missing keys would
/// be misclassified as [`Delta::Exited`].
///
/// ## Revision semantics
///
/// `revision` is an optional **nondecreasing monotonic hint** for complete current state (not an
/// immutable snapshot identity and not proof of complete intermediate event history):
///
/// - A regression (`observed < previous`) is refused with [`KeyedError::StaleRevision`] and emits
///   zero partial deltas.
/// - Equal revisions (`5 -> 5`) with changed visible values are accepted and reconciled.
/// - Forward gaps (`5 -> 8`) are accepted as complete current state; intermediate transitions
///   between `5` and `8` are not reconstructed.
/// - Across mixed tagged/untagged sequences (`Some(5) -> None -> Some(obs)`), the last accepted
///   revision (`5`) is retained so a later regression (`obs < 5`) is still refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompleteSnapshot<K, V> {
    pub rows: Vec<(K, V)>,
    /// Optional nondecreasing monotonic source revision hint.
    pub revision: Option<u64>,
}

impl<K, V> CompleteSnapshot<K, V> {
    /// Creates a complete snapshot with no revision metadata.
    pub fn new(rows: Vec<(K, V)>) -> Self {
        Self {
            rows,
            revision: None,
        }
    }

    /// Creates a complete snapshot tagged with a monotonic source revision.
    pub fn with_revision(rows: Vec<(K, V)>, revision: u64) -> Self {
        Self {
            rows,
            revision: Some(revision),
        }
    }
}

impl<K, V> From<Vec<(K, V)>> for CompleteSnapshot<K, V> {
    fn from(rows: Vec<(K, V)>) -> Self {
        Self::new(rows)
    }
}

/// Output delivered by [`KeyedChanges`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyedChange<K, V> {
    /// Initial complete keyed answer in ascending key order (may be empty).
    Baseline(Vec<(K, V)>),
    /// Atomic, non-empty diff from the previous accepted snapshot to the next one.
    ///
    /// Exits appear first in ascending key order, followed by entries and modifications in
    /// ascending key order.
    Batch(Vec<Delta<(K, V)>>),
}

impl<K, V> KeyedChange<K, V> {
    /// Returns `true` when this item is the initial [`KeyedChange::Baseline`].
    pub fn is_baseline(&self) -> bool {
        matches!(self, Self::Baseline(_))
    }

    /// Returns `true` when this item is an incremental [`KeyedChange::Batch`].
    pub fn is_batch(&self) -> bool {
        matches!(self, Self::Batch(_))
    }

    /// Applies this baseline or atomic batch to a materialized keyed map `state`.
    pub fn apply(&self, state: &mut BTreeMap<K, V>)
    where
        K: Ord + Clone,
        V: Clone,
    {
        match self {
            Self::Baseline(rows) => {
                state.clear();
                for (k, v) in rows {
                    state.insert(k.clone(), v.clone());
                }
            }
            Self::Batch(deltas) => {
                for delta in deltas {
                    match delta {
                        Delta::Exited((k, _)) => {
                            state.remove(k);
                        }
                        Delta::Entered((k, v)) => {
                            state.insert(k.clone(), v.clone());
                        }
                        Delta::Modified { after: (k, v), .. } => {
                            state.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
        }
    }
}

/// Failure produced by keyed snapshot reconciliation or [`KeyedChanges`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyedError<E> {
    /// The underlying snapshot read or authorization check failed.
    Source(E),
    /// Two rows in the same complete snapshot carried the same key.
    DuplicateKey,
    /// A snapshot exceeded the configured complete-snapshot capacity limit.
    CapacityExceeded { max_rows: usize },
    /// A snapshot carried a revision lower than the previously accepted snapshot.
    StaleRevision { previous: u64, observed: u64 },
    /// The supplied plan contains a stage that does not define a complete keyed snapshot.
    UnsupportedPlan(&'static str),
}

impl<E> KeyedError<E> {
    /// Maps the underlying source error while preserving all reconciliation error variants.
    pub fn map_source<F, E2>(self, f: F) -> KeyedError<E2>
    where
        F: FnOnce(E) -> E2,
    {
        match self {
            Self::Source(err) => KeyedError::Source(f(err)),
            Self::DuplicateKey => KeyedError::DuplicateKey,
            Self::CapacityExceeded { max_rows } => KeyedError::CapacityExceeded { max_rows },
            Self::StaleRevision { previous, observed } => {
                KeyedError::StaleRevision { previous, observed }
            }
            Self::UnsupportedPlan(stage) => KeyedError::UnsupportedPlan(stage),
        }
    }
}

impl KeyedError<Infallible> {
    /// Widens a pure snapshot-validation error into any caller-chosen source error type `E`.
    pub fn into_error<E>(self) -> KeyedError<E> {
        self.map_source(|never| match never {})
    }
}

impl<E: fmt::Display> fmt::Display for KeyedError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(err) => err.fmt(f),
            Self::DuplicateKey => f.write_str("complete keyed snapshot contained a duplicate key"),
            Self::CapacityExceeded { max_rows } => write!(
                f,
                "complete keyed snapshot exceeded the capacity limit of {max_rows} rows"
            ),
            Self::StaleRevision { previous, observed } => write!(
                f,
                "stale keyed snapshot revision {observed} is older than accepted revision {previous}"
            ),
            Self::UnsupportedPlan(stage) => write!(
                f,
                "keyed snapshot subscriptions do not support `{stage}` stages"
            ),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for KeyedError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(err) => Some(err),
            Self::DuplicateKey
            | Self::CapacityExceeded { .. }
            | Self::StaleRevision { .. }
            | Self::UnsupportedPlan(_) => None,
        }
    }
}

/// Validates capacity and key uniqueness for a single complete snapshot, returning its
/// canonical ascending-key map.
///
/// Uses [`Infallible`] as the source error type so callers never need to supply a dummy error
/// type parameter.
pub fn validate_keyed_snapshot<K, V>(
    incoming: Vec<(K, V)>,
    max_rows: usize,
) -> Result<BTreeMap<K, V>, KeyedError<Infallible>>
where
    K: Ord,
{
    Ok(ordered_snapshot(incoming, max_rows)?.into_iter().collect())
}

fn ordered_snapshot<K: Ord, V>(
    mut incoming: Vec<(K, V)>,
    max_rows: usize,
) -> Result<Vec<(K, V)>, KeyedError<Infallible>> {
    if incoming.len() > max_rows {
        return Err(KeyedError::CapacityExceeded { max_rows });
    }
    incoming.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    if incoming.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(KeyedError::DuplicateKey);
    }
    Ok(incoming)
}

/// Pure synchronous reconciler comparing a previous complete keyed state against a new complete
/// keyed snapshot.
///
/// Capacity (`<= max_rows`) and key uniqueness are validated before comparing against `previous`.
/// Returned deltas are deterministic: all [`Delta::Exited`] entries in ascending key order come
/// first, followed by [`Delta::Entered`] and [`Delta::Modified`] entries in ascending key order.
/// When visible state is unchanged, the returned delta vector is empty.
pub fn reconcile_keyed<K, V>(
    previous: &BTreeMap<K, V>,
    incoming: Vec<(K, V)>,
    max_rows: usize,
) -> Result<(BTreeMap<K, V>, Vec<Delta<(K, V)>>), KeyedError<Infallible>>
where
    K: Ord + Clone,
    V: PartialEq + Clone,
{
    let rows = ordered_snapshot(incoming, max_rows)?;
    let deltas = snapshot_deltas(previous, &rows, |_| {});
    Ok((rows.into_iter().collect(), deltas))
}

// One linear merge for both APIs. The stateful caller also needs the positions
// of changed rows so it can move their values into the retained map.
fn snapshot_deltas<K: Ord + Clone, V: PartialEq + Clone>(
    previous: &BTreeMap<K, V>,
    rows: &[(K, V)],
    mut upsert: impl FnMut(usize),
) -> Vec<Delta<(K, V)>> {
    let mut old = previous.iter().peekable();
    let mut exits = Vec::new();
    let mut changes = Vec::new();
    for (i, (key, value)) in rows.iter().enumerate() {
        while let Some((k, v)) = old.next_if(|(k, _)| *k < key) {
            exits.push(Delta::Exited((k.clone(), v.clone())));
        }
        if let Some((k, v)) = old.next_if(|(k, _)| *k == key) {
            if transition(Some(v), Some(value)).is_none() {
                continue;
            }
            changes.push(Delta::Modified {
                before: (k.clone(), v.clone()),
                after: (key.clone(), value.clone()),
            });
        } else {
            changes.push(Delta::Entered((key.clone(), value.clone())));
        }
        upsert(i);
    }
    exits.extend(old.map(|(k, v)| Delta::Exited((k.clone(), v.clone()))));
    exits.extend(changes);
    exits
}

fn reconcile_keyed_in_place<K: Ord + Clone, V: PartialEq + Clone>(
    state: &mut BTreeMap<K, V>,
    incoming: Vec<(K, V)>,
    max_rows: usize,
) -> Result<Vec<Delta<(K, V)>>, KeyedError<Infallible>> {
    let mut rows = ordered_snapshot(incoming, max_rows)?;
    let mut upserts = Vec::new();
    let deltas = snapshot_deltas(state, &rows, |i| upserts.push(i));
    if deltas.is_empty() {
        return Ok(deltas);
    }
    if deltas.len().saturating_mul(4) < state.len() {
        for change in &deltas {
            let Delta::Exited((key, _)) = change else {
                break;
            };
            state.remove(key);
        }
        // Taking higher positions first keeps all remaining positions valid.
        for i in upserts.into_iter().rev() {
            let (key, value) = rows.swap_remove(i);
            state.insert(key, value);
        }
    } else {
        *state = rows.into_iter().collect();
    }
    Ok(deltas)
}

/// One incremental CDC operation against a keyed subscription's visible state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyedCdcOp<K, V> {
    /// A row entered the authorized visible result with key `K` and visible value `V`.
    Entered(K, V),
    /// A row with key `K` left the authorized visible result.
    Exited(K),
    /// A row remained in the authorized visible result (possibly changing its key or visible fields).
    Modified {
        before_key: K,
        after_key: K,
        after_value: V,
    },
}

/// Outcome of applying an incremental CDC batch to [`KeyedCdcState`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyedCdcOutcome<K, V> {
    /// Visible keyed state did not change (hidden-field update or self-cancelling batch).
    Unchanged,
    /// Atomic visible batch matching the exact M2 full-refresh semantics.
    Batch(KeyedChange<K, V>),
    /// Incremental history was missing or out of sequence (`observed > expected`, or no revisioned
    /// baseline was installed). Incremental state has been discarded; the host must supply a
    /// fresh complete baseline via [`KeyedCdcState::reset_baseline`].
    HistoryLost { expected: u64, observed: u64 },
}

/// Per-subscription state for complete snapshots and trusted, ordered CDC batches.
///
/// Both inputs update one visible map. Use [`Self::apply_snapshot`] for complete
/// answers and [`Self::apply_cdc_batch`] for consecutive revisions. Changing
/// inputs preserves the listener's baseline. Start a new state when the query,
/// projection or authority changes. Never compare across permission boundaries.
#[derive(Clone, Debug)]
pub struct KeyedCdcState<K, V> {
    state: Option<BTreeMap<K, V>>,
    // An untagged snapshot preserves the stale-read check, but cannot anchor CDC.
    watermark: Option<u64>,
    tagged: bool,
    max_rows: usize,
}

impl<K, V> KeyedCdcState<K, V>
where
    K: Ord + Clone,
    V: PartialEq + Clone,
{
    /// Creates an uninitialized subscription bounded by `max_rows`.
    pub fn new(max_rows: usize) -> Self {
        Self {
            state: None,
            watermark: None,
            tagged: false,
            max_rows,
        }
    }

    /// Returns `true` when a validated baseline is currently installed.
    pub fn has_baseline(&self) -> bool {
        self.state.is_some()
    }

    /// Revision of the current view. An untagged snapshot returns this to `None`
    /// but retains the previous revision as a lower bound on future snapshots.
    pub fn last_revision(&self) -> Option<u64> {
        self.watermark.filter(|_| self.tagged)
    }

    /// Number of currently tracked visible rows.
    pub fn len(&self) -> usize {
        self.state.as_ref().map_or(0, BTreeMap::len)
    }

    /// Returns `true` when zero visible rows are currently tracked.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn clear(&mut self) {
        *self = Self::new(self.max_rows);
    }

    fn check_revision(&mut self, revision: Option<u64>) -> Result<(), KeyedError<Infallible>> {
        if let (Some(previous), Some(observed)) = (self.watermark, revision)
            && observed < previous
        {
            self.clear();
            return Err(KeyedError::StaleRevision { previous, observed });
        }
        Ok(())
    }

    fn accept_revision(&mut self, revision: Option<u64>) {
        self.watermark = revision.or(self.watermark);
        self.tagged = revision.is_some();
    }

    /// Installs an authoritative [`CompleteSnapshot`] and always emits a replacement
    /// baseline. Use [`Self::apply_snapshot`] to continue an existing view.
    pub fn reset_baseline(
        &mut self,
        snapshot: CompleteSnapshot<K, V>,
    ) -> Result<KeyedChange<K, V>, KeyedError<Infallible>> {
        self.check_revision(snapshot.revision)?;
        self.install(snapshot, true)
    }

    fn install(
        &mut self,
        snapshot: CompleteSnapshot<K, V>,
        retain: bool,
    ) -> Result<KeyedChange<K, V>, KeyedError<Infallible>> {
        let map =
            validate_keyed_snapshot(snapshot.rows, self.max_rows).inspect_err(|_| self.clear())?;
        // A stream ending at its baseline can move the rows out without cloning.
        let baseline = if retain {
            let rows = map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            self.state = Some(map);
            self.accept_revision(snapshot.revision);
            rows
        } else {
            map.into_iter().collect()
        };
        Ok(KeyedChange::Baseline(baseline))
    }

    /// Reconciles a complete answer against the same map used by CDC.
    ///
    /// Returns a baseline if uninitialized, one ordered batch on a visible
    /// change, or `None` when unchanged. A complete tagged answer can advance
    /// across a gap. An untagged answer cannot anchor subsequent CDC, even
    /// when its values are unchanged. Invalid input clears the entire state.
    pub fn apply_snapshot(
        &mut self,
        snapshot: CompleteSnapshot<K, V>,
    ) -> Result<Option<KeyedChange<K, V>>, KeyedError<Infallible>> {
        self.check_revision(snapshot.revision)?;
        let Some(state) = self.state.as_mut() else {
            return self.install(snapshot, true).map(Some);
        };
        let deltas = reconcile_keyed_in_place(state, snapshot.rows, self.max_rows)
            .inspect_err(|_| self.clear())?;
        self.accept_revision(snapshot.revision);
        Ok((!deltas.is_empty()).then_some(KeyedChange::Batch(deltas)))
    }

    /// Applies one atomic, ordered CDC batch at `revision`.
    ///
    /// - Rejects `revision < last_revision` with [`KeyedError::StaleRevision`] and clears state.
    /// - Discards incremental state and returns [`KeyedCdcOutcome::HistoryLost`] on any revision
    ///   gap (`revision > last_revision + 1`) or if no revisioned baseline is installed.
    /// - Validates duplicate keys and `max_rows` before mutating committed state; failures emit
    ///   zero partial deltas and clear incremental state.
    pub fn apply_cdc_batch(
        &mut self,
        revision: u64,
        ops: impl IntoIterator<Item = KeyedCdcOp<K, V>>,
    ) -> Result<KeyedCdcOutcome<K, V>, KeyedError<Infallible>> {
        // Without a tagged view, CDC reports missing history even if the
        // supplied revision is older than a previous complete answer.
        self.check_revision(self.tagged.then_some(revision))?;
        let (Some(prev_rev), Some(state)) = (self.last_revision(), &mut self.state) else {
            self.clear();
            return Ok(KeyedCdcOutcome::HistoryLost {
                expected: 0,
                observed: revision,
            });
        };
        let expected = prev_rev.saturating_add(1);
        if revision > expected {
            self.clear();
            return Ok(KeyedCdcOutcome::HistoryLost {
                expected,
                observed: revision,
            });
        }

        // Only the first write to each key consults committed membership.
        // Later writes replace its staged value. Capacity applies to the net
        // batch, so an entry can precede an exit even at the limit.
        let mut staged: BTreeMap<K, Option<V>> = BTreeMap::new();
        let mut len = state.len();
        let mut stage = |key, value: Option<V>| {
            use std::collections::btree_map::Entry;
            let slot = staged.entry(key);
            let present = match &slot {
                Entry::Occupied(e) => e.get().is_some(),
                Entry::Vacant(e) => state.contains_key(e.key()),
            };
            len = len - usize::from(present) + usize::from(value.is_some());
            *slot.or_insert(None) = value;
            present
        };
        for op in ops {
            let duplicate = match op {
                KeyedCdcOp::Exited(key) => {
                    stage(key, None);
                    continue;
                }
                KeyedCdcOp::Entered(key, value) => stage(key, Some(value)),
                KeyedCdcOp::Modified {
                    before_key,
                    after_key,
                    after_value,
                } => {
                    let moved = before_key != after_key;
                    if moved {
                        stage(before_key, None);
                    }
                    let occupied = stage(after_key, Some(after_value));
                    moved && occupied
                }
            };
            if duplicate {
                self.clear();
                return Err(KeyedError::DuplicateKey);
            }
        }

        if len > self.max_rows {
            self.clear();
            return Err(KeyedError::CapacityExceeded {
                max_rows: self.max_rows,
            });
        }

        let mut exits = Vec::new();
        let mut entries_and_mods = Vec::new();
        // All checks have passed. Move previous values straight into the
        // delivery and keep one copy of each new value in the map.
        for (key, next) in staged {
            let Some(value) = next else {
                if let Some(old) = state.remove(&key) {
                    exits.push(Delta::Exited((key, old)));
                }
                continue;
            };
            if let Some(current) = state.get_mut(&key) {
                let old = std::mem::replace(current, value);
                if transition(Some(&old), Some(current)).is_some() {
                    entries_and_mods.push(Delta::Modified {
                        before: (key.clone(), old),
                        after: (key, current.clone()),
                    });
                }
            } else {
                state.insert(key.clone(), value.clone());
                entries_and_mods.push(Delta::Entered((key, value)));
            }
        }
        self.accept_revision(Some(revision));

        exits.extend(entries_and_mods);
        if exits.is_empty() {
            Ok(KeyedCdcOutcome::Unchanged)
        } else {
            Ok(KeyedCdcOutcome::Batch(KeyedChange::Batch(exits)))
        }
    }
}

/// Pull-based stream reconciling successive [`CompleteSnapshot`]s into one
/// [`KeyedChange::Baseline`] followed by atomic [`KeyedChange::Batch`] diffs.
///
/// State belongs to this subscription. Dropping it immediately drops the upstream stream,
/// any pending refresh, and the retained keyed map.
pub struct KeyedChanges<S, K, V> {
    deliveries: Deliveries<S>,
    unsupported_plan: Option<&'static str>,
    state: KeyedCdcState<K, V>,
}

impl<S, K, V> Unpin for KeyedChanges<S, K, V> {}

impl<S, K, V, E> KeyedChanges<S, K, V>
where
    S: Stream<Item = Result<CompleteSnapshot<K, V>, E>>,
    K: Ord + Clone,
    V: PartialEq + Clone,
{
    /// Creates a new keyed snapshot reconciler bounded by `max_rows`.
    pub fn new(input: S, max_rows: usize) -> Self {
        Self {
            deliveries: Deliveries::new(Some(input)),
            unsupported_plan: None,
            state: KeyedCdcState::new(max_rows),
        }
    }

    fn refused(stage: &'static str, max_rows: usize) -> Self {
        Self {
            deliveries: Deliveries::new(None),
            unsupported_plan: Some(stage),
            state: KeyedCdcState::new(max_rows),
        }
    }

    /// Bounds the number of delivered [`KeyedChange`] items, including the initial baseline.
    /// Zero completes immediately without polling upstream.
    pub fn take(mut self, n: usize) -> Self {
        self.deliveries.limit(n);
        self
    }
}

impl<S, K, V, E> Stream for KeyedChanges<S, K, V>
where
    S: Stream<Item = Result<CompleteSnapshot<K, V>, E>>,
    K: Ord + Clone,
    V: PartialEq + Clone,
{
    type Item = Result<KeyedChange<K, V>, KeyedError<E>>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(stage) = this.unsupported_plan.take() {
            return Poll::Ready(
                (!this.deliveries.exhausted()).then_some(Err(KeyedError::UnsupportedPlan(stage))),
            );
        }
        let result = this.deliveries.poll(cx, |item, last| {
            let snapshot = item.map_err(KeyedError::Source)?;
            if last && !this.state.has_baseline() {
                this.state.install(snapshot, false).map(Some)
            } else {
                this.state.apply_snapshot(snapshot)
            }
            .map_err(KeyedError::into_error)
        });
        if this.deliveries.closed() {
            this.state.clear();
        }
        result
    }
}

impl<S, K, V, E> IntoFuture for KeyedChanges<S, K, V>
where
    S: Stream<Item = Result<CompleteSnapshot<K, V>, E>>,
    K: Ord + Clone,
    V: PartialEq + Clone,
{
    type Output = Result<Vec<KeyedChange<K, V>>, KeyedError<E>>;
    type IntoFuture = crate::CollectStream<Self, KeyedChange<K, V>>;

    fn into_future(self) -> Self::IntoFuture {
        crate::CollectStream::new(self)
    }
}

/// Drives a signal-triggered keyed snapshot subscription from any fallible snapshot factory
/// `make`.
///
/// ## Invalidation & scheduling semantics
///
/// - **Register invalidations first:** The host should create/subscribe `signals` *before* the
///   baseline read begins so concurrent writes are captured.
/// - **Current-state coalescing:** Refreshes are strictly serialized (at most one in flight).
///   When a refresh completes immediately on first poll, subsequent signals run one per signal.
///   When an active refresh yields `Poll::Pending`, ready signals arriving during that read
///   coalesce into a single pending-dirty flag (bounded work per poll, zero unbounded buffering),
///   guaranteeing a follow-up refresh once the active read completes—even if `signals` closes
///   while the read is in flight.
/// - **Owned or one-shot sources:** Use this factory entry point whenever each refresh constructs
///   a fresh owned source, database transaction, or `linqr-wire::KeyedSelection::bind(...)` under
///   current authority:
///
/// ```
/// use futures_util::stream;
/// use linqr::prelude::*;
/// use linqr_stream::{watch_keyed_snapshots, CompleteSnapshot, KeyedChange};
///
/// #[derive(Queryable, Clone, Debug, PartialEq)]
/// struct Item { #[linqr(key)] id: u64, points: i64 }
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let snapshots = vec![
///     vec![Item { id: 1, points: 8 }],
///     vec![Item { id: 1, points: 13 }],
/// ];
/// let mut idx = 0usize;
/// let plan = Item::plan().query(|i| i.points >= 8).select(|i| (i.id, i.points));
/// let changes = watch_keyed_snapshots(stream::iter([()]), 16, move || {
///     let owned = snapshots[idx.min(snapshots.len() - 1)].clone();
///     idx += 1;
///     let plan = plan.clone();
///     async move {
///         let rows: Vec<(u64, i64)> = owned.apply(&plan).take(17).all().run()?;
///         Ok::<_, EvalError>(CompleteSnapshot::new(
///             rows.into_iter().map(|r| (r.0, r)).collect(),
///         ))
///     }
/// })
/// .await?;
/// assert!(matches!(changes[0], KeyedChange::Baseline(_)));
/// assert_eq!(changes.len(), 2);
/// # Ok(())
/// # }
/// ```
pub fn watch_keyed_snapshots<Signals, Make, Fut, K, V, E>(
    signals: Signals,
    max_rows: usize,
    make: Make,
) -> KeyedChanges<
    impl Stream<Item = Result<CompleteSnapshot<K, V>, E>> + use<Signals, Make, Fut, K, V, E>,
    K,
    V,
>
where
    Signals: Stream,
    Make: FnMut() -> Fut,
    Fut: Future<Output = Result<CompleteSnapshot<K, V>, E>>,
    K: Ord + Clone,
    V: PartialEq + Clone,
{
    KeyedChanges::new(
        SignalRefresh::new(signals, RefreshPolicy::CoalescePending, make),
        max_rows,
    )
}

fn validate_keyed_plan<T: Queryable>(plan: &linqr::ir::LogicalPlan<T>) -> Result<(), &'static str> {
    for stage in plan.stages() {
        match stage {
            LogicalStage::Filter(_) => {}
            LogicalStage::Sort(_) => return Err("order_by"),
            LogicalStage::Skip(_) => return Err("skip"),
            LogicalStage::Take(_) => return Err("take"),
            LogicalStage::Group(_) => return Err("group_by"),
        }
    }
    Ok(())
}

/// Re-evaluates a complete unordered filter/projection `plan` against a cloneable `source` once
/// on initial subscription and then on explicit current-state invalidations from `signals`,
/// reconciling successive snapshots into [`KeyedChange::Baseline`] and atomic
/// [`KeyedChange::Batch`] updates.
///
/// Plans containing `order_by`, `skip`, `take`, or `group_by` stages do not define complete keyed
/// snapshots and are refused with [`KeyedError::UnsupportedPlan`] before any upstream read.
/// Internally probes `max_rows + 1` rows so overflow is detected with
/// [`KeyedError::CapacityExceeded`] rather than silently truncating and emitting false exits.
///
/// For borrowed slices without projection, `AllOp` yields `&T`, so `key_fn` receives `&&T`:
///
/// ```
/// use futures_util::stream;
/// use linqr::prelude::*;
/// use linqr_stream::{watch_keyed_on, KeyedChange};
///
/// #[derive(Queryable, Clone, Debug, PartialEq)]
/// struct Ticket { #[linqr(key)] id: u64, open: bool }
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let rows = vec![Ticket { id: 42, open: true }];
/// let plan = Ticket::plan().query(|t| t.open);
/// let changes = watch_keyed_on(&rows, &plan, |row: &&Ticket| row.id, stream::empty::<()>(), 16)
///     .await?;
/// assert_eq!(changes, vec![KeyedChange::Baseline(vec![(42, &rows[0])])]);
/// # Ok(())
/// # }
/// ```
///
/// For owned one-shot sources or per-refresh authority binding, use [`watch_keyed_snapshots`].
pub fn watch_keyed_on<S, Out, M, Row, K, KeyFn, Signals, E>(
    source: S,
    plan: &Plan<S::Entity, Out, M>,
    key_fn: KeyFn,
    signals: Signals,
    max_rows: usize,
) -> KeyedChanges<
    impl Stream<Item = Result<CompleteSnapshot<K, Row>, E>>
        + use<S, Out, M, Row, K, KeyFn, Signals, E>,
    K,
    Row,
>
where
    S: LinqSource + Clone,
    Out: FromRow,
    M: StagedMode + Clone,
    M::Staged: Clone,
    Question<S::Entity, AllOp<Out, M::Staged>>: ExecAsync<S, Output = Vec<Row>, Error = E>,
    Row: PartialEq + Clone,
    K: Ord + Clone,
    KeyFn: Fn(&Row) -> K + Clone,
    Signals: Stream,
{
    if let Err(stage) = validate_keyed_plan(plan) {
        drop(source);
        drop(signals);
        return KeyedChanges::refused(stage, max_rows);
    }
    let question = plan.clone().take(max_rows.saturating_add(1)).all();
    KeyedChanges::new(
        SignalRefresh::new(signals, RefreshPolicy::CoalescePending, move || {
            let key_fn = key_fn.clone();
            question
                .clone()
                .exec_async(source.clone(), ())
                .map_ok(move |(rows, _)| {
                    CompleteSnapshot::new(rows.into_iter().map(|row| (key_fn(&row), row)).collect())
                })
        }),
        max_rows,
    )
}
