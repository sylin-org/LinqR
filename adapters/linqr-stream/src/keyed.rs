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

use crate::changes::{transition, ChangeKind, RefreshPolicy, SignalRefresh};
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
    if incoming.len() > max_rows {
        return Err(KeyedError::CapacityExceeded { max_rows });
    }
    let mut next = BTreeMap::new();
    for (key, value) in incoming {
        if next.insert(key, value).is_some() {
            return Err(KeyedError::DuplicateKey);
        }
    }
    Ok(next)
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
    let next = validate_keyed_snapshot(incoming, max_rows)?;
    let mut exits = Vec::new();
    let mut entries_and_mods = Vec::new();

    // Linear two-pointer merge over both ascending key maps (O(M) comparisons, zero BTree lookups).
    let mut prev_iter = previous.iter().peekable();
    let mut next_iter = next.iter().peekable();
    while let (Some(&(pk, pv)), Some(&(nk, nv))) = (prev_iter.peek(), next_iter.peek()) {
        match pk.cmp(nk) {
            std::cmp::Ordering::Less => {
                exits.push(Delta::Exited((pk.clone(), pv.clone())));
                prev_iter.next();
            }
            std::cmp::Ordering::Greater => {
                entries_and_mods.push(Delta::Entered((nk.clone(), nv.clone())));
                next_iter.next();
            }
            std::cmp::Ordering::Equal => {
                if let Some(ChangeKind::Updated) = transition(Some(pv), Some(nv)) {
                    entries_and_mods.push(Delta::Modified {
                        before: (pk.clone(), pv.clone()),
                        after: (nk.clone(), nv.clone()),
                    });
                }
                prev_iter.next();
                next_iter.next();
            }
        }
    }
    for (pk, pv) in prev_iter {
        exits.push(Delta::Exited((pk.clone(), pv.clone())));
    }
    for (nk, nv) in next_iter {
        entries_and_mods.push(Delta::Entered((nk.clone(), nv.clone())));
    }

    exits.extend(entries_and_mods);
    Ok((next, exits))
}

