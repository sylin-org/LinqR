//! Complete keyed snapshot reconciliation and signal-driven keyed subscriptions.
//!
//! Unlike rolling [`Feed::running`](crate::Feed::running) (append-only arrival streams) and
//! whole-answer [`Changes`](crate::Changes) (scalar/aggregate answer comparisons),
//! [`KeyedView::snapshots`] compares successive *complete* keyed answers and emits:
//!
//! 1. One [`KeyedChange::Baseline`] (in ascending key order by default, including an empty baseline), then
//! 2. Zero or more atomic [`KeyedChange::Batch`] items, each carrying `Delta::Exited` entries
//!    first in ascending key order followed by `Delta::Entered` and `Delta::Modified` entries in
//!    ascending key order.
//!
//! Unchanged refreshes are suppressed after validating capacity, key uniqueness, and optional
//! monotonic revision numbers. Incomplete, duplicate-key, overflowing, stale-revision, or failed
//! refreshes terminate with a single [`KeyedError`] and never emit partial deltas or false exits.

use crate::changes::{Changes, Following, refresh_on};
use futures_core::Stream;
use linqr::exec::{AllOp, ExecAsync};
use linqr::ir::{Delta, LogicalStage};
use linqr::prelude::*;
use linqr::query::StagedMode;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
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

/// Output delivered by [`KeyedView::snapshots`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyedChange<K, V> {
    /// Initial complete keyed answer in key order by default (may be empty).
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
                        Delta::Modified {
                            before: (old, _),
                            after: (k, v),
                        } => {
                            if old != k {
                                state.remove(old);
                            }
                            state.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
        }
    }
}

/// Failure produced by keyed snapshot reconciliation or [`KeyedView::snapshots`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyedError<E = Infallible> {
    /// The underlying snapshot read or authorization check failed.
    Source(E),
    /// The captured question was invalid before any source was opened.
    InvalidPlan(linqr::EvalError),
    /// Two rows in the same complete snapshot carried the same key.
    DuplicateKey,
    /// A modification referred to a key absent from the current or staged view.
    MissingKey,
    /// A snapshot exceeded the configured complete-snapshot capacity limit.
    CapacityExceeded { max_rows: usize },
    /// Missing revisioned baseline or skipped log revision. Supply a fresh baseline.
    /// `expected` is the successor of the last known revision (saturating at
    /// `u64::MAX`), or zero when no revision has been accepted.
    HistoryLost { expected: u64, observed: u64 },
    /// An older snapshot or a log revision already accepted.
    StaleRevision { previous: u64, observed: u64 },
    /// The supplied plan contains a stage that does not define a complete keyed snapshot.
    UnsupportedPlan(&'static str),
}

impl KeyedError {
    fn with_source<E>(self) -> KeyedError<E> {
        match self {
            Self::Source(never) => match never {},
            Self::InvalidPlan(e) => KeyedError::InvalidPlan(e),
            Self::HistoryLost { expected, observed } => {
                KeyedError::HistoryLost { expected, observed }
            }
            Self::DuplicateKey => KeyedError::DuplicateKey,
            Self::MissingKey => KeyedError::MissingKey,
            Self::CapacityExceeded { max_rows } => KeyedError::CapacityExceeded { max_rows },
            Self::StaleRevision { previous, observed } => {
                KeyedError::StaleRevision { previous, observed }
            }
            Self::UnsupportedPlan(stage) => KeyedError::UnsupportedPlan(stage),
        }
    }
}

