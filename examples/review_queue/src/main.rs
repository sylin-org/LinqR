//! Standalone LinqR consumer demonstrating the end-to-end review queue workflow:
//! - Four-surface query agreement (unadorned Rust closure, `q!`, `linqr-codec` text, JSON `WireQuery`)
//! - Permission-aware discovery (`Codec::describe`, `describe_tool`)
//! - Ask each question under current authority and count provider reads
//! - Complete keyed snapshot reconciliation (`Changes` & `KeyedView::follow`) across the worked trace,
//!   contrasted against scalar `follow` count and append-only `Feed::running`
//! - Deterministic grant revocation mid-subscription and drop cancellation
//! - Rule comparison (`except` + `verify`), keeping `Unknown` distinct from proofs and audit errors distinct
//!   from empty violation lists.

mod federation;

use futures_util::{FutureExt, StreamExt, stream};
use linqr::entity::ColumnDef;
use linqr::exec::{AsyncAdapter, SyncAdapter};
use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, Permit};
use linqr::ir::{Delta, LogicalPlan, Scalar};
use linqr::prelude::*;
use linqr::query::{AsyncExecutor, Executor, Fetch, LinqSource};
use linqr::question::{Measures, Question};
use linqr_codec::{Clause, Codec};
use linqr_stream::{CompleteSnapshot, Feed, Follow, KeyedChange, KeyedError, KeyedView};
use linqr_wire::{
    AllOrError, Questions, WireDelivery, WireError, WireExecError, WireLimits, WireResponse,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Queryable, Clone, Debug, PartialEq)]
struct Ticket {
    #[linqr(key)]
    id: u64,
    tenant_id: u64,
    open: bool,
    points: i64,
    priority: i64,
    title: String,
    assignee: String,
    secret_note: String,
}

#[rules]
impl Ticket {
    #[must("NON_NEGATIVE_POINTS")]
    fn non_negative_points(&self) -> bool {
        self.points >= 0
    }

    #[should("LARGE_TICKET_SPLIT")]
    fn large_ticket_should_be_split(&self) -> bool {
        self.points <= 13
    }
}

struct SupportGuard;
impl GuardContributor<()> for SupportGuard {
    fn check_column(&self, col: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
        if col.path == ["secret_note"] {
            AccessDecision::Deny("secret_note is restricted".into())
        } else {
            AccessDecision::Abstain
        }
    }

    fn veil(&self, col: &ColumnDef, _: &()) -> Option<linqr::guard::Veil<()>> {
        (col.path == ["assignee"]).then_some(|_, _| "[redacted]".into())
    }
}

struct RevokePoints;
impl GuardContributor<()> for RevokePoints {
    fn check_column(&self, col: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
        if col.path == ["points"] {
            AccessDecision::Deny("points access revoked".into())
        } else {
            AccessDecision::Abstain
        }
    }
}

type TicketSnapshots = Arc<Mutex<Vec<Result<Vec<Ticket>, &'static str>>>>;

/// Cloneable snapshot provider backed by the shared live sequence so scalar `follow` and
/// keyed `KeyedView::follow` observe the exact same mutations and count real provider reads.
#[derive(Clone)]
struct LiveTicketProvider {
    snapshots: TicketSnapshots,
    step: Arc<AtomicUsize>,
    provider_reads: Arc<AtomicUsize>,
}

impl LiveTicketProvider {
    fn current(&self) -> Result<Vec<Ticket>, &'static str> {
        let idx = self.step.load(Ordering::SeqCst);
        self.snapshots.lock().unwrap()[idx].clone()
    }
}

impl LinqSource for LiveTicketProvider {
    type Entity = Ticket;
    type Family = SyncAdapter;
}

impl linqr::FirstRow for LiveTicketProvider {}

impl Executor for LiveTicketProvider {
    type Error = linqr::EvalError;