/// Validates and reconciles `incoming` directly against `state` without rebuilding the full
/// `BTreeMap` on unchanged or sparse refreshes.
fn reconcile_keyed_in_place<K, V>(
    state: &mut BTreeMap<K, V>,
    mut incoming: Vec<(K, V)>,
    max_rows: usize,
) -> Result<Vec<Delta<(K, V)>>, KeyedError<Infallible>>
where
    K: Ord + Clone,
    V: PartialEq + Clone,
{
    if incoming.len() > max_rows {
        return Err(KeyedError::CapacityExceeded { max_rows });
    }
    incoming.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    for pair in incoming.windows(2) {
        if pair[0].0 == pair[1].0 {
            return Err(KeyedError::DuplicateKey);
        }
    }

    let mut exits = Vec::new();
    let mut entries_and_mods = Vec::new();
    let mut remove_keys: Vec<K> = Vec::new();
    let mut upsert_indices: Vec<usize> = Vec::new();

    {
        let mut prev_iter = state.iter().peekable();
        let mut next_idx = 0usize;
        while let (Some(&(pk, pv)), Some((nk, nv))) = (prev_iter.peek(), incoming.get(next_idx)) {
            match pk.cmp(nk) {
                std::cmp::Ordering::Less => {
                    exits.push(Delta::Exited((pk.clone(), pv.clone())));
                    remove_keys.push(pk.clone());
                    prev_iter.next();
                }
                std::cmp::Ordering::Greater => {
                    entries_and_mods.push(Delta::Entered((nk.clone(), nv.clone())));
                    upsert_indices.push(next_idx);
                    next_idx += 1;
                }
                std::cmp::Ordering::Equal => {
                    if let Some(ChangeKind::Updated) = transition(Some(pv), Some(nv)) {
                        entries_and_mods.push(Delta::Modified {
                            before: (pk.clone(), pv.clone()),
                            after: (nk.clone(), nv.clone()),
                        });
                        upsert_indices.push(next_idx);
                    }
                    prev_iter.next();
                    next_idx += 1;
                }
            }
        }
        for (pk, pv) in prev_iter {
            exits.push(Delta::Exited((pk.clone(), pv.clone())));
            remove_keys.push(pk.clone());
        }
        while next_idx < incoming.len() {
            let (nk, nv) = &incoming[next_idx];
            entries_and_mods.push(Delta::Entered((nk.clone(), nv.clone())));
            upsert_indices.push(next_idx);
            next_idx += 1;
        }
    }

    let changed = remove_keys.len() + upsert_indices.len();
    if changed == 0 {
        return Ok(Vec::new());
    }

    // Mutate in place when changes are sparse; rebuild when dense.
    if changed.saturating_mul(4) < state.len().max(1) {
        for key in remove_keys {
            state.remove(&key);
        }
        // Move only changed entries out of `incoming` (popping in reverse index order avoids shifts).
        let mut slots: Vec<Option<(K, V)>> = incoming.into_iter().map(Some).collect();
        for idx in upsert_indices {
            if let Some((k, v)) = slots[idx].take() {
                state.insert(k, v);
            }
        }
    } else {
        *state = incoming.into_iter().collect();
    }

    exits.extend(entries_and_mods);
    Ok(exits)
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

/// Per-subscription incremental keyed reconciler for trusted, ordered CDC batches.
///
/// Enforces the exact same visible equality, deterministic delta ordering (exits ascending,
/// then entries/modifications ascending), duplicate-key detection, capacity cap, and monotonic
/// revision checks as [`KeyedChanges`]. On any revision gap (`observed > previous + 1`),
/// incremental state is discarded and [`KeyedCdcOutcome::HistoryLost`] is returned explicitly
/// so the host requests a fresh complete baseline.
#[derive(Clone, Debug)]
pub struct KeyedCdcState<K, V> {
    state: Option<BTreeMap<K, V>>,
    last_revision: Option<u64>,
    max_rows: usize,
}

impl<K, V> KeyedCdcState<K, V>
where
    K: Ord + Clone,
    V: PartialEq + Clone,
{
    /// Creates an uninitialized incremental state bounded by `max_rows`.
    pub fn new(max_rows: usize) -> Self {
        Self {
            state: None,
            last_revision: None,
            max_rows,
        }
    }

    /// Returns `true` when a validated baseline is currently installed.
    pub fn has_baseline(&self) -> bool {
        self.state.is_some()
    }

    /// Returns the last accepted revision, if a revisioned baseline or batch is active.
    pub fn last_revision(&self) -> Option<u64> {
        self.last_revision
    }

    /// Number of currently tracked visible rows.
    pub fn len(&self) -> usize {
        self.state.as_ref().map_or(0, BTreeMap::len)
    }

    /// Returns `true` when zero visible rows are currently tracked.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Installs or resets the subscription from an authoritative [`CompleteSnapshot`],
    /// returning its deterministic [`KeyedChange::Baseline`].
    pub fn reset_baseline(
        &mut self,
        snapshot: CompleteSnapshot<K, V>,
    ) -> Result<KeyedChange<K, V>, KeyedError<Infallible>> {
        if let (Some(prev), Some(obs)) = (self.last_revision, snapshot.revision) {
            if obs < prev {
                self.state = None;
                self.last_revision = None;
                return Err(KeyedError::StaleRevision {
                    previous: prev,
                    observed: obs,
                });
            }
        }
        let map = match validate_keyed_snapshot(snapshot.rows, self.max_rows) {
            Ok(map) => map,
            Err(err) => {
                self.state = None;
                self.last_revision = None;
                return Err(err);
            }
        };
        let baseline: Vec<(K, V)> = map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        self.state = Some(map);
        self.last_revision = snapshot.revision;
        Ok(KeyedChange::Baseline(baseline))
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
        let (Some(state), Some(prev_rev)) = (&mut self.state, self.last_revision) else {
            self.state = None;
            self.last_revision = None;
            return Ok(KeyedCdcOutcome::HistoryLost {
                expected: 0,
                observed: revision,
            });
        };

        if revision < prev_rev {
            self.state = None;
            self.last_revision = None;
            return Err(KeyedError::StaleRevision {
                previous: prev_rev,
                observed: revision,
            });
        }
        let expected = prev_rev.saturating_add(1);
        if revision > expected {
            self.state = None;
            self.last_revision = None;
            return Ok(KeyedCdcOutcome::HistoryLost {
                expected,
                observed: revision,
            });
        }

        let mut staged: BTreeMap<K, Option<V>> = BTreeMap::new();
        let is_present = |k: &K, staged: &BTreeMap<K, Option<V>>, state: &BTreeMap<K, V>| -> bool {
            match staged.get(k) {
                Some(opt) => opt.is_some(),
                None => state.contains_key(k),
            }
        };

        for op in ops {
            match op {
                KeyedCdcOp::Exited(key) => {
                    staged.insert(key, None);
                }
                KeyedCdcOp::Entered(key, value) => {
                    if is_present(&key, &staged, state) {
                        self.state = None;
                        self.last_revision = None;
                        return Err(KeyedError::DuplicateKey);
                    }
                    staged.insert(key, Some(value));
                }
                KeyedCdcOp::Modified {
                    before_key,
                    after_key,
                    after_value,
                } => {
                    if before_key == after_key {
                        staged.insert(after_key, Some(after_value));
                    } else {
                        staged.insert(before_key, None);
                        if is_present(&after_key, &staged, state) {
                            self.state = None;
                            self.last_revision = None;
                            return Err(KeyedError::DuplicateKey);
                        }
                        staged.insert(after_key, Some(after_value));
                    }
                }
            }
        }

        let mut net_len = state.len() as isize;
        for (k, next_opt) in &staged {
            let was = state.contains_key(k);
            let now = next_opt.is_some();
            match (was, now) {
                (false, true) => net_len += 1,
                (true, false) => net_len -= 1,
                _ => {}
            }
        }
        if net_len < 0 || (net_len as usize) > self.max_rows {
            self.state = None;
            self.last_revision = None;
            return Err(KeyedError::CapacityExceeded {
                max_rows: self.max_rows,
            });
        }

        let mut exits = Vec::new();
        let mut entries_and_mods = Vec::new();
        for (k, next_opt) in &staged {
            match (state.get(k), next_opt) {
                (Some(old_v), None) => {
                    exits.push(Delta::Exited((k.clone(), old_v.clone())));
                }
                (None, Some(new_v)) => {
                    entries_and_mods.push(Delta::Entered((k.clone(), new_v.clone())));
                }
                (Some(old_v), Some(new_v)) if old_v != new_v => {
                    entries_and_mods.push(Delta::Modified {
                        before: (k.clone(), old_v.clone()),
                        after: (k.clone(), new_v.clone()),
                    });
                }
                _ => {}
            }
        }

        for (k, next_opt) in staged {
            match next_opt {
                Some(v) => {
                    state.insert(k, v);
                }
                None => {
                    state.remove(&k);
                }
            }
        }
        self.last_revision = Some(revision);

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
    input: Option<Pin<Box<S>>>,
    unsupported_plan: Option<&'static str>,
    state: Option<BTreeMap<K, V>>,
    last_revision: Option<u64>,
    max_rows: usize,
    remaining: Option<usize>,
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
            input: Some(Box::pin(input)),
            unsupported_plan: None,
            state: None,
            last_revision: None,
            max_rows,
            remaining: None,
        }
    }

    fn refused(stage: &'static str, max_rows: usize) -> Self {
        Self {
            input: None,
            unsupported_plan: Some(stage),
            state: None,
            last_revision: None,
            max_rows,
            remaining: None,
        }
    }

    /// Bounds the number of delivered [`KeyedChange`] items, including the initial baseline.
    /// Zero completes immediately without polling upstream.
    pub fn take(mut self, n: usize) -> Self {
        self.remaining = Some(self.remaining.map_or(n, |old| old.min(n)));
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
        if this.remaining == Some(0) {
            this.input = None;
            this.unsupported_plan = None;
            this.state = None;
            return Poll::Ready(None);
        }
        if let Some(stage) = this.unsupported_plan.take() {
            return Poll::Ready(Some(Err(KeyedError::UnsupportedPlan(stage))));
        }
        let Some(input) = &mut this.input else {
            return Poll::Ready(None);
        };
        let _budget = super::PollBudgetGuard::enter();
        // Even an infinite, always-ready sequence of unchanged snapshots must yield.
        while super::remaining_poll_budget() > 0 {
            let before = super::remaining_poll_budget();
            let polled = std::task::ready!(input.as_mut().poll_next(cx));
            if super::remaining_poll_budget() == before {
                let _ = super::consume_poll_budget();
            }
            match polled {
                Some(Ok(snapshot)) => {
                    if let (Some(prev_rev), Some(obs_rev)) = (this.last_revision, snapshot.revision)
                    {
                        if obs_rev < prev_rev {
                            this.input = None;
                            this.state = None;
                            return Poll::Ready(Some(Err(KeyedError::StaleRevision {
                                previous: prev_rev,
                                observed: obs_rev,
                            })));
                        }
                    }

                    match &mut this.state {
                        None => {
                            let map = match validate_keyed_snapshot(snapshot.rows, this.max_rows) {
                                Ok(map) => map,
                                Err(err) => {
                                    this.input = None;
                                    this.state = None;
                                    return Poll::Ready(Some(Err(err.into_error())));
                                }
                            };
                            if let Some(rev) = snapshot.revision {
                                this.last_revision = Some(rev);
                            }
                            if let Some(left) = &mut this.remaining {
                                *left -= 1;
                            }
                            let baseline = if this.remaining == Some(0) {
                                this.input = None;
                                map.into_iter().collect()
                            } else {
                                let rows: Vec<(K, V)> =
                                    map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                                this.state = Some(map);
                                rows
                            };
                            return Poll::Ready(Some(Ok(KeyedChange::Baseline(baseline))));
                        }
                        Some(previous) => {
                            let deltas =
                                match reconcile_keyed_in_place(previous, snapshot.rows, this.max_rows) {
                                    Ok(deltas) => deltas,
                                    Err(err) => {
                                        this.input = None;
                                        this.state = None;
                                        return Poll::Ready(Some(Err(err.into_error())));
                                    }
                                };
                            if let Some(rev) = snapshot.revision {
                                this.last_revision = Some(rev);
                            }
                            if deltas.is_empty() {
                                continue;
                            }
                            if let Some(left) = &mut this.remaining {
                                *left -= 1;
                            }
                            if this.remaining == Some(0) {
                                this.input = None;
                                this.state = None;
                            }
                            return Poll::Ready(Some(Ok(KeyedChange::Batch(deltas))));
                        }
                    }
                }
                Some(Err(err)) => {
                    this.input = None;
                    this.state = None;
                    return Poll::Ready(Some(Err(KeyedError::Source(err))));
                }
                None => {
                    this.input = None;
                    return Poll::Ready(None);
                }
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

/// Every [`KeyedChange`] of a finite [`KeyedChanges`], in order, once its input ends.
pub struct AllKeyedChanges<S, K, V> {
    changes: KeyedChanges<S, K, V>,
    seen: Vec<KeyedChange<K, V>>,
}

impl<S, K, V> Unpin for AllKeyedChanges<S, K, V> {}

impl<S, K, V, E> Future for AllKeyedChanges<S, K, V>
where
    S: Stream<Item = Result<CompleteSnapshot<K, V>, E>>,
    K: Ord + Clone,
    V: PartialEq + Clone,
{
    type Output = Result<Vec<KeyedChange<K, V>>, KeyedError<E>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let _budget = super::PollBudgetGuard::enter();
        while super::remaining_poll_budget() > 0 {
            let before = super::remaining_poll_budget();
            let polled = std::task::ready!(Pin::new(&mut this.changes).poll_next(cx));
            if super::remaining_poll_budget() == before {
                let _ = super::consume_poll_budget();
            }
            match polled {
                Some(Ok(item)) => this.seen.push(item),
                Some(Err(err)) => return Poll::Ready(Err(err)),
                None => return Poll::Ready(Ok(std::mem::take(&mut this.seen))),
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

impl<S, K, V, E> IntoFuture for KeyedChanges<S, K, V>
where
    S: Stream<Item = Result<CompleteSnapshot<K, V>, E>>,
    K: Ord + Clone,
    V: PartialEq + Clone,
{
    type Output = Result<Vec<KeyedChange<K, V>>, KeyedError<E>>;
    type IntoFuture = AllKeyedChanges<S, K, V>;

    fn into_future(self) -> Self::IntoFuture {
        AllKeyedChanges {
            changes: self,
            seen: Vec::new(),
        }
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