impl<E: fmt::Display> fmt::Display for KeyedError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(err) => err.fmt(f),
            Self::InvalidPlan(err) => err.fmt(f),
            Self::HistoryLost { expected, observed } => write!(
                f,
                "missing keyed history at revision {observed} (expected {expected}), reset from a complete answer"
            ),
            Self::MissingKey => f.write_str("modified key missing from visible result"),
            Self::DuplicateKey => f.write_str("duplicate key in visible result"),
            Self::CapacityExceeded { max_rows } => write!(
                f,
                "visible result exceeded the capacity limit of {max_rows} rows"
            ),
            Self::StaleRevision { previous, observed } => write!(
                f,
                "stale revision {observed} conflicts with accepted revision {previous}"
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
            Self::InvalidPlan(err) => Some(err),
            Self::DuplicateKey
            | Self::MissingKey
            | Self::CapacityExceeded { .. }
            | Self::HistoryLost { .. }
            | Self::StaleRevision { .. }
            | Self::UnsupportedPlan(_) => None,
        }
    }
}

fn ordered_snapshot<K: Ord, V>(
    mut incoming: Vec<(K, V)>,
    max_rows: usize,
) -> Result<Vec<(K, V)>, KeyedError> {
    if incoming.len() > max_rows {
        return Err(KeyedError::CapacityExceeded { max_rows });
    }
    incoming.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    if incoming.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(KeyedError::DuplicateKey);
    }
    Ok(incoming)
}

// A refresh borrows the previous value. A log can move it out of the
// committed slot. Compare before cloning in either case.
fn upsert<K: Clone, V: PartialEq + Clone>(
    key: &K,
    previous: Option<Cow<'_, V>>,
    current: &V,
) -> Option<Delta<(K, V)>> {
    Delta::between(previous, Some(Cow::Borrowed(current)))
        .map(|change| change.map(|value| (key.clone(), value.into_owned())))
}