    fn exec_fetch<Out: linqr::FromRow>(
        &self,
        plan: &LogicalPlan<Ticket>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, linqr::EvalError> {
        self.provider_reads.fetch_add(1, Ordering::SeqCst);
        let rows = self.current().expect("valid snapshot");
        (&rows).exec_fetch(plan, fetch)
    }

    fn exec_count(&self, plan: &LogicalPlan<Ticket>) -> Result<usize, linqr::EvalError> {
        self.provider_reads.fetch_add(1, Ordering::SeqCst);
        let rows = self.current().expect("valid snapshot");
        (&rows).exec_count(plan)
    }

    fn exec_aggregate<Out: linqr::FromRow>(
        &self,
        question: &Question<Ticket, Measures<Out>>,
    ) -> Result<Out, linqr::EvalError> {
        self.provider_reads.fetch_add(1, Ordering::SeqCst);
        let rows = self.current().expect("valid snapshot");
        (&rows).exec_aggregate(question)
    }
}

#[derive(Clone)]
struct ScopedLiveProvider {
    inner: LiveTicketProvider,
    scope: linqr::Rule<Ticket>,
}

impl LinqSource for ScopedLiveProvider {
    type Entity = Ticket;
    type Family = SyncAdapter;
}

impl linqr::FirstRow for ScopedLiveProvider {}

impl linqr::ScopeExt for LiveTicketProvider {
    type Scoped = ScopedLiveProvider;
    fn seal(self, filter: &linqr::Rule<Ticket>) -> Self::Scoped {
        ScopedLiveProvider {
            inner: self,
            scope: filter.clone(),
        }
    }
}

impl linqr::ScopeExt for ScopedLiveProvider {
    type Scoped = Self;
    fn seal(self, filter: &linqr::Rule<Ticket>) -> Self::Scoped {
        linqr::scoped::NarrowScope::narrow(self, filter)
    }
}

impl linqr::scoped::NarrowScope for ScopedLiveProvider {
    type Entity = Ticket;
    type OwnedSource = Self;
    fn narrow(mut self, filter: &linqr::Rule<Ticket>) -> Self {
        self.scope = self.scope.then(filter);
        self
    }
    fn into_owned_source(self) -> Self {
        self
    }
}

impl linqr::scoped::OneShotSource for ScopedLiveProvider {}

impl Executor for ScopedLiveProvider {
    type Error = linqr::EvalError;

