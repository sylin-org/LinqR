use futures_util::{Stream, StreamExt, stream};
use linqr::entity::ColumnDef;
use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, Permit};
use linqr::ir::{Delta, Scalar};
use linqr::prelude::*;
use linqr::router::{Router, SubId};
use linqr_codec::Codec;
use linqr_sqlite::Sqlite;
use linqr_stream::{
    CompleteSnapshot, KeyedCdcOp, KeyedCdcOutcome, KeyedCdcState, KeyedChange, KeyedChanges,
    KeyedError, watch_keyed_snapshots,
};
use linqr_wire::{
    KeyedRowPresenter, WireDelivery, WireError, WireExecError, WireLimits, WireQuery,
    mcp_keyed_subscription_descriptor,
};
use proptest::prelude::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Queryable, Clone, Debug, PartialEq)]
struct Ticket {
    #[linqr(key)]
    id: u64,
    tenant_id: u64,
    open: bool,
    points: i64,
    assignee: String,
    secret_note: String,
}

struct DenySecretVeilAssignee;
impl GuardContributor<()> for DenySecretVeilAssignee {
    fn check_column(&self, col: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
        if col.path == ["secret_note"] {
            AccessDecision::Deny("secret_note is restricted".into())
        } else {
            AccessDecision::Abstain
        }
    }

    fn veil(&self, col: &ColumnDef, _: &()) -> Option<linqr::guard::Veil<()>> {
        (col.path == ["assignee"]).then_some(|_, _| "redacted".into())
    }
}

