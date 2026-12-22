//! M4 measurement harness for keyed snapshot subscriptions.
//!
//! Measures the M2 full-refresh baseline (typed `watch_keyed_on` and wire
//! `KeyedSelection` + `watch_keyed_snapshots`) across:
//! - 1, 10, and 50 subscriptions
//! - 1,000 and 100,000 rows (~5% matching selectivity)
//! - sparse (5 row mutations/refresh) and dense (10% row mutations/refresh) changes
//! - identical and distinct grants (scopes + permits)
//! - slow reader (coalesced signals while a refresh yields `Pending`)
//! - in-memory `Vec` and in-memory SQLite acquisition
//!
//! Records source reads, preparations, time to first answer (TTFA), p50 and p95
//! update latency, exact retained heap bytes (in an isolated memory pass so the
//! timed pass pays no allocator accounting cost), and dropped/coalesced signals.

use futures_util::Stream;
use linqr::entity::ColumnDef;
use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError, Permit};
use linqr::ir::Scalar;
use linqr::prelude::*;
use linqr::router::{Router, SubId};
use linqr_sqlite::Sqlite;
use linqr_stream::{
    watch_keyed_snapshots, CompleteSnapshot, KeyedCdcOp, KeyedCdcOutcome, KeyedCdcState,
    KeyedChange, KeyedChanges, KeyedError,
};
use linqr_wire::{KeyedRow, KeyedRowPresenter, KeyedSelection, WireQuery};
use serde_json::Value;
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

// --- Allocator tracking (inactive during timed runs; active only in memory pass) ---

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

fn snapshot_memory_bytes() -> (usize, usize) {
    let live = LIVE_BYTES.load(Relaxed).max(0) as usize;
    let peak = PEAK_BYTES.load(Relaxed).max(0) as usize;
    (live, peak)
}

