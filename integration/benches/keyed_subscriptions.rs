//! M4 measurement harness for keyed snapshot subscriptions.
//!
//! Measures full-refresh (`watch_keyed_snapshots`), host-shared immutable sample
//! acquisition, and incremental CDC (`Router::subscribe_permitted` +
//! `KeyedSelection::subscribe_router` + `KeyedCdcState`) across two explicit,
//! deterministic workloads:
//!
//! - `growth`: preserves the original growing-result fixture (10 rows sparse /
//!   10% dense per refresh, 50/50 across both tenants; 100k ticks emit entries only
//!   while 1k ticks also exercise modifications and exits).
//! - `steady`: balanced steady-state churn holding every subscriber's visible
//!   cardinality constant across ticks (60% visible deltas split equally across
//!   entries, modifications, and exits; 40% hidden-only suppression writes):
//!   - Sparse (1k or 100k): 10 total rows written -> 1 entry, 1 mod, 1 exit, 2 hidden-only per tenant (3 visible deltas/sub)
//!   - Dense (1k): 100 total rows written -> 10 entries, 10 mods, 10 exits, 20 hidden-only per tenant (30 visible deltas/sub)
//!   - Dense (100k): 10,000 total rows written -> 1,000 entries, 1,000 mods, 1,000 exits, 2,000 hidden-only per tenant (3,000 visible deltas/sub)
//!
//! CLI flags:
//! - `--workload steady | growth | both` (default: `steady`; `--quick` defaults to `both`)
//! - `--quick` (smoke sweep: 5 refreshes at 1k, 3 at 100k, 1 warm-up tick)
//! - `--validate` (runs the exhaustive untimed Rust-map & fresh-query oracle validation,
//!   pool wraparound re-entry proof, and negative mix-skew check)
//! - `--refreshes-1k <N>` (default: 15)
//! - `--refreshes-100k <N>` (default: 7)
//! - `--warmup <N>` (default: 1 synchronized warm-up tick outside measured samples)

use futures_util::Stream;
use linqr::entity::ColumnDef;
use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError, Permit};
use linqr::ir::{Delta, Scalar};
use linqr::prelude::*;
use linqr::router::{Router, SubId};
use linqr_sqlite::Sqlite;
use linqr_stream::{
    watch_keyed_snapshots, CompleteSnapshot, KeyedCdcOp, KeyedCdcOutcome, KeyedCdcState,
    KeyedChange, KeyedChanges, KeyedError,
};
use linqr_wire::{KeyedRow, KeyedRowPresenter, KeyedSelection, WireQuery};
use serde_json::{json, Value};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

// --- Allocator tracking (inactive during timed runs; active only in isolated memory pass) ---

#[global_allocator]
static HEAP: TrackedAlloc = TrackedAlloc;

struct TrackedAlloc;

static TRACKING: AtomicBool = AtomicBool::new(false);
static LIVE_BYTES: AtomicIsize = AtomicIsize::new(0);
static PEAK_BYTES: AtomicIsize = AtomicIsize::new(0);

#[inline]
fn record_delta(delta: isize) {
    if TRACKING.load(Relaxed) {
        let now = LIVE_BYTES.fetch_add(delta, Relaxed) + delta;
        let mut peak = PEAK_BYTES.load(Relaxed);
        while now > peak {
            match PEAK_BYTES.compare_exchange_weak(peak, now, Relaxed, Relaxed) {
                Ok(_) => break,
                Err(cur) => peak = cur,
            }
        }
    }
}

// SAFETY: Delegates directly to `System`; atomic updates never allocate.
unsafe impl GlobalAlloc for TrackedAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            record_delta(layout.size() as isize);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            record_delta(layout.size() as isize);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        record_delta(-(layout.size() as isize));
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let out = unsafe { System.realloc(ptr, layout, new_size) };
        if !out.is_null() {
            record_delta(new_size as isize - layout.size() as isize);
        }
        out
    }
}

fn begin_memory_tracking() {
    LIVE_BYTES.store(0, Relaxed);
    PEAK_BYTES.store(0, Relaxed);
    TRACKING.store(true, Relaxed);
}

fn finish_memory_tracking() -> (usize, usize) {
    let live = LIVE_BYTES.load(Relaxed).max(0) as usize;
    let peak = PEAK_BYTES.load(Relaxed).max(0) as usize;
    TRACKING.store(false, Relaxed);
    (live, peak)
}

// --- Domain fixture ---