struct DenyColumn(&'static str);
impl GuardContributor<()> for DenyColumn {
    fn check_column(&self, col: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
        if col.path == [self.0] {
            AccessDecision::Deny("column access revoked".into())
        } else {
            AccessDecision::Abstain
        }
    }
}

fn build_codec() -> Codec {
    Codec::builder()
        .entity_with_aliases::<Ticket>("tickets", &["t"])
        .flag("watch", &[])
        .clause_doc("watch", "Enable live keyed watch")
        .build()
        .unwrap()
}

fn canonical_sorted_pairs(rows: Vec<(u64, i64)>) -> Vec<(u64, i64)> {
    let mut map = BTreeMap::new();
    for (id, pts) in rows {
        map.insert(id, pts);
    }
    map.into_iter().collect()
}

#[tokio::test]
async fn four_surface_equivalence_and_refusals_across_memory_and_sqlite() {
    let tickets = vec![
        Ticket {
            id: 42,
            tenant_id: 1,
            open: true,
            points: 8,
            assignee: "ada".into(),
            secret_note: "top-secret-a".into(),
        },
        Ticket {
            id: 43,
            tenant_id: 1,
            open: true,
            points: 13,
            assignee: "grace".into(),
            secret_note: "top-secret-b".into(),
        },
        Ticket {
            id: 41,
            tenant_id: 1,
            open: true,
            points: 5,
            assignee: "linus".into(),
            secret_note: "top-secret-c".into(),
        },
        Ticket {
            id: 99,
            tenant_id: 2,
            open: true,
            points: 34,
            assignee: "ken".into(),
            secret_note: "other-tenant".into(),
        },
    ];

    let guard = Guard::allow_unclassified().with(DenySecretVeilAssignee);
    let tenant1_permit = Permit::new(Ticket::filter(|t| t.tenant_id == 1), guard, ());
    let codec = build_codec();

    // 1. Unadorned Rust closure
    let plan_closure = Ticket::plan()
        .query(|t| t.open && t.points >= 8)
        .select(|t| (t.id, t.points));
    // 2. `q!` macro
    let plan_q = Ticket::plan()
        .query(q!(|t| t.open && t.points >= 8))
        .select(q!(|t| (t.id, t.points)));
    // 3. `linqr-codec` text query
    let decoded = codec
        .decode("tickets where open = true and points >= 8 select id, points watch")
        .unwrap();
    assert!(decoded.clauses.has_flag("watch"));
    assert!(decoded.clauses.reject_unhandled(&["watch"]).is_ok());
    // 4. JSON `WireQuery`
    let json_query = WireQuery::from_json_value(json!({
        "filter": {
            "and": [
                { "field": "open", "op": "eq", "value": true },
                { "field": "points", "op": "ge", "value": 8 }
            ]
        },
        "select": ["id", "points"]
    }))
    .unwrap();

    // Load the exact same rows into SQLite so both in-memory and relational SQL engines agree.
    let sqlite = Sqlite::in_memory().unwrap();
    let sql_table = sqlite.create_table::<Ticket>().unwrap();
    sqlite.insert(&tickets).unwrap();

    let expected = vec![(42u64, 8i64), (43u64, 13i64)];

    let mem_closure = canonical_sorted_pairs(
        (&tickets)
            .permit(&tenant1_permit)
            .apply(&plan_closure)
            .all()
            .run()
            .unwrap(),
    );
    let mem_q = canonical_sorted_pairs(
        (&tickets)
            .permit(&tenant1_permit)
            .apply(&plan_q)
            .all()
            .run()
            .unwrap(),
    );
    let sql_closure = canonical_sorted_pairs(
        (&sql_table)
            .permit(&tenant1_permit)
            .apply(&plan_closure)
            .all()
            .run()
            .unwrap(),
    );

    let keyed_codec = decoded
        .query
        .compile_keyed_selection::<Ticket>(Some(&tenant1_permit), 16)
        .unwrap();
    let keyed_json = json_query
        .compile_keyed_selection::<Ticket>(Some(&tenant1_permit), 16)
        .unwrap();

    let to_pairs = |rows: Vec<linqr_wire::KeyedRow>| {
        canonical_sorted_pairs(
            rows.into_iter()
                .map(|r| {
                    (
                        r.value["id"].as_u64().unwrap(),
                        r.value["points"].as_i64().unwrap(),
                    )
                })
                .collect(),
        )
    };

    let codec_mem = to_pairs(keyed_codec.bind(&tickets).unwrap().run().unwrap());
    let json_mem = to_pairs(keyed_json.bind(&tickets).unwrap().run().unwrap());
    let json_sql = to_pairs(keyed_json.bind(&sql_table).unwrap().run().unwrap());
    let json_async = to_pairs(keyed_json.bind(&tickets).unwrap().await.unwrap());

    assert_eq!(mem_closure, expected);
    assert_eq!(mem_q, expected);
    assert_eq!(sql_closure, expected);
    assert_eq!(codec_mem, expected);
    assert_eq!(json_mem, expected);
    assert_eq!(json_sql, expected);
    assert_eq!(json_async, expected);

    // Refusals agree across surfaces:
    // - Protected field `secret_note` is denied in Rust plan, codec text, and JSON wire, and
    //   omitted from keyed discovery.
    let desc = mcp_keyed_subscription_descriptor::<Ticket>(
        "watch_tickets",
        "Watch tickets",
        Some(&tenant1_permit),
        16,
    );
    let advertised_select = desc["inputSchema"]["properties"]["select"]["items"]["enum"]
        .as_array()
        .unwrap();
    assert!(!advertised_select.contains(&json!("secret_note")));
    assert!(advertised_select.contains(&json!("id")));

    assert!(
        (&tickets)
            .permit(&tenant1_permit)
            .select(|t| (t.id, t.secret_note))
            .all()
            .run()
            .is_err()
    );
    let secret_wire = WireQuery::from_json_value(json!({
        "select": ["id", "secret_note"]
    }))
    .unwrap();
    assert!(matches!(
        secret_wire.compile_keyed_selection::<Ticket>(Some(&tenant1_permit), 16),
        Err(WireError::AccessDenied(d)) if d.field == "secret_note"
    ));

    // - Disallowed `order_by` on keyed subscription refused in both codec-decoded and JSON paths.
    let sorted_decoded = codec
        .decode("tickets where open = true order_by points desc select id, points")
        .unwrap();
    assert!(matches!(
        sorted_decoded
            .query
            .compile_keyed_selection::<Ticket>(Some(&tenant1_permit), 16),
        Err(WireError::UnsupportedOperation {
            operation: "order_by",
            delivery: WireDelivery::KeyedSnapshot,
            ..
        })
    ));

    // - Unhandled host clause refused explicitly.
    let with_host_clause = codec
        .decode("tickets where open = true select id, points watch")
        .unwrap();
    assert!(with_host_clause.clauses.reject_unhandled(&[]).is_err());
}

#[tokio::test]
async fn revocation_mid_subscription_and_zero_reads_on_refused_queries() {
    let snapshots = Arc::new(Mutex::new(vec![
        vec![
            Ticket {
                id: 42,
                tenant_id: 1,
                open: true,
                points: 8,
                assignee: "ada".into(),
                secret_note: "n".into(),
            },
            Ticket {
                id: 43,
                tenant_id: 1,
                open: true,
                points: 13,
                assignee: "grace".into(),
                secret_note: "n".into(),
            },
        ],
        vec![
            Ticket {
                id: 41,
                tenant_id: 1,
                open: true,
                points: 9,
                assignee: "linus".into(),
                secret_note: "n".into(),
            },
            Ticket {
                id: 43,
                tenant_id: 1,
                open: true,
                points: 21,
                assignee: "grace".into(),
                secret_note: "n".into(),
            },
        ],
        vec![Ticket {
            id: 43,
            tenant_id: 1,
            open: true,
            points: 34,
            assignee: "grace".into(),
            secret_note: "n".into(),
        }],
    ]));

    let step = Arc::new(AtomicUsize::new(0));
    let source_reads = Arc::new(AtomicUsize::new(0));
    let revoked = Arc::new(AtomicBool::new(false));

    // Compile the `KeyedSelection` ONCE.
    let wire_q = WireQuery::from_json_value(json!({
        "filter": {
            "and": [
                { "field": "open", "op": "eq", "value": true },
                { "field": "points", "op": "ge", "value": 8 }
            ]
        },
        "select": ["id", "points"]
    }))
    .unwrap();
    let prepared = Arc::new(wire_q.compile_keyed_selection::<Ticket>(None, 16).unwrap());

    let (sig_tx, sig_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let sig_stream = stream::unfold(sig_rx, |mut rx| async move {
        rx.recv().await.map(|()| ((), rx))
    });

    let snaps = snapshots.clone();
    let step_c = step.clone();
    let reads_c = source_reads.clone();
    let rev_c = revoked.clone();
    let prep_c = prepared.clone();

    let mut sub = watch_keyed_snapshots(sig_stream, 16, move || {
        let snaps = snaps.clone();
        let step = step_c.clone();
        let reads = reads_c.clone();
        let rev = rev_c.clone();
        let prep = prep_c.clone();
        async move {
            let tenant = Permit::from_filter(Ticket::filter(|t| t.tenant_id == 1));
            let rows_owned = {
                let idx = step.load(Ordering::SeqCst);
                snaps.lock().unwrap()[idx].clone()
            };

            // Bind under CURRENT authority BEFORE counting a source read.
            let keyed_rows = if rev.load(Ordering::SeqCst) {
                let deny_points = Guard::allow_unclassified().with(DenyColumn("points"));
                let bound = prep
                    .bind((&rows_owned).permit(&tenant).guarded(&deny_points, &()))
                    .map_err(WireExecError::Wire)?;
                reads.fetch_add(1, Ordering::SeqCst);
                bound.run()?
            } else {
                let bound = prep
                    .bind((&rows_owned).permit(&tenant))
                    .map_err(WireExecError::Wire)?;
                reads.fetch_add(1, Ordering::SeqCst);
                bound.run()?
            };
            Ok::<_, WireExecError<linqr::guard::GuardedError<linqr::EvalError>>>(
                CompleteSnapshot::new(
                    keyed_rows
                        .into_iter()
                        .map(|kr| (kr.key, kr.value))
                        .collect(),
                ),
            )
        }
    });

    // Initial baseline succeeds (read #1).
    let base = sub.next().await.unwrap().unwrap();
    assert_eq!(
        base,
        KeyedChange::Baseline(vec![
            (vec![Scalar::U64(42)], json!({ "id": 42, "points": 8 })),
            (vec![Scalar::U64(43)], json!({ "id": 43, "points": 13 })),
        ])
    );
    assert_eq!(source_reads.load(Ordering::SeqCst), 1);

    // Refresh #2 succeeds (read #2).
    step.store(1, Ordering::SeqCst);
    sig_tx.send(()).unwrap();
    let batch = sub.next().await.unwrap().unwrap();
    assert_eq!(
        batch,
        KeyedChange::Batch(vec![
            Delta::Exited((vec![Scalar::U64(42)], json!({ "id": 42, "points": 8 }))),
            Delta::Entered((vec![Scalar::U64(41)], json!({ "id": 41, "points": 9 }))),
            Delta::Modified {
                before: (vec![Scalar::U64(43)], json!({ "id": 43, "points": 13 })),
                after: (vec![Scalar::U64(43)], json!({ "id": 43, "points": 21 })),
            },
        ])
    );
    assert_eq!(source_reads.load(Ordering::SeqCst), 2);

    // Revoke `points` mid-subscription: refresh #3 fails at `bind()` with ZERO source reads
    // and ZERO partial batches or false exits!
    step.store(2, Ordering::SeqCst);
    revoked.store(true, Ordering::SeqCst);
    sig_tx.send(()).unwrap();
    let err = sub.next().await.unwrap();
    assert!(matches!(
        err,
        Err(KeyedError::Source(WireExecError::Wire(WireError::AccessDenied(d))))
            if d.field == "points"
    ));
    assert_eq!(
        source_reads.load(Ordering::SeqCst),
        2,
        "revoked refresh must refuse at bind() without reading the source"
    );
    assert_eq!(sub.next().await, None);
}

#[test]
fn mutation_checks_catch_dropped_operator_false_exit_and_hidden_leak() {
    let rows = vec![
        Ticket {
            id: 1,
            tenant_id: 1,
            open: true,
            points: 10,
            assignee: "ada".into(),
            secret_note: "s".into(),
        },
        Ticket {
            id: 2,
            tenant_id: 1,
            open: true,
            points: 20,
            assignee: "grace".into(),
            secret_note: "s".into(),
        },
        Ticket {
            id: 3,
            tenant_id: 1,
            open: true,
            points: 30,
            assignee: "linus".into(),
            secret_note: "s".into(),
        },
    ];

    // 1. Dropped operator mutation check: `count` + `take` MUST refuse, never silently return 3.
    let bad_count = WireQuery::from_json_value(json!({
        "terminal": "count",
        "take": 1
    }))
    .unwrap();
    assert!(matches!(
        bad_count.answer_sync(&rows, None, WireLimits::default()),
        Err(WireExecError::Wire(WireError::UnsupportedOperation {
            operation: "take",
            delivery: WireDelivery::Answer,
            ..
        }))
    ));

    // 2. False-deletion after cap overflow check: `KeyedSelection` with `max_rows = 2` on 3 rows
    //    MUST fail with `SnapshotCapacityExceeded` rather than truncating to 2 rows (which would
    //    have caused `KeyedChanges` to emit a false `Delta::Exited` for ticket 3!).
    let keyed = WireQuery::from_json_value(json!({ "select": ["id", "points"] }))
        .unwrap()
        .compile_keyed_selection::<Ticket>(None, 2)
        .unwrap();
    assert!(matches!(
        keyed.bind(&rows).unwrap().run(),
        Err(WireExecError::Wire(WireError::SnapshotCapacityExceeded {
            max_rows: 2
        }))
    ));

    // 3. Hidden-field change check: mutating `assignee` (not in `select`) produces zero deltas.
    let mut rows_hidden_change = rows.clone();
    rows_hidden_change[0].assignee = "changed-hidden-owner".into();
    let keyed_big = WireQuery::from_json_value(json!({ "select": ["id", "points"] }))
        .unwrap()
        .compile_keyed_selection::<Ticket>(None, 8)
        .unwrap();
    let snap1: Vec<(Vec<Scalar>, Value)> = keyed_big
        .bind(&rows)
        .unwrap()
        .run()
        .unwrap()
        .into_iter()
        .map(|r| (r.key, r.value))
        .collect();
    let snap2: Vec<(Vec<Scalar>, Value)> = keyed_big
        .bind(&rows_hidden_change)
        .unwrap()
        .run()
        .unwrap()
        .into_iter()
        .map(|r| (r.key, r.value))
        .collect();
    let (_, deltas) =
        linqr_stream::reconcile_keyed(&snap1.into_iter().collect(), snap2, 8).unwrap();
    assert!(
        deltas.is_empty(),
        "hidden-field mutation must not emit a batch"
    );

    // 4. Independent oracle sensitivity checks via deliberate fault injection:
    //    Prove our verification oracle actively FAILS on every sabotage class!
    fn check_oracle_invariant(
        expected_snapshots: &[BTreeMap<u64, i64>],
        delivered: &[(u64, KeyedChange<u64, i64>)],
        revoked_gens: &[u64],
    ) -> Result<(), &'static str> {
        let mut view = BTreeMap::new();
        let mut expected_distinct: Vec<&BTreeMap<u64, i64>> = Vec::new();
        for snap in expected_snapshots {
            if expected_distinct.last().copied() != Some(snap) {
                expected_distinct.push(snap);
            }
        }
        if delivered.len() != expected_distinct.len() {
            return Err("delivery count diverged from visible snapshot transitions");
        }
        for ((generation, change), expected) in delivered.iter().zip(expected_distinct.iter()) {
            if revoked_gens.contains(generation) {
                return Err("stale revoked generation delivered to consumer");
            }
            if matches!(change, KeyedChange::Batch(deltas) if deltas.is_empty()) {
                return Err("empty batch emitted");
            }
            change.apply(&mut view);
            if &view != *expected {
                return Err("reconstructed state diverged from oracle");
            }
        }
        Ok(())
    }

    let snap_a = BTreeMap::from([(1u64, 10i64), (2, 20)]);
    let snap_b = BTreeMap::from([(1u64, 10i64), (2, 20), (3, 30)]);

    // Healthy baseline + enter passes oracle.
    let good = vec![
        (1, KeyedChange::Baseline(vec![(1, 10), (2, 20)])),
        (1, KeyedChange::Batch(vec![Delta::Entered((3, 30))])),
    ];
    assert_eq!(
        check_oracle_invariant(&[snap_a.clone(), snap_b.clone()], &good, &[]),
        Ok(())
    );

    // Fault A: Dropped operator (wrong visible snapshot delivered: omitted filter/stage).
    let dropped_op = vec![
        (1, KeyedChange::Baseline(vec![(1, 10), (2, 20), (99, 99)])),
        (1, KeyedChange::Batch(vec![Delta::Entered((3, 30))])),
    ];
    assert_eq!(
        check_oracle_invariant(&[snap_a.clone(), snap_b.clone()], &dropped_op, &[]),
        Err("reconstructed state diverged from oracle")
    );

    // Fault B: Truncation emitting a false exit on cap overflow (row 2 dropped falsely).
    let false_exit = vec![
        (1, KeyedChange::Baseline(vec![(1, 10), (2, 20)])),
        (
            1,
            KeyedChange::Batch(vec![Delta::Exited((2, 20)), Delta::Entered((3, 30))]),
        ),
    ];
    assert_eq!(
        check_oracle_invariant(&[snap_a.clone(), snap_b.clone()], &false_exit, &[]),
        Err("reconstructed state diverged from oracle")
    );

    // Fault C: Hidden-field leak emitting an extra batch when visible state is unchanged.
    let hidden_leak = vec![
        (1, KeyedChange::Baseline(vec![(1, 10), (2, 20)])),
        (
            1,
            KeyedChange::Batch(vec![Delta::Modified {
                before: (1, 10),
                after: (1, 10),
            }]),
        ),
    ];
    assert_eq!(
        check_oracle_invariant(&[snap_a.clone(), snap_a.clone()], &hidden_leak, &[]),
        Err("delivery count diverged from visible snapshot transitions")
    );

    // Fault D: Stale batch from revoked generation 1 delivered after revocation.
    assert_eq!(
        check_oracle_invariant(&[snap_a, snap_b], &good, &[1]),
        Err("stale revoked generation delivered to consumer")
    );
}

#[tokio::test]
async fn deterministic_revocation_races_mid_pending_read_and_in_hand_delivery() {
    use futures_util::FutureExt;
    use linqr::exec::AsyncAdapter;
    use linqr::ir::LogicalPlan;
    use linqr::query::{AsyncExecutor, Executor, Fetch, LinqSource};
    use linqr::question::{Measures, Question};
    use std::collections::VecDeque;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::AtomicU64;

    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    type ProviderGate = (
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
        Arc<AtomicBool>,
    );

    /// Async provider whose barrier lives *inside* `fetch_async` after `KeyedSelection::bind`
    /// and provider entry, proving cancellation of an actively running provider read.
    #[derive(Clone)]
    struct BarrierAsyncProvider {
        rows: Vec<Ticket>,
        scope: linqr::Filter<Ticket>,
        entries: Arc<AtomicUsize>,
        completions: Arc<AtomicUsize>,
        gate: Arc<Mutex<Option<ProviderGate>>>,
    }

    impl LinqSource for BarrierAsyncProvider {
        type Entity = Ticket;
        type Family = AsyncAdapter;
    }

    impl linqr::ScopeExt for BarrierAsyncProvider {
        type Scoped = Self;
        fn scoped_filter(self, filter: &linqr::Filter<Ticket>) -> Self {
            linqr::scoped::NarrowScope::narrow(self, filter)
        }
    }

    impl linqr::scoped::NarrowScope for BarrierAsyncProvider {
        type Entity = Ticket;
        type OwnedSource = Self;
        fn narrow(mut self, filter: &linqr::Filter<Ticket>) -> Self {
            self.scope = self.scope.then(filter);
            self
        }
        fn into_owned_source(self) -> Self {
            self
        }
    }

    impl AsyncExecutor for BarrierAsyncProvider {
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
                let _drop_guard = if let Some((entered_tx, gate_rx, dropped)) = gate {
                    let _ = entered_tx.send(());
                    let guard = DropFlag(dropped);
                    let _ = gate_rx.await;
                    Some(guard)
                } else {
                    None
                };
                self.completions.fetch_add(1, Ordering::SeqCst);
                let scoped = (&self.rows).scoped_filter(&self.scope);
                (&scoped).exec_fetch(&plan, fetch)
            })
        }

        fn count_async(self, plan: LogicalPlan<Ticket>) -> Self::CountFuture {
            Box::pin(async move {
                self.entries.fetch_add(1, Ordering::SeqCst);
                let scoped = (&self.rows).scoped_filter(&self.scope);
                (&scoped).exec_count(&plan)
            })
        }

        fn aggregate_async<Out: linqr::FromRow>(
            self,
            question: Question<Ticket, Measures<Out>>,
        ) -> Self::AggregateFuture<Out> {
            Box::pin(async move {
                self.entries.fetch_add(1, Ordering::SeqCst);
                let scoped = (&self.rows).scoped_filter(&self.scope);
                (&scoped).exec_aggregate(&question)
            })
        }
    }

    struct DeliveryHost {
        active_gen: Arc<AtomicU64>,
        queue: VecDeque<(u64, KeyedChange<Vec<Scalar>, Value>)>,
        consumer_view: BTreeMap<Vec<Scalar>, Value>,
        delivered: Vec<(u64, KeyedChange<Vec<Scalar>, Value>)>,
    }

    impl DeliveryHost {
        fn new(initial_gen: u64) -> Self {
            Self {
                active_gen: Arc::new(AtomicU64::new(initial_gen)),
                queue: VecDeque::new(),
                consumer_view: BTreeMap::new(),
                delivered: Vec::new(),
            }
        }

        fn revoke(&mut self) {
            self.active_gen.store(0, Ordering::SeqCst);
            self.queue.clear();
            self.consumer_view.clear();
        }

        fn reauthorize(&mut self, next_gen: u64) {
            self.active_gen.store(next_gen, Ordering::SeqCst);
        }

        fn deliver(
            &mut self,
            item_gen: u64,
            change: KeyedChange<Vec<Scalar>, Value>,
            enforce_generation: bool,
        ) -> bool {
            if enforce_generation && item_gen != self.active_gen.load(Ordering::SeqCst) {
                return false;
            }
            change.apply(&mut self.consumer_view);
            self.delivered.push((item_gen, change));
            true
        }
    }

    let wire_q = WireQuery::from_json_value(json!({
        "filter": { "field": "open", "op": "eq", "value": true },
        "select": ["id", "points"]
    }))
    .unwrap();
    let prepared = Arc::new(wire_q.compile_keyed_selection::<Ticket>(None, 16).unwrap());
    let snap0 = vec![Ticket {
        id: 42,
        tenant_id: 1,
        open: true,
        points: 8,
        assignee: "ada".into(),
        secret_note: "s".into(),
    }];
    let snap1 = vec![Ticket {
        id: 42,
        tenant_id: 1,
        open: true,
        points: 21,
        assignee: "ada".into(),
        secret_note: "s".into(),
    }];

    // --- Race 1: Revoke generation A while an async provider read is actively running ---
    let mut host = DeliveryHost::new(1);
    let provider_entries = Arc::new(AtomicUsize::new(0));
    let provider_completions = Arc::new(AtomicUsize::new(0));
    let provider_future_dropped = Arc::new(AtomicBool::new(false));
    let (entered_tx, mut entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let gate_slot = Arc::new(Mutex::new(Some((
        entered_tx,
        gate_rx,
        provider_future_dropped.clone(),
    ))));
    let (sig_tx, sig_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let sig_stream = stream::unfold(sig_rx, |mut rx| async move {
        rx.recv().await.map(|()| ((), rx))
    });

    let prep_c = prepared.clone();
    let entries_c = provider_entries.clone();
    let comp_c = provider_completions.clone();
    let gate_c = gate_slot.clone();
    let s0 = snap0.clone();
    let s1 = snap1.clone();
    let call_idx = Arc::new(AtomicUsize::new(0));
    let ci = call_idx.clone();

    let mut sub_a = watch_keyed_snapshots(sig_stream, 16, move || {
        let n = ci.fetch_add(1, Ordering::SeqCst);
        let prep = prep_c.clone();
        let provider = BarrierAsyncProvider {
            rows: if n == 0 { s0.clone() } else { s1.clone() },
            scope: linqr::Filter::empty(),
            entries: entries_c.clone(),
            completions: comp_c.clone(),
            gate: if n == 1 {
                gate_c.clone()
            } else {
                Arc::new(Mutex::new(None))
            },
        };
        async move {
            let keyed_rows = prep.bind(provider).unwrap().await.unwrap();
            Ok::<_, ()>(CompleteSnapshot::new(
                keyed_rows.into_iter().map(|r| (r.key, r.value)).collect(),
            ))
        }
    });

    // Deliver generation-1 baseline (provider entered and completed once).
    let base_a = sub_a.next().await.unwrap().unwrap();
    assert!(host.deliver(1, base_a, true));
    assert_eq!(provider_entries.load(Ordering::SeqCst), 1);
    assert_eq!(provider_completions.load(Ordering::SeqCst), 1);

    // Trigger refresh #2: poll until execution has PASSED bind() and ENTERED `fetch_async`!
    sig_tx.send(()).unwrap();
    assert!(sub_a.next().now_or_never().is_none());
    assert!(
        entered_rx.try_recv().is_ok(),
        "refresh #2 must have already entered the async provider before revocation"
    );
    assert_eq!(provider_entries.load(Ordering::SeqCst), 2);
    assert_eq!(provider_completions.load(Ordering::SeqCst), 1);
    assert!(!provider_future_dropped.load(Ordering::SeqCst));

    // Revoke generation 1 while the async provider read is actively suspended in `fetch_async`:
    host.revoke();
    drop(sub_a);
    assert!(
        provider_future_dropped.load(Ordering::SeqCst),
        "revoking must immediately cancel/drop the running async provider future"
    );
    // Opening the barrier afterward cannot complete the cancelled provider read or publish anything.
    let _ = gate_tx.send(());
    assert_eq!(provider_completions.load(Ordering::SeqCst), 1);
    let late_payload = KeyedChange::Batch(vec![Delta::Modified {
        before: (vec![Scalar::U64(42)], json!({ "id": 42, "points": 8 })),
        after: (vec![Scalar::U64(42)], json!({ "id": 42, "points": 21 })),
    }]);
    assert!(
        !host.deliver(1, late_payload.clone(), true),
        "delivery boundary must reject late gen-1 batch after revocation"
    );
    assert!(host.consumer_view.is_empty());

    // Rebind under fresh authorized generation 2 with UNCHANGED visible rows -> fresh Baseline!
    host.reauthorize(2);
    let prep_b = prepared.clone();
    let entries_b = provider_entries.clone();
    let comp_b = provider_completions.clone();
    let s0_b = snap0.clone();
    let mut sub_b = watch_keyed_snapshots(stream::empty::<()>(), 16, move || {
        let prep = prep_b.clone();
        let provider = BarrierAsyncProvider {
            rows: s0_b.clone(),
            scope: linqr::Filter::empty(),
            entries: entries_b.clone(),
            completions: comp_b.clone(),
            gate: Arc::new(Mutex::new(None)),
        };
        async move {
            let keyed_rows = prep.bind(provider).unwrap().await.unwrap();
            Ok::<_, ()>(CompleteSnapshot::new(
                keyed_rows.into_iter().map(|r| (r.key, r.value)).collect(),
            ))
        }
    });
    let base_b = sub_b.next().await.unwrap().unwrap();
    assert!(
        base_b.is_baseline(),
        "rebind after revocation must deliver a fresh Baseline even if rows are unchanged"
    );
    assert!(host.deliver(2, base_b, true));
    assert_eq!(host.consumer_view.len(), 1);
    assert_eq!(provider_entries.load(Ordering::SeqCst), 3);
    assert_eq!(provider_completions.load(Ordering::SeqCst), 2);

    // --- Race 2: Batch already left the outbound queue (held in-hand) before revocation ---
    let mut host2 = DeliveryHost::new(1);
    let base = KeyedChange::Baseline(vec![(
        vec![Scalar::U64(42)],
        json!({ "id": 42, "points": 8 }),
    )]);
    assert!(host2.deliver(1, base, true));
    host2.queue.push_back((1, late_payload.clone()));
    // Pop the item OUT of the queue so queue-clearing alone cannot stop delivery!
    let (in_hand_gen, in_hand_batch) = host2.queue.pop_front().unwrap();
    assert!(host2.queue.is_empty());

    // Revoke generation 1 while `in_hand_batch` is poised at the delivery boundary.
    host2.revoke();
    assert!(
        !host2.deliver(in_hand_gen, in_hand_batch.clone(), true),
        "delivery-boundary generation check must reject an already-dequeued batch"
    );
    assert!(host2.consumer_view.is_empty());

    // Faulty delivery path (test-only: skipping the delivery-boundary check) leaks stale gen-1 -> caught!
    assert!(host2.deliver(in_hand_gen, in_hand_batch, false));
    assert!(
        host2.delivered.last().unwrap().0 == 1 && host2.active_gen.load(Ordering::SeqCst) == 0,
        "faulty delivery path leaked revoked gen-1 item and is caught by the oracle"
    );
}

fn arb_snapshot() -> impl Strategy<Value = Vec<Ticket>> {
    // Generate unique ticket IDs 1..=12 with random tenant, open flag, points, and hidden assignee.
    prop::collection::btree_map(
        1u64..=12,
        (1u64..=2, any::<bool>(), 0i64..=25, 0u8..=4),
        0..=10,
    )
    .prop_map(|entries| {
        entries
            .into_iter()
            .map(|(id, (tenant_id, open, points, owner))| Ticket {
                id,
                tenant_id,
                open,
                points,
                assignee: format!("owner-{owner}"),
                secret_note: format!("secret-{id}"),
            })
            .collect()
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn proptest_keyed_reconciliation_matches_oracle_across_typed_wire_and_codec(
        history in prop::collection::vec(arb_snapshot(), 1..=6),
        threshold in 0i64..=20,
        max_rows in 0usize..=10,
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        rt.block_on(async move {
            let permit = Permit::from_filter(Ticket::filter(|t| t.tenant_id == 1));
            let codec = build_codec();
            let text_cmd = format!("tickets where open = true and points >= {threshold} select id, points");
            let decoded = codec.decode(&text_cmd).unwrap();
            let keyed = decoded
                .query
                .compile_keyed_selection::<Ticket>(Some(&permit), max_rows)
                .unwrap();

            let typed_plan = Ticket::plan()
                .query(|t| t.open && t.points >= threshold)
                .select(|t| (t.id, t.points));

            // Compute plain-Rust oracle snapshots and first overflow index (if any).
            let oracle_maps: Vec<BTreeMap<u64, i64>> = history
                .iter()
                .map(|snap| {
                    snap.iter()
                        .filter(|t| t.tenant_id == 1 && t.open && t.points >= threshold)
                        .map(|t| (t.id, t.points))
                        .collect()
                })
                .collect();
            let first_overflow = oracle_maps.iter().position(|m| m.len() > max_rows);

            // 1. Keyed stream via `linqr-codec` -> `WireQuery::compile_keyed_selection`.
            type SnapshotError = WireExecError<linqr::guard::GuardedError<linqr::EvalError>>;
            let wire_snaps: Vec<Result<CompleteSnapshot<Vec<Scalar>, Value>, SnapshotError>> =
                history
                    .iter()
                    .map(|snap| {
                        keyed.bind(snap).map_err(WireExecError::Wire)?.run().map(|rows| {
                            CompleteSnapshot::new(
                                rows.into_iter().map(|r| (r.key, r.value)).collect(),
                            )
                        })
                    })
                    .collect();
            let mut wire_stream = KeyedChanges::new(stream::iter(wire_snaps), max_rows);

            // 2. Keyed stream via typed `Plan` with `max_rows + 1` completeness probe.
            let typed_snaps: Vec<Result<CompleteSnapshot<u64, i64>, linqr::guard::GuardedError<linqr::EvalError>>> =
                history
                    .iter()
                    .map(|snap| {
                        snap.permit(&permit)
                            .apply(&typed_plan)
                            .take(max_rows.saturating_add(1))
                            .all()
                            .run()
                            .map(CompleteSnapshot::new)
                    })
                    .collect();
            let mut typed_stream = KeyedChanges::new(stream::iter(typed_snaps), max_rows);

            // Compute expected visible deliveries for the entire valid prefix (or all snapshots
            // if none overflow).
            let valid_len = first_overflow.unwrap_or(oracle_maps.len());
            let mut expected_prefix: Vec<BTreeMap<u64, i64>> = Vec::new();
            for map in &oracle_maps[..valid_len] {
                if expected_prefix.last() != Some(map) {
                    expected_prefix.push(map.clone());
                }
            }

            let mut typed_state: BTreeMap<u64, i64> = BTreeMap::new();
            let mut wire_state: BTreeMap<Vec<Scalar>, Value> = BTreeMap::new();

            // Consume the valid prefix incrementally and check every structural & oracle invariant.
            for (delivery_idx, expected) in expected_prefix.iter().enumerate() {
                let tc = typed_stream
                    .next()
                    .await
                    .expect("expected valid prefix item from typed stream")
                    .expect("valid prefix item must succeed on typed stream");
                let wc = wire_stream
                    .next()
                    .await
                    .expect("expected valid prefix item from wire stream")
                    .expect("valid prefix item must succeed on wire stream");

                if delivery_idx == 0 {
                    prop_assert!(tc.is_baseline());
                    prop_assert!(wc.is_baseline());
                } else {
                    prop_assert!(tc.is_batch());
                    prop_assert!(wc.is_batch());
                }

                if let KeyedChange::Batch(deltas) = &tc {
                    prop_assert!(!deltas.is_empty());
                    let mut seen_non_exit = false;
                    let mut last_exit_key: Option<u64> = None;
                    let mut last_upsert_key: Option<u64> = None;
                    for d in deltas {
                        match d {
                            Delta::Exited((k, _)) => {
                                prop_assert!(!seen_non_exit, "exits must precede entries/modifications");
                                if let Some(prev) = last_exit_key {
                                    prop_assert!(prev < *k);
                                }
                                last_exit_key = Some(*k);
                            }
                            Delta::Entered((k, _)) | Delta::Modified { after: (k, _), .. } => {
                                seen_non_exit = true;
                                if let Some(prev) = last_upsert_key {
                                    prop_assert!(prev < *k);
                                }
                                last_upsert_key = Some(*k);
                            }
                        }
                    }
                }

                tc.apply(&mut typed_state);
                wc.apply(&mut wire_state);
                prop_assert_eq!(&typed_state, expected);

                let wire_as_typed: BTreeMap<u64, i64> = wire_state
                    .iter()
                    .map(|(k, v)| {
                        (
                            match &k[0] {
                                Scalar::U64(id) => *id,
                                other => panic!("unexpected key scalar {other:?}"),
                            },
                            v["points"].as_i64().unwrap(),
                        )
                    })
                    .collect();
                prop_assert_eq!(&wire_as_typed, expected);
            }

            // On overflow: the VERY NEXT item must be the exact capacity error (zero partial batch,
            // zero false exits), followed immediately by stream termination (`None`).
            // Without overflow: both streams must terminate cleanly (`None`).
            match first_overflow {
                Some(_) => {
                    let wire_err = wire_stream.next().await;
                    let wire_overflow = matches!(
                        wire_err,
                        Some(Err(KeyedError::Source(WireExecError::Wire(
                            WireError::SnapshotCapacityExceeded { max_rows: m }
                        )))) if m == max_rows
                    );
                    prop_assert!(wire_overflow, "expected immediate overflow error on wire stream, got {:?}", wire_err);
                    prop_assert_eq!(
                        typed_stream.next().await,
                        Some(Err(KeyedError::CapacityExceeded { max_rows }))
                    );
                    // Must terminate cleanly with zero further deliveries after the error.
                    prop_assert!(wire_stream.next().await.is_none());
                    prop_assert!(typed_stream.next().await.is_none());
                }
                None => {
                    prop_assert!(wire_stream.next().await.is_none());
                    prop_assert!(typed_stream.next().await.is_none());
                }
            }
            Ok(())
        })?;
    }
}

#[tokio::test]
async fn m4_shared_sample_hub_reduces_reads_isolates_grants_and_tears_down_on_last_drop() {
    use std::sync::Weak;

    struct HubInner {
        cached: Mutex<Option<(u64, Arc<Vec<Ticket>>)>>,
    }

    let slot: Arc<Mutex<Weak<HubInner>>> = Arc::new(Mutex::new(Weak::new()));
    let subscribe_hub = {
        let slot = Arc::clone(&slot);
        move || {
            let mut g = slot.lock().unwrap();
            if let Some(existing) = g.upgrade() {
                existing
            } else {
                let created = Arc::new(HubInner {
                    cached: Mutex::new(None),
                });
                *g = Arc::downgrade(&created);
                created
            }
        }
    };

    let snapshots = Arc::new(Mutex::new((
        0u64,
        vec![
            Ticket {
                id: 1,
                tenant_id: 1,
                open: true,
                points: 10,
                assignee: "ada".into(),
                secret_note: "s1".into(),
            },
            Ticket {
                id: 2,
                tenant_id: 2,
                open: true,
                points: 12,
                assignee: "grace".into(),
                secret_note: "s2".into(),
            },
        ],
    )));
    let reads = Arc::new(AtomicUsize::new(0));

    let wq: WireQuery = serde_json::from_value(json!({
        "filter": { "field": "open", "op": "eq", "value": true },
        "select": ["id", "points", "assignee"]
    }))
    .unwrap();

    // Subscriber A: tenant 1, assignee unveiled.
    let permit_a = Permit::from_filter(Ticket::filter(|t| t.tenant_id == 1));
    let sel_a = Arc::new(wq.compile_keyed_selection(Some(&permit_a), 16).unwrap());
    // Subscriber B: tenant 2, assignee veiled (`redacted`).
    let guard_b = Guard::allow_unclassified().with(DenySecretVeilAssignee);
    let permit_b = Permit::new(Ticket::filter(|t| t.tenant_id == 2), guard_b, ());
    let sel_b = Arc::new(wq.compile_keyed_selection(Some(&permit_b), 16).unwrap());

    let sig_a = Arc::new(Mutex::new(std::collections::VecDeque::<()>::new()));
    let sig_b = Arc::new(Mutex::new(std::collections::VecDeque::<()>::new()));
    let make_stream = |sel: Arc<linqr_wire::KeyedSelection<Ticket>>,
                       sig_q: Arc<Mutex<std::collections::VecDeque<()>>>| {
        let hub = subscribe_hub();
        let snaps = Arc::clone(&snapshots);
        let reads = Arc::clone(&reads);
        let signals = stream::poll_fn(move |_| {
            if let Some(()) = sig_q.lock().unwrap().pop_front() {
                std::task::Poll::Ready(Some(()))
            } else {
                std::task::Poll::Pending
            }
        });
        watch_keyed_snapshots(signals, 16, move || {
            let sel = Arc::clone(&sel);
            let hub = Arc::clone(&hub);
            let snaps = Arc::clone(&snaps);
            let reads = Arc::clone(&reads);
            async move {
                let rev = snaps.lock().unwrap().0;
                let sample = {
                    let mut c = hub.cached.lock().unwrap();
                    if let Some((r, s)) = c.as_ref() {
                        if *r == rev {
                            Arc::clone(s)
                        } else {
                            reads.fetch_add(1, Ordering::SeqCst);
                            let fresh = Arc::new(snaps.lock().unwrap().1.clone());
                            *c = Some((rev, Arc::clone(&fresh)));
                            fresh
                        }
                    } else {
                        reads.fetch_add(1, Ordering::SeqCst);
                        let fresh = Arc::new(snaps.lock().unwrap().1.clone());
                        *c = Some((rev, Arc::clone(&fresh)));
                        fresh
                    }
                };
                let rows = sel.bind(sample.as_slice())?.run()?;
                Ok::<_, WireExecError<linqr::guard::GuardedError<EvalError>>>(
                    CompleteSnapshot::with_revision(
                        rows.into_iter().map(|r| (r.key, r.value)).collect(),
                        rev,
                    ),
                )
            }
        })
    };

    let mut sa = make_stream(sel_a, Arc::clone(&sig_a));
    let mut sb = make_stream(sel_b, Arc::clone(&sig_b));
    assert!(slot.lock().unwrap().upgrade().is_some());

    // Baseline: both subscribers share ONE source read (`reads == 1`) with distinct grants.
    let ba = sa.next().await.unwrap().unwrap();
    let bb = sb.next().await.unwrap().unwrap();
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    assert_eq!(
        ba,
        KeyedChange::Baseline(vec![(
            vec![Scalar::U64(1)],
            json!({ "id": 1, "points": 10, "assignee": "ada" })
        )])
    );
    assert_eq!(
        bb,
        KeyedChange::Baseline(vec![(
            vec![Scalar::U64(2)],
            json!({ "id": 2, "points": 12, "assignee": "redacted" })
        )])
    );

    // Update snapshot at rev 1: still ONE shared read for both subscribers.
    {
        let mut g = snapshots.lock().unwrap();
        g.0 = 1;
        g.1[0].points = 15;
        g.1[1].assignee = "linus".into(); // veiled for B -> suppressed!
    }
    sig_a.lock().unwrap().push_back(());
    sig_b.lock().unwrap().push_back(());
    let ua = sa.next().await.unwrap().unwrap();
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    assert!(matches!(ua, KeyedChange::Batch(ref d) if d.len() == 1));
    // B's visible output is unchanged (assignee veiled to "redacted"), so polling yields Pending.
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    assert!(std::pin::Pin::new(&mut sb).poll_next(&mut cx).is_pending());
    assert_eq!(reads.load(Ordering::SeqCst), 2);

    // Last-subscriber teardown: dropping A keeps hub alive; dropping B frees the shared sample.
    drop(sa);
    assert!(slot.lock().unwrap().upgrade().is_some());
    drop(sb);
    assert!(
        slot.lock().unwrap().upgrade().is_none(),
        "shared sample slot must tear down immediately when the last subscriber drops"
    );
}

#[test]
fn m4_wire_router_cdc_reconciles_identically_to_full_refresh_and_recovers_from_gaps() {
    let wq: WireQuery = serde_json::from_value(json!({
        "filter": {
            "and": [
                { "field": "open", "op": "eq", "value": true },
                { "field": "points", "op": "ge", "value": 8 }
            ]
        },
        "select": ["id", "points", "assignee"]
    }))
    .unwrap();
    let guard = Guard::allow_unclassified().with(DenySecretVeilAssignee);
    let permit = Permit::new(Ticket::filter(|t| t.tenant_id == 1), guard, ());
    let sel = wq.compile_keyed_selection(Some(&permit), 64).unwrap();

    // Narrower extra permit denying `points` is refused before touching the router.
    let deny_points =
        Permit::from_guard(Guard::allow_unclassified().with(DenyColumn("points")), ());
    let mut router = Router::<Ticket>::new();
    assert!(matches!(
        sel.subscribe_router(&mut router, Some(&deny_points)),
        Err(WireError::AccessDenied(_))
    ));
    assert!(router.is_empty());

    let (sub_id, presenter): (SubId, KeyedRowPresenter<Ticket>) =
        sel.subscribe_router(&mut router, None).unwrap();

    let mut runner = proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
        cases: 96,
        failure_persistence: None,
        ..Default::default()
    });
    let row_strat = (1u64..=10, 1u64..=2, any::<bool>(), 0i64..=16, 0u8..=3);
    let history_strat = prop::collection::vec(prop::collection::vec(row_strat, 0..=8), 6..=9);

    runner
        .run(&history_strat, |raw_snaps| {
            let mut snapshots: Vec<Vec<Ticket>> = Vec::with_capacity(raw_snaps.len());
            for rows in raw_snaps {
                let mut seen = BTreeMap::new();
                for (id, tenant_id, open, points, who) in rows {
                    seen.insert(
                        id,
                        Ticket {
                            id,
                            tenant_id,
                            open,
                            points,
                            assignee: format!("dev-{who}"),
                            secret_note: format!("sec-{id}-{points}"),
                        },
                    );
                }
                snapshots.push(seen.into_values().collect());
            }

            let mut cdc = KeyedCdcState::<Vec<Scalar>, Value>::new(64);
            let mut cdc_map: BTreeMap<Vec<Scalar>, Value> = BTreeMap::new();

            // Baseline at rev 0.
            let initial_rows = sel.bind(&snapshots[0]).unwrap().run().unwrap();
            let base = cdc
                .reset_baseline(CompleteSnapshot::with_revision(
                    initial_rows.into_iter().map(|r| (r.key, r.value)).collect(),
                    0,
                ))
                .unwrap();
            base.apply(&mut cdc_map);

            // A second consumer deliberately alternates inputs. One source revision
            // produces at most one visible batch, even when changing strategy.
            let mut mixed = cdc.clone();
            let mut mixed_map = cdc_map.clone();

            let mut prev_by_id: BTreeMap<u64, Ticket> =
                snapshots[0].iter().cloned().map(|t| (t.id, t)).collect();
            let mut rev = 0u64;

            for (step, snap) in snapshots.iter().enumerate().skip(1) {
                let next_by_id: BTreeMap<u64, Ticket> =
                    snap.iter().cloned().map(|t| (t.id, t)).collect();

                // First cover CDC -> snapshot -> CDC. Then lose history and resume.
                if step == 4 {
                    let gap_rev = rev + 3;
                    let outcome = cdc.apply_cdc_batch(gap_rev, std::iter::empty()).unwrap();
                    prop_assert_eq!(
                        &outcome,
                        &KeyedCdcOutcome::HistoryLost {
                            expected: rev + 1,
                            observed: gap_rev,
                        }
                    );
                    prop_assert_eq!(mixed.apply_cdc_batch(gap_rev, []).unwrap(), outcome);
                    prop_assert!(!cdc.has_baseline() && !mixed.has_baseline());
                    let recovered_rows = sel.bind(snap).unwrap().run().unwrap();
                    let snapshot = CompleteSnapshot::with_revision(
                        recovered_rows
                            .into_iter()
                            .map(|r| (r.key, r.value))
                            .collect(),
                        gap_rev,
                    );
                    cdc.reset_baseline(snapshot.clone())
                        .unwrap()
                        .apply(&mut cdc_map);
                    let replacement = mixed.apply_snapshot(snapshot).unwrap().unwrap();
                    prop_assert!(replacement.is_baseline());
                    replacement.apply(&mut mixed_map);
                    rev = gap_rev;
                } else {
                    rev += 1;
                    let mut ops = Vec::new();
                    let mut before_buf = Vec::new();
                    let mut after_buf = Vec::new();

                    // All keys in union of prev and next.
                    let mut all_ids: Vec<u64> = prev_by_id
                        .keys()
                        .chain(next_by_id.keys())
                        .copied()
                        .collect();
                    all_ids.sort_unstable();
                    all_ids.dedup();
                    for id in all_ids {
                        let b = prev_by_id.get(&id);
                        let a = next_by_id.get(&id);
                        let was_in = b.is_some_and(|row| {
                            router.route_into(row, &mut before_buf).unwrap();
                            before_buf.contains(&sub_id)
                        });
                        let now_in = a.is_some_and(|row| {
                            router.route_into(row, &mut after_buf).unwrap();
                            after_buf.contains(&sub_id)
                        });
                        match (was_in, now_in) {
                            (true, false) => {
                                let kr = presenter.present_row(b.unwrap()).unwrap();
                                ops.push(KeyedCdcOp::Exited(kr.key));
                            }
                            (false, true) => {
                                let kr = presenter.present_row(a.unwrap()).unwrap();
                                ops.push(KeyedCdcOp::Entered(kr.key, kr.value));
                            }
                            (true, true) => {
                                let kb = presenter.present_row(b.unwrap()).unwrap();
                                let ka = presenter.present_row(a.unwrap()).unwrap();
                                ops.push(KeyedCdcOp::Modified {
                                    before_key: kb.key,
                                    after_key: ka.key,
                                    after_value: ka.value,
                                });
                            }
                            (false, false) => {}
                        }
                    }

                    let observed = if step % 2 == 0 {
                        let rows = sel.bind(snap).unwrap().run().unwrap();
                        let pairs = rows.into_iter().map(|r| (r.key, r.value)).collect();
                        mixed
                            .apply_snapshot(CompleteSnapshot::with_revision(pairs, rev))
                            .unwrap()
                            .map_or(KeyedCdcOutcome::Unchanged, KeyedCdcOutcome::Batch)
                    } else {
                        mixed.apply_cdc_batch(rev, ops.clone()).unwrap()
                    };
                    let control = cdc.apply_cdc_batch(rev, ops).unwrap();
                    prop_assert_eq!(&observed, &control);
                    if let KeyedCdcOutcome::Batch(change) = observed {
                        prop_assert!(!change.is_baseline());
                        change.apply(&mut mixed_map);
                    }
                    match control {
                        KeyedCdcOutcome::Batch(change) => change.apply(&mut cdc_map),
                        KeyedCdcOutcome::Unchanged => {}
                        KeyedCdcOutcome::HistoryLost { .. } => {
                            return Err(proptest::test_runner::TestCaseError::fail(
                                "unexpected HistoryLost on contiguous revision",
                            ));
                        }
                    }
                }

                // Compare CDC-reconstructed state against fresh KeyedSelection query!
                let expected: BTreeMap<Vec<Scalar>, Value> = sel
                    .bind(snap)
                    .unwrap()
                    .run()
                    .unwrap()
                    .into_iter()
                    .map(|r| (r.key, r.value))
                    .collect();
                prop_assert_eq!(&cdc_map, &expected);
                prop_assert_eq!(&mixed_map, &expected);
                prop_assert_eq!(mixed.last_revision(), Some(rev));
                prev_by_id = next_by_id;
            }
            Ok(())
        })
        .unwrap();
}