// Merge in key order and move only changed values into a sparse update.
fn reconcile<K: Ord + Clone, V: PartialEq + Clone>(
    state: &mut BTreeMap<K, V>,
    incoming: Vec<(K, V)>,
    max_rows: usize,
) -> Result<Vec<Delta<(K, V)>>, KeyedError> {
    let mut rows = ordered_snapshot(incoming, max_rows)?;
    let mut upserts = Vec::new();
    let mut old = state.iter().peekable();
    let mut exits = Vec::new();
    let mut changes = Vec::new();
    for (i, (key, value)) in rows.iter().enumerate() {
        while let Some((k, v)) = old.next_if(|(k, _)| *k < key) {
            exits.push(Delta::Exited((k.clone(), v.clone())));
        }
        let previous = old
            .next_if(|(k, _)| *k == key)
            .map(|(_, v)| Cow::Borrowed(v));
        if let Some(change) = upsert(key, previous, value) {
            changes.push(change);
            upserts.push(i);
        }
    }
    exits.extend(old.map(|(k, v)| Delta::Exited((k.clone(), v.clone()))));
    exits.extend(changes);
    let deltas = exits;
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
pub enum KeyedEdit<K, V> {
    /// A row entered the authorized visible result with key `K` and visible value `V`.
    Entered(K, V),
    /// Remove the key if present. Repeated exits are idempotent.
    Exited(K),
    /// A row remained in the visible result. The old key must exist after
    /// earlier edits in this batch, even when the new key is the same.
    Modified {
        before_key: K,
        after_key: K,
        after_value: V,
    },
}

impl<K, V> From<Delta<(K, V)>> for KeyedEdit<K, V> {
    fn from(change: Delta<(K, V)>) -> Self {
        match change {
            Delta::Entered((key, value)) => Self::Entered(key, value),
            Delta::Exited((key, _)) => Self::Exited(key),
            Delta::Modified {
                before: (before_key, _),
                after: (after_key, after_value),
            } => Self::Modified {
                before_key,
                after_key,
                after_value,
            },
        }
    }
}

/// Per-subscription state for complete snapshots and trusted, ordered CDC batches.
///
/// Both inputs update one visible map. Use [`Self::refresh`] for complete
/// answers and [`Self::advance`] for consecutive revisions. Changing
/// inputs preserves the listener's baseline. Start a new state when the query,
/// projection or authority changes. Never compare across permission boundaries.
#[derive(Clone, Debug)]
pub struct KeyedView<K, V> {
    state: Option<BTreeMap<K, V>>,
    // An untagged snapshot preserves the stale-read check, but cannot anchor CDC.
    watermark: Option<u64>,
    tagged: bool,
    preserve_order: bool,
    max_rows: usize,
}

impl<K, V> KeyedView<K, V>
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
            preserve_order: false,
            max_rows,
        }
    }

    /// Retain incoming presentation order on baselines only. Later batches
    /// continue to report exits and upserts in deterministic key order.
    pub fn preserving_baseline_order(max_rows: usize) -> Self {
        Self {
            preserve_order: true,
            ..Self::new(max_rows)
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

    fn drop_baseline(&mut self) {
        self.state = None;
        self.tagged = false;
    }

    fn check_revision(&mut self, revision: Option<u64>) -> Result<(), KeyedError> {
        if let (Some(previous), Some(observed)) = (self.watermark, revision)
            && observed < previous
        {
            self.drop_baseline();
            return Err(KeyedError::StaleRevision { previous, observed });
        }
        Ok(())
    }

    fn accept_revision(&mut self, revision: Option<u64>) {
        self.watermark = revision.or(self.watermark);
        self.tagged = revision.is_some();
    }

    /// Installs an authoritative [`CompleteSnapshot`] and always emits a replacement
    /// baseline. Use [`Self::refresh`] to continue an existing view.
    pub fn reset(
        &mut self,
        snapshot: CompleteSnapshot<K, V>,
    ) -> Result<KeyedChange<K, V>, KeyedError> {
        self.check_revision(snapshot.revision)?;
        self.install(snapshot, true)
    }

    fn install(
        &mut self,
        snapshot: CompleteSnapshot<K, V>,
        retain: bool,
    ) -> Result<KeyedChange<K, V>, KeyedError> {
        let rows = if self.preserve_order {
            if snapshot.rows.len() > self.max_rows {
                self.drop_baseline();
                return Err(KeyedError::CapacityExceeded {
                    max_rows: self.max_rows,
                });
            }
            let mut seen = std::collections::BTreeSet::new();
            if snapshot.rows.iter().any(|(k, _)| !seen.insert(k)) {
                self.drop_baseline();
                return Err(KeyedError::DuplicateKey);
            }
            snapshot.rows
        } else {
            ordered_snapshot(snapshot.rows, self.max_rows).inspect_err(|_| self.drop_baseline())?
        };
        if retain {
            self.state = Some(rows.iter().cloned().collect());
            self.accept_revision(snapshot.revision);
        }
        Ok(KeyedChange::Baseline(rows))
    }

    fn commit(
        &mut self,
        revision: Option<u64>,
        deltas: Vec<Delta<(K, V)>>,
    ) -> Option<KeyedChange<K, V>> {
        self.accept_revision(revision);
        (!deltas.is_empty()).then_some(KeyedChange::Batch(deltas))
    }

    /// Reconciles a complete answer against the same map used by CDC.
    ///
    /// Returns a baseline if uninitialized, one ordered batch on a visible
    /// change, or `None` when unchanged. A complete tagged answer can advance
    /// across a gap. An untagged answer cannot anchor subsequent CDC, even
    /// when its values are unchanged. Invalid input drops the baseline but retains the last accepted revision as a floor.
    pub fn refresh(
        &mut self,
        snapshot: CompleteSnapshot<K, V>,
    ) -> Result<Option<KeyedChange<K, V>>, KeyedError> {
        self.check_revision(snapshot.revision)?;
        let Some(state) = self.state.as_mut() else {
            return self.install(snapshot, true).map(Some);
        };
        let deltas =
            reconcile(state, snapshot.rows, self.max_rows).inspect_err(|_| self.drop_baseline())?;
        Ok(self.commit(snapshot.revision, deltas))
    }

    /// Accept a consecutive log revision known to contain no visible edits.
    pub fn unchanged(&mut self, revision: u64) -> Result<(), KeyedError> {
        self.advance(revision, std::iter::empty::<KeyedEdit<K, V>>())
            .map(|_| ())
    }

    /// Applies one atomic, ordered CDC batch at `revision`.
    ///
    /// Pass a selection's `Option<Delta<(K, V)>>` directly, a batch of such
    /// deltas, or [`KeyedEdit`]s when the log only has the previous key.
    /// The stored answer supplies previous values, even for key moves.
    ///
    /// - Rejects `revision <= last_revision` with [`KeyedError::StaleRevision`] and clears state.
    /// - Discards incremental state and returns [`KeyedError::HistoryLost`] on any revision
    ///   gap (`revision > last_revision + 1`) or if no revisioned baseline is installed.
    /// - Validates duplicate keys and `max_rows` before mutating committed state; failures emit
    ///   zero partial deltas and clear incremental state.
    pub fn advance(
        &mut self,
        revision: u64,
        ops: impl IntoIterator<Item = impl Into<KeyedEdit<K, V>>>,
    ) -> Result<Option<KeyedChange<K, V>>, KeyedError> {
        let (Some(prev_rev), Some(state)) = (self.last_revision(), &mut self.state) else {
            let expected = self.watermark.map_or(0, |rev| rev.saturating_add(1));
            self.drop_baseline();
            return Err(KeyedError::HistoryLost {
                expected,
                observed: revision,
            });
        };
        if revision <= prev_rev {
            self.drop_baseline();
            return Err(KeyedError::StaleRevision {
                previous: prev_rev,
                observed: revision,
            });
        }
        // A greater u64 exists, so the successor cannot overflow.
        let expected = prev_rev + 1;
        if revision > expected {
            self.drop_baseline();
            return Err(KeyedError::HistoryLost {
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
            let duplicate = match op.into() {
                KeyedEdit::Exited(key) => {
                    stage(key, None);
                    continue;
                }
                KeyedEdit::Entered(key, value) => stage(key, Some(value)),
                KeyedEdit::Modified {
                    before_key,
                    after_key,
                    after_value,
                } => {
                    let moved = before_key != after_key;
                    if moved {
                        if !stage(before_key, None) {
                            self.drop_baseline();
                            return Err(KeyedError::MissingKey);
                        }
                        stage(after_key, Some(after_value))
                    } else {
                        if !stage(after_key, Some(after_value)) {
                            self.drop_baseline();
                            return Err(KeyedError::MissingKey);
                        }
                        false
                    }
                }
            };
            if duplicate {
                self.drop_baseline();
                return Err(KeyedError::DuplicateKey);
            }
        }

        if len > self.max_rows {
            self.drop_baseline();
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
            use std::collections::btree_map::Entry;
            let change = match state.entry(key) {
                Entry::Occupied(mut slot) => {
                    let old = slot.insert(value);
                    upsert(slot.key(), Some(Cow::Owned(old)), slot.get())
                }
                Entry::Vacant(slot) => {
                    let entered = upsert(slot.key(), None, &value);
                    slot.insert(value);
                    entered
                }
            };
            entries_and_mods.extend(change);
        }
        exits.extend(entries_and_mods);
        Ok(self.commit(Some(revision), exits))
    }
}

impl<S, K, V, E> Stream for Changes<S, KeyedView<K, V>>
where
    S: Stream<Item = Result<CompleteSnapshot<K, V>, E>>,
    K: Ord + Clone,
    V: PartialEq + Clone,
{
    type Item = Result<KeyedChange<K, V>, KeyedError<E>>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().poll(cx, |view, item, last| {
            let snapshot = item.map_err(KeyedError::Source)?;
            if last && !view.has_baseline() {
                view.install(snapshot, false).map(Some)
            } else {
                view.refresh(snapshot)
            }
            .map_err(KeyedError::with_source)
        })
    }
}

impl<K: Ord + Clone, V: PartialEq + Clone> KeyedView<K, V> {
    /// Continue this view from complete answers. A fresh view emits a baseline first.
    pub fn snapshots<S, E>(self, input: S) -> Changes<S, Self>
    where
        S: Stream<Item = Result<CompleteSnapshot<K, V>, E>>,
    {
        Changes::with_state(input, self)
    }

    /// Read a complete snapshot on first poll, then after invalidation.
    /// Subscribe before the initial read. Signals received during a pending
    /// read coalesce into one follow-up, even if the signal stream closes.
    pub fn follow<Sig, Make, Fut, E>(
        self,
        signals: Sig,
        make: Make,
    ) -> Changes<impl Stream<Item = Result<CompleteSnapshot<K, V>, E>>, Self>
    where
        Sig: Stream,
        Make: FnMut() -> Fut,
        Fut: Future<Output = Result<CompleteSnapshot<K, V>, E>>,
    {
        self.snapshots(refresh_on(signals, make))
    }
}

fn validate_keyed_plan<T: Queryable>(plan: &linqr::ir::LogicalPlan<T>) -> Result<(), &'static str> {
    for stage in plan.stages() {
        match stage {
            LogicalStage::Filter(_) => {}
            LogicalStage::Sort(_) => return Err("order_by"),
            LogicalStage::Skip(_) => return Err("skip"),
            LogicalStage::Take(_) => return Err("take"),
            LogicalStage::Group(_) => return Err("group_by"),
            LogicalStage::GroupWindow(_) => return Err("group_window"),
            LogicalStage::Analytic(_) => return Err("window"),
        }
    }
    Ok(())
}

/// Observe a complete selection. Whole entities supply their declared key.
/// A projection can supply a stable key from its visible fields.
pub trait Track<Out, Row, E>: Sized {
    /// Use the declared key. Refuse incomplete plans before acquiring the baseline.
    #[allow(clippy::type_complexity)]
    fn changes(
        self,
        capacity: usize,
    ) -> Result<
        Changes<
            impl Stream<Item = Result<CompleteSnapshot<Out::Key, Row>, E>>,
            KeyedView<Out::Key, Row>,
        >,
        KeyedError,
    >
    where
        Out: linqr::HasKey,
        Out::Key: Ord + Clone,
        Row: std::borrow::Borrow<Out>,
    {
        self.changes_by(capacity, |row| linqr::HasKey::key(row.borrow()))
    }

    /// Identify each row by a stable key in the visible projection.
    #[allow(clippy::type_complexity)]
    fn changes_by<K: Ord + Clone>(
        self,
        capacity: usize,
        key: impl Fn(&Row) -> K,
    ) -> Result<
        Changes<impl Stream<Item = Result<CompleteSnapshot<K, Row>, E>>, KeyedView<K, Row>>,
        KeyedError,
    >;
}

impl<S, Sig, Out, M, Row, E> Track<Out, Row, E> for Query<Following<S, Sig>, Out, M>
where
    S: LinqSource + Clone,
    Sig: Stream,
    Out: FromRow,
    M: StagedMode,
    Question<S::Entity, AllOp<Out, M::Staged>>: ExecAsync<S, Output = Vec<Row>, Error = E>,
    Row: PartialEq + Clone,
{
    fn changes_by<K: Ord + Clone>(
        self,
        capacity: usize,
        key: impl Fn(&Row) -> K,
    ) -> Result<
        Changes<impl Stream<Item = Result<CompleteSnapshot<K, Row>, E>>, KeyedView<K, Row>>,
        KeyedError,
    > {
        let (Following { source, signals }, plan) = self.into_parts();
        plan.validate().map_err(KeyedError::InvalidPlan)?;
        validate_keyed_plan(&plan).map_err(KeyedError::UnsupportedPlan)?;
        let question = plan.take(capacity.saturating_add(1)).all();
        let snapshots = refresh_on(signals, move || {
            question.clone().exec_async(source.clone(), ())
        });
        use futures_util::TryStreamExt;
        Ok(
            KeyedView::new(capacity).snapshots(snapshots.map_ok(move |(rows, _)| {
                CompleteSnapshot::new(rows.into_iter().map(|r| (key(&r), r)).collect())
            })),
        )
    }
}