#[derive(Queryable, Clone, Debug, PartialEq)]
struct Ticket {
    #[linqr(key)]
    id: u64,
    tenant: u32,
    open: bool,
    points: i64,
    category: u32,
    assignee: String,
    secret_note: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Workload {
    Growth,
    Steady,
}

impl Workload {
    fn label(self) -> &'static str {
        match self {
            Self::Growth => "growth",
            Self::Steady => "steady",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Density {
    Sparse,
    Dense,
}

impl Density {
    fn label(self) -> &'static str {
        match self {
            Self::Sparse => "sparse",
            Self::Dense => "dense",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GrantMode {
    Identical,
    Distinct,
}

impl GrantMode {
    fn label(self) -> &'static str {
        match self {
            Self::Identical => "identical",
            Self::Distinct => "distinct",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BatchCounts {
    entries: usize,
    modifications: usize,
    exits: usize,
}

impl BatchCounts {
    fn total(self) -> usize {
        self.entries + self.modifications + self.exits
    }

    fn add_assign(&mut self, other: Self) {
        self.entries += other.entries;
        self.modifications += other.modifications;
        self.exits += other.exits;
    }

    fn from_deltas<K, V>(deltas: &[Delta<(K, V)>]) -> Self {
        let mut counts = Self::default();
        for d in deltas {
            match d {
                Delta::Entered(_) => counts.entries += 1,
                Delta::Modified { .. } => counts.modifications += 1,
                Delta::Exited(_) => counts.exits += 1,
            }
        }
        counts
    }
}

fn steady_expected_per_sub(rows: usize, density: Density) -> BatchCounts {
    let unit = match density {
        Density::Sparse => 1,
        Density::Dense => (rows / 1_000) * 10,
    };
    BatchCounts {
        entries: unit,
        modifications: unit,
        exits: unit,
    }
}

fn build_growth_fixture(rows: usize) -> Vec<Ticket> {
    let mut out = Vec::with_capacity(rows);
    for i in 0..rows {
        let id = i as u64 + 1;
        // ~5% match `open && points >= 8 && tenant == 0`:
        // 50% tenant == 0, 50% open == true, 20% points >= 8 -> 0.5 * 0.5 * 0.2 = 5%.
        let tenant = if i % 2 == 0 { 0 } else { 1 };
        let open = (i / 2) % 2 == 0;
        let points = match (i / 4) % 5 {
            0 => 8 + ((i % 7) as i64),
            1 => 3,
            2 => 5,
            3 => 1,
            _ => 7,
        };
        let category = (i % 10) as u32;
        out.push(Ticket {
            id,
            tenant,
            open,
            points,
            category,
            assignee: format!("dev-{}", i % 16),
            secret_note: format!("note-{id}"),
        });
    }
    out
}

/// Applies deterministic growth-workload mutations for tick `step` (1-indexed) and returns
/// the exact `(before, after)` pairs.
fn mutate_growth_fixture(rows: &mut [Ticket], step: usize, density: Density) -> Vec<(Ticket, Ticket)> {
    let n = rows.len();
    assert!(n >= 10 && n % 2 == 0, "fixture size must be even and >= 10");
    let count = match density {
        Density::Sparse => 10.min(n),
        Density::Dense => ((n / 10) & !1).max(10).min(n),
    };
    let pair_count = count / 2;
    let pair_stride = ((n / pair_count) & !1).max(2);
    let even_offset = ((step * 18) % n) & !1;
    let mut changes = Vec::with_capacity(count);
    for p in 0..pair_count {
        let even_idx = (even_offset + p * pair_stride) % n;
        for tenant_bit in 0..2 {
            let idx = even_idx + tenant_bit;
            let before = rows[idx].clone();
            match p % 5 {
                // Open a row and move points into the matching range for thresholds 8..=12.
                0 | 1 => {
                    rows[idx].points = if rows[idx].points >= 12 {
                        12 + ((rows[idx].points - 12 + 3) % 15)
                    } else {
                        12 + ((step as i64) % 5)
                    };
                    rows[idx].open = true;
                }
                // Reopening always qualifies. Closing a below-threshold row produces no delta.
                2 | 3 => {
                    rows[idx].open = !rows[idx].open;
                    if rows[idx].open && rows[idx].points < 14 {
                        rows[idx].points = 14;
                    }
                }
                // Hidden-field-only mutation (assignee/secret_note not visible when unselected/veiled).
                _ => {
                    rows[idx].secret_note = format!("rev-{step}-{p}-{tenant_bit}");
                    rows[idx].assignee = format!("eng-{}", (step + p) % 32);
                }
            }
            let after = rows[idx].clone();
            changes.push((before, after));
        }
    }
    changes
}

enum FixturePools {
    Growth,
    Steady {
        /// Per-tenant FIFO queue of open rows with `points >= 12` (`40 * scale` per tenant).
        eligible: [VecDeque<usize>; 2],
        /// Per-tenant FIFO queue of closed rows (`450 * scale` per tenant).
        closed: [VecDeque<usize>; 2],
    },
}

struct FixtureDriver {
    rows: Vec<Ticket>,
    pools: FixturePools,
}

impl FixtureDriver {
    fn new(workload: Workload, row_count: usize) -> Self {
        match workload {
            Workload::Growth => Self {
                rows: build_growth_fixture(row_count),
                pools: FixturePools::Growth,
            },
            Workload::Steady => {
                assert!(
                    row_count >= 1_000 && row_count % 1_000 == 0,
                    "steady fixture requires a multiple of 1,000 rows"
                );
                let scale = row_count / 1_000;
                let eligible_per_tenant = 40 * scale;
                let band_per_tenant = 10 * scale;
                let per_tenant = 500 * scale;
                // Spread 10 band tickets across scores 8..=11 so thresholds 8..=12 produce
                // distinct, stable cardinalities (50, 47, 44, 42, 40 per 1k rows).
                const BAND_POINTS: [i64; 10] = [8, 8, 8, 9, 9, 9, 10, 10, 11, 11];

                let mut rows = Vec::with_capacity(row_count);
                let mut eligible = [
                    VecDeque::with_capacity(eligible_per_tenant),
                    VecDeque::with_capacity(eligible_per_tenant),
                ];
                let mut closed = [
                    VecDeque::with_capacity(per_tenant - eligible_per_tenant - band_per_tenant),
                    VecDeque::with_capacity(per_tenant - eligible_per_tenant - band_per_tenant),
                ];

                for rank in 0..per_tenant {
                    for tenant in 0u32..2 {
                        let idx = rank * 2 + (tenant as usize);
                        let id = idx as u64 + 1;
                        let (open, points) = if rank < eligible_per_tenant {
                            eligible[tenant as usize].push_back(idx);
                            (true, 12 + ((rank % 10) as i64))
                        } else if rank < eligible_per_tenant + band_per_tenant {
                            let b = rank - eligible_per_tenant;
                            (true, BAND_POINTS[b % BAND_POINTS.len()])
                        } else {
                            closed[tenant as usize].push_back(idx);
                            (false, 5)
                        };
                        rows.push(Ticket {
                            id,
                            tenant,
                            open,
                            points,
                            category: (idx % 10) as u32,
                            assignee: format!("dev-{}", idx % 16),
                            secret_note: format!("note-{id}"),
                        });
                    }
                }
                Self {
                    rows,
                    pools: FixturePools::Steady { eligible, closed },
                }
            }
        }
    }

    fn rows(&self) -> &[Ticket] {
        &self.rows
    }

    fn step(&mut self, step: usize, density: Density) -> Vec<(Ticket, Ticket)> {
        match &mut self.pools {
            FixturePools::Growth => mutate_growth_fixture(&mut self.rows, step, density),
            FixturePools::Steady { eligible, closed } => {
                let scale = self.rows.len() / 1_000;
                let unit = match density {
                    Density::Sparse => 1,
                    Density::Dense => 10 * scale,
                };
                // 5 writes per unit per tenant * 2 tenants = 10 * unit total distinct writes.
                let mut changes = Vec::with_capacity(10 * unit);

                for tenant in 0..2usize {
                    // Select four disjoint cohorts from the pre-tick pools.
                    let mut exit_cohort = Vec::with_capacity(unit);
                    let mut mod_cohort = Vec::with_capacity(unit);
                    let mut hidden_cohort = Vec::with_capacity(2 * unit);
                    let mut enter_cohort = Vec::with_capacity(unit);

                    for _ in 0..unit {
                        exit_cohort.push(eligible[tenant].pop_front().expect("eligible exit"));
                    }
                    for _ in 0..unit {
                        mod_cohort.push(eligible[tenant].pop_front().expect("eligible mod"));
                    }
                    for _ in 0..(2 * unit) {
                        hidden_cohort.push(eligible[tenant].pop_front().expect("eligible hidden"));
                    }
                    for _ in 0..unit {
                        enter_cohort.push(closed[tenant].pop_front().expect("closed enter"));
                    }

                    // 1. Entries: reopen closed tickets with points >= 12.
                    for &idx in &enter_cohort {
                        let before = self.rows[idx].clone();
                        self.rows[idx].open = true;
                        self.rows[idx].points = 12 + (((step + idx) % 10) as i64);
                        let after = self.rows[idx].clone();
                        changes.push((before, after));
                    }
                    // 2. Modifications: keep membership and key, change points between distinct values >= 12.
                    for &idx in &mod_cohort {
                        let before = self.rows[idx].clone();
                        let cur = self.rows[idx].points;
                        let next = if cur >= 20 {
                            12 + ((cur - 12 + 3) % 8)
                        } else {
                            cur + 3
                        };
                        debug_assert!(next >= 12 && next != cur);
                        self.rows[idx].points = next;
                        let after = self.rows[idx].clone();
                        changes.push((before, after));
                    }
                    // 3. Exits: close matching tickets.
                    for &idx in &exit_cohort {
                        let before = self.rows[idx].clone();
                        self.rows[idx].open = false;
                        self.rows[idx].points = 5;
                        let after = self.rows[idx].clone();
                        changes.push((before, after));
                    }
                    // 4. Hidden-only: mutate real values on matching tickets (`secret_note` and
                    //    veiled/unselected `assignee`) while authorized projection stays equal.
                    for &idx in &hidden_cohort {
                        let before = self.rows[idx].clone();
                        self.rows[idx].secret_note = format!("hidden-{step}-{idx}");
                        self.rows[idx].assignee = format!("eng-{step}-{}", idx % 32);
                        let after = self.rows[idx].clone();
                        changes.push((before, after));
                    }

                    // Rotate cohorts back into pools (preserving constant pool sizes and exercising wraparound).
                    for idx in mod_cohort {
                        eligible[tenant].push_back(idx);
                    }
                    for idx in hidden_cohort {
                        eligible[tenant].push_back(idx);
                    }
                    for idx in enter_cohort {
                        eligible[tenant].push_back(idx);
                    }
                    for idx in exit_cohort {
                        closed[tenant].push_back(idx);
                    }
                }
                changes
            }
        }
    }
}

// --- Deterministic manual signal stream ---

#[derive(Default)]
struct SignalQueue {
    pending: VecDeque<()>,
    closed: bool,
    emitted: usize,
    popped: usize,
}

#[derive(Clone)]
struct SignalSender(Arc<Mutex<SignalQueue>>);

struct SignalReceiver(Arc<Mutex<SignalQueue>>);

fn signal_channel() -> (SignalSender, SignalReceiver) {
    let q = Arc::new(Mutex::new(SignalQueue::default()));
    (SignalSender(Arc::clone(&q)), SignalReceiver(q))
}

impl SignalSender {
    fn notify(&self) {
        let mut q = self.0.lock().unwrap();
        q.pending.push_back(());
        q.emitted += 1;
    }

    fn close(&self) {
        self.0.lock().unwrap().closed = true;
    }

    fn stats(&self) -> (usize, usize) {
        let q = self.0.lock().unwrap();
        (q.emitted, q.popped)
    }
}

impl Stream for SignalReceiver {
    type Item = ();

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut q = self.0.lock().unwrap();
        if let Some(()) = q.pending.pop_front() {
            q.popped += 1;
            Poll::Ready(Some(()))
        } else if q.closed {
            Poll::Ready(None)
        } else {
            Poll::Pending
        }
    }
}

// --- Yield-once future for slow-reader Pending coalescing ---

struct YieldOnce<T, F: FnOnce() -> T> {
    yielded: bool,
    make: Option<F>,
}

impl<T, F: FnOnce() -> T> Unpin for YieldOnce<T, F> {}

impl<T, F: FnOnce() -> T> Future for YieldOnce<T, F> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.yielded {
            self.yielded = true;
            Poll::Pending
        } else {
            Poll::Ready((self.make.take().expect("polled after ready"))())
        }
    }
}

fn poll_once<S: Stream + Unpin>(stream: &mut S) -> Poll<Option<S::Item>> {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    Pin::new(stream).poll_next(&mut cx)
}

fn drain_ready<
    S: Stream<Item = Result<KeyedChange<K, V>, KeyedError<E>>> + Unpin,
    K,
    V,
    E: std::fmt::Debug,
>(
    stream: &mut S,
) -> Vec<KeyedChange<K, V>> {
    let mut out = Vec::new();
    loop {
        match poll_once(stream) {
            Poll::Ready(Some(Ok(item))) => out.push(item),
            Poll::Ready(Some(Err(err))) => panic!("unexpected stream error: {err:?}"),
            Poll::Ready(None) | Poll::Pending => break,
        }
    }
    out
}

// --- Metrics summary ---

struct RunMetrics {
    scenario: String,
    rows: usize,
    subs: usize,
    samples: usize,
    preparations: usize,
    source_reads: usize,
    baselines: usize,
    batches: usize,
    dropped_inputs: usize,
    ttfa: Duration,
    median_update: Duration,
    max_update: Duration,
    retained_bytes: usize,
    peak_bytes: usize,
}

fn median(sorted: &[Duration]) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    let idx = ((sorted.len() as f64) * 0.50).ceil() as usize;
    sorted[idx.saturating_sub(1).min(sorted.len() - 1)]
}

fn fmt_dur(d: Duration) -> String {
    let us = d.as_secs_f64() * 1_000_000.0;
    if us >= 1_000.0 {
        format!("{:.2} ms", us / 1_000.0)
    } else {
        format!("{:.1} us", us)
    }
}

fn fmt_bytes(b: usize) -> String {
    if b >= 1024 * 1024 {
        format!("{:.2} MiB", b as f64 / (1024.0 * 1024.0))
    } else if b >= 1024 {
        format!("{:.1} KiB", b as f64 / 1024.0)
    } else {
        format!("{b} B")
    }
}

fn print_header() {
    println!(
        "{:<44} {:>7} {:>4} {:>4} {:>5} {:>6} {:>5} {:>5} {:>5} {:>10} {:>10} {:>10} {:>11} {:>11}",
        "Scenario",
        "Rows",
        "Subs",
        "Samp",
        "Preps",
        "Reads",
        "Base",
        "Batch",
        "Drop",
        "TTFA",
        "med upd",
        "max upd",
        "Retained",
        "Peak"
    );
    println!("{}", "-".repeat(156));
}

fn print_row(m: &RunMetrics) {
    println!(
        "{:<44} {:>7} {:>4} {:>4} {:>5} {:>6} {:>5} {:>5} {:>5} {:>10} {:>10} {:>10} {:>11} {:>11}",
        m.scenario,
        m.rows,
        m.subs,
        m.samples,
        m.preparations,
        m.source_reads,
        m.baselines,
        m.batches,
        m.dropped_inputs,
        fmt_dur(m.ttfa),
        fmt_dur(m.median_update),
        fmt_dur(m.max_update),
        fmt_bytes(m.retained_bytes),
        fmt_bytes(m.peak_bytes),
    );
}

// --- Guard / Permit builders ---

struct TicketGuard {
    veil_assignee: bool,
}

impl GuardContributor<()> for TicketGuard {
    fn check_column(&self, col: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
        if col.path == ["secret_note"] {
            AccessDecision::Deny("secret_note is restricted".into())
        } else {
            AccessDecision::Abstain
        }
    }

    fn veil(&self, col: &ColumnDef, _: &()) -> Option<linqr::guard::Veil<()>> {
        (self.veil_assignee && col.path == ["assignee"]).then_some(|_, _| "***".into())
    }
}

fn sub_tenant(sub_idx: usize, grant_mode: GrantMode) -> u32 {
    match grant_mode {
        GrantMode::Identical => 0,
        GrantMode::Distinct => (sub_idx % 2) as u32,
    }
}

fn sub_min_points(sub_idx: usize, grant_mode: GrantMode) -> i64 {
    match grant_mode {
        GrantMode::Identical => 8,
        GrantMode::Distinct => 8 + (sub_idx % 5) as i64,
    }
}

fn sub_selects_veiled_assignee(sub_idx: usize, grant_mode: GrantMode) -> bool {
    matches!(grant_mode, GrantMode::Distinct) && sub_idx % 2 == 1
}

fn make_wire_query_for(min_points: i64, select_assignee: bool) -> WireQuery {
    let select: Vec<&'static str> = if select_assignee {
        vec!["id", "points", "assignee"]
    } else {
        vec!["id", "points", "category"]
    };
    serde_json::from_value(json!({
        "filter": {
            "and": [
                { "field": "open", "op": "eq", "value": true },
                { "field": "points", "op": "ge", "value": min_points }
            ]
        },
        "select": select
    }))
    .expect("valid WireQuery")
}

fn make_permit_for(tenant: u32, veil_assignee: bool) -> Permit<Ticket> {
    let guard = Guard::allow_unclassified().with(TicketGuard { veil_assignee });
    Permit::new(Ticket::filter(move |t| t.tenant == tenant), guard, ())
}

fn make_wire_query(sub_idx: usize, grant_mode: GrantMode) -> WireQuery {
    make_wire_query_for(
        sub_min_points(sub_idx, grant_mode),
        sub_selects_veiled_assignee(sub_idx, grant_mode),
    )
}

fn make_permit(sub_idx: usize, grant_mode: GrantMode) -> Permit<Ticket> {
    make_permit_for(
        sub_tenant(sub_idx, grant_mode),
        sub_selects_veiled_assignee(sub_idx, grant_mode),
    )
}

// --- Steady-state per-batch invariants helper ---

fn assert_steady_batch<K, V>(
    workload: Workload,
    rows: usize,
    density: Density,
    baseline_len: usize,
    current_len: usize,
    deltas: &[Delta<(K, V)>],
    totals: &mut BatchCounts,
) {
    let c = BatchCounts::from_deltas(deltas);
    totals.add_assign(c);
    if workload == Workload::Steady {
        let exp = steady_expected_per_sub(rows, density);
        assert_eq!(
            c, exp,
            "steady batch mix mismatch: expected {exp:?}, got {c:?}"
        );
        assert_eq!(
            current_len, baseline_len,
            "steady subscriber cardinality drifted from baseline {baseline_len} to {current_len}"
        );
    }
}

fn assert_steady_totals(
    workload: Workload,
    rows: usize,
    density: Density,
    subs: usize,
    refreshes: usize,
    totals: BatchCounts,
) {
    if workload == Workload::Steady {
        let per = steady_expected_per_sub(rows, density);
        let expected = BatchCounts {
            entries: per.entries * subs * refreshes,
            modifications: per.modifications * subs * refreshes,
            exits: per.exits * subs * refreshes,
        };
        assert_eq!(
            totals, expected,
            "steady aggregate batch totals mismatch across {subs} subs x {refreshes} ticks"
        );
    }
}

// --- Shared immutable sample hub (scope-keyed, with Weak last-subscriber teardown) ---

struct SharedSampleInner<S> {
    cached: Mutex<Option<(u64, Arc<S>)>>,
}

struct SharedSampleHandle<S> {
    inner: Arc<SharedSampleInner<S>>,
}

impl<S> SharedSampleHandle<S> {
    fn get_or_acquire<E>(
        &self,
        rev: u64,
        acquire: impl FnOnce() -> Result<S, E>,
    ) -> Result<Arc<S>, E> {
        let mut guard = self.inner.cached.lock().unwrap();
        if let Some((cached_rev, sample)) = guard.as_ref() {
            if *cached_rev == rev {
                return Ok(Arc::clone(sample));
            }
        }
        let sample = Arc::new(acquire()?);
        *guard = Some((rev, Arc::clone(&sample)));
        Ok(sample)
    }
}

struct SharedSampleHub<S> {
    slot: Mutex<Weak<SharedSampleInner<S>>>,
}

impl<S> SharedSampleHub<S> {
    fn new() -> Self {
        Self {
            slot: Mutex::new(Weak::new()),
        }
    }

    fn subscribe(&self) -> SharedSampleHandle<S> {
        let mut slot = self.slot.lock().unwrap();
        if let Some(existing) = slot.upgrade() {
            return SharedSampleHandle { inner: existing };
        }
        let created = Arc::new(SharedSampleInner {
            cached: Mutex::new(None),
        });
        *slot = Arc::downgrade(&created);
        SharedSampleHandle { inner: created }
    }