fn end_memory_tracking() {
    TRACKING.store(false, Relaxed);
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

fn build_fixture(rows: usize) -> Vec<Ticket> {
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

#[derive(Clone, Copy, Debug)]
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

#[derive(Clone, Copy, Debug)]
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

/// Applies deterministic mutations for tick `step` (1-indexed) and returns the
/// exact `(before, after)` pairs for CDC validation/comparison.
fn mutate_fixture(rows: &mut [Ticket], step: usize, density: Density) -> Vec<(Ticket, Ticket)> {
    let n = rows.len();
    let count = match density {
        Density::Sparse => 5.min(n),
        Density::Dense => (n / 10).max(5).min(n),
    };
    let mut changes = Vec::with_capacity(count);
    // Stride across the table so we touch matching, non-matching, and hidden fields.
    let stride = (n / count).max(1);
    let offset = (step * 17) % n;
    for k in 0..count {
        let idx = (offset + k * stride) % n;
        let before = rows[idx].clone();
        match k % 5 {
            // Visible modification on a matching row (or nudge points upward)
            0 | 1 => {
                rows[idx].points = if rows[idx].points >= 8 {
                    8 + ((rows[idx].points - 8 + 3) % 15)
                } else {
                    12
                };
                rows[idx].open = true;
            }
            // Toggle open -> exit or enter
            2 | 3 => {
                rows[idx].open = !rows[idx].open;
                if rows[idx].open && rows[idx].points < 8 {
                    rows[idx].points = 10;
                }
            }
            // Hidden-field-only mutation (assignee/secret_note not visible when not selected)
            _ => {
                rows[idx].secret_note = format!("rev-{step}-{k}");
                rows[idx].assignee = format!("eng-{}", (step + k) % 32);
            }
        }
        let after = rows[idx].clone();
        changes.push((before, after));
    }
    changes
}

// --- Deterministic manual signal stream (tracks emitted vs observed signals) ---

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

// --- Yield-once future to exercise async Pending + RefreshPolicy::CoalescePending ---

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

fn drain_ready<S: Stream<Item = Result<KeyedChange<K, V>, KeyedError<E>>> + Unpin, K, V, E: std::fmt::Debug>(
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
    preparations: usize,
    source_reads: usize,
    deliveries: usize,
    dropped_inputs: usize,
    ttfa: Duration,
    p50_update: Duration,
    p95_update: Duration,
    retained_bytes: usize,
    peak_bytes: usize,
}

fn percentile(sorted: &[Duration], pct: f64) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    let idx = (((sorted.len() as f64) * pct).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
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
        "{:<40} {:>7} {:>4} {:>5} {:>6} {:>6} {:>5} {:>10} {:>10} {:>10} {:>11} {:>11}",
        "Scenario",
        "Rows",
        "Subs",
        "Preps",
        "Reads",
        "Deliv",
        "Drop",
        "TTFA",
        "p50 upd",
        "p95 upd",
        "Retained",
        "Peak"
    );
    println!("{}", "-".repeat(141));
}

fn print_row(m: &RunMetrics) {
    println!(
        "{:<40} {:>7} {:>4} {:>5} {:>6} {:>6} {:>5} {:>10} {:>10} {:>10} {:>11} {:>11}",
        m.scenario,
        m.rows,
        m.subs,
        m.preparations,
        m.source_reads,
        m.deliveries,
        m.dropped_inputs,
        fmt_dur(m.ttfa),
        fmt_dur(m.p50_update),
        fmt_dur(m.p95_update),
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

fn make_wire_query(sub_idx: usize, grant_mode: GrantMode) -> WireQuery {
    let min_points = match grant_mode {
        GrantMode::Identical => 8,
        GrantMode::Distinct => 8 + (sub_idx % 5) as i64,
    };
    let select: Vec<&'static str> = match grant_mode {
        GrantMode::Identical => vec!["id", "points", "category"],
        GrantMode::Distinct if sub_idx % 2 == 0 => vec!["id", "points", "category"],
        GrantMode::Distinct => vec!["id", "points", "assignee"],
    };
    serde_json::from_value(serde_json::json!({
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

fn make_permit(sub_idx: usize, grant_mode: GrantMode) -> Permit<Ticket> {
    let tenant = match grant_mode {
        GrantMode::Identical => 0u32,
        GrantMode::Distinct => (sub_idx % 2) as u32,
    };
    let veil_assignee = matches!(grant_mode, GrantMode::Distinct) && sub_idx % 2 == 1;
    let guard = Guard::allow_unclassified().with(TicketGuard { veil_assignee });
    Permit::new(Ticket::filter(move |t| t.tenant == tenant), guard, ())
}

// --- Scenario 1: Wire full-refresh baseline (per-subscription source acquisition) ---

fn run_wire_full_refresh_once(
    rows: usize,
    subs: usize,
    refreshes: usize,
    density: Density,
    grant_mode: GrantMode,
    measure_memory: bool,
) -> RunMetrics {
    let mut fixture = build_fixture(rows);
    let current = Arc::new(Mutex::new((0u64, fixture.clone())));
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
                // Full-refresh baseline: each subscription acquires its own snapshot copy.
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

    // Initial baseline across all subscriptions.
    let mut deliveries = 0usize;
    for (i, s) in streams.iter_mut().enumerate() {
        let items = drain_ready(s);
        assert_eq!(items.len(), 1, "expected exactly 1 baseline");
        assert!(items[0].is_baseline());
        items[0].apply(&mut states[i]);
        deliveries += 1;
    }
    let ttfa = t0.elapsed();

    let mut update_latencies = Vec::with_capacity(refreshes);
    for step in 1..=refreshes {
        mutate_fixture(&mut fixture, step, density);
        {
            let mut g = current.lock().unwrap();
            g.0 = step as u64;
            g.1 = fixture.clone();
        }
        let u0 = Instant::now();
        for tx in &senders {
            tx.notify();
        }
        for (i, s) in streams.iter_mut().enumerate() {
            for item in drain_ready(s) {
                item.apply(&mut states[i]);
                deliveries += 1;
            }
        }
        update_latencies.push(u0.elapsed());
    }

    let (retained_bytes, peak_bytes) = if measure_memory {
        let stats = snapshot_memory_bytes();
        end_memory_tracking();
        stats
    } else {
        (0, 0)
    };

    for tx in &senders {
        tx.close();
    }
    drop(streams);
    drop(states);

    update_latencies.sort();
    RunMetrics {
        scenario: format!("wire-full/{}/{}", density.label(), grant_mode.label()),
        rows,
        subs,
        preparations,
        source_reads: reads.load(Relaxed),
        deliveries,
        dropped_inputs: 0,
        ttfa,
        p50_update: percentile(&update_latencies, 0.50),
        p95_update: percentile(&update_latencies, 0.95),
        retained_bytes,
        peak_bytes,
    }
}

// --- Scenario 2: Typed full-refresh baseline (zero JSON, Arc<Vec<Ticket>> shared sample) ---

fn run_typed_full_refresh_once(
    rows: usize,
    subs: usize,
    refreshes: usize,
    density: Density,
    measure_memory: bool,
) -> RunMetrics {
    let mut fixture = build_fixture(rows);
    let current = Arc::new(Mutex::new((0u64, Arc::new(fixture.clone()))));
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

    let mut deliveries = 0usize;
    for (i, s) in streams.iter_mut().enumerate() {
        let items = drain_ready(s);
        assert_eq!(items.len(), 1);
        items[0].apply(&mut states[i]);
        deliveries += 1;
    }
    let ttfa = t0.elapsed();

    let mut update_latencies = Vec::with_capacity(refreshes);
    for step in 1..=refreshes {
        mutate_fixture(&mut fixture, step, density);
        {
            let mut g = current.lock().unwrap();
            g.0 = step as u64;
            g.1 = Arc::new(fixture.clone());
        }
        let u0 = Instant::now();
        for tx in &senders {
            tx.notify();
        }
        for (i, s) in streams.iter_mut().enumerate() {
            for item in drain_ready(s) {
                item.apply(&mut states[i]);
                deliveries += 1;
            }
        }
        update_latencies.push(u0.elapsed());
    }

    let (retained_bytes, peak_bytes) = if measure_memory {
        let stats = snapshot_memory_bytes();
        end_memory_tracking();
        stats
    } else {
        (0, 0)
    };

    for tx in &senders {
        tx.close();
    }
    drop(streams);
    drop(states);

    update_latencies.sort();
    RunMetrics {
        scenario: format!("typed-full/{}/identical", density.label()),
        rows,
        subs,
        preparations,
        source_reads: reads.load(Relaxed),
        deliveries,
        dropped_inputs: 0,
        ttfa,
        p50_update: percentile(&update_latencies, 0.50),
        p95_update: percentile(&update_latencies, 0.95),
        retained_bytes,
        peak_bytes,
    }
}

// --- Scenario 3: SQLite full-refresh baseline (real engine acquisition cost) ---

fn run_sqlite_full_refresh_once(
    rows: usize,
    subs: usize,
    refreshes: usize,
    density: Density,
    measure_memory: bool,
) -> RunMetrics {
    let mut fixture = build_fixture(rows);
    let db = Arc::new(Sqlite::in_memory().expect("sqlite in-memory"));
    db.create_table::<Ticket>().expect("create table");
    db.insert(&fixture).expect("insert fixture");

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

    let mut deliveries = 0usize;
    for (i, s) in streams.iter_mut().enumerate() {
        let items = drain_ready(s);
        assert_eq!(items.len(), 1);
        items[0].apply(&mut states[i]);
        deliveries += 1;
    }
    let ttfa = t0.elapsed();

    let mut update_latencies = Vec::with_capacity(refreshes);
    for step in 1..=refreshes {
        mutate_fixture(&mut fixture, step, density);
        db.replace_rows(&fixture).expect("replace rows");
        rev.store(step, Relaxed);

        let u0 = Instant::now();
        for tx in &senders {
            tx.notify();
        }
        for (i, s) in streams.iter_mut().enumerate() {
            for item in drain_ready(s) {
                item.apply(&mut states[i]);
                deliveries += 1;
            }
        }
        update_latencies.push(u0.elapsed());
    }

    let (retained_bytes, peak_bytes) = if measure_memory {
        let stats = snapshot_memory_bytes();
        end_memory_tracking();
        stats
    } else {
        (0, 0)
    };

    for tx in &senders {
        tx.close();
    }
    drop(streams);
    drop(states);

    update_latencies.sort();
    RunMetrics {
        scenario: format!("sqlite-wire-full/{}/identical", density.label()),
        rows,
        subs,
        preparations,
        source_reads: reads.load(Relaxed),
        deliveries,
        dropped_inputs: 0,
        ttfa,
        p50_update: percentile(&update_latencies, 0.50),
        p95_update: percentile(&update_latencies, 0.95),
        retained_bytes,
        peak_bytes,
    }
}

// --- Scenario 4: Slow reader (32 signals burst while refresh is Pending) ---

fn run_slow_reader_once(
    rows: usize,
    subs: usize,
    bursts: usize,
    signals_per_burst: usize,
    measure_memory: bool,
) -> RunMetrics {
    let mut fixture = build_fixture(rows);
    let current = Arc::new(Mutex::new((0u64, Arc::new(fixture.clone()))));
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
            // Yield once so signals arriving mid-read coalesce under RefreshPolicy::CoalescePending.
            YieldOnce {
                yielded: false,
                make: Some(move || {
                    reads_ref.fetch_add(1, Relaxed);
                    let (rev, sample) = {
                        let g = current_ref.lock().unwrap();
                        (g.0, Arc::clone(&g.1))
                    };
                    let keyed_rows: Vec<KeyedRow> =
                        compiled.bind(sample.as_slice())?.run()?;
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

    // Complete baseline (two polls per YieldOnce).
    let mut deliveries = 0usize;
    for (i, s) in streams.iter_mut().enumerate() {
        assert!(poll_once(s).is_pending());
        match poll_once(s) {
            Poll::Ready(Some(Ok(item))) => {
                assert!(item.is_baseline());
                item.apply(&mut states[i]);
                deliveries += 1;
            }
            other => panic!("expected baseline, got {other:?}"),
        }
    }
    let ttfa = t0.elapsed();

    let mut update_latencies = Vec::with_capacity(bursts);
    let mut rev_counter = 0u64;
    for _ in 0..bursts {
        // Prepare first mutation outside the refresh timer.
        rev_counter += 1;
        mutate_fixture(&mut fixture, rev_counter as usize, Density::Sparse);
        let first_snap = Arc::new(fixture.clone());
        let mut burst_snaps = Vec::with_capacity(signals_per_burst);
        burst_snaps.push((rev_counter, first_snap));
        for _ in 1..signals_per_burst {
            rev_counter += 1;
            mutate_fixture(&mut fixture, rev_counter as usize, Density::Sparse);
            burst_snaps.push((rev_counter, Arc::new(fixture.clone())));
        }

        let u0 = Instant::now();
        {
            let mut g = current.lock().unwrap();
            *g = burst_snaps[0].clone();
        }
        for tx in &senders {
            tx.notify();
        }
        // Start refresh (enters Pending).
        for s in streams.iter_mut() {
            assert!(poll_once(s).is_pending());
        }
        // Burst remaining signals while the reader is slow and refresh is in flight.
        for snap in &burst_snaps[1..] {
            {
                let mut g = current.lock().unwrap();
                *g = snap.clone();
            }
            for tx in &senders {
                tx.notify();
            }
        }
        // Reader wakes up and drains until quiescent.
        for (i, s) in streams.iter_mut().enumerate() {
            loop {
                match poll_once(s) {
                    Poll::Ready(Some(Ok(item))) => {
                        item.apply(&mut states[i]);
                        deliveries += 1;
                    }
                    Poll::Ready(Some(Err(err))) => panic!("unexpected slow reader err: {err:?}"),
                    Poll::Ready(None) => break,
                    Poll::Pending => match poll_once(s) {
                        Poll::Ready(Some(Ok(item))) => {
                            item.apply(&mut states[i]);
                            deliveries += 1;
                        }
                        Poll::Ready(Some(Err(err))) => {
                            panic!("unexpected slow reader err: {err:?}")
                        }
                        Poll::Ready(None) | Poll::Pending => break,
                    },
                }
            }
        }
        update_latencies.push(u0.elapsed());
    }

    // Verify exact convergence to final state on subscriber 0.
    let expected_wq = make_wire_query(0, GrantMode::Identical);
    let expected_permit = make_permit(0, GrantMode::Identical);
    let expected_sel = expected_wq
        .compile_keyed_selection(Some(&expected_permit), max_rows)
        .unwrap();
    let expected_rows = expected_sel.bind(fixture.as_slice()).unwrap().run().unwrap();
    let expected_map: BTreeMap<_, _> = expected_rows
        .into_iter()
        .map(|r| (r.key, r.value))
        .collect();
    assert_eq!(
        states[0], expected_map,
        "slow reader must converge to exact final snapshot"
    );

    let (retained_bytes, peak_bytes) = if measure_memory {
        let stats = snapshot_memory_bytes();
        end_memory_tracking();
        stats
    } else {
        (0, 0)
    };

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
        scenario: format!("slow-reader/burst{signals_per_burst}"),
        rows,
        subs,
        preparations,
        source_reads: reads.load(Relaxed),
        deliveries,
        dropped_inputs,
        ttfa,
        p50_update: percentile(&update_latencies, 0.50),
        p95_update: percentile(&update_latencies, 0.95),
        retained_bytes,
        peak_bytes,
    }
}

// --- Scenario 5: Shared immutable sample hub (M4 acquisition optimization) ---

struct SharedSampleInner<S> {
    cached: Mutex<Option<(u64, Arc<S>)>>,
}

struct SharedSampleHandle<S> {
    inner: Arc<SharedSampleInner<S>>,
}

impl<S> SharedSampleHandle<S> {
    fn get_or_acquire<E>(&self, rev: u64, acquire: impl FnOnce() -> Result<S, E>) -> Result<Arc<S>, E> {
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

fn run_wire_shared_sample_once(
    rows: usize,
    subs: usize,
    refreshes: usize,
    density: Density,
    grant_mode: GrantMode,
    measure_memory: bool,
) -> RunMetrics {
    let mut fixture = build_fixture(rows);
    let current = Arc::new(Mutex::new((0u64, fixture.clone())));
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
        let handle = Arc::new(hub.subscribe());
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
                        Ok(current_ref.lock().unwrap().1.clone())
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

    let mut deliveries = 0usize;
    for (i, s) in streams.iter_mut().enumerate() {
        let items = drain_ready(s);
        assert_eq!(items.len(), 1);
        items[0].apply(&mut states[i]);
        deliveries += 1;
    }
    let ttfa = t0.elapsed();

    let mut update_latencies = Vec::with_capacity(refreshes);
    for step in 1..=refreshes {
        mutate_fixture(&mut fixture, step, density);
        {
            let mut g = current.lock().unwrap();
            g.0 = step as u64;
            g.1 = fixture.clone();
        }
        let u0 = Instant::now();
        for tx in &senders {
            tx.notify();
        }
        for (i, s) in streams.iter_mut().enumerate() {
            for item in drain_ready(s) {
                item.apply(&mut states[i]);
                deliveries += 1;
            }
        }
        update_latencies.push(u0.elapsed());
    }

    let (retained_bytes, peak_bytes) = if measure_memory {
        let stats = snapshot_memory_bytes();
        end_memory_tracking();
        stats
    } else {
        (0, 0)
    };

    for tx in &senders {
        tx.close();
    }
    drop(streams);
    drop(states);
    assert!(
        !hub.is_live(),
        "shared sample hub must tear down immediately when the last subscriber drops"
    );

    update_latencies.sort();
    RunMetrics {
        scenario: format!("wire-shared/{}/{}", density.label(), grant_mode.label()),
        rows,
        subs,
        preparations,
        source_reads: reads.load(Relaxed),
        deliveries,
        dropped_inputs: 0,
        ttfa,
        p50_update: percentile(&update_latencies, 0.50),
        p95_update: percentile(&update_latencies, 0.95),
        retained_bytes,
        peak_bytes,
    }
}

fn run_sqlite_shared_sample_once(
    rows: usize,
    subs: usize,
    refreshes: usize,
    density: Density,
    measure_memory: bool,
) -> RunMetrics {
    let mut fixture = build_fixture(rows);
    let db = Arc::new(Sqlite::in_memory().expect("sqlite in-memory"));
    db.create_table::<Ticket>().expect("create table");
    db.insert(&fixture).expect("insert fixture");

    let rev = Arc::new(AtomicUsize::new(0));
    let reads = Arc::new(AtomicUsize::new(0));
    // Compatible scope (`tenant == 0`) shared immutable sample acquired once per refresh from SQLite.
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
                let sample = handle.get_or_acquire::<linqr_store::StorageError>(r, || {
                    reads_ref.fetch_add(1, Relaxed);
                    let table = db_ref.table::<Ticket>();
                    table.query(|t| t.tenant == 0).all().run()
                }).map_err(|e| linqr_wire::WireExecError::Source(GuardedError::Source(e)))?;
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

    let mut deliveries = 0usize;
    for (i, s) in streams.iter_mut().enumerate() {
        let items = drain_ready(s);
        assert_eq!(items.len(), 1);
        items[0].apply(&mut states[i]);
        deliveries += 1;
    }
    let ttfa = t0.elapsed();

    let mut update_latencies = Vec::with_capacity(refreshes);
    for step in 1..=refreshes {
        mutate_fixture(&mut fixture, step, density);
        db.replace_rows(&fixture).expect("replace rows");
        rev.store(step, Relaxed);

        let u0 = Instant::now();
        for tx in &senders {
            tx.notify();
        }
        for (i, s) in streams.iter_mut().enumerate() {
            for item in drain_ready(s) {
                item.apply(&mut states[i]);
                deliveries += 1;
            }
        }
        update_latencies.push(u0.elapsed());
    }

    let (retained_bytes, peak_bytes) = if measure_memory {
        let stats = snapshot_memory_bytes();
        end_memory_tracking();
        stats
    } else {
        (0, 0)
    };

    for tx in &senders {
        tx.close();
    }
    drop(streams);
    drop(states);
    assert!(!hub.is_live(), "SQLite shared sample hub must tear down on last drop");

    update_latencies.sort();
    RunMetrics {
        scenario: format!("sqlite-wire-shared/{}/identical", density.label()),
        rows,
        subs,
        preparations,
        source_reads: reads.load(Relaxed),
        deliveries,
        dropped_inputs: 0,
        ttfa,
        p50_update: percentile(&update_latencies, 0.50),
        p95_update: percentile(&update_latencies, 0.95),
        retained_bytes,
        peak_bytes,
    }
}

// --- Scenario 6: Incremental CDC via Router + KeyedSelection::subscribe_router + KeyedCdcState ---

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
    rows: usize,
    subs: usize,
    refreshes: usize,
    density: Density,
    measure_memory: bool,
) -> RunMetrics {
    let mut fixture = build_fixture(rows);
    let max_rows = rows;
    let mut preparations = 0usize;
    let mut source_reads = 0usize;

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

    // Single baseline scan routed across all subscriptions.
    source_reads += 1;
    let mut hits = Vec::new();
    for row in &fixture {
        router.route_into(row, &mut hits).expect("baseline route");
        for &sid in &hits {
            let idx = sub_index[&sid];
            baseline_rows[idx].push((row.id, (row.id, row.points, row.category)));
        }
    }
    let mut deliveries = 0usize;
    for (i, rows_vec) in baseline_rows.into_iter().enumerate() {
        let base = cdc_states[i]
            .reset_baseline(CompleteSnapshot::with_revision(rows_vec, 0))
            .expect("baseline");
        base.apply(&mut materialized[i]);
        deliveries += 1;
    }
    let ttfa = t0.elapsed();

    let mut before_buf = Vec::new();
    let mut after_buf = Vec::new();
    let mut per_sub_ops: Vec<Vec<KeyedCdcOp<u64, (u64, i64, u32)>>> = vec![Vec::new(); subs];
    let mut touched = Vec::new();
    let mut touched_flag = vec![false; subs];

    let mut update_latencies = Vec::with_capacity(refreshes);
    for step in 1..=refreshes {
        let pairs = mutate_fixture(&mut fixture, step, density);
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
        for idx in touched.drain(..) {
            touched_flag[idx] = false;
            match cdc_states[idx]
                .apply_cdc_batch(step as u64, per_sub_ops[idx].drain(..))
                .expect("apply cdc batch")
            {
                KeyedCdcOutcome::Batch(change) => {
                    change.apply(&mut materialized[idx]);
                    deliveries += 1;
                }
                KeyedCdcOutcome::Unchanged => {}
                KeyedCdcOutcome::HistoryLost { .. } => panic!("unexpected gap in contiguous CDC"),
            }
        }
        // Keep last_revision advancing even for untouched subscriptions (no-op empty batch).
        for state in &mut cdc_states {
            if state.last_revision() != Some(step as u64) {
                let out = state
                    .apply_cdc_batch(step as u64, std::iter::empty())
                    .expect("advance revision");
                assert_eq!(out, KeyedCdcOutcome::Unchanged);
            }
        }
        update_latencies.push(u0.elapsed());
    }

    // Verify exact equivalence against fresh collection query.
    let expected: BTreeMap<u64, (u64, i64, u32)> = fixture
        .iter()
        .filter(|t| t.tenant == 0 && t.open && t.points >= 8)
        .map(|t| (t.id, (t.id, t.points, t.category)))
        .collect();
    assert_eq!(
        materialized[0], expected,
        "typed CDC must match fresh query exactly"
    );

    let (retained_bytes, peak_bytes) = if measure_memory {
        let stats = snapshot_memory_bytes();
        end_memory_tracking();
        stats
    } else {
        (0, 0)
    };

    update_latencies.sort();
    RunMetrics {
        scenario: format!("typed-cdc/{}/identical", density.label()),
        rows,
        subs,
        preparations,
        source_reads,
        deliveries,
        dropped_inputs: 0,
        ttfa,
        p50_update: percentile(&update_latencies, 0.50),
        p95_update: percentile(&update_latencies, 0.95),
        retained_bytes,
        peak_bytes,
    }
}

fn run_wire_cdc_once(
    rows: usize,
    subs: usize,
    refreshes: usize,
    density: Density,
    grant_mode: GrantMode,
    measure_memory: bool,
) -> RunMetrics {
    let mut fixture = build_fixture(rows);
    let max_rows = rows;
    let mut preparations = 0usize;
    let mut source_reads = 0usize;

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

    // Single baseline scan routed across all subscriptions.
    source_reads += 1;
    let mut hits = Vec::new();
    for row in &fixture {
        router.route_into(row, &mut hits).expect("baseline route");
        for &sid in &hits {
            let idx = sub_index[&sid];
            let kr = presenters[idx].present_row(row).expect("present row");
            baseline_rows[idx].push((kr.key, kr.value));
        }
    }
    let mut deliveries = 0usize;
    for (i, rows_vec) in baseline_rows.into_iter().enumerate() {
        let base = cdc_states[i]
            .reset_baseline(CompleteSnapshot::with_revision(rows_vec, 0))
            .expect("baseline");
        base.apply(&mut materialized[i]);
        deliveries += 1;
    }
    let ttfa = t0.elapsed();

    let mut before_buf = Vec::new();
    let mut after_buf = Vec::new();
    let mut per_sub_ops: Vec<Vec<KeyedCdcOp<Vec<Scalar>, Value>>> = vec![Vec::new(); subs];
    let mut touched = Vec::new();
    let mut touched_flag = vec![false; subs];

    let mut update_latencies = Vec::with_capacity(refreshes);
    for step in 1..=refreshes {
        let pairs = mutate_fixture(&mut fixture, step, density);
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
        for idx in touched.drain(..) {
            touched_flag[idx] = false;
            match cdc_states[idx]
                .apply_cdc_batch(step as u64, per_sub_ops[idx].drain(..))
                .expect("apply cdc batch")
            {
                KeyedCdcOutcome::Batch(change) => {
                    change.apply(&mut materialized[idx]);
                    deliveries += 1;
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
    }

    // Verify exact equivalence against fresh KeyedSelection on sub 0 and last sub.
    for check_idx in [0, subs - 1] {
        let wq = make_wire_query(check_idx, grant_mode);
        let permit = make_permit(check_idx, grant_mode);
        let sel = wq
            .compile_keyed_selection(Some(&permit), max_rows)
            .unwrap();
        let expected: BTreeMap<_, _> = sel
            .bind(fixture.as_slice())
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

    let (retained_bytes, peak_bytes) = if measure_memory {
        let stats = snapshot_memory_bytes();
        end_memory_tracking();
        stats
    } else {
        (0, 0)
    };

    update_latencies.sort();
    RunMetrics {
        scenario: format!("wire-cdc/{}/{}", density.label(), grant_mode.label()),
        rows,
        subs,
        preparations,
        source_reads,
        deliveries,
        dropped_inputs: 0,
        ttfa,
        p50_update: percentile(&update_latencies, 0.50),
        p95_update: percentile(&update_latencies, 0.95),
        retained_bytes,
        peak_bytes,
    }
}

fn measure<F: Fn(bool) -> RunMetrics>(run: F) -> RunMetrics {
    let mut timed = run(false);
    let mem = run(true);
    timed.retained_bytes = mem.retained_bytes;
    timed.peak_bytes = mem.peak_bytes;
    timed
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let quick = args.iter().any(|a| a == "--quick");
    let refreshes_1k = if quick { 5 } else { 20 };
    let refreshes_100k = if quick { 3 } else { 10 };

    println!("=== LinqR M4 Keyed Subscription Measurements (Baseline vs Shared vs CDC) ===");
    println!(
        "Target: {}-{}, profile: {}, selectivity: ~5% (50 / 1,000; 5,000 / 100,000)",
        std::env::consts::ARCH,
        std::env::consts::OS,
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    );
    println!(
        "Refreshes: {refreshes_1k} (1k rows), {refreshes_100k} (100k rows), 5 bursts x 32 signals (slow reader)\n"
    );

    print_header();

    // 1,000 rows: baseline vs shared sample vs incremental CDC
    for &subs in &[1, 10, 50] {
        print_row(&measure(|mem| {
            run_typed_full_refresh_once(1_000, subs, refreshes_1k, Density::Sparse, mem)
        }));
        print_row(&measure(|mem| {
            run_typed_cdc_once(1_000, subs, refreshes_1k, Density::Sparse, mem)
        }));
        print_row(&measure(|mem| {
            run_wire_full_refresh_once(
                1_000,
                subs,
                refreshes_1k,
                Density::Sparse,
                GrantMode::Identical,
                mem,
            )
        }));
        print_row(&measure(|mem| {
            run_wire_shared_sample_once(
                1_000,
                subs,
                refreshes_1k,
                Density::Sparse,
                GrantMode::Identical,
                mem,
            )
        }));
        print_row(&measure(|mem| {
            run_wire_cdc_once(
                1_000,
                subs,
                refreshes_1k,
                Density::Sparse,
                GrantMode::Identical,
                mem,
            )
        }));
        print_row(&measure(|mem| {
            run_wire_full_refresh_once(
                1_000,
                subs,
                refreshes_1k,
                Density::Sparse,
                GrantMode::Distinct,
                mem,
            )
        }));
        print_row(&measure(|mem| {
            run_wire_cdc_once(
                1_000,
                subs,
                refreshes_1k,
                Density::Sparse,
                GrantMode::Distinct,
                mem,
            )
        }));
        print_row(&measure(|mem| {
            run_wire_full_refresh_once(
                1_000,
                subs,
                refreshes_1k,
                Density::Dense,
                GrantMode::Identical,
                mem,
            )
        }));
        print_row(&measure(|mem| {
            run_wire_cdc_once(
                1_000,
                subs,
                refreshes_1k,
                Density::Dense,
                GrantMode::Identical,
                mem,
            )
        }));
        print_row(&measure(|mem| {
            run_sqlite_full_refresh_once(1_000, subs, refreshes_1k, Density::Sparse, mem)
        }));
        print_row(&measure(|mem| {
            run_sqlite_shared_sample_once(1_000, subs, refreshes_1k, Density::Sparse, mem)
        }));
        print_row(&measure(|mem| run_slow_reader_once(1_000, subs, 5, 32, mem)));
    }

    println!();

    // 100,000 rows: baseline vs shared sample vs incremental CDC
    for &subs in &[1, 10, 50] {
        print_row(&measure(|mem| {
            run_typed_full_refresh_once(100_000, subs, refreshes_100k, Density::Sparse, mem)
        }));
        print_row(&measure(|mem| {
            run_typed_cdc_once(100_000, subs, refreshes_100k, Density::Sparse, mem)
        }));
        print_row(&measure(|mem| {
            run_wire_full_refresh_once(
                100_000,
                subs,
                refreshes_100k,
                Density::Sparse,
                GrantMode::Identical,
                mem,
            )
        }));
        print_row(&measure(|mem| {
            run_wire_shared_sample_once(
                100_000,
                subs,
                refreshes_100k,
                Density::Sparse,
                GrantMode::Identical,
                mem,
            )
        }));
        print_row(&measure(|mem| {
            run_wire_cdc_once(
                100_000,
                subs,
                refreshes_100k,
                Density::Sparse,
                GrantMode::Identical,
                mem,
            )
        }));
        print_row(&measure(|mem| {
            run_wire_full_refresh_once(
                100_000,
                subs,
                refreshes_100k,
                Density::Sparse,
                GrantMode::Distinct,
                mem,
            )
        }));
        print_row(&measure(|mem| {
            run_wire_cdc_once(
                100_000,
                subs,
                refreshes_100k,
                Density::Sparse,
                GrantMode::Distinct,
                mem,
            )
        }));
        print_row(&measure(|mem| {
            run_wire_full_refresh_once(
                100_000,
                subs,
                refreshes_100k,
                Density::Dense,
                GrantMode::Identical,
                mem,
            )
        }));
        print_row(&measure(|mem| {
            run_wire_cdc_once(
                100_000,
                subs,
                refreshes_100k,
                Density::Dense,
                GrantMode::Identical,
                mem,
            )
        }));
        print_row(&measure(|mem| run_slow_reader_once(100_000, subs, 5, 32, mem)));
    }
}