    fn exec_fetch<Out: linqr::FromRow>(
        &self,
        plan: &LogicalPlan<Ticket>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, linqr::EvalError> {
        self.inner.provider_reads.fetch_add(1, Ordering::SeqCst);
        let rows = self.inner.current().expect("valid snapshot");
        let scoped = (&rows).under(&self.scope);
        (&scoped).exec_fetch(plan, fetch)
    }

    fn exec_count(&self, plan: &LogicalPlan<Ticket>) -> Result<usize, linqr::EvalError> {
        self.inner.provider_reads.fetch_add(1, Ordering::SeqCst);
        let rows = self.inner.current().expect("valid snapshot");
        let scoped = (&rows).under(&self.scope);
        (&scoped).exec_count(plan)
    }

    fn exec_aggregate<Out: linqr::FromRow>(
        &self,
        question: &Question<Ticket, Measures<Out>>,
    ) -> Result<Out, linqr::EvalError> {
        self.inner.provider_reads.fetch_add(1, Ordering::SeqCst);
        let rows = self.inner.current().expect("valid snapshot");
        let scoped = (&rows).under(&self.scope);
        (&scoped).exec_aggregate(question)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeliveryState {
    AwaitingBaseline(u64),
    Live(u64),
    Revoked,
}

/// The host checks authorization again at delivery, even for in-flight changes.
struct DeliveryHost {
    state: DeliveryState,
    max_generation: u64,
    outbound: VecDeque<(u64, KeyedChange<Vec<Scalar>, Value>)>,
    consumer_view: BTreeMap<Vec<Scalar>, Value>,
}

impl DeliveryHost {
    fn new(generation: u64) -> Self {
        assert!(generation > 0);
        Self {
            state: DeliveryState::AwaitingBaseline(generation),
            max_generation: generation,
            outbound: VecDeque::new(),
            consumer_view: BTreeMap::new(),
        }
    }

    fn revoke(&mut self) {
        self.state = DeliveryState::Revoked;
        self.outbound.clear();
        self.consumer_view.clear();
    }

    fn reauthorize(&mut self, generation: u64) -> bool {
        if generation <= self.max_generation {
            return false;
        }
        self.revoke();
        self.max_generation = generation;
        self.state = DeliveryState::AwaitingBaseline(generation);
        true
    }

    fn deliver(&mut self, item_generation: u64, change: KeyedChange<Vec<Scalar>, Value>) -> bool {
        match self.state {
            DeliveryState::AwaitingBaseline(current)
                if item_generation == current && change.is_baseline() =>
            {
                self.state = DeliveryState::Live(current);
            }
            DeliveryState::Live(current) if item_generation == current => {}
            _ => return false,
        }
        change.apply(&mut self.consumer_view);
        true
    }
}

struct PendingDrop(Arc<AtomicBool>);
impl Drop for PendingDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

type AsyncGate = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
    Arc<AtomicBool>,
);

/// Pause inside `fetch_async` to exercise revocation during a provider read.
#[derive(Clone)]
struct AsyncTicketProvider {
    rows: Vec<Ticket>,
    scope: linqr::Rule<Ticket>,
    entries: Arc<AtomicUsize>,
    completions: Arc<AtomicUsize>,
    gate: Arc<Mutex<Option<AsyncGate>>>,
}

impl LinqSource for AsyncTicketProvider {
    type Entity = Ticket;
    type Family = AsyncAdapter;
}

impl linqr::FirstRow for AsyncTicketProvider {}

impl linqr::ScopeExt for AsyncTicketProvider {
    type Scoped = Self;
    fn seal(self, filter: &linqr::Rule<Ticket>) -> Self {
        linqr::scoped::NarrowScope::narrow(self, filter)
    }
}

impl linqr::scoped::NarrowScope for AsyncTicketProvider {
    type Entity = Ticket;
    type OwnedSource = Self;
    fn narrow(mut self, filter: &linqr::Rule<Ticket>) -> Self {
        self.scope = self.scope.then(filter);
        self
    }
    fn into_owned_source(self) -> Self {
        self
    }
}

impl AsyncExecutor for AsyncTicketProvider {
    type Error = linqr::EvalError;
    type FetchFuture<Out: linqr::FromRow> =
        Pin<Box<dyn Future<Output = Result<Vec<Out>, linqr::EvalError>> + Send>>;
    type CountFuture = Pin<Box<dyn Future<Output = Result<usize, linqr::EvalError>> + Send>>;
    type AggregateFuture<Out: linqr::FromRow> =
        Pin<Box<dyn Future<Output = Result<Out, linqr::EvalError>> + Send>>;

    fn fetch_async<Out: linqr::FromRow>(
        self,
        plan: LogicalPlan<Ticket>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        Box::pin(async move {
            self.entries.fetch_add(1, Ordering::SeqCst);
            let gate = self.gate.lock().unwrap().take();
            let _guard = if let Some((entered_tx, gate_rx, dropped)) = gate {
                let _ = entered_tx.send(());
                let guard = PendingDrop(dropped);
                let _ = gate_rx.await;
                Some(guard)
            } else {
                None
            };
            self.completions.fetch_add(1, Ordering::SeqCst);
            let scoped = (&self.rows).under(&self.scope);
            (&scoped).exec_fetch(&plan, fetch)
        })
    }

    fn count_async(self, plan: LogicalPlan<Ticket>) -> Self::CountFuture {
        Box::pin(async move {
            self.entries.fetch_add(1, Ordering::SeqCst);
            let scoped = (&self.rows).under(&self.scope);
            (&scoped).exec_count(&plan)
        })
    }

    fn aggregate_async<Out: linqr::FromRow>(
        self,
        question: Question<Ticket, Measures<Out>>,
    ) -> Self::AggregateFuture<Out> {
        Box::pin(async move {
            self.entries.fetch_add(1, Ordering::SeqCst);
            let scoped = (&self.rows).under(&self.scope);
            (&scoped).exec_aggregate(&question)
        })
    }
}

fn ticket(
    id: u64,
    tenant_id: u64,
    open: bool,
    points: i64,
    priority: i64,
    title: &str,
    assignee: &str,
) -> Ticket {
    Ticket {
        id,
        tenant_id,
        open,
        points,
        priority,
        title: title.into(),
        assignee: assignee.into(),
        secret_note: format!("internal-note-{id}"),
    }
}

fn require_watch(clauses: &linqr_codec::ClauseBag) -> Result<(), String> {
    clauses.reject_unhandled(&["watch"])?;
    if !clauses.has_flag("watch") {
        return Err("watch is required for this handler".into());
    }
    Ok(())
}

#[test]
fn watch_handler_refuses_unhandled_clauses_before_dispatch() {
    let permit = Permit::new(
        Ticket::rule(|t| t.tenant_id == 1),
        Guard::allow_unclassified().with(SupportGuard),
        (),
    );
    let answers = permit.answers(AllOrError { max_rows: 16 });
    let codec = Codec::builder()
        .questions("tickets", &[], &answers)
        .clause(Clause::flag("watch"))
        .clause(Clause::flag("export"))
        .build()
        .unwrap();
    for text in ["tickets select id watch export", "tickets select id"] {
        assert!(require_watch(&codec.decode(text).unwrap().clauses).is_err());
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // -------------------------------------------------------------------------
    // 1. Setup: tenant permit + column guard + codec + permission-aware discovery
    // -------------------------------------------------------------------------
    let guard = Guard::allow_unclassified().with(SupportGuard);
    let tenant = Ticket::rule(|t| t.tenant_id == 1);
    let tenant1_permit = Permit::new(tenant.clone(), guard, ());
    let limits = WireLimits {
        default_take: 25,
        max_take: 100,
    };

    let answers = tenant1_permit.answers(limits);
    let watch = tenant1_permit.answers(AllOrError { max_rows: 16 });
    let codec = Codec::builder()
        .questions("tickets", &["t"], &answers)
        .clause(Clause::flag("watch").doc("Subscribe to complete keyed snapshot changes"))
        .build()?;

    let manifest = codec.describe();
    assert_eq!(manifest.entities.len(), 1);
    assert_eq!(manifest.entities[0].name, "tickets");
    assert!(
        manifest.entities[0]
            .columns
            .iter()
            .all(|c| c.name != "secret_note")
    );
    let typo = codec.parse("t select secret_not").unwrap_err();
    assert!(!typo.to_string().contains("secret_note"));

    let query_desc = answers.describe_tool("query_tickets");
    let keyed_desc = watch.describe_tool("watch_review_queue");
    let keyed_props = keyed_desc["inputSchema"]["properties"].as_object().unwrap();
    assert_eq!(
        keyed_props.len(),
        2,
        "keyed discovery advertises only filter and select"
    );
    assert!(keyed_props.contains_key("filter"));
    assert!(keyed_props.contains_key("select"));
    assert_eq!(
        keyed_desc["inputSchema"]["x-linqr-key-fields"],
        json!(["id"])
    );
    let advertised_select = keyed_props["select"]["items"]["enum"].as_array().unwrap();
    assert!(!advertised_select.contains(&json!("secret_note")));
    assert!(
        !query_desc["inputSchema"]["properties"]["select"]["items"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("secret_note"))
    );
    println!(
        "[1/6] Permission-aware discovery verified (secret_note hidden; keyed surface = filter + select)"
    );

    // -------------------------------------------------------------------------
    // 2. Four-surface agreement & explicit refusals (M0 + M1)
    // -------------------------------------------------------------------------
    let snap0 = vec![
        ticket(42, 1, true, 8, 5, "Fix cache stampede", "ada"),
        ticket(43, 1, true, 13, 7, "Harden TLS handshake", "grace"),
        ticket(41, 1, true, 5, 4, "Tune retry backoff", "linus"),
        ticket(99, 2, true, 34, 9, "Other tenant incident", "ken"),
    ];

    let queue = federation::Queue::bind(tenant1_permit.clone(), 1)?;
    let left = queue.read(1, 1, &snap0[..2])?;
    let right = queue.read(1, 2, &snap0[2..])?;
    assert_eq!(
        queue.merge(vec![right, left])?,
        WireResponse::Rows(vec![
            json!({"id": 43, "points": 13}),
            json!({"id": 42, "points": 8})
        ])
    );

    let review = Ticket::rule(|t| t.open && t.points >= 8);
    let review_q = Ticket::rule(q!(|t| t.open && t.points >= 8));

    let decoded =
        codec.decode("tickets where open = true and points >= 8 select id, points watch")?;
    assert_eq!(decoded.entity, "tickets");
    require_watch(&decoded.clauses)?;

    // Unhandled host clauses are never silently ignored.
    assert!(decoded.clauses.reject_unhandled(&[]).is_err());

    let wire_json = json!({
        "filter": {
            "and": [
                { "field": "open", "op": "eq", "value": true },
                { "field": "points", "op": "ge", "value": 8 }
            ]
        },
        "select": ["id", "points"]
    });

    // Compile ONCE (`keyed_preparations == 1`) and reuse across snapshots.
    let mut keyed_preparations = 0usize;
    let keyed_from_codec = {
        keyed_preparations += 1;
        watch.compile(&decoded.query)?
    };
    let keyed_from_json = watch.json(wire_json)?;
    let prepared_count = answers.json(json!({
        "filter": {
            "and": [
                { "field": "open", "op": "eq", "value": true },
                { "field": "points", "op": "ge", "value": 8 }
            ]
        },
        "terminal": "count"
    }))?;

    let to_sorted = |mut v: Vec<(u64, i64)>| {
        v.sort_by_key(|(id, _)| *id);
        v
    };
    let authorized = snap0.as_slice().under(&tenant1_permit);
    let closure_rows = to_sorted(
        authorized
            .query(review.test())
            .select(|t| (t.id, t.points))
            .all()?,
    );
    let q_rows = to_sorted(
        authorized
            .query(review_q.test())
            .select(q!(|t| (t.id, t.points)))
            .all()?,
    );
    let codec_rows = to_sorted(
        (&snap0)
            .ask(&keyed_from_codec)?
            .into_iter()
            .map(|(_, value)| {
                (
                    value["id"].as_u64().unwrap(),
                    value["points"].as_i64().unwrap(),
                )
            })
            .collect(),
    );
    let json_rows = to_sorted(
        (&snap0)
            .ask(&keyed_from_json)?
            .into_iter()
            .map(|(_, value)| {
                (
                    value["id"].as_u64().unwrap(),
                    value["points"].as_i64().unwrap(),
                )
            })
            .collect(),
    );
    assert_eq!(closure_rows, vec![(42, 8), (43, 13)]);
    assert_eq!(closure_rows, q_rows);
    assert_eq!(closure_rows, codec_rows);
    assert_eq!(closure_rows, json_rows);
    assert_eq!((&snap0).ask(&prepared_count)?, WireResponse::Count(2));

    // Refusals agree across surfaces: protected field, disallowed sort, and unsupported count+take.
    assert!(
        (&snap0)
            .under(&tenant1_permit)
            .select(|t| (t.id, t.secret_note))
            .all()
            .is_err()
    );
    assert!(matches!(
        watch.json(json!({ "select": ["id", "secret_note"] })),
        Err(WireError::AccessDenied(d)) if d.field == "secret_note"
    ));
    let sorted_text =
        codec.parse("tickets where open = true order_by points desc select id, points")?;
    assert!(matches!(
        watch.compile(&sorted_text.query),
        Err(WireError::UnsupportedOperation {
            operation: "order_by",
            delivery: WireDelivery::KeyedSnapshot,
            ..
        })
    ));
    assert!(matches!(
        answers.json(json!({ "terminal": "count", "take": 1 })),
        Err(WireError::UnsupportedOperation {
            operation: "take",
            delivery: WireDelivery::Answer,
            ..
        })
    ));
    println!(
        "[2/6] Four-surface equivalence and explicit refusals verified (keyed_preparations = {keyed_preparations})"
    );

    // -------------------------------------------------------------------------
    // 3. Worked trace: keyed reconciliation vs scalar count vs append-only feed
    // -------------------------------------------------------------------------
    let snapshots: TicketSnapshots = Arc::new(Mutex::new(vec![
        // 0: Initial -> 42 (8), 43 (13)
        Ok(snap0.clone()),
        // 1: Hidden assignee change on 42 -> suppressed
        Ok(vec![
            ticket(42, 1, true, 8, 5, "Fix cache stampede", "ken"),
            ticket(43, 1, true, 13, 7, "Harden TLS handshake", "grace"),
            ticket(41, 1, true, 5, 4, "Tune retry backoff", "linus"),
            ticket(99, 2, true, 34, 9, "Other tenant incident", "ken"),
        ]),
        // 2: 42 closes, 41 reaches 9 -> Exit 42 + Enter 41 in one atomic batch
        Ok(vec![
            ticket(42, 1, false, 8, 5, "Fix cache stampede", "ken"),
            ticket(43, 1, true, 13, 7, "Harden TLS handshake", "grace"),
            ticket(41, 1, true, 9, 4, "Tune retry backoff", "linus"),
            ticket(99, 2, true, 34, 9, "Other tenant incident", "ken"),
        ]),
        // 3: 43 reaches 21 -> Modify 43 (13 -> 21)
        Ok(vec![
            ticket(42, 1, false, 8, 5, "Fix cache stampede", "ken"),
            ticket(43, 1, true, 21, 7, "Harden TLS handshake", "grace"),
            ticket(41, 1, true, 9, 4, "Tune retry backoff", "linus"),
            ticket(99, 2, true, 34, 9, "Other tenant incident", "ken"),
        ]),
        // 4: Half-failed source read -> single error, zero false exits
        Err("connection reset mid-snapshot"),
    ]));

    // Contrast 1: Append-only `Feed::running` folds arrivals monotonically in one pass.
    let arrival_counts: Vec<usize> = Feed::replay(snap0.clone())
        .under(&tenant)
        .running()
        .query(|t| t.open && t.points >= 8)
        .count()
        .await?;
    assert_eq!(arrival_counts, vec![1, 2]);

    // Contrast 2: Scalar `follow` driven through the EXACT SAME 4 live snapshots (including the
    // 42 -> 41 same-count replacement!). It executes 4 provider reads (1 initial + 3 signals) and
    // emits only `[2]` because the count stays 2 across the replacement and points edit.
    let count_q = review.count();
    let scalar_step = Arc::new(AtomicUsize::new(0));
    let scalar_provider_reads = Arc::new(AtomicUsize::new(0));
    let scalar_provider = LiveTicketProvider {
        snapshots: snapshots.clone(),
        step: scalar_step.clone(),
        provider_reads: scalar_provider_reads.clone(),
    };
    let (scalar_tx, scalar_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let scalar_stream = stream::unfold(scalar_rx, |mut rx| async move {
        rx.recv().await.map(|()| ((), rx))
    });
    let mut scalar_watch = scalar_provider
        .under(&tenant)
        .follow(scalar_stream)
        .ask(&count_q);
    assert_eq!(scalar_watch.next().await.unwrap()?, 2);
    for next_step in 1..=3 {
        scalar_step.store(next_step, Ordering::SeqCst);
        scalar_tx.send(())?;
        assert!(
            scalar_watch.next().now_or_never().is_none(),
            "scalar count must suppress repeated 2 at step {next_step}"
        );
    }
    drop(scalar_tx);
    assert!(scalar_watch.next().await.is_none());
    assert_eq!(
        scalar_provider_reads.load(Ordering::SeqCst),
        4,
        "scalar follow executed 4 real provider reads across all 4 live snapshots"
    );

    // Keyed reconciliation reuses `keyed_from_codec` (prepared ONCE) and counts real provider reads.
    let step = Arc::new(AtomicUsize::new(0));
    let keyed_provider_reads = Arc::new(AtomicUsize::new(0));
    let keyed_provider = LiveTicketProvider {
        snapshots: snapshots.clone(),
        step: step.clone(),
        provider_reads: keyed_provider_reads.clone(),
    };
    let keyed_shared = Arc::new(keyed_from_codec);
    let (sig_tx, sig_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let sig_stream = stream::unfold(sig_rx, |mut rx| async move {
        rx.recv().await.map(|()| ((), rx))
    });

    let provider_c = keyed_provider.clone();
    let keyed_c = keyed_shared.clone();
    let mut sub = KeyedView::new(16).follow(sig_stream, move || {
        let provider = provider_c.clone();
        let keyed = keyed_c.clone();
        async move {
            // Check snapshot transport health first (simulating mid-read transport error at step 4).
            let _ = provider.current().map_err(std::io::Error::other)?;
            let keyed_rows = provider
                .ask(keyed.as_ref())
                .map_err(std::io::Error::other)?;
            Ok::<_, std::io::Error>(keyed_rows.snapshot(1, 1, None))
        }
    });

    let mut view: BTreeMap<Vec<Scalar>, Value> = BTreeMap::new();

    // Baseline: [42 -> 8, 43 -> 13]
    let d0 = sub.next().await.unwrap()?;
    assert_eq!(
        d0,
        KeyedChange::Baseline(vec![
            (vec![Scalar::U64(42)], json!({ "id": 42, "points": 8 })),
            (vec![Scalar::U64(43)], json!({ "id": 43, "points": 13 })),
        ])
    );
    d0.apply(&mut view);

    // Step 1: Hidden assignee change -> suppressed
    step.store(1, Ordering::SeqCst);
    sig_tx.send(())?;
    assert!(sub.next().now_or_never().is_none());
    assert_eq!(keyed_provider_reads.load(Ordering::SeqCst), 2);

    // Step 2: 42 closes & 41 reaches 9 -> Exited(42) then Entered(41) in one atomic batch
    step.store(2, Ordering::SeqCst);
    sig_tx.send(())?;
    let d2 = sub.next().await.unwrap()?;
    assert_eq!(
        d2,
        KeyedChange::Batch(vec![
            Delta::Exited((vec![Scalar::U64(42)], json!({ "id": 42, "points": 8 }))),
            Delta::Entered((vec![Scalar::U64(41)], json!({ "id": 41, "points": 9 }))),
        ])
    );
    d2.apply(&mut view);

    // Step 3: 43 reaches 21 -> Modified(43)
    step.store(3, Ordering::SeqCst);
    sig_tx.send(())?;
    let d3 = sub.next().await.unwrap()?;
    assert_eq!(
        d3,
        KeyedChange::Batch(vec![Delta::Modified {
            before: (vec![Scalar::U64(43)], json!({ "id": 43, "points": 13 })),
            after: (vec![Scalar::U64(43)], json!({ "id": 43, "points": 21 })),
        }])
    );
    d3.apply(&mut view);

    // Step 4: Half-failed source read -> one error, zero false exits
    step.store(4, Ordering::SeqCst);
    sig_tx.send(())?;
    let d4 = sub.next().await.unwrap();
    assert!(matches!(
        d4,
        Err(KeyedError::Source(ref e)) if e.to_string() == "connection reset mid-snapshot"
    ));
    assert!(sub.next().await.is_none());
    assert_eq!(
        view.len(),
        2,
        "failed refresh must leave consumer view untouched"
    );
    assert_eq!(keyed_provider_reads.load(Ordering::SeqCst), 4);
    println!(
        "[3/6] Worked trace verified (keyed_preparations = {keyed_preparations}, scalar_provider_reads = {}, keyed_provider_reads = {}, final view keys = 41, 43)",
        scalar_provider_reads.load(Ordering::SeqCst),
        keyed_provider_reads.load(Ordering::SeqCst),
    );

    // -------------------------------------------------------------------------
    // 4. Deterministic grant revocation: between reads, mid-pending-read, and in-hand delivery
    // -------------------------------------------------------------------------
    let revoked = Arc::new(AtomicBool::new(false));
    let revoke_provider_reads = Arc::new(AtomicUsize::new(0));
    let revoke_provider = LiveTicketProvider {
        snapshots: snapshots.clone(),
        step: Arc::new(AtomicUsize::new(0)),
        provider_reads: revoke_provider_reads.clone(),
    };
    let (rev_tx, rev_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let rev_stream = stream::unfold(rev_rx, |mut rx| async move {
        rx.recv().await.map(|()| ((), rx))
    });

    let rev_flag = revoked.clone();
    let rev_prov_c = revoke_provider.clone();
    let keyed_rev = keyed_shared.clone();
    let mut rev_sub = KeyedView::new(16).follow(rev_stream, move || {
        let flag = rev_flag.clone();
        let prov = rev_prov_c.clone();
        let keyed = keyed_rev.clone();
        async move {
            let keyed_rows = if flag.load(Ordering::SeqCst) {
                let deny = Guard::allow_unclassified().with(RevokePoints);
                prov.under(&deny.on(&())).ask(keyed.as_ref())?
            } else {
                prov.ask(keyed.as_ref())?
            };
            Ok::<_, WireExecError<linqr::EvalError>>(keyed_rows.snapshot(1, 1, None))
        }
    });

    assert!(rev_sub.next().await.unwrap()?.is_baseline());
    assert_eq!(revoke_provider_reads.load(Ordering::SeqCst), 1);

    // 4a. Revoke `points` between reads: the next ask fails before entering the provider.
    revoked.store(true, Ordering::SeqCst);
    rev_tx.send(())?;
    let rev_err = rev_sub.next().await.unwrap();
    assert!(matches!(
        rev_err,
        Err(KeyedError::Source(WireExecError::Wire(WireError::AccessDenied(d))))
            if d.field == "points"
    ));
    assert_eq!(revoke_provider_reads.load(Ordering::SeqCst), 1);
    assert_eq!(rev_sub.next().await, None);

    // 4b. Deterministic barrier race INSIDE an async provider after entry: revoke generation 1
    //     while `fetch_async` is actively running, observe provider future cancellation, reject
    //     any late gen-1 delivery, and verify a fresh Baseline on rebind.
    let mut host = DeliveryHost::new(1);
    let race_entries = Arc::new(AtomicUsize::new(0));
    let race_completions = Arc::new(AtomicUsize::new(0));
    let race_dropped = Arc::new(AtomicBool::new(false));
    let (entered_tx, mut entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let gate_cell = Arc::new(Mutex::new(Some((
        entered_tx,
        gate_rx,
        race_dropped.clone(),
    ))));
    let (race_tx, race_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let race_stream = stream::unfold(race_rx, |mut rx| async move {
        rx.recv().await.map(|()| ((), rx))
    });
    let call_n = Arc::new(AtomicUsize::new(0));
    let cn = call_n.clone();
    let re = race_entries.clone();
    let rc = race_completions.clone();
    let gc = gate_cell.clone();
    let ks = keyed_shared.clone();
    let snaps_race = snapshots.clone();

    let mut race_sub = KeyedView::new(16).follow(race_stream, move || {
        let idx = cn.fetch_add(1, Ordering::SeqCst);
        let rows = snaps_race.lock().unwrap()[if idx == 0 { 0 } else { 3 }]
            .as_ref()
            .unwrap()
            .clone();
        let prov = AsyncTicketProvider {
            rows,
            scope: linqr::Rule::empty(),
            entries: re.clone(),
            completions: rc.clone(),
            gate: if idx == 1 {
                gc.clone()
            } else {
                Arc::new(Mutex::new(None))
            },
        };
        let ks = ks.clone();
        async move {
            let keyed_rows = prov.ask(ks.as_ref()).await.unwrap();
            Ok::<_, ()>(keyed_rows.snapshot(1, 1, None))
        }
    });
    let gen1_base = race_sub.next().await.unwrap().unwrap();
    assert!(host.deliver(1, gen1_base));
    assert_eq!(race_entries.load(Ordering::SeqCst), 1);
    assert_eq!(race_completions.load(Ordering::SeqCst), 1);

    race_tx.send(())?;
    assert!(race_sub.next().now_or_never().is_none());
    assert!(
        entered_rx.try_recv().is_ok(),
        "refresh #2 must have entered AsyncTicketProvider::fetch_async before revocation"
    );
    assert_eq!(race_entries.load(Ordering::SeqCst), 2);
    assert_eq!(race_completions.load(Ordering::SeqCst), 1);

    host.revoke();
    drop(race_sub);
    assert!(race_dropped.load(Ordering::SeqCst));
    let _ = gate_tx.send(());
    assert_eq!(race_completions.load(Ordering::SeqCst), 1);

    // 4c. Already-produced gen-1 batch has LEFT the outbound queue (held in-hand) before revocation:
    //     the unconditional delivery-boundary generation check rejects it.
    let stale_batch = KeyedChange::Batch(vec![Delta::Modified {
        before: (vec![Scalar::U64(43)], json!({ "id": 43, "points": 13 })),
        after: (vec![Scalar::U64(43)], json!({ "id": 43, "points": 21 })),
    }]);
    host.outbound.push_back((1, stale_batch));
    let (in_hand_gen, in_hand_item) = host.outbound.pop_front().unwrap();
    host.revoke();
    assert!(!host.deliver(0, KeyedChange::Baseline(vec![])));
    assert!(!host.deliver(in_hand_gen, in_hand_item.clone()));
    assert!(host.consumer_view.is_empty());

    // Reauthorize as generation 2 on the UNCHANGED baseline snapshot -> fresh Baseline delivered!
    assert!(!host.reauthorize(1));
    assert!(host.reauthorize(2));
    assert!(!host.deliver(2, in_hand_item));
    assert!(host.consumer_view.is_empty());
    let prov_gen2 = AsyncTicketProvider {
        rows: snap0.clone(),
        scope: linqr::Rule::empty(),
        entries: race_entries.clone(),
        completions: race_completions.clone(),
        gate: Arc::new(Mutex::new(None)),
    };
    let keyed_gen2 = keyed_shared.clone();
    let mut sub_gen2 = KeyedView::new(16).follow(stream::empty::<()>(), move || {
        let p = prov_gen2.clone();
        let k = keyed_gen2.clone();
        async move {
            let rows = p.ask(k.as_ref()).await.unwrap();
            Ok::<_, ()>(rows.snapshot(1, 2, None))
        }
    });
    let gen2_base = sub_gen2.next().await.unwrap().unwrap();
    assert!(gen2_base.is_baseline());
    assert!(host.deliver(2, gen2_base));
    assert_eq!(host.consumer_view.len(), 2);
    assert_eq!(race_entries.load(Ordering::SeqCst), 3);
    assert_eq!(race_completions.load(Ordering::SeqCst), 2);
    println!(
        "[4/6] Deterministic revocation verified (between reads, running async-provider barrier, and in-hand delivery)"
    );

    // -------------------------------------------------------------------------
    // 5. Cancellation drops in-flight refresh and signal receiver immediately
    // -------------------------------------------------------------------------
    struct DropRecorder(Arc<AtomicBool>);
    impl Drop for DropRecorder {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let fut_dropped = Arc::new(AtomicBool::new(false));
    let (cancel_tx, cancel_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let cancel_stream = stream::unfold(cancel_rx, |mut rx| async move {
        rx.recv().await.map(|()| ((), rx))
    });
    let fd = fut_dropped.clone();
    let mut pending_sub = KeyedView::new(8).follow(cancel_stream, move || {
        let rec = DropRecorder(fd.clone());
        async move {
            let _keep = rec;
            std::future::pending::<Result<CompleteSnapshot<u64, i64>, ()>>().await
        }
    });
    assert!(pending_sub.next().now_or_never().is_none());
    assert!(!fut_dropped.load(Ordering::SeqCst));
    assert!(!cancel_tx.is_closed());
    drop(pending_sub);
    assert!(fut_dropped.load(Ordering::SeqCst));
    assert!(cancel_tx.is_closed());
    println!("[5/6] Subscription cancellation verified (in-flight refresh and signals dropped)");

    // -------------------------------------------------------------------------
    // 6. Rule comparison (`except` + `verify`), `Unknown` vs proof, and audit outcomes
    // -------------------------------------------------------------------------
    let before = Ticket::rule(|t| t.open && t.points >= 8);
    let after = Ticket::rule(|t| t.open && (t.points >= 8 || t.priority >= 9));

    let added = after.except(&before);
    assert_eq!(
        before.except(&after).is_satisfiable(),
        Satisfiability::Unsatisfiable
    );
    let witness = added
        .is_satisfiable()
        .materialize()?
        .expect("a ticket newly admitted by priority >= 9");
    assert!(!before.matches(&witness)? && after.matches(&witness)?);

    let impact_rows = vec![
        witness.clone(),
        ticket(41, 1, true, 5, 4, "Normal", "linus"),
        ticket(42, 1, true, 8, 5, "Existing", "ada"),
    ];
    let newly_admitted = impact_rows.ask(&added.count())?;
    assert_eq!(newly_admitted, 1);

    // Keep `Satisfiability::Unknown` distinct from `Unsatisfiable` or `Satisfiable` on an
    // unsupported string predicate (`contains`).
    let unsupported_rule = Ticket::rule(|t| t.open && t.title.contains("urgent"));
    assert_eq!(
        unsupported_rule.is_satisfiable(),
        Satisfiability::Unknown,
        "unsupported string theory must report Unknown rather than a false proof"
    );

    // Policy audit: clean vs advisories/violations vs authorization error stay distinct.
    let policy = Ticket::policy();
    let clean_rows = vec![ticket(1, 1, true, 8, 5, "Clean", "ada")];
    assert!(clean_rows[0].non_negative_points() && clean_rows[0].large_ticket_should_be_split());
    assert!(clean_rows.audit(&policy)?.is_empty());

    let flagged_rows = vec![
        ticket(2, 1, true, 21, 8, "Too big", "grace"),
        ticket(3, 1, true, -1, 8, "Negative", "linus"),
    ];
    let findings = flagged_rows.audit(&policy)?;
    assert_eq!(findings.len(), 2);
    assert!(
        findings
            .iter()
            .flat_map(|(_, vs)| vs)
            .any(|v| { v.code == "NON_NEGATIVE_POINTS" && v.severity == RuleSeverity::Must })
    );
    assert!(
        findings
            .iter()
            .flat_map(|(_, vs)| vs)
            .any(|v| { v.code == "LARGE_TICKET_SPLIT" && v.severity == RuleSeverity::Warn })
    );

    // Guard denial during audit returns `Err`, never masquerading as `Ok(vec![])`!
    let revoke_points = Guard::allow_unclassified().with(RevokePoints);
    assert!(
        flagged_rows
            .under(&revoke_points.on(&()))
            .audit(&policy)
            .is_err(),
        "audit failure must stay distinct from a clean zero-violation audit"
    );
    println!(
        "[6/6] Rule comparison (`except` + `verify`), Unknown distinction, and policy audit verified"
    );

    println!("All review_queue checks passed!");
    Ok(())
}