    fn is_live(&self) -> bool {
        self.slot.lock().unwrap().upgrade().is_some()
    }
}

// --- Runner 1: Wire full-refresh ---

fn run_wire_full_refresh_once(
    workload: Workload,
    rows: usize,
    subs: usize,
    warmup: usize,
    refreshes: usize,
    density: Density,
    grant_mode: GrantMode,
    measure_memory: bool,
) -> RunMetrics {
    let mut driver = FixtureDriver::new(workload, rows);
    let current = Arc::new(Mutex::new((0u64, driver.rows().to_vec())));
    let reads = Arc::new(AtomicUsize::new(0));
    let mut preparations = 0usize;
    let max_rows = rows;

    if measure_memory {
        begin_memory_tracking();
    }

    let t0 = Instant::now();
    let mut senders = Vec::with_capacity(subs);
    let mut streams = Vec::with_capacity(subs);
    let mut states: Vec<BTreeMap<Vec<Scalar>, Value>> = Vec::with_capacity(subs);

    for i in 0..subs {
        let wq = make_wire_query(i, grant_mode);
        let permit = make_permit(i, grant_mode);
        let compiled: Arc<KeyedSelection<Ticket>> = Arc::new(
            wq.compile_keyed_selection(Some(&permit), max_rows)
                .expect("compile keyed selection"),
        );
        preparations += 1;

        let (tx, rx) = signal_channel();
        let current_ref = Arc::clone(&current);
        let reads_ref = Arc::clone(&reads);
        let stream = watch_keyed_snapshots(rx, max_rows, move || {
            let compiled = Arc::clone(&compiled);
            let current_ref = Arc::clone(&current_ref);
            let reads_ref = Arc::clone(&reads_ref);
            async move {
                reads_ref.fetch_add(1, Relaxed);
                let (rev, owned_rows) = {
                    let g = current_ref.lock().unwrap();
                    (g.0, g.1.clone())
                };
                let keyed_rows: Vec<KeyedRow> = compiled.bind(&owned_rows)?.run()?;
                let pairs = keyed_rows.into_iter().map(|r| (r.key, r.value)).collect();
                Ok::<_, linqr_wire::WireExecError<GuardedError<EvalError>>>(
                    CompleteSnapshot::with_revision(pairs, rev),
                )
            }
        });
        senders.push(tx);
        streams.push(stream);
        states.push(BTreeMap::new());
    }

    let mut baselines = 0usize;
    let mut baseline_lens = Vec::with_capacity(subs);
    for (i, s) in streams.iter_mut().enumerate() {
        let items = drain_ready(s);
        assert_eq!(items.len(), 1, "expected exactly 1 baseline");
        assert!(items[0].is_baseline());
        items[0].apply(&mut states[i]);
        baseline_lens.push(states[i].len());
        baselines += 1;
    }
    let ttfa = t0.elapsed();
    let baseline_reads = reads.load(Relaxed);

    // Synchronized warm-up ticks outside measured samples.
    let mut rev = 0u64;
    for _ in 0..warmup {
        rev += 1;
        driver.step(rev as usize, density);
        {
            let mut g = current.lock().unwrap();
            g.0 = rev;
            g.1 = driver.rows().to_vec();
        }
        for tx in &senders {
            tx.notify();
        }
        for (i, s) in streams.iter_mut().enumerate() {
            for item in drain_ready(s) {
                item.apply(&mut states[i]);
            }
        }
    }
    let reads_before_measured = reads.load(Relaxed);

    let mut batches = 0usize;
    let mut batch_totals = BatchCounts::default();
    let mut update_latencies = Vec::with_capacity(refreshes);
    for _ in 0..refreshes {
        rev += 1;
        driver.step(rev as usize, density);
        {
            let mut g = current.lock().unwrap();
            g.0 = rev;
            g.1 = driver.rows().to_vec();
        }
        let u0 = Instant::now();
        for tx in &senders {
            tx.notify();
        }
        let mut tick_items = Vec::with_capacity(subs);
        for (i, s) in streams.iter_mut().enumerate() {
            let items = drain_ready(s);
            for item in &items {
                item.apply(&mut states[i]);
            }
            tick_items.push((i, items));
        }
        update_latencies.push(u0.elapsed());

        // Check batch invariants outside timed interval.
        for (i, items) in tick_items {
            assert_eq!(items.len(), 1, "expected 1 batch per subscriber per tick");
            if let KeyedChange::Batch(ref deltas) = items[0] {
                assert_steady_batch(
                    workload,
                    rows,
                    density,
                    baseline_lens[i],
                    states[i].len(),
                    deltas,
                    &mut batch_totals,
                );
                batches += 1;
            } else {
                panic!("expected Batch");
            }
        }
    }

    let measured_reads = baseline_reads + (reads.load(Relaxed) - reads_before_measured);

    // End memory tracking BEFORE any final reference check or teardown.
    let (retained_bytes, peak_bytes) = if measure_memory {
        finish_memory_tracking()
    } else {
        (0, 0)
    };

    assert_eq!(baselines, subs);
    assert_eq!(batches, subs * refreshes);
    assert_steady_totals(workload, rows, density, subs, refreshes, batch_totals);

    for tx in &senders {
        tx.close();
    }
    drop(streams);
    drop(states);

    update_latencies.sort();
    RunMetrics {
        scenario: format!(
            "{}/wire-full/{}/{}",
            workload.label(),
            density.label(),
            grant_mode.label()
        ),
        rows,
        subs,
        samples: refreshes,
        preparations,
        source_reads: measured_reads,
        baselines,
        batches,
        dropped_inputs: 0,
        ttfa,
        median_update: median(&update_latencies),
        max_update: *update_latencies.last().unwrap_or(&Duration::ZERO),
        retained_bytes,
        peak_bytes,
    }
}

// --- Runner 2: Typed full-refresh ---

fn run_typed_full_refresh_once(
    workload: Workload,
    rows: usize,
    subs: usize,
    warmup: usize,
    refreshes: usize,
    density: Density,
    measure_memory: bool,
) -> RunMetrics {
    let mut driver = FixtureDriver::new(workload, rows);
    let current = Arc::new(Mutex::new((0u64, Arc::new(driver.rows().to_vec()))));
    let reads = Arc::new(AtomicUsize::new(0));
    let mut preparations = 0usize;
    let max_rows = rows;

    if measure_memory {
        begin_memory_tracking();
    }

    let t0 = Instant::now();
    let mut senders = Vec::with_capacity(subs);
    let mut streams = Vec::with_capacity(subs);
    let mut states: Vec<BTreeMap<u64, (u64, i64, u32)>> = Vec::with_capacity(subs);

    for _ in 0..subs {
        let plan = Ticket::plan()
            .query(|t| t.tenant == 0 && t.open && t.points >= 8)
            .select(|t| (t.id, t.points, t.category));
        preparations += 1;

        let (tx, rx) = signal_channel();
        let current_ref = Arc::clone(&current);
        let reads_ref = Arc::clone(&reads);
        let stream = watch_keyed_snapshots(rx, max_rows, move || {
            let plan = plan.clone();
            let current_ref = Arc::clone(&current_ref);
            let reads_ref = Arc::clone(&reads_ref);
            async move {
                reads_ref.fetch_add(1, Relaxed);
                let (rev, sample) = {
                    let g = current_ref.lock().unwrap();
                    (g.0, Arc::clone(&g.1))
                };
                let rows: Vec<(u64, i64, u32)> =
                    sample.as_slice().apply(&plan).take(max_rows + 1).all().run()?;
                let pairs = rows.into_iter().map(|r| (r.0, r)).collect();
                Ok::<_, EvalError>(CompleteSnapshot::with_revision(pairs, rev))
            }
        });
        senders.push(tx);
        streams.push(stream);
        states.push(BTreeMap::new());
    }

    let mut baselines = 0usize;
    let mut baseline_lens = Vec::with_capacity(subs);
    for (i, s) in streams.iter_mut().enumerate() {
        let items = drain_ready(s);
        assert_eq!(items.len(), 1);
        items[0].apply(&mut states[i]);
        baseline_lens.push(states[i].len());
        baselines += 1;
    }
    let ttfa = t0.elapsed();
    let baseline_reads = reads.load(Relaxed);

    let mut rev = 0u64;
    for _ in 0..warmup {
        rev += 1;
        driver.step(rev as usize, density);
        {
            let mut g = current.lock().unwrap();
            g.0 = rev;
            g.1 = Arc::new(driver.rows().to_vec());
        }
        for tx in &senders {
            tx.notify();
        }
        for (i, s) in streams.iter_mut().enumerate() {
            for item in drain_ready(s) {
                item.apply(&mut states[i]);
            }
        }
    }
    let reads_before_measured = reads.load(Relaxed);

    let mut batches = 0usize;
    let mut batch_totals = BatchCounts::default();
    let mut update_latencies = Vec::with_capacity(refreshes);
    for _ in 0..refreshes {
        rev += 1;
        driver.step(rev as usize, density);
        {
            let mut g = current.lock().unwrap();
            g.0 = rev;
            g.1 = Arc::new(driver.rows().to_vec());
        }
        let u0 = Instant::now();
        for tx in &senders {
            tx.notify();
        }
        let mut tick_items = Vec::with_capacity(subs);
        for (i, s) in streams.iter_mut().enumerate() {
            let items = drain_ready(s);
            for item in &items {
                item.apply(&mut states[i]);
            }
            tick_items.push((i, items));
        }
        update_latencies.push(u0.elapsed());

        for (i, items) in tick_items {
            assert_eq!(items.len(), 1);
            if let KeyedChange::Batch(ref deltas) = items[0] {
                assert_steady_batch(
                    workload,
                    rows,
                    density,
                    baseline_lens[i],
                    states[i].len(),
                    deltas,
                    &mut batch_totals,
                );
                batches += 1;
            } else {
                panic!("expected Batch");
            }
        }
    }

    let measured_reads = baseline_reads + (reads.load(Relaxed) - reads_before_measured);

    let (retained_bytes, peak_bytes) = if measure_memory {
        finish_memory_tracking()
    } else {
        (0, 0)
    };

    assert_eq!(baselines, subs);
    assert_eq!(batches, subs * refreshes);
    assert_steady_totals(workload, rows, density, subs, refreshes, batch_totals);

    for tx in &senders {
        tx.close();
    }
    drop(streams);
    drop(states);

    update_latencies.sort();
    RunMetrics {
        scenario: format!("{}/typed-full/{}/identical", workload.label(), density.label()),
        rows,
        subs,
        samples: refreshes,
        preparations,
        source_reads: measured_reads,
        baselines,
        batches,
        dropped_inputs: 0,
        ttfa,
        median_update: median(&update_latencies),
        max_update: *update_latencies.last().unwrap_or(&Duration::ZERO),
        retained_bytes,
        peak_bytes,
    }
}

// --- Runner 3: SQLite wire full-refresh ---

fn run_sqlite_full_refresh_once(
    workload: Workload,
    rows: usize,
    subs: usize,
    warmup: usize,
    refreshes: usize,
    density: Density,
    measure_memory: bool,
) -> RunMetrics {
    let mut driver = FixtureDriver::new(workload, rows);
    let db = Arc::new(Sqlite::in_memory().expect("sqlite in-memory"));
    db.create_table::<Ticket>().expect("create table");
    db.insert(driver.rows()).expect("insert fixture");

    let rev = Arc::new(AtomicUsize::new(0));
    let reads = Arc::new(AtomicUsize::new(0));
    let mut preparations = 0usize;
    let max_rows = rows;

    if measure_memory {
        begin_memory_tracking();
    }

    let t0 = Instant::now();
    let mut senders = Vec::with_capacity(subs);
    let mut streams = Vec::with_capacity(subs);
    let mut states: Vec<BTreeMap<Vec<Scalar>, Value>> = Vec::with_capacity(subs);

    for i in 0..subs {
        let wq = make_wire_query(i, GrantMode::Identical);
        let permit = make_permit(i, GrantMode::Identical);
        let compiled: Arc<KeyedSelection<Ticket>> = Arc::new(
            wq.compile_keyed_selection(Some(&permit), max_rows)
                .expect("compile keyed selection"),
        );
        preparations += 1;

        let (tx, rx) = signal_channel();
        let db_ref = Arc::clone(&db);
        let rev_ref = Arc::clone(&rev);
        let reads_ref = Arc::clone(&reads);
        let stream = watch_keyed_snapshots(rx, max_rows, move || {
            let compiled = Arc::clone(&compiled);
            let db_ref = Arc::clone(&db_ref);
            let rev_ref = Arc::clone(&rev_ref);
            let reads_ref = Arc::clone(&reads_ref);
            async move {
                reads_ref.fetch_add(1, Relaxed);
                let table = db_ref.table::<Ticket>();
                let keyed_rows: Vec<KeyedRow> = compiled.bind(&table)?.run()?;
                let pairs = keyed_rows.into_iter().map(|r| (r.key, r.value)).collect();
                Ok::<_, linqr_wire::WireExecError<GuardedError<linqr_store::StorageError>>>(
                    CompleteSnapshot::with_revision(pairs, rev_ref.load(Relaxed) as u64),
                )
            }
        });
        senders.push(tx);
        streams.push(stream);
        states.push(BTreeMap::new());
    }

    let mut baselines = 0usize;
    let mut baseline_lens = Vec::with_capacity(subs);
    for (i, s) in streams.iter_mut().enumerate() {
        let items = drain_ready(s);
        assert_eq!(items.len(), 1);
        items[0].apply(&mut states[i]);
        baseline_lens.push(states[i].len());
        baselines += 1;
    }
    let ttfa = t0.elapsed();
    let baseline_reads = reads.load(Relaxed);

    let mut step = 0usize;
    for _ in 0..warmup {
        step += 1;
        driver.step(step, density);
        db.replace_rows(driver.rows()).expect("replace rows");
        rev.store(step, Relaxed);
        for tx in &senders {
            tx.notify();
        }
        for (i, s) in streams.iter_mut().enumerate() {
            for item in drain_ready(s) {
                item.apply(&mut states[i]);
            }
        }
    }
    let reads_before_measured = reads.load(Relaxed);

    let mut batches = 0usize;
    let mut batch_totals = BatchCounts::default();
    let mut update_latencies = Vec::with_capacity(refreshes);
    for _ in 0..refreshes {
        step += 1;
        driver.step(step, density);
        db.replace_rows(driver.rows()).expect("replace rows");
        rev.store(step, Relaxed);

        let u0 = Instant::now();
        for tx in &senders {
            tx.notify();
        }
        let mut tick_items = Vec::with_capacity(subs);
        for (i, s) in streams.iter_mut().enumerate() {
            let items = drain_ready(s);
            for item in &items {
                item.apply(&mut states[i]);
            }
            tick_items.push((i, items));
        }
        update_latencies.push(u0.elapsed());

        for (i, items) in tick_items {
            assert_eq!(items.len(), 1);
            if let KeyedChange::Batch(ref deltas) = items[0] {
                assert_steady_batch(
                    workload,
                    rows,
                    density,
                    baseline_lens[i],
                    states[i].len(),
                    deltas,
                    &mut batch_totals,
                );
                batches += 1;
            } else {
                panic!("expected Batch");
            }
        }
    }

    let measured_reads = baseline_reads + (reads.load(Relaxed) - reads_before_measured);

    let (retained_bytes, peak_bytes) = if measure_memory {
        finish_memory_tracking()
    } else {
        (0, 0)
    };

    assert_eq!(baselines, subs);
    assert_eq!(batches, subs * refreshes);
    assert_steady_totals(workload, rows, density, subs, refreshes, batch_totals);

    for tx in &senders {
        tx.close();
    }
    drop(streams);
    drop(states);

    update_latencies.sort();
    RunMetrics {
        scenario: format!(
            "{}/sqlite-wire-full/{}/identical",
            workload.label(),
            density.label()
        ),
        rows,
        subs,
        samples: refreshes,
        preparations,
        source_reads: measured_reads,
        baselines,
        batches,
        dropped_inputs: 0,
        ttfa,
        median_update: median(&update_latencies),
        max_update: *update_latencies.last().unwrap_or(&Duration::ZERO),
        retained_bytes,
        peak_bytes,
    }
}

// --- Runner 4: Wire shared immutable sample (per-tenant scope-compatible hub) ---

fn run_wire_shared_sample_once(
    workload: Workload,
    rows: usize,
    subs: usize,
    warmup: usize,
    refreshes: usize,
    density: Density,
    grant_mode: GrantMode,
    measure_memory: bool,
) -> RunMetrics {
    let mut driver = FixtureDriver::new(workload, rows);
    let current = Arc::new(Mutex::new((0u64, driver.rows().to_vec())));
    let reads = Arc::new(AtomicUsize::new(0));
    // One compatible immutable sample hub per tenant scope (`tenant == 0` / `tenant == 1`).
    let hubs = [
        Arc::new(SharedSampleHub::<Vec<Ticket>>::new()),
        Arc::new(SharedSampleHub::<Vec<Ticket>>::new()),
    ];
    let mut preparations = 0usize;
    let max_rows = rows;

    if measure_memory {
        begin_memory_tracking();
    }

    let t0 = Instant::now();
    let mut senders = Vec::with_capacity(subs);
    let mut streams = Vec::with_capacity(subs);
    let mut states: Vec<BTreeMap<Vec<Scalar>, Value>> = Vec::with_capacity(subs);

    for i in 0..subs {
        let tenant = sub_tenant(i, grant_mode);
        let wq = make_wire_query(i, grant_mode);
        let permit = make_permit(i, grant_mode);
        let compiled: Arc<KeyedSelection<Ticket>> = Arc::new(
            wq.compile_keyed_selection(Some(&permit), max_rows)
                .expect("compile keyed selection"),
        );
        preparations += 1;

        let (tx, rx) = signal_channel();
        let current_ref = Arc::clone(&current);
        let reads_ref = Arc::clone(&reads);
        let handle = Arc::new(hubs[tenant as usize].subscribe());
        let stream = watch_keyed_snapshots(rx, max_rows, move || {
            let compiled = Arc::clone(&compiled);
            let current_ref = Arc::clone(&current_ref);
            let reads_ref = Arc::clone(&reads_ref);
            let handle = Arc::clone(&handle);
            async move {
                let rev = current_ref.lock().unwrap().0;
                let sample = handle
                    .get_or_acquire::<EvalError>(rev, || {
                        reads_ref.fetch_add(1, Relaxed);
                        let g = current_ref.lock().unwrap();
                        Ok(g.1.iter().filter(|t| t.tenant == tenant).cloned().collect())
                    })
                    .map_err(|e| linqr_wire::WireExecError::Source(GuardedError::Source(e)))?;
                let keyed_rows: Vec<KeyedRow> = compiled.bind(sample.as_slice())?.run()?;
                let pairs = keyed_rows.into_iter().map(|r| (r.key, r.value)).collect();
                Ok::<_, linqr_wire::WireExecError<GuardedError<EvalError>>>(
                    CompleteSnapshot::with_revision(pairs, rev),
                )
            }
        });
        senders.push(tx);
        streams.push(stream);
        states.push(BTreeMap::new());
    }

    let mut baselines = 0usize;
    let mut baseline_lens = Vec::with_capacity(subs);
    for (i, s) in streams.iter_mut().enumerate() {
        let items = drain_ready(s);
        assert_eq!(items.len(), 1);
        items[0].apply(&mut states[i]);
        baseline_lens.push(states[i].len());
        baselines += 1;
    }
    let ttfa = t0.elapsed();
    let baseline_reads = reads.load(Relaxed);

    let mut rev = 0u64;
    for _ in 0..warmup {
        rev += 1;
        driver.step(rev as usize, density);
        {
            let mut g = current.lock().unwrap();
            g.0 = rev;
            g.1 = driver.rows().to_vec();
        }
        for tx in &senders {
            tx.notify();
        }
        for (i, s) in streams.iter_mut().enumerate() {
            for item in drain_ready(s) {
                item.apply(&mut states[i]);
            }
        }
    }
    let reads_before_measured = reads.load(Relaxed);

    let mut batches = 0usize;
    let mut batch_totals = BatchCounts::default();
    let mut update_latencies = Vec::with_capacity(refreshes);
    for _ in 0..refreshes {
        rev += 1;
        driver.step(rev as usize, density);
        {
            let mut g = current.lock().unwrap();
            g.0 = rev;
            g.1 = driver.rows().to_vec();
        }
        let u0 = Instant::now();
        for tx in &senders {
            tx.notify();
        }
        let mut tick_items = Vec::with_capacity(subs);
        for (i, s) in streams.iter_mut().enumerate() {
            let items = drain_ready(s);
            for item in &items {
                item.apply(&mut states[i]);
            }
            tick_items.push((i, items));
        }
        update_latencies.push(u0.elapsed());

        for (i, items) in tick_items {
            assert_eq!(items.len(), 1);
            if let KeyedChange::Batch(ref deltas) = items[0] {
                assert_steady_batch(
                    workload,
                    rows,
                    density,
                    baseline_lens[i],
                    states[i].len(),
                    deltas,
                    &mut batch_totals,
                );
                batches += 1;
            } else {
                panic!("expected Batch");
            }
        }
    }

    let measured_reads = baseline_reads + (reads.load(Relaxed) - reads_before_measured);

    let (retained_bytes, peak_bytes) = if measure_memory {
        finish_memory_tracking()
    } else {
        (0, 0)
    };

    assert_eq!(baselines, subs);
    assert_eq!(batches, subs * refreshes);
    assert_steady_totals(workload, rows, density, subs, refreshes, batch_totals);

    for tx in &senders {
        tx.close();
    }
    drop(streams);
    drop(states);
    for (tenant, hub) in hubs.iter().enumerate() {
        assert!(
            !hub.is_live(),
            "shared sample hub for tenant {tenant} must tear down when the last subscriber drops"
        );
    }

    update_latencies.sort();
    RunMetrics {
        scenario: format!(
            "{}/wire-shared/{}/{}",
            workload.label(),
            density.label(),
            grant_mode.label()
        ),
        rows,
        subs,
        samples: refreshes,
        preparations,
        source_reads: measured_reads,
        baselines,
        batches,
        dropped_inputs: 0,
        ttfa,
        median_update: median(&update_latencies),
        max_update: *update_latencies.last().unwrap_or(&Duration::ZERO),
        retained_bytes,
        peak_bytes,
    }
}

// --- Runner 5: SQLite wire shared immutable sample ---

fn run_sqlite_shared_sample_once(
    workload: Workload,
    rows: usize,
    subs: usize,
    warmup: usize,
    refreshes: usize,
    density: Density,
    measure_memory: bool,
) -> RunMetrics {
    let mut driver = FixtureDriver::new(workload, rows);
    let db = Arc::new(Sqlite::in_memory().expect("sqlite in-memory"));
    db.create_table::<Ticket>().expect("create table");
    db.insert(driver.rows()).expect("insert fixture");

    let rev = Arc::new(AtomicUsize::new(0));
    let reads = Arc::new(AtomicUsize::new(0));
    let hub = Arc::new(SharedSampleHub::<Vec<Ticket>>::new());
    let mut preparations = 0usize;
    let max_rows = rows;

    if measure_memory {
        begin_memory_tracking();
    }

    let t0 = Instant::now();
    let mut senders = Vec::with_capacity(subs);
    let mut streams = Vec::with_capacity(subs);
    let mut states: Vec<BTreeMap<Vec<Scalar>, Value>> = Vec::with_capacity(subs);

    for i in 0..subs {
        let wq = make_wire_query(i, GrantMode::Identical);
        let permit = make_permit(i, GrantMode::Identical);
        let compiled: Arc<KeyedSelection<Ticket>> = Arc::new(
            wq.compile_keyed_selection(Some(&permit), max_rows)
                .expect("compile keyed selection"),
        );
        preparations += 1;

        let (tx, rx) = signal_channel();
        let db_ref = Arc::clone(&db);
        let rev_ref = Arc::clone(&rev);
        let reads_ref = Arc::clone(&reads);
        let handle = Arc::new(hub.subscribe());
        let stream = watch_keyed_snapshots(rx, max_rows, move || {
            let compiled = Arc::clone(&compiled);
            let db_ref = Arc::clone(&db_ref);
            let rev_ref = Arc::clone(&rev_ref);
            let reads_ref = Arc::clone(&reads_ref);
            let handle = Arc::clone(&handle);
            async move {
                let r = rev_ref.load(Relaxed) as u64;
                let sample = handle
                    .get_or_acquire::<linqr_store::StorageError>(r, || {
                        reads_ref.fetch_add(1, Relaxed);
                        let table = db_ref.table::<Ticket>();
                        table.query(|t| t.tenant == 0).all().run()
                    })
                    .map_err(|e| linqr_wire::WireExecError::Source(GuardedError::Source(e)))?;
                let keyed_rows: Vec<KeyedRow> = compiled
                    .bind(sample.as_slice())
                    .map_err(linqr_wire::WireExecError::Wire)?
                    .run()
                    .map_err(|err| match err {
                        linqr_wire::WireExecError::Wire(w) => linqr_wire::WireExecError::Wire(w),
                        linqr_wire::WireExecError::Source(GuardedError::Denied(d)) => {
                            linqr_wire::WireExecError::Source(GuardedError::Denied(d))
                        }
                        linqr_wire::WireExecError::Source(GuardedError::Source(e)) => {
                            panic!("eval error over sampled rows: {e}")
                        }
                    })?;
                let pairs = keyed_rows.into_iter().map(|r| (r.key, r.value)).collect();
                Ok::<_, linqr_wire::WireExecError<GuardedError<linqr_store::StorageError>>>(
                    CompleteSnapshot::with_revision(pairs, r),
                )
            }
        });
        senders.push(tx);
        streams.push(stream);
        states.push(BTreeMap::new());
    }

    let mut baselines = 0usize;
    let mut baseline_lens = Vec::with_capacity(subs);
    for (i, s) in streams.iter_mut().enumerate() {
        let items = drain_ready(s);
        assert_eq!(items.len(), 1);
        items[0].apply(&mut states[i]);
        baseline_lens.push(states[i].len());
        baselines += 1;
    }
    let ttfa = t0.elapsed();
    let baseline_reads = reads.load(Relaxed);

    let mut step = 0usize;
    for _ in 0..warmup {
        step += 1;
        driver.step(step, density);
        db.replace_rows(driver.rows()).expect("replace rows");
        rev.store(step, Relaxed);
        for tx in &senders {
            tx.notify();
        }
        for (i, s) in streams.iter_mut().enumerate() {
            for item in drain_ready(s) {
                item.apply(&mut states[i]);
            }
        }
    }
    let reads_before_measured = reads.load(Relaxed);

    let mut batches = 0usize;
    let mut batch_totals = BatchCounts::default();
    let mut update_latencies = Vec::with_capacity(refreshes);
    for _ in 0..refreshes {
        step += 1;
        driver.step(step, density);
        db.replace_rows(driver.rows()).expect("replace rows");
        rev.store(step, Relaxed);

        let u0 = Instant::now();
        for tx in &senders {
            tx.notify();
        }
        let mut tick_items = Vec::with_capacity(subs);
        for (i, s) in streams.iter_mut().enumerate() {
            let items = drain_ready(s);
            for item in &items {
                item.apply(&mut states[i]);
            }
            tick_items.push((i, items));
        }
        update_latencies.push(u0.elapsed());

        for (i, items) in tick_items {
            assert_eq!(items.len(), 1);
            if let KeyedChange::Batch(ref deltas) = items[0] {
                assert_steady_batch(
                    workload,
                    rows,
                    density,
                    baseline_lens[i],
                    states[i].len(),
                    deltas,
                    &mut batch_totals,
                );
                batches += 1;
            } else {
                panic!("expected Batch");
            }
        }
    }

    let measured_reads = baseline_reads + (reads.load(Relaxed) - reads_before_measured);

    let (retained_bytes, peak_bytes) = if measure_memory {
        finish_memory_tracking()
    } else {
        (0, 0)
    };

    assert_eq!(baselines, subs);
    assert_eq!(batches, subs * refreshes);
    assert_steady_totals(workload, rows, density, subs, refreshes, batch_totals);

    for tx in &senders {
        tx.close();
    }
    drop(streams);
    drop(states);
    assert!(
        !hub.is_live(),
        "SQLite shared sample hub must tear down on last drop"
    );

    update_latencies.sort();
    RunMetrics {
        scenario: format!(
            "{}/sqlite-wire-shared/{}/identical",
            workload.label(),
            density.label()
        ),
        rows,
        subs,
        samples: refreshes,
        preparations,
        source_reads: measured_reads,
        baselines,
        batches,
        dropped_inputs: 0,
        ttfa,
        median_update: median(&update_latencies),
        max_update: *update_latencies.last().unwrap_or(&Duration::ZERO),
        retained_bytes,
        peak_bytes,
    }
}

// --- Runner 6: Incremental CDC via Router + KeyedSelection::subscribe_router + KeyedCdcState ---

fn route_membership_pairs<T: Queryable>(
    router: &Router<T>,
    pairs: &[(T, T)],
    before_buf: &mut Vec<SubId>,
    after_buf: &mut Vec<SubId>,
    mut on_change: impl FnMut(SubId, Option<&T>, Option<&T>),
) {
    for (before, after) in pairs {
        router.route_into(before, before_buf).expect("route before");
        router.route_into(after, after_buf).expect("route after");
        let (mut bi, mut ai) = (0usize, 0usize);
        while bi < before_buf.len() && ai < after_buf.len() {
            match before_buf[bi].cmp(&after_buf[ai]) {
                std::cmp::Ordering::Less => {
                    on_change(before_buf[bi], Some(before), None);
                    bi += 1;
                }
                std::cmp::Ordering::Greater => {
                    on_change(after_buf[ai], None, Some(after));
                    ai += 1;
                }
                std::cmp::Ordering::Equal => {
                    on_change(before_buf[bi], Some(before), Some(after));
                    bi += 1;
                    ai += 1;
                }
            }
        }
        while bi < before_buf.len() {
            on_change(before_buf[bi], Some(before), None);
            bi += 1;
        }
        while ai < after_buf.len() {
            on_change(after_buf[ai], None, Some(after));
            ai += 1;
        }
    }
}

fn run_typed_cdc_once(
    workload: Workload,
    rows: usize,
    subs: usize,
    warmup: usize,
    refreshes: usize,
    density: Density,
    measure_memory: bool,
) -> RunMetrics {
    let mut driver = FixtureDriver::new(workload, rows);
    let max_rows = rows;
    let mut preparations = 0usize;

    if measure_memory {
        begin_memory_tracking();
    }

    let t0 = Instant::now();
    let mut router = Router::<Ticket>::new();
    let mut sub_index: BTreeMap<SubId, usize> = BTreeMap::new();
    let mut cdc_states: Vec<KeyedCdcState<u64, (u64, i64, u32)>> = Vec::with_capacity(subs);
    let mut materialized: Vec<BTreeMap<u64, (u64, i64, u32)>> = Vec::with_capacity(subs);
    let mut baseline_rows: Vec<Vec<(u64, (u64, i64, u32))>> = vec![Vec::new(); subs];

    for i in 0..subs {
        let filter = Ticket::filter(|t| t.tenant == 0 && t.open && t.points >= 8);
        let id = router.subscribe(filter).expect("subscribe router");
        sub_index.insert(id, i);
        cdc_states.push(KeyedCdcState::new(max_rows));
        materialized.push(BTreeMap::new());
        preparations += 1;
    }

    let mut source_reads = 1usize; // initial baseline scan
    let mut hits = Vec::new();
    for row in driver.rows() {
        router.route_into(row, &mut hits).expect("baseline route");
        for &sid in &hits {
            let idx = sub_index[&sid];
            baseline_rows[idx].push((row.id, (row.id, row.points, row.category)));
        }
    }
    let mut baselines = 0usize;
    let mut baseline_lens = Vec::with_capacity(subs);
    for (i, rows_vec) in baseline_rows.into_iter().enumerate() {
        let base = cdc_states[i]
            .reset_baseline(CompleteSnapshot::with_revision(rows_vec, 0))
            .expect("baseline");
        base.apply(&mut materialized[i]);
        baseline_lens.push(materialized[i].len());
        baselines += 1;
    }
    let ttfa = t0.elapsed();

    let mut before_buf = Vec::new();
    let mut after_buf = Vec::new();
    let mut per_sub_ops: Vec<Vec<KeyedCdcOp<u64, (u64, i64, u32)>>> = vec![Vec::new(); subs];
    let mut touched = Vec::new();
    let mut touched_flag = vec![false; subs];

    let mut step = 0usize;
    // Synchronized warm-up ticks outside measured samples.
    for _ in 0..warmup {
        step += 1;
        let pairs = driver.step(step, density);
        route_membership_pairs(
            &router,
            &pairs,
            &mut before_buf,
            &mut after_buf,
            |sid, before, after| {
                let idx = sub_index[&sid];
                if !touched_flag[idx] {
                    touched_flag[idx] = true;
                    touched.push(idx);
                }
                match (before, after) {
                    (Some(b), None) => per_sub_ops[idx].push(KeyedCdcOp::Exited(b.id)),
                    (None, Some(a)) => per_sub_ops[idx]
                        .push(KeyedCdcOp::Entered(a.id, (a.id, a.points, a.category))),
                    (Some(b), Some(a)) => per_sub_ops[idx].push(KeyedCdcOp::Modified {
                        before_key: b.id,
                        after_key: a.id,
                        after_value: (a.id, a.points, a.category),
                    }),
                    (None, None) => {}
                }
            },
        );
        for idx in touched.drain(..) {
            touched_flag[idx] = false;
            if let KeyedCdcOutcome::Batch(change) = cdc_states[idx]
                .apply_cdc_batch(step as u64, per_sub_ops[idx].drain(..))
                .expect("warmup cdc batch")
            {
                change.apply(&mut materialized[idx]);
            }
        }
        for state in &mut cdc_states {
            if state.last_revision() != Some(step as u64) {
                let _ = state.apply_cdc_batch(step as u64, std::iter::empty()).unwrap();
            }
        }
    }

    let mut batches = 0usize;
    let mut batch_totals = BatchCounts::default();
    let mut update_latencies = Vec::with_capacity(refreshes);
    for _ in 0..refreshes {
        step += 1;
        let pairs = driver.step(step, density);
        let u0 = Instant::now();
        source_reads += 1;
        route_membership_pairs(
            &router,
            &pairs,
            &mut before_buf,
            &mut after_buf,
            |sid, before, after| {
                let idx = sub_index[&sid];
                if !touched_flag[idx] {
                    touched_flag[idx] = true;
                    touched.push(idx);
                }
                match (before, after) {
                    (Some(b), None) => per_sub_ops[idx].push(KeyedCdcOp::Exited(b.id)),
                    (None, Some(a)) => per_sub_ops[idx]
                        .push(KeyedCdcOp::Entered(a.id, (a.id, a.points, a.category))),
                    (Some(b), Some(a)) => per_sub_ops[idx].push(KeyedCdcOp::Modified {
                        before_key: b.id,
                        after_key: a.id,
                        after_value: (a.id, a.points, a.category),
                    }),
                    (None, None) => {}
                }
            },
        );
        let mut tick_changes = Vec::with_capacity(touched.len());
        for idx in touched.drain(..) {
            touched_flag[idx] = false;
            match cdc_states[idx]
                .apply_cdc_batch(step as u64, per_sub_ops[idx].drain(..))
                .expect("apply cdc batch")
            {
                KeyedCdcOutcome::Batch(change) => {
                    change.apply(&mut materialized[idx]);
                    tick_changes.push((idx, change));
                }
                KeyedCdcOutcome::Unchanged => {}
                KeyedCdcOutcome::HistoryLost { .. } => panic!("unexpected gap in contiguous CDC"),
            }
        }
        for state in &mut cdc_states {
            if state.last_revision() != Some(step as u64) {
                let out = state
                    .apply_cdc_batch(step as u64, std::iter::empty())
                    .expect("advance revision");
                assert_eq!(out, KeyedCdcOutcome::Unchanged);
            }
        }
        update_latencies.push(u0.elapsed());

        assert_eq!(tick_changes.len(), subs);
        for (idx, change) in tick_changes {
            if let KeyedChange::Batch(ref deltas) = change {
                assert_steady_batch(
                    workload,
                    rows,
                    density,
                    baseline_lens[idx],
                    materialized[idx].len(),
                    deltas,
                    &mut batch_totals,
                );
                batches += 1;
            }
        }
    }

    // End memory tracking BEFORE constructing the reference check map!
    let (retained_bytes, peak_bytes) = if measure_memory {
        finish_memory_tracking()
    } else {
        (0, 0)
    };

    // Final exact equivalence check outside memory tracking and timing.
    let expected: BTreeMap<u64, (u64, i64, u32)> = driver
        .rows()
        .iter()
        .filter(|t| t.tenant == 0 && t.open && t.points >= 8)
        .map(|t| (t.id, (t.id, t.points, t.category)))
        .collect();
    assert_eq!(
        materialized[0], expected,
        "typed CDC must match fresh query exactly"
    );
    assert_eq!(baselines, subs);
    assert_eq!(batches, subs * refreshes);
    assert_steady_totals(workload, rows, density, subs, refreshes, batch_totals);

    update_latencies.sort();
    RunMetrics {
        scenario: format!("{}/typed-cdc/{}/identical", workload.label(), density.label()),
        rows,
        subs,
        samples: refreshes,
        preparations,
        source_reads,
        baselines,
        batches,
        dropped_inputs: 0,
        ttfa,
        median_update: median(&update_latencies),
        max_update: *update_latencies.last().unwrap_or(&Duration::ZERO),
        retained_bytes,
        peak_bytes,
    }
}

fn run_wire_cdc_once(
    workload: Workload,
    rows: usize,
    subs: usize,
    warmup: usize,
    refreshes: usize,
    density: Density,
    grant_mode: GrantMode,
    measure_memory: bool,
) -> RunMetrics {
    let mut driver = FixtureDriver::new(workload, rows);
    let max_rows = rows;
    let mut preparations = 0usize;

    if measure_memory {
        begin_memory_tracking();
    }

    let t0 = Instant::now();
    let mut router = Router::<Ticket>::new();
    let mut sub_index: BTreeMap<SubId, usize> = BTreeMap::new();
    let mut presenters: Vec<KeyedRowPresenter<Ticket>> = Vec::with_capacity(subs);
    let mut cdc_states: Vec<KeyedCdcState<Vec<Scalar>, Value>> = Vec::with_capacity(subs);
    let mut materialized: Vec<BTreeMap<Vec<Scalar>, Value>> = Vec::with_capacity(subs);
    let mut baseline_rows: Vec<Vec<(Vec<Scalar>, Value)>> = vec![Vec::new(); subs];

    for i in 0..subs {
        let wq = make_wire_query(i, grant_mode);
        let permit = make_permit(i, grant_mode);
        let sel = wq
            .compile_keyed_selection(Some(&permit), max_rows)
            .expect("compile keyed selection");
        let (sid, presenter) = sel
            .subscribe_router(&mut router, None)
            .expect("subscribe router");
        sub_index.insert(sid, i);
        presenters.push(presenter);
        cdc_states.push(KeyedCdcState::new(max_rows));
        materialized.push(BTreeMap::new());
        preparations += 1;
    }

    let mut source_reads = 1usize; // initial baseline scan
    let mut hits = Vec::new();
    for row in driver.rows() {
        router.route_into(row, &mut hits).expect("baseline route");
        for &sid in &hits {
            let idx = sub_index[&sid];
            let kr = presenters[idx].present_row(row).expect("present row");
            baseline_rows[idx].push((kr.key, kr.value));
        }
    }
    let mut baselines = 0usize;
    let mut baseline_lens = Vec::with_capacity(subs);
    for (i, rows_vec) in baseline_rows.into_iter().enumerate() {
        let base = cdc_states[i]
            .reset_baseline(CompleteSnapshot::with_revision(rows_vec, 0))
            .expect("baseline");
        base.apply(&mut materialized[i]);
        baseline_lens.push(materialized[i].len());
        baselines += 1;
    }
    let ttfa = t0.elapsed();

    let mut before_buf = Vec::new();
    let mut after_buf = Vec::new();
    let mut per_sub_ops: Vec<Vec<KeyedCdcOp<Vec<Scalar>, Value>>> = vec![Vec::new(); subs];
    let mut touched = Vec::new();
    let mut touched_flag = vec![false; subs];

    let mut step = 0usize;
    for _ in 0..warmup {
        step += 1;
        let pairs = driver.step(step, density);
        route_membership_pairs(
            &router,
            &pairs,
            &mut before_buf,
            &mut after_buf,
            |sid, before, after| {
                let idx = sub_index[&sid];
                if !touched_flag[idx] {
                    touched_flag[idx] = true;
                    touched.push(idx);
                }
                match (before, after) {
                    (Some(b), None) => {
                        let kr = presenters[idx].present_row(b).expect("present before");
                        per_sub_ops[idx].push(KeyedCdcOp::Exited(kr.key));
                    }
                    (None, Some(a)) => {
                        let kr = presenters[idx].present_row(a).expect("present after");
                        per_sub_ops[idx].push(KeyedCdcOp::Entered(kr.key, kr.value));
                    }
                    (Some(b), Some(a)) => {
                        let kb = presenters[idx].present_row(b).expect("present before");
                        let ka = presenters[idx].present_row(a).expect("present after");
                        per_sub_ops[idx].push(KeyedCdcOp::Modified {
                            before_key: kb.key,
                            after_key: ka.key,
                            after_value: ka.value,
                        });
                    }
                    (None, None) => {}
                }
            },
        );
        for idx in touched.drain(..) {
            touched_flag[idx] = false;
            if let KeyedCdcOutcome::Batch(change) = cdc_states[idx]
                .apply_cdc_batch(step as u64, per_sub_ops[idx].drain(..))
                .expect("warmup cdc batch")
            {
                change.apply(&mut materialized[idx]);
            }
        }
        for state in &mut cdc_states {
            if state.last_revision() != Some(step as u64) {
                let _ = state.apply_cdc_batch(step as u64, std::iter::empty()).unwrap();
            }
        }
    }

    let mut batches = 0usize;
    let mut batch_totals = BatchCounts::default();
    let mut update_latencies = Vec::with_capacity(refreshes);
    for _ in 0..refreshes {
        step += 1;
        let pairs = driver.step(step, density);
        let u0 = Instant::now();
        source_reads += 1;
        route_membership_pairs(
            &router,
            &pairs,
            &mut before_buf,
            &mut after_buf,
            |sid, before, after| {
                let idx = sub_index[&sid];
                if !touched_flag[idx] {
                    touched_flag[idx] = true;
                    touched.push(idx);
                }
                match (before, after) {
                    (Some(b), None) => {
                        let kr = presenters[idx].present_row(b).expect("present before");
                        per_sub_ops[idx].push(KeyedCdcOp::Exited(kr.key));
                    }
                    (None, Some(a)) => {
                        let kr = presenters[idx].present_row(a).expect("present after");
                        per_sub_ops[idx].push(KeyedCdcOp::Entered(kr.key, kr.value));
                    }
                    (Some(b), Some(a)) => {
                        let kb = presenters[idx].present_row(b).expect("present before");
                        let ka = presenters[idx].present_row(a).expect("present after");
                        per_sub_ops[idx].push(KeyedCdcOp::Modified {
                            before_key: kb.key,
                            after_key: ka.key,
                            after_value: ka.value,
                        });
                    }
                    (None, None) => {}
                }
            },
        );
        let mut tick_changes = Vec::with_capacity(touched.len());
        for idx in touched.drain(..) {
            touched_flag[idx] = false;
            match cdc_states[idx]
                .apply_cdc_batch(step as u64, per_sub_ops[idx].drain(..))
                .expect("apply cdc batch")
            {
                KeyedCdcOutcome::Batch(change) => {
                    change.apply(&mut materialized[idx]);
                    tick_changes.push((idx, change));
                }
                KeyedCdcOutcome::Unchanged => {}
                KeyedCdcOutcome::HistoryLost { .. } => panic!("unexpected gap in contiguous CDC"),
            }
        }
        for state in &mut cdc_states {
            if state.last_revision() != Some(step as u64) {
                let out = state
                    .apply_cdc_batch(step as u64, std::iter::empty())
                    .expect("advance revision");
                assert_eq!(out, KeyedCdcOutcome::Unchanged);
            }
        }
        update_latencies.push(u0.elapsed());

        assert_eq!(tick_changes.len(), subs);
        for (idx, change) in tick_changes {
            if let KeyedChange::Batch(ref deltas) = change {
                assert_steady_batch(
                    workload,
                    rows,
                    density,
                    baseline_lens[idx],
                    materialized[idx].len(),
                    deltas,
                    &mut batch_totals,
                );
                batches += 1;
            }
        }
    }

    // End memory tracking BEFORE constructing the fresh reference check maps!
    let (retained_bytes, peak_bytes) = if measure_memory {
        finish_memory_tracking()
    } else {
        (0, 0)
    };

    for check_idx in [0, subs - 1] {
        let wq = make_wire_query(check_idx, grant_mode);
        let permit = make_permit(check_idx, grant_mode);
        let sel = wq.compile_keyed_selection(Some(&permit), max_rows).unwrap();
        let expected: BTreeMap<_, _> = sel
            .bind(driver.rows())
            .unwrap()
            .run()
            .unwrap()
            .into_iter()
            .map(|r| (r.key, r.value))
            .collect();
        assert_eq!(
            materialized[check_idx], expected,
            "wire CDC sub {check_idx} must match fresh KeyedSelection exactly"
        );
    }
    assert_eq!(baselines, subs);
    assert_eq!(batches, subs * refreshes);
    assert_steady_totals(workload, rows, density, subs, refreshes, batch_totals);

    update_latencies.sort();
    RunMetrics {
        scenario: format!(
            "{}/wire-cdc/{}/{}",
            workload.label(),
            density.label(),
            grant_mode.label()
        ),
        rows,
        subs,
        samples: refreshes,
        preparations,
        source_reads,
        baselines,
        batches,
        dropped_inputs: 0,
        ttfa,
        median_update: median(&update_latencies),
        max_update: *update_latencies.last().unwrap_or(&Duration::ZERO),
        retained_bytes,
        peak_bytes,
    }
}

// --- Runner 7: Slow reader (separate coalescing experiment; never imposes 1 batch/signal) ---

fn run_slow_reader_once(
    workload: Workload,
    rows: usize,
    subs: usize,
    bursts: usize,
    signals_per_burst: usize,
    measure_memory: bool,
) -> RunMetrics {
    let mut driver = FixtureDriver::new(workload, rows);
    let current = Arc::new(Mutex::new((0u64, Arc::new(driver.rows().to_vec()))));
    let reads = Arc::new(AtomicUsize::new(0));
    let mut preparations = 0usize;
    let max_rows = rows;

    if measure_memory {
        begin_memory_tracking();
    }

    let t0 = Instant::now();
    let mut senders = Vec::with_capacity(subs);
    let mut streams: Vec<KeyedChanges<_, Vec<Scalar>, Value>> = Vec::with_capacity(subs);
    let mut states: Vec<BTreeMap<Vec<Scalar>, Value>> = Vec::with_capacity(subs);

    for i in 0..subs {
        let wq = make_wire_query(i, GrantMode::Identical);
        let permit = make_permit(i, GrantMode::Identical);
        let compiled: Arc<KeyedSelection<Ticket>> = Arc::new(
            wq.compile_keyed_selection(Some(&permit), max_rows)
                .expect("compile keyed selection"),
        );
        preparations += 1;

        let (tx, rx) = signal_channel();
        let current_ref = Arc::clone(&current);
        let reads_ref = Arc::clone(&reads);
        let stream = watch_keyed_snapshots(rx, max_rows, move || {
            let compiled = Arc::clone(&compiled);
            let current_ref = Arc::clone(&current_ref);
            let reads_ref = Arc::clone(&reads_ref);
            YieldOnce {
                yielded: false,
                make: Some(move || {
                    reads_ref.fetch_add(1, Relaxed);
                    let (rev, sample) = {
                        let g = current_ref.lock().unwrap();
                        (g.0, Arc::clone(&g.1))
                    };
                    let keyed_rows: Vec<KeyedRow> = compiled.bind(sample.as_slice())?.run()?;
                    let pairs = keyed_rows.into_iter().map(|r| (r.key, r.value)).collect();
                    Ok::<_, linqr_wire::WireExecError<GuardedError<EvalError>>>(
                        CompleteSnapshot::with_revision(pairs, rev),
                    )
                }),
            }
        });
        senders.push(tx);
        streams.push(stream);
        states.push(BTreeMap::new());
    }

    let mut baselines = 0usize;
    for (i, s) in streams.iter_mut().enumerate() {
        assert!(poll_once(s).is_pending());
        match poll_once(s) {
            Poll::Ready(Some(Ok(item))) => {
                assert!(item.is_baseline());
                item.apply(&mut states[i]);
                baselines += 1;
            }
            other => panic!("expected baseline, got {other:?}"),
        }
    }
    let ttfa = t0.elapsed();

    let mut batches = 0usize;
    let mut update_latencies = Vec::with_capacity(bursts);
    let mut rev_counter = 0u64;
    for _ in 0..bursts {
        // Prepare snapshots outside both the refresh timer and memory tracking for fair bounds.
        let was_tracking = TRACKING.swap(false, Relaxed);
        let mut burst_snaps = Vec::with_capacity(signals_per_burst);
        for _ in 0..signals_per_burst {
            rev_counter += 1;
            driver.step(rev_counter as usize, Density::Sparse);
            burst_snaps.push((rev_counter, Arc::new(driver.rows().to_vec())));
        }
        TRACKING.store(was_tracking, Relaxed);

        let u0 = Instant::now();
        {
            let was = TRACKING.swap(false, Relaxed);
            let mut g = current.lock().unwrap();
            *g = burst_snaps[0].clone();
            TRACKING.store(was, Relaxed);
        }
        for tx in &senders {
            tx.notify();
        }
        for s in streams.iter_mut() {
            assert!(poll_once(s).is_pending());
        }
        for snap in &burst_snaps[1..] {
            {
                let was = TRACKING.swap(false, Relaxed);
                let mut g = current.lock().unwrap();
                *g = snap.clone();
                TRACKING.store(was, Relaxed);
            }
            for tx in &senders {
                tx.notify();
            }
        }
        // Require consecutive Pending polls and no new read on the last one.
        // This stopping rule relies on this fixture's deterministic YieldOnce future.
        for (i, s) in streams.iter_mut().enumerate() {
            let mut pending_streak = 0u8;
            loop {
                let reads_before = reads.load(Relaxed);
                match poll_once(s) {
                    Poll::Ready(Some(Ok(item))) => {
                        pending_streak = 0;
                        item.apply(&mut states[i]);
                        batches += 1;
                    }
                    Poll::Ready(Some(Err(err))) => panic!("unexpected slow reader err: {err:?}"),
                    Poll::Ready(None) => break,
                    Poll::Pending => {
                        if reads.load(Relaxed) != reads_before {
                            pending_streak = 1;
                        } else {
                            pending_streak += 1;
                            if pending_streak >= 2 {
                                break;
                            }
                        }
                    }
                }
            }
        }
        update_latencies.push(u0.elapsed());
        // Drop untracked burst snapshots with tracking paused so their deallocs don't underflow LIVE_BYTES.
        let was_tracking_drop = TRACKING.swap(false, Relaxed);
        drop(burst_snaps);
        TRACKING.store(was_tracking_drop, Relaxed);
    }

    // End memory tracking BEFORE constructing the final reference map!
    let (retained_bytes, peak_bytes) = if measure_memory {
        finish_memory_tracking()
    } else {
        (0, 0)
    };

    let expected_wq = make_wire_query(0, GrantMode::Identical);
    let expected_permit = make_permit(0, GrantMode::Identical);
    let expected_sel = expected_wq
        .compile_keyed_selection(Some(&expected_permit), max_rows)
        .unwrap();
    let expected_rows = expected_sel.bind(driver.rows()).unwrap().run().unwrap();
    let expected_map: BTreeMap<_, _> = expected_rows
        .into_iter()
        .map(|r| (r.key, r.value))
        .collect();
    assert_eq!(
        states[0], expected_map,
        "slow reader must converge to exact final snapshot"
    );

    let total_emitted: usize = senders.iter().map(|tx| tx.stats().0).sum();
    let refresh_reads = reads.load(Relaxed).saturating_sub(subs);
    let dropped_inputs = total_emitted.saturating_sub(refresh_reads);

    for tx in &senders {
        tx.close();
    }
    drop(streams);
    drop(states);

    update_latencies.sort();
    RunMetrics {
        scenario: format!("{}/slow-reader/burst{signals_per_burst}", workload.label()),
        rows,
        subs,
        samples: bursts,
        preparations,
        source_reads: reads.load(Relaxed),
        baselines,
        batches,
        dropped_inputs,
        ttfa,
        median_update: median(&update_latencies),
        max_update: *update_latencies.last().unwrap_or(&Duration::ZERO),
        retained_bytes,
        peak_bytes,
    }
}

// --- Independent untimed Rust-map oracle & steady-state validation suite (`--validate`) ---

#[derive(Clone, Copy, Debug)]
struct GrantProfile {
    tenant: u32,
    min_points: i64,
    select_assignee: bool,
    veil_assignee: bool,
}

fn oracle_project_row(row: &Ticket, profile: GrantProfile) -> Option<(Vec<Scalar>, Value)> {
    if row.tenant != profile.tenant || !row.open || row.points < profile.min_points {
        return None;
    }
    let value = if profile.select_assignee {
        let assignee = if profile.veil_assignee {
            "***"
        } else {
            row.assignee.as_str()
        };
        json!({ "id": row.id, "points": row.points, "assignee": assignee })
    } else {
        json!({ "id": row.id, "points": row.points, "category": row.category })
    };
    Some((vec![Scalar::U64(row.id)], value))
}

fn oracle_snapshot_map(rows: &[Ticket], profile: GrantProfile) -> BTreeMap<Vec<Scalar>, Value> {
    let mut map = BTreeMap::new();
    for row in rows {
        if let Some((k, v)) = oracle_project_row(row, profile) {
            let prev = map.insert(k, v);
            assert!(prev.is_none(), "duplicate key in oracle snapshot");
        }
    }
    map
}

fn oracle_diff(
    prev: &BTreeMap<Vec<Scalar>, Value>,
    next: &BTreeMap<Vec<Scalar>, Value>,
) -> Vec<Delta<(Vec<Scalar>, Value)>> {
    let mut exits = Vec::new();
    let mut upserts = Vec::new();
    for (k, old_v) in prev {
        if !next.contains_key(k) {
            exits.push(Delta::Exited((k.clone(), old_v.clone())));
        }
    }
    for (k, new_v) in next {
        match prev.get(k) {
            None => upserts.push(Delta::Entered((k.clone(), new_v.clone()))),
            Some(old_v) if old_v != new_v => upserts.push(Delta::Modified {
                before: (k.clone(), old_v.clone()),
                after: (k.clone(), new_v.clone()),
            }),
            Some(_) => {}
        }
    }
    exits.extend(upserts);
    exits
}

/// Validates batch ordering, non-empty atomicity, exact `(entries, mods, exits)` mix,
/// no duplicate keys inside a batch, and constant cardinality against `baseline_len`.
fn check_batch_strict<K: Ord, V>(
    deltas: &[Delta<(K, V)>],
    expected_mix: BatchCounts,
    baseline_len: usize,
    reconstructed_len: usize,
) -> Result<(), String> {
    if deltas.is_empty() {
        return Err("batch is empty".into());
    }
    let mut seen_non_exit = false;
    let mut last_exit: Option<&K> = None;
    let mut last_upsert: Option<&K> = None;
    let mut touched_keys = BTreeSet::new();
    for d in deltas {
        match d {
            Delta::Exited((k, _)) => {
                if seen_non_exit {
                    return Err("Delta::Exited appeared after Entered/Modified".into());
                }
                if let Some(prev) = last_exit {
                    if prev >= k {
                        return Err("exits are not strictly ascending by key".into());
                    }
                }
                last_exit = Some(k);
                if !touched_keys.insert(k) {
                    return Err("duplicate key in batch exits".into());
                }
            }
            Delta::Entered((k, _)) | Delta::Modified { after: (k, _), .. } => {
                seen_non_exit = true;
                if let Some(prev) = last_upsert {
                    if prev >= k {
                        return Err("entries/modifications are not strictly ascending by key".into());
                    }
                }
                last_upsert = Some(k);
                if !touched_keys.insert(k) {
                    return Err("duplicate key in batch entries/modifications".into());
                }
            }
        }
    }
    let got = BatchCounts::from_deltas(deltas);
    if got != expected_mix {
        return Err(format!(
            "batch mix mismatch: expected {expected_mix:?} (total {}), got {got:?} (total {})",
            expected_mix.total(),
            got.total()
        ));
    }
    if reconstructed_len != baseline_len {
        return Err(format!(
            "cardinality drifted: baseline {baseline_len}, got {reconstructed_len}"
        ));
    }
    Ok(())
}

fn run_steady_validation() {
    println!("=== LinqR M4 Steady-State Oracle & Cross-Path Validation ===");

    // 1. Negative check: a skewed batch with the right batch count (1), right total visible
    //    delta count (3), and unchanged final cardinality (50 == 50) MUST be rejected!
    let skewed_deltas: Vec<Delta<(u64, i64)>> = vec![
        Delta::Modified {
            before: (1, 12),
            after: (1, 15),
        },
        Delta::Modified {
            before: (2, 12),
            after: (2, 15),
        },
        Delta::Modified {
            before: (3, 12),
            after: (3, 15),
        },
    ];
    let expected_sparse = BatchCounts {
        entries: 1,
        modifications: 1,
        exits: 1,
    };
    assert_eq!(skewed_deltas.len(), expected_sparse.total());
    let neg_res = check_batch_strict(&skewed_deltas, expected_sparse, 50, 50);
    assert!(
        neg_res.is_err(),
        "negative check MUST reject a skewed 0/3/0 mix even when delta count and cardinality match"
    );
    println!("[1/4] Negative check passed (rejected skewed 0/3/0 batch with matching total=3 and cardinality=50)");

    // 2. All 10 `(tenant, threshold 8..=12, projection/veil)` grant profiles (covering both
    //    tenants, all thresholds 8..=12, unselected hidden fields, and constantly veiled assignee).
    let mut profiles = Vec::new();
    for tenant in 0u32..2 {
        for min_points in 8i64..=12 {
            let select_assignee = tenant == 1;
            profiles.push(GrantProfile {
                tenant,
                min_points,
                select_assignee,
                veil_assignee: select_assignee,
            });
        }
    }

    // 3. Validate both sizes (1k and 100k) and both densities (Sparse and Dense) across all 10
    //    grant profiles, comparing independent Rust map oracle, fresh KeyedSelection queries,
    //    full-refresh KeyedChanges, shared-sample KeyedChanges, and Router+KeyedCdcState!
    for &(rows, density, ticks) in &[
        (1_000usize, Density::Sparse, 15usize),
        (1_000usize, Density::Dense, 50usize), // 50 ticks wraps 40-row eligible 12.5x AND wraps 450-row closed pool!
        (100_000usize, Density::Sparse, 7usize),
        (100_000usize, Density::Dense, 3usize),
    ] {
        let mut driver = FixtureDriver::new(Workload::Steady, rows);
        let expected_mix = steady_expected_per_sub(rows, density);
        let expected_writes = if density == Density::Sparse {
            10
        } else {
            rows / 10
        };

        // Set up full-refresh, shared-sample, and CDC subscribers for all 10 profiles.
        let current = Arc::new(Mutex::new((0u64, driver.rows().to_vec())));
        let hubs = [
            Arc::new(SharedSampleHub::<Vec<Ticket>>::new()),
            Arc::new(SharedSampleHub::<Vec<Ticket>>::new()),
        ];
        let mut router = Router::<Ticket>::new();
        let mut sub_index: BTreeMap<SubId, usize> = BTreeMap::new();
        let mut selections: Vec<Arc<KeyedSelection<Ticket>>> = Vec::with_capacity(profiles.len());
        let mut presenters: Vec<KeyedRowPresenter<Ticket>> = Vec::with_capacity(profiles.len());
        let mut cdc_states: Vec<KeyedCdcState<Vec<Scalar>, Value>> =
            Vec::with_capacity(profiles.len());
        let mut cdc_maps: Vec<BTreeMap<Vec<Scalar>, Value>> = Vec::with_capacity(profiles.len());

        let mut full_txs = Vec::with_capacity(profiles.len());
        let mut full_streams = Vec::with_capacity(profiles.len());
        let mut full_maps: Vec<BTreeMap<Vec<Scalar>, Value>> = Vec::with_capacity(profiles.len());

        let mut shared_txs = Vec::with_capacity(profiles.len());
        let mut shared_streams = Vec::with_capacity(profiles.len());
        let mut shared_maps: Vec<BTreeMap<Vec<Scalar>, Value>> = Vec::with_capacity(profiles.len());

        let mut oracle_maps: Vec<BTreeMap<Vec<Scalar>, Value>> = Vec::with_capacity(profiles.len());
        let mut baseline_lens = Vec::with_capacity(profiles.len());

        for (i, &prof) in profiles.iter().enumerate() {
            let wq = make_wire_query_for(prof.min_points, prof.select_assignee);
            let permit = make_permit_for(prof.tenant, prof.veil_assignee);
            let sel = Arc::new(wq.compile_keyed_selection(Some(&permit), rows).unwrap());
            let (sid, presenter) = sel.subscribe_router(&mut router, None).unwrap();
            sub_index.insert(sid, i);
            selections.push(Arc::clone(&sel));
            presenters.push(presenter);
            cdc_states.push(KeyedCdcState::new(rows));
            cdc_maps.push(BTreeMap::new());

            // Full-refresh stream
            let (ftx, frx) = signal_channel();
            let sel_f = Arc::clone(&sel);
            let cur_f = Arc::clone(&current);
            let fs = watch_keyed_snapshots(frx, rows, move || {
                let sel_f = Arc::clone(&sel_f);
                let cur_f = Arc::clone(&cur_f);
                async move {
                    let (rev, snap) = {
                        let g = cur_f.lock().unwrap();
                        (g.0, g.1.clone())
                    };
                    let kr = sel_f.bind(&snap)?.run()?;
                    Ok::<_, linqr_wire::WireExecError<GuardedError<EvalError>>>(
                        CompleteSnapshot::with_revision(
                            kr.into_iter().map(|r| (r.key, r.value)).collect(),
                            rev,
                        ),
                    )
                }
            });
            full_txs.push(ftx);
            full_streams.push(fs);
            full_maps.push(BTreeMap::new());

            // Shared-sample stream
            let (stx, srx) = signal_channel();
            let sel_s = Arc::clone(&sel);
            let cur_s = Arc::clone(&current);
            let handle = Arc::new(hubs[prof.tenant as usize].subscribe());
            let tenant = prof.tenant;
            let ss = watch_keyed_snapshots(srx, rows, move || {
                let sel_s = Arc::clone(&sel_s);
                let cur_s = Arc::clone(&cur_s);
                let handle = Arc::clone(&handle);
                async move {
                    let rev = cur_s.lock().unwrap().0;
                    let sample = handle
                        .get_or_acquire::<EvalError>(rev, || {
                            let g = cur_s.lock().unwrap();
                            Ok(g.1.iter().filter(|t| t.tenant == tenant).cloned().collect())
                        })
                        .map_err(|e| linqr_wire::WireExecError::Source(GuardedError::Source(e)))?;
                    let kr = sel_s.bind(sample.as_slice())?.run()?;
                    Ok::<_, linqr_wire::WireExecError<GuardedError<EvalError>>>(
                        CompleteSnapshot::with_revision(
                            kr.into_iter().map(|r| (r.key, r.value)).collect(),
                            rev,
                        ),
                    )
                }
            });
            shared_txs.push(stx);
            shared_streams.push(ss);
            shared_maps.push(BTreeMap::new());

            // Oracle baseline
            let om = oracle_snapshot_map(driver.rows(), prof);
            baseline_lens.push(om.len());
            oracle_maps.push(om);
        }

        // Baseline all three strategies and verify against oracle + fresh query.
        for i in 0..profiles.len() {
            let fi = drain_ready(&mut full_streams[i]);
            assert_eq!(fi.len(), 1);
            assert!(fi[0].is_baseline());
            fi[0].apply(&mut full_maps[i]);
            assert_eq!(full_maps[i], oracle_maps[i]);

            let si = drain_ready(&mut shared_streams[i]);
            assert_eq!(si.len(), 1);
            assert!(si[0].is_baseline());
            si[0].apply(&mut shared_maps[i]);
            assert_eq!(shared_maps[i], oracle_maps[i]);

            let fresh: Vec<(Vec<Scalar>, Value)> = selections[i]
                .bind(driver.rows())
                .unwrap()
                .run()
                .unwrap()
                .into_iter()
                .map(|r| (r.key, r.value))
                .collect();
            let base = cdc_states[i]
                .reset_baseline(CompleteSnapshot::with_revision(fresh, 0))
                .unwrap();
            base.apply(&mut cdc_maps[i]);
            assert_eq!(cdc_maps[i], oracle_maps[i]);
        }

        // Track wraparound re-entry on the 50-tick 1k dense run.
        let mut exited_ids_sub0: BTreeSet<u64> = BTreeSet::new();
        let mut reentered_count_sub0 = 0usize;

        let mut before_buf = Vec::new();
        let mut after_buf = Vec::new();
        let mut per_sub_ops: Vec<Vec<KeyedCdcOp<Vec<Scalar>, Value>>> =
            vec![Vec::new(); profiles.len()];

        for step in 1..=ticks {
            let pairs = driver.step(step, density);
            assert_eq!(
                pairs.len(),
                expected_writes,
                "unexpected total write count on tick {step}"
            );
            // Assert every key is mutated at most once per tick and preserves id & tenant.
            let mut seen_ids = BTreeSet::new();
            for (b, a) in &pairs {
                assert_eq!(b.id, a.id, "key must be preserved");
                assert_eq!(b.tenant, a.tenant, "tenant must be preserved");
                assert!(seen_ids.insert(b.id), "duplicate key written in one tick");
            }

            // Update source snapshot for full & shared.
            {
                let mut g = current.lock().unwrap();
                g.0 = step as u64;
                g.1 = driver.rows().to_vec();
            }
            for tx in &full_txs {
                tx.notify();
            }
            for tx in &shared_txs {
                tx.notify();
            }

            // Route CDC pairs.
            route_membership_pairs(
                &router,
                &pairs,
                &mut before_buf,
                &mut after_buf,
                |sid, before, after| {
                    let idx = sub_index[&sid];
                    match (before, after) {
                        (Some(b), None) => {
                            let kr = presenters[idx].present_row(b).unwrap();
                            per_sub_ops[idx].push(KeyedCdcOp::Exited(kr.key));
                        }
                        (None, Some(a)) => {
                            let kr = presenters[idx].present_row(a).unwrap();
                            per_sub_ops[idx].push(KeyedCdcOp::Entered(kr.key, kr.value));
                        }
                        (Some(b), Some(a)) => {
                            let kb = presenters[idx].present_row(b).unwrap();
                            let ka = presenters[idx].present_row(a).unwrap();
                            per_sub_ops[idx].push(KeyedCdcOp::Modified {
                                before_key: kb.key,
                                after_key: ka.key,
                                after_value: ka.value,
                            });
                        }
                        (None, None) => {}
                    }
                },
            );

            for i in 0..profiles.len() {
                let next_oracle = oracle_snapshot_map(driver.rows(), profiles[i]);
                let expected_deltas = oracle_diff(&oracle_maps[i], &next_oracle);
                check_batch_strict(
                    &expected_deltas,
                    expected_mix,
                    baseline_lens[i],
                    next_oracle.len(),
                )
                .unwrap_or_else(|e| {
                    panic!(
                        "oracle batch check failed ({rows} {}, tick {step}, profile {:?}): {e}",
                        density.label(),
                        profiles[i]
                    )
                });

                // Check full-refresh batch matches oracle byte-for-byte.
                let fi = drain_ready(&mut full_streams[i]);
                assert_eq!(fi.len(), 1);
                let KeyedChange::Batch(ref f_deltas) = fi[0] else {
                    panic!("expected full Batch");
                };
                assert_eq!(f_deltas, &expected_deltas);
                fi[0].apply(&mut full_maps[i]);
                assert_eq!(full_maps[i], next_oracle);

                // Check shared-sample batch matches oracle byte-for-byte.
                let si = drain_ready(&mut shared_streams[i]);
                assert_eq!(si.len(), 1);
                let KeyedChange::Batch(ref s_deltas) = si[0] else {
                    panic!("expected shared Batch");
                };
                assert_eq!(s_deltas, &expected_deltas);
                si[0].apply(&mut shared_maps[i]);
                assert_eq!(shared_maps[i], next_oracle);

                // Check CDC batch matches oracle byte-for-byte.
                let KeyedCdcOutcome::Batch(cdc_change) = cdc_states[i]
                    .apply_cdc_batch(step as u64, per_sub_ops[i].drain(..))
                    .unwrap()
                else {
                    panic!("expected CDC Batch");
                };
                let KeyedChange::Batch(ref c_deltas) = cdc_change else {
                    panic!("expected CDC Batch variant");
                };
                assert_eq!(c_deltas, &expected_deltas);
                cdc_change.apply(&mut cdc_maps[i]);
                assert_eq!(cdc_maps[i], next_oracle);

                if i == 0 {
                    for d in c_deltas {
                        match d {
                            Delta::Exited((k, _)) => {
                                if let Scalar::U64(id) = k[0] {
                                    exited_ids_sub0.insert(id);
                                }
                            }
                            Delta::Entered((k, _)) => {
                                if let Scalar::U64(id) = k[0] {
                                    if exited_ids_sub0.contains(&id) {
                                        reentered_count_sub0 += 1;
                                    }
                                }
                            }
                            Delta::Modified { .. } => {}
                        }
                    }
                }

                // Cross-check against fresh authorized KeyedSelection query on final tick (and every 1k tick).
                if rows == 1_000 || step == ticks {
                    let fresh: BTreeMap<_, _> = selections[i]
                        .bind(driver.rows())
                        .unwrap()
                        .run()
                        .unwrap()
                        .into_iter()
                        .map(|r| (r.key, r.value))
                        .collect();
                    assert_eq!(fresh, next_oracle);
                }

                oracle_maps[i] = next_oracle;
            }
        }

        if rows == 1_000 && density == Density::Dense {
            assert!(
                reentered_count_sub0 > 0,
                "50-tick 1k dense run must wrap the 450-row closed pool and exercise key re-entry"
            );
            println!(
                "[2/4] Pool wraparound verified on 1k dense (50 ticks): {reentered_count_sub0} previously exited keys re-entered"
            );
        }

        for tx in &full_txs {
            tx.close();
        }
        for tx in &shared_txs {
            tx.close();
        }
        drop(full_streams);
        drop(shared_streams);
        for hub in &hubs {
            assert!(!hub.is_live(), "shared hub teardown failed during validation");
        }
        println!(
            "  validated steady {rows:>6} rows / {:<6} x {ticks:>2} ticks x 10 profiles (t0+t1, thresh 8..=12): exact {}/{}/{} per sub/tick",
            density.label(),
            expected_mix.entries,
            expected_mix.modifications,
            expected_mix.exits,
        );
    }

    // 4. Typed full-refresh vs typed CDC check on steady 1k sparse & dense.
    for density in [Density::Sparse, Density::Dense] {
        let m_full = run_typed_full_refresh_once(Workload::Steady, 1_000, 2, 1, 5, density, false);
        let m_cdc = run_typed_cdc_once(Workload::Steady, 1_000, 2, 1, 5, density, false);
        assert_eq!(m_full.baselines, 2);
        assert_eq!(m_full.batches, 10);
        assert_eq!(m_cdc.baselines, 2);
        assert_eq!(m_cdc.batches, 10);
    }
    println!("[3/4] Typed full-refresh & typed CDC steady invariants verified");
    println!("[4/4] All steady-state oracle validations passed!\n");
}

// --- Benchmark runner driver ---

fn measure<F: Fn(bool) -> RunMetrics>(run: F) -> RunMetrics {
    let mut timed = run(false);
    let mem = run(true);
    timed.retained_bytes = mem.retained_bytes;
    timed.peak_bytes = mem.peak_bytes;
    timed
}

fn run_workload_suite(
    workload: Workload,
    refreshes_1k: usize,
    refreshes_100k: usize,
    warmup: usize,
) {
    println!("--- Workload: {} ---", workload.label());
    print_header();

    // 1,000 rows: 1, 10, 50 subs
    for &subs in &[1, 10, 50] {
        // Typed (identical grants, sparse & dense)
        for density in [Density::Sparse, Density::Dense] {
            print_row(&measure(|mem| {
                run_typed_full_refresh_once(
                    workload,
                    1_000,
                    subs,
                    warmup,
                    refreshes_1k,
                    density,
                    mem,
                )
            }));
            print_row(&measure(|mem| {
                run_typed_cdc_once(workload, 1_000, subs, warmup, refreshes_1k, density, mem)
            }));
        }
        // Wire (full, shared, CDC across sparse & dense x identical & distinct)
        for density in [Density::Sparse, Density::Dense] {
            for grant_mode in [GrantMode::Identical, GrantMode::Distinct] {
                print_row(&measure(|mem| {
                    run_wire_full_refresh_once(
                        workload,
                        1_000,
                        subs,
                        warmup,
                        refreshes_1k,
                        density,
                        grant_mode,
                        mem,
                    )
                }));
                print_row(&measure(|mem| {
                    run_wire_shared_sample_once(
                        workload,
                        1_000,
                        subs,
                        warmup,
                        refreshes_1k,
                        density,
                        grant_mode,
                        mem,
                    )
                }));
                print_row(&measure(|mem| {
                    run_wire_cdc_once(
                        workload,
                        1_000,
                        subs,
                        warmup,
                        refreshes_1k,
                        density,
                        grant_mode,
                        mem,
                    )
                }));
            }
        }
        // SQLite 1k full vs shared (sparse & dense)
        for density in [Density::Sparse, Density::Dense] {
            print_row(&measure(|mem| {
                run_sqlite_full_refresh_once(
                    workload,
                    1_000,
                    subs,
                    warmup,
                    refreshes_1k,
                    density,
                    mem,
                )
            }));
            print_row(&measure(|mem| {
                run_sqlite_shared_sample_once(
                    workload,
                    1_000,
                    subs,
                    warmup,
                    refreshes_1k,
                    density,
                    mem,
                )
            }));
        }
        // Separate slow-reader coalescing experiment
        print_row(&measure(|mem| {
            run_slow_reader_once(workload, 1_000, subs, 5, 32, mem)
        }));
    }

    println!();

    // 100,000 rows: 1, 10, 50 subs
    for &subs in &[1, 10, 50] {
        for density in [Density::Sparse, Density::Dense] {
            print_row(&measure(|mem| {
                run_typed_full_refresh_once(
                    workload,
                    100_000,
                    subs,
                    warmup,
                    refreshes_100k,
                    density,
                    mem,
                )
            }));
            print_row(&measure(|mem| {
                run_typed_cdc_once(workload, 100_000, subs, warmup, refreshes_100k, density, mem)
            }));
        }
        for density in [Density::Sparse, Density::Dense] {
            for grant_mode in [GrantMode::Identical, GrantMode::Distinct] {
                print_row(&measure(|mem| {
                    run_wire_full_refresh_once(
                        workload,
                        100_000,
                        subs,
                        warmup,
                        refreshes_100k,
                        density,
                        grant_mode,
                        mem,
                    )
                }));
                print_row(&measure(|mem| {
                    run_wire_shared_sample_once(
                        workload,
                        100_000,
                        subs,
                        warmup,
                        refreshes_100k,
                        density,
                        grant_mode,
                        mem,
                    )
                }));
                print_row(&measure(|mem| {
                    run_wire_cdc_once(
                        workload,
                        100_000,
                        subs,
                        warmup,
                        refreshes_100k,
                        density,
                        grant_mode,
                        mem,
                    )
                }));
            }
        }
        print_row(&measure(|mem| {
            run_slow_reader_once(workload, 100_000, subs, 5, 32, mem)
        }));
    }
    println!();
}

enum WorkloadChoice {
    Steady,
    Growth,
    Both,
}

fn parse_usize_flag(args: &[String], flag: &str) -> Option<usize> {
    let pos = args.iter().position(|a| a == flag)?;
    let raw = args
        .get(pos + 1)
        .unwrap_or_else(|| panic!("missing value after {flag}"));
    Some(
        raw.parse::<usize>()
            .unwrap_or_else(|_| panic!("invalid integer `{raw}` for {flag}")),
    )
}

fn parse_workload_flag(args: &[String], quick: bool) -> WorkloadChoice {
    if let Some(pos) = args.iter().position(|a| a == "--workload") {
        let raw = args
            .get(pos + 1)
            .expect("missing value after --workload (expected steady, growth, or both)");
        return match raw.as_str() {
            "steady" => WorkloadChoice::Steady,
            "growth" => WorkloadChoice::Growth,
            "both" => WorkloadChoice::Both,
            other => panic!("unknown --workload `{other}` (expected steady, growth, or both)"),
        };
    }
    if quick {
        WorkloadChoice::Both
    } else {
        WorkloadChoice::Steady
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let validate_only = args.iter().any(|a| a == "--validate");
    if validate_only {
        run_steady_validation();
        return;
    }

    let quick = args.iter().any(|a| a == "--quick");
    let choice = parse_workload_flag(&args, quick);
    let refreshes_1k = parse_usize_flag(&args, "--refreshes-1k").unwrap_or(if quick { 5 } else { 15 });
    let refreshes_100k =
        parse_usize_flag(&args, "--refreshes-100k").unwrap_or(if quick { 3 } else { 7 });
    let warmup = parse_usize_flag(&args, "--warmup").unwrap_or(1);

    println!("=== LinqR M4 Keyed Subscription Measurements ===");
    println!(
        "Target: {}-{}, profile: {}, warmup: {} tick(s), measured refreshes: {} (1k) / {} (100k), slow-reader: 5 bursts x 32 signals",
        std::env::consts::ARCH,
        std::env::consts::OS,
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        warmup,
        refreshes_1k,
        refreshes_100k,
    );
    println!(
        "Steady write mix: 60% visible (20% entries / 20% modifications / 20% exits), 40% hidden-only suppression."
    );
    println!(
        "Note: At {} / {} samples, nearest-rank p95 equals max upd; update latency covers the subscriber group.\n",
        refreshes_1k, refreshes_100k
    );

    if quick {
        run_steady_validation();
    }

    match choice {
        WorkloadChoice::Steady => {
            run_workload_suite(Workload::Steady, refreshes_1k, refreshes_100k, warmup);
        }
        WorkloadChoice::Growth => {
            run_workload_suite(Workload::Growth, refreshes_1k, refreshes_100k, warmup);
        }
        WorkloadChoice::Both => {
            run_workload_suite(Workload::Steady, refreshes_1k, refreshes_100k, warmup);
            run_workload_suite(Workload::Growth, refreshes_1k, refreshes_100k, warmup);
        }
    }
}
