use super::*;
use crate::ir::EvalError;
use crate::prelude::*;
use std::future::IntoFuture;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

fn block_on_ready<F: Future>(fut: F) -> F::Output {
    let mut cx = Context::from_waker(Waker::noop());
    let mut pinned = Box::pin(fut);
    match pinned.as_mut().poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("test future did not resolve immediately"),
    }
}

#[guard]
#[derive(Queryable, Clone, Debug, PartialEq)]
struct Order {
    id: u64,
    region: String,
    #[guard(class = "pii.note", veil = "last4")]
    customer_note: String,
    #[guard(class = "finance.budget", veil = "zero")]
    budget: Decimal,
}

#[derive(Default)]
struct Ctx {
    allow_pii: bool,
    allow_budget: bool,
    order_audits: AtomicUsize,
}

struct OrderPolicy;
impl GuardContributor<Ctx> for OrderPolicy {
    fn check_column(&self, column: &ColumnDef, _usage: ColumnUsage, ctx: &Ctx) -> AccessDecision {
        match column.note("guard", "class") {
            Some("pii.note") => {
                if ctx.allow_pii {
                    AccessDecision::Permit
                } else {
                    AccessDecision::Deny("pii clearance required".into())
                }
            }
            Some("finance.budget") => {
                if ctx.allow_budget {
                    AccessDecision::Permit
                } else {
                    AccessDecision::Deny("budget clearance required".into())
                }
            }
            _ => AccessDecision::Abstain,
        }
    }

    fn on_access(&self, column: &ColumnDef, _usage: ColumnUsage, ctx: &Ctx) {
        if column.note("guard", "class").is_some() {
            ctx.order_audits.fetch_add(1, Ordering::SeqCst);
        }
    }
}

struct AsyncMockSource<T: Queryable> {
    rows: Vec<T>,
    invocations: Arc<AtomicUsize>,
    scope: Rule<T>,
}

impl<T: Queryable> AsyncMockSource<T> {
    fn new(rows: Vec<T>, invocations: Arc<AtomicUsize>) -> Self {
        Self {
            rows,
            invocations,
            scope: Rule::empty(),
        }
    }
}

impl<T: Queryable> LinqSource for AsyncMockSource<T> {
    type Entity = T;
    type Family = crate::exec::AsyncAdapter;
}

impl<T: Queryable> ScopeExt for AsyncMockSource<T> {
    type Scoped = Self;

    fn seal(self, filter: &Rule<T>) -> Self {
        self.narrow(filter)
    }
}

impl<T: Queryable> NarrowScope for AsyncMockSource<T> {
    type Entity = T;
    type OwnedSource = Self;

    fn narrow(mut self, filter: &Rule<T>) -> Self {
        self.scope = self.scope.then(filter);
        self
    }

    fn into_owned_source(self) -> Self {
        self
    }
}

impl<T: Queryable> OneShotSource for AsyncMockSource<T> {}

struct Region(&'static str);

impl Refine<Region> for AsyncMockSource<Order> {
    fn refine(self, choice: Region) -> Self {
        self.narrow(&Order::rule(|o| o.region == choice.0))
    }
}

#[test]
fn refine_preserves_guard_and_delivery_until_first_poll() {
    let calls = Arc::new(AtomicUsize::new(0));
    let permit = Permit::new(
        Order::rule(|o| o.id > 1),
        Guard::allow_unclassified().with(OrderPolicy),
        Ctx::default(),
    );
    let orders = || AsyncMockSource::new(sample_orders(), calls.clone());
    let guarded = || orders().under(&permit);
    let query = orders().take(1).refine(Region("EU"));
    assert_eq!(query.source().rows.len(), 2);
    drop(query.into_future());
    let pending = guarded()
        .take(1)
        .select(|o| o.id)
        .measure()
        .refine(Region("EU"))
        .into_future();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let (ids, report) = block_on_ready(pending).unwrap();
    assert_eq!(ids, [2]);
    assert_eq!(report.progress.yielded, 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Losing either the grant or the choice would produce a row.
    let ids = guarded().take(1).select(|o| o.id).refine(Region("NA"));
    assert!(block_on_ready(ids.into_future()).unwrap().is_empty());
    let ids = guarded()
        .into_owned()
        .take(1)
        .select(|o| o.id)
        .refine(Region("NA"));
    assert!(block_on_ready(ids.into_future()).unwrap().is_empty());
    let denied = guarded().take(1).select(|o| o.budget).refine(Region("EU"));
    assert!(matches!(
        block_on_ready(denied.into_future()),
        Err(GuardedError::Denied(_))
    ));
    let denied = guarded().into_owned().take(1).refine(Region("EU"));
    assert!(matches!(
        block_on_ready(denied.into_future()),
        Err(GuardedError::Denied(_))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

struct MockFetchFuture<T: Queryable, Out>(
    Option<(Vec<T>, LogicalPlan<T>, Fetch)>,
    PhantomData<fn() -> Out>,
);

impl<T: Queryable, Out> Unpin for MockFetchFuture<T, Out> {}

impl<T: Queryable, Out: FromRow> Future for MockFetchFuture<T, Out> {
    type Output = Result<Vec<Out>, EvalError>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        let (rows, mut plan, fetch) = self.0.take().expect("polled after completion");
        if fetch == Fetch::First {
            let data = plan.data_mut();
            data.stages.push(LogicalStage::Take(1));
        }
        Poll::Ready(
            crate::collections::exec_mem_projected_all::<_, Out, ()>(rows.into_source(), &plan, ())
                .map(|(v, _)| v),
        )
    }
}

struct MockCountFuture<T: Queryable>(Option<(Vec<T>, LogicalPlan<T>)>);

impl<T: Queryable> Unpin for MockCountFuture<T> {}

impl<T: Queryable> Future for MockCountFuture<T> {
    type Output = Result<usize, EvalError>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        let (rows, plan) = self.0.take().expect("polled after completion");
        Poll::Ready(crate::collections::mem_count(rows.into_source(), &plan))
    }
}

type MockAggregateState<T, Out> = Option<(Vec<T>, Rule<T>, Question<T, Measures<Out>>)>;

struct MockAggregateFuture<T: Queryable, Out>(MockAggregateState<T, Out>);

impl<T: Queryable, Out> Unpin for MockAggregateFuture<T, Out> {}

impl<T: Queryable, Out: FromRow> Future for MockAggregateFuture<T, Out> {
    type Output = Result<Out, EvalError>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        let (rows, scope, question) = self.0.take().expect("polled after completion");
        Poll::Ready(rows.under(&scope).ask(&question))
    }
}

impl<T: Queryable + Send> AsyncExecutor for AsyncMockSource<T> {
    type Error = EvalError;
    type FetchFuture<Out: FromRow> = MockFetchFuture<T, Out>;
    type CountFuture = MockCountFuture<T>;
    type AggregateFuture<Out: FromRow> = MockAggregateFuture<T, Out>;

    fn fetch_async<Out: FromRow>(
        self,
        plan: LogicalPlan<Self::Entity>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        let plan = crate::scoped::prepend_scope_logical(&self.scope, &plan);
        MockFetchFuture(Some((self.rows, plan, fetch)), PhantomData)
    }

    fn count_async(self, plan: LogicalPlan<Self::Entity>) -> Self::CountFuture {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        let plan = crate::scoped::prepend_scope_logical(&self.scope, &plan);
        MockCountFuture(Some((self.rows, plan)))
    }

    fn aggregate_async<Out: FromRow>(
        self,
        question: Question<Self::Entity, Measures<Out>>,
    ) -> Self::AggregateFuture<Out> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        MockAggregateFuture(Some((self.rows, self.scope, question)))
    }
}

fn sample_orders() -> Vec<Order> {
    vec![
        Order {
            id: 1,
            region: "NA".into(),
            customer_note: "VIP-9876".into(),
            budget: Decimal::new(15050, 2),
        },
        Order {
            id: 2,
            region: "EU".into(),
            customer_note: "STD-1234".into(),
            budget: Decimal::new(24950, 2),
        },
    ]
}

#[test]
fn contains_predicate_charges_filter_usage_and_blocks_classified_columns() {
    let guard = Guard::allow_unclassified().with(OrderPolicy);
    let denied_ctx = Ctx::default();
    let allowed_ctx = Ctx {
        allow_pii: true,
        ..Ctx::default()
    };

    let plan_inline = Order::plan()
        .query(|o| o.customer_note.contains("VIP"))
        .select(|o| o.id);
    let plan_q = Order::plan()
        .query(q!(|o| o.customer_note.contains("VIP")))
        .select(q!(|o| o.id));

    for plan in [&plan_inline, &plan_q] {
        let err = guard.on(&denied_ctx).check(plan).unwrap_err();
        assert_eq!(err.field, "customer_note");
        assert_eq!(err.usage, ColumnUsage::Filter);
        assert_eq!(denied_ctx.order_audits.load(Ordering::SeqCst), 0);

        guard.on(&allowed_ctx).check(plan).unwrap();
    }
    assert_eq!(allowed_ctx.order_audits.load(Ordering::SeqCst), 2);
}

#[test]
fn restricting_again_keeps_column_checks_and_scopes_before_windows() {
    let orders = sample_orders();
    let low = Ctx::default();
    let grant = Guard::allow_unclassified().with(OrderPolicy).on(&low);
    let eu = Order::rule(|o| o.region == "EU");
    let source = orders.under(&grant);
    let narrowed = source.under(&eu);
    assert_eq!(narrowed.take(1).select(|o| o.id).all().unwrap(), [2]);
    assert!(narrowed.sum(|o| o.budget).is_err());
    assert_eq!(source.count().unwrap(), 2);
    let once = AsyncMockSource::new(orders.clone(), Arc::new(AtomicUsize::new(0)));
    let sum = once.under(&grant).under(&eu).sum(|o| o.id);
    assert_eq!(block_on_ready(sum.into_future()).unwrap(), 2);
}

#[test]
fn boundary_guarded_aggregates_work_for_sync_and_async_and_short_circuit_on_denial() {
    let orders = sample_orders();
    let guard = Guard::allow_unclassified().with(OrderPolicy);
    let low = Ctx::default();
    let finance = Ctx {
        allow_budget: true,
        ..Ctx::default()
    };

    let id_sum = (&orders).under(&guard.on(&low)).sum(|o| o.id).unwrap();
    assert_eq!(id_sum, 3);

    let denied = (&orders)
        .under(&guard.on(&low))
        .sum(|o| o.budget)
        .unwrap_err();
    assert!(matches!(
        denied,
        GuardedError::Denied(ref d) if d.field == "budget" && d.usage == ColumnUsage::Project
    ));

    let summary = (&orders)
        .scoped(|o| o.region == "NA")
        .under(&guard.on(&finance))
        .aggregate(|g| {
            (
                g.count(),
                g.budget.sum(),
                g.budget.min(),
                g.budget.max(),
                g.budget.avg(),
            )
        })
        .unwrap();
    assert_eq!(
        summary,
        (
            1,
            Decimal::new(15050, 2),
            Some(Decimal::new(15050, 2)),
            Some(Decimal::new(15050, 2)),
            Some(150.5),
        )
    );
    assert_eq!(finance.order_audits.load(Ordering::SeqCst), 1);

    let calls = Arc::new(AtomicUsize::new(0));
    let mock_denied_op = AsyncMockSource::new(orders.clone(), Arc::clone(&calls));
    let err = block_on_ready(
        mock_denied_op
            .under(&guard.on(&low))
            .aggregate(|g| (g.count(), g.budget.sum()))
            .into_future(),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        GuardedError::Denied(ref d) if d.field == "budget" && d.usage == ColumnUsage::Project
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let mock_denied_filter = AsyncMockSource::new(orders.clone(), Arc::clone(&calls));
    let err = block_on_ready(
        mock_denied_filter
            .under(&guard.on(&low))
            .query(|o| o.customer_note.contains("VIP"))
            .sum(|o| o.id)
            .into_future(),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        GuardedError::Denied(ref d) if d.field == "customer_note" && d.usage == ColumnUsage::Filter
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let mock_ok = AsyncMockSource::new(orders, Arc::clone(&calls));
    let total = block_on_ready(
        mock_ok
            .under(&guard.on(&finance))
            .sum(|o| o.budget)
            .into_future(),
    )
    .unwrap();
    assert_eq!(total, Decimal::new(400, 0));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn guarded_collection_terminals_use_their_own_demand() {
    let orders = sample_orders();
    let guard = Guard::allow_unclassified().with(OrderPolicy);
    let low = Ctx::default();

    let guarded = (&orders).under(&guard.on(&low));
    let classified = || guarded.select(|o| o.budget);
    assert_eq!(classified().count().unwrap(), 2);
    assert!(classified().exists().unwrap());
    assert!(matches!(
        classified().all(),
        Err(GuardedError::Denied(ref denial)) if denial.field == "budget"
    ));

    let signed = vec![1_i64];
    assert!(matches!(
        (&signed)
            .under(&guard.on(&low))
            .select(|value| *value / 0)
            .all(),
        Err(GuardedError::Source(EvalError::DivisionByZero))
    ));
}

#[test]
fn group_members_are_authorized_even_when_only_keys_or_counts_survive() {
    let orders = sample_orders();
    let guard = Guard::allow_unclassified().with(OrderPolicy);
    let low = Ctx::default();
    let finance = Ctx {
        allow_budget: true,
        ..Ctx::default()
    };
    let grouped = Order::plan()
        .group_by(|o| o.region)
        .select(|g| (g.key(), (g.budget / Decimal::ZERO).sum()));
    let keys = grouped.select(|r| r.0);
    let denied = || (&orders).under(&guard.on(&low));
    assert!(matches!(
        grouped.on(&denied()).count(),
        Err(GuardedError::Denied(d)) if d.field == "budget" && d.usage == ColumnUsage::Project
    ));
    assert!(matches!(
        keys.on(&denied()).all(),
        Err(GuardedError::Denied(d)) if d.field == "budget"
    ));
    assert_eq!(low.order_audits.load(Ordering::SeqCst), 0);
    assert!(matches!(
        keys.on(&(&orders).under(&guard.on(&finance))).count(),
        Err(GuardedError::Source(EvalError::DivisionByZero))
    ));
    assert_eq!(finance.order_audits.load(Ordering::SeqCst), 1);
}

#[test]
fn scalar_cardinality_authorizes_checked_projections() {
    let orders = sample_orders();
    let guard = Guard::allow_unclassified().with(OrderPolicy);
    let low = Ctx::default();
    let finance = Ctx {
        allow_budget: true,
        ..Ctx::default()
    };
    let checked = Order::plan().select(|o| (o.budget / Decimal::new(0, 0), o.customer_note));
    let low_orders = (&orders).under(&guard.on(&low));
    let guarded = || checked.on(&low_orders);
    let projected_budget = |denial: Denied| {
        assert_eq!(
            (denial.field.as_str(), denial.usage),
            ("budget", ColumnUsage::Project)
        );
    };
    projected_budget(guard.on(&low).check(checked.count().plan()).unwrap_err());
    assert!(matches!(
        guarded().count(),
        Err(GuardedError::Denied(d)) if d.field == "budget"
    ));
    assert!(matches!(
        guarded().exists(),
        Err(GuardedError::Denied(d)) if d.field == "budget"
    ));
    assert!(matches!(
        checked.on(&(&orders).under(&guard.on(&finance))).count(),
        Err(GuardedError::Source(EvalError::DivisionByZero))
    ));
    assert_eq!(finance.order_audits.load(Ordering::SeqCst), 1);

    let invocations = Arc::new(AtomicUsize::new(0));
    let bounded = || {
        checked.on(
            AsyncMockSource::new(orders.clone(), Arc::clone(&invocations)).under(&guard.on(&low)),
        )
    };
    assert!(matches!(
        block_on_ready(bounded().exactly(1).into_future()),
        Err(GuardedError::Denied(d)) if d.field == "budget"
    ));
    assert!(matches!(
        block_on_ready(bounded().at_least(1).into_future()),
        Err(GuardedError::Denied(d)) if d.field == "budget"
    ));
    assert_eq!(invocations.load(Ordering::SeqCst), 0);
    assert!(block_on_ready(bounded().at_least(0).into_future()).unwrap());
    assert_eq!(invocations.load(Ordering::SeqCst), 1);
}

#[test]
fn decimal_redaction_and_veiling_work_with_default_zero_redact_and_custom_veil() {
    struct BandVeil;
    impl GuardContributor<Ctx> for BandVeil {
        fn veil(&self, column: &ColumnDef, _: &Ctx) -> Option<Veil<Ctx>> {
            if column.note("guard", "class") != Some("finance.budget") {
                return None;
            }
            Some(|value, _| match value {
                Scalar::Decimal(d) if *d >= Decimal::new(200, 0) => ">=200".into(),
                Scalar::Decimal(_) => "<200".into(),
                _ => "[REDACTED]".into(),
            })
        }
    }

    let budget_col = Order::schema()
        .columns
        .iter()
        .find(|c| c.path == ["budget"])
        .unwrap();
    let val = Scalar::Decimal(Decimal::new(15050, 2));

    let low = Ctx::default();
    let finance = Ctx {
        allow_budget: true,
        ..Ctx::default()
    };

    let base = Guard::allow_unclassified().with(OrderPolicy);
    assert_eq!(
        base.on::<Order>(&low).present(budget_col, &val),
        "[REDACTED]"
    );
    assert_eq!(
        base.on::<Order>(&finance).present(budget_col, &val),
        "150.5"
    );
    let masked = Guard::allow_unclassified().with(OrderPolicy).with(Mask);
    assert_eq!(masked.on::<Order>(&finance).present(budget_col, &val), "0");
    let redacted = Guard::allow_unclassified().with(OrderPolicy).with(Redact);
    assert_eq!(
        redacted.on::<Order>(&finance).present(budget_col, &val),
        "[REDACTED]"
    );
    let banded = Guard::allow_unclassified().with(OrderPolicy).with(BandVeil);
    assert_eq!(
        banded.on::<Order>(&finance).present(budget_col, &val),
        "<200"
    );
}

#[test]
fn permit_unifies_sealed_row_scope_and_erased_column_guard() {
    let orders = sample_orders();
    let guard = Guard::allow_unclassified().with(OrderPolicy).with(Mask);
    let budget_col = Order::schema()
        .columns
        .iter()
        .find(|c| c.path == ["budget"])
        .unwrap();
    let id_col = Order::schema()
        .columns
        .iter()
        .find(|c| c.path == ["id"])
        .unwrap();

    let unrestricted: Permit<Order> = Permit::unrestricted();
    assert!(
        unrestricted
            .columns()
            .allows(budget_col, ColumnUsage::Project)
    );
    assert_eq!(
        unrestricted.present(budget_col, &Scalar::Decimal(Decimal::new(15050, 2))),
        "150.5"
    );

    let deny_all_classified: Permit<Order> =
        Permit::from_guard(Guard::<Ctx>::allow_unclassified(), Ctx::default());
    assert!(
        !deny_all_classified
            .columns()
            .allows(budget_col, ColumnUsage::Project)
    );
    assert!(
        deny_all_classified
            .columns()
            .allows(id_col, ColumnUsage::Project)
    );

    let finance_permit = Permit::new(
        Order::rule(|o| o.region == "NA"),
        guard,
        Ctx {
            allow_budget: true,
            ..Ctx::default()
        },
    );
    assert!(
        finance_permit
            .columns()
            .allows(budget_col, ColumnUsage::Project)
    );
    assert!(
        !finance_permit.columns().allows(
            Order::schema()
                .columns
                .iter()
                .find(|c| c.path == ["customer_note"])
                .unwrap(),
            ColumnUsage::Project,
        )
    );
    assert_eq!(
        finance_permit.present(budget_col, &Scalar::Decimal(Decimal::new(15050, 2))),
        "0"
    );

    let narrowed = finance_permit.and(&Permit::from(Order::rule(|o| o.id == 1)));
    let rows = (&orders)
        .under(&narrowed)
        .query(|o| o.id == 2 || o.region == "EU")
        .select(|o| o.id)
        .all()
        .unwrap();
    assert!(rows.is_empty());

    let sum = (&orders).under(&finance_permit).sum(|o| o.budget).unwrap();
    assert_eq!(sum, Decimal::new(15050, 2));

    let denied = (&orders)
        .under(&finance_permit)
        .select(|o| o.customer_note)
        .all()
        .unwrap_err();
    assert!(matches!(
        denied,
        GuardedError::Denied(ref d) if d.field == "customer_note" && d.usage == ColumnUsage::Project
    ));

    let is_one = (&orders).under(&finance_permit).exactly(1).unwrap();
    assert!(is_one);

    let calls = Arc::new(AtomicUsize::new(0));
    let denied_async =
        AsyncMockSource::new(orders.clone(), Arc::clone(&calls)).under(&finance_permit);
    let err =
        block_on_ready(denied_async.select(|o| o.customer_note).all().into_future()).unwrap_err();
    assert!(matches!(
        err,
        GuardedError::Denied(ref d) if d.field == "customer_note" && d.usage == ColumnUsage::Project
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let allowed_async = AsyncMockSource::new(orders, Arc::clone(&calls)).under(&finance_permit);
    let async_sum = block_on_ready(allowed_async.sum(|o| o.budget).into_future()).unwrap();
    assert_eq!(async_sum, Decimal::new(15050, 2));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// An audit writes the values its rules read into each explanation as text.
#[cfg(feature = "policy")]
#[test]
fn a_guarded_audit_needs_explain_access_and_refuses_a_masked_column() {
    use crate::policy::Policy;

    let orders = sample_orders();
    let budget = Policy::<Order>::new()
        .must("BUDGET", "a budget stays under 200", |o| {
            o.budget < Decimal::new(200, 0)
        })
        .unwrap();
    let region = Policy::<Order>::new()
        .must("REGION", "an order ships within NA", |o| o.region == "NA")
        .unwrap();
    // An audit reads whole rows, so the caller holds every clearance.
    let cleared = || Ctx {
        allow_pii: true,
        allow_budget: true,
        ..Ctx::default()
    };

    // The guard is asked about `Explain`, and a permitted caller reads the value.
    let guard = Guard::allow_unclassified().with(OrderPolicy);
    let ctx = cleared();
    let audited = orders
        .as_slice()
        .under(&guard.on(&ctx))
        .audit(&budget)
        .unwrap();
    assert_eq!(audited.len(), 1);
    assert_eq!(
        audited[0].1[0].clauses[0].actual,
        [("budget".to_owned(), "249.5".to_owned())]
    );
    // Two classified columns are read into the row, and `budget` is filtered and explained.
    assert_eq!(ctx.order_audits.load(Ordering::SeqCst), 4);

    // A caller without the clearance is refused before any row is read.
    let low = Ctx::default();
    let denied = orders
        .as_slice()
        .under(&guard.on(&low))
        .audit(&budget)
        .unwrap_err();
    assert!(matches!(denied, GuardedError::Denied(_)));

    // A masked column cannot be explained in clear.
    let masked = Guard::allow_unclassified().with(OrderPolicy).with(Mask);
    let ctx = cleared();
    let refusal = |denied: GuardedError<EvalError>| match denied {
        GuardedError::Denied(d) => (d.field, d.usage),
        other => panic!("{other}"),
    };
    let question = Order::plan().audit(&budget);
    assert!(matches!(
        question.under(&masked.on(&ctx)),
        Err(Denied {
            usage: ColumnUsage::Explain,
            ..
        })
    ));
    let sync = orders
        .as_slice()
        .under(&masked.on(&ctx))
        .audit(&budget)
        .unwrap_err();
    assert_eq!(refusal(sync), ("budget".to_owned(), ColumnUsage::Explain));
    assert_eq!(ctx.order_audits.load(Ordering::SeqCst), 0);

    // Rules over other columns are still audited, and the masked value stays out of the text.
    let audited = orders
        .as_slice()
        .under(&masked.on(&ctx))
        .audit(&region)
        .unwrap();
    assert_eq!(audited.len(), 1);
    assert!(!format!("{:?}", audited[0].1).contains("249.5"));
    // The explanation of a masked column is written through the handle's presentation.
    let handle = orders.as_slice().under(&masked.on(&ctx));
    let shown = budget.explain_with(&orders[1], handle.columns());
    assert_eq!(
        shown[0].clauses[0].actual,
        [("budget".to_owned(), "0".to_owned())]
    );
}

#[cfg(feature = "policy")]
#[test]
fn audit_checks_each_diagnostic_even_when_selection_stops_at_a_constant() {
    struct Block(ColumnUsage);
    impl GuardContributor<Ctx> for Block {
        fn check_column(&self, column: &ColumnDef, usage: ColumnUsage, _: &Ctx) -> AccessDecision {
            if column.path == ["budget"] && usage == self.0 {
                AccessDecision::Deny("blocked".into())
            } else {
                AccessDecision::Permit
            }
        }
    }

    let policy = Policy::<Order>::new()
        .must("hold", "Review all orders", |_| false)
        .unwrap()
        .warn("budget", "Review cost", |o| o.budget < Decimal::new(200, 0))
        .unwrap();
    let audit = Order::plan().take(1).audit(&policy);
    assert!(audit.plan().needed_fields(false).is_empty());
    let ctx = Ctx {
        allow_budget: true,
        allow_pii: true,
        ..Ctx::default()
    };
    let reviewer = Guard::allow_unclassified()
        .with(OrderPolicy)
        .on(&ctx)
        .and(&Permit::from(Order::rule(|o| o.region == "EU")));
    let checked = audit.under(&reviewer).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));

    for usage in [ColumnUsage::Filter, ColumnUsage::Explain] {
        let limited = Guard::new().with(Block(usage)).on(&ctx);
        assert!(matches!(audit.under(&limited), Err(d) if d.usage == usage));
        let db = AsyncMockSource::new(sample_orders(), calls.clone()).under(&limited);
        let result = block_on_ready(db.ask(&checked).into_future());
        assert!(matches!(result, Err(GuardedError::Denied(d)) if d.usage == usage));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(ctx.order_audits.load(Ordering::SeqCst), 0);

        // Removing the warning removes that field's filter and explanation demand.
        let required = policy.only(RuleSeverity::Must);
        assert!(Order::plan().audit(&required).under(&limited).is_ok());
    }

    let orders = sample_orders();
    let found = orders.ask(&checked).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].0.id, 2);
    assert_eq!(
        found[0]
            .1
            .iter()
            .map(|v| v.code.as_str())
            .collect::<Vec<_>>(),
        ["hold", "budget"]
    );
    assert_eq!(ctx.order_audits.load(Ordering::SeqCst), 4);
}

#[test]
fn reviewed_questions_keep_their_scope_and_recheck_the_source_before_reading() {
    let orders = sample_orders();
    let guard = Guard::allow_unclassified().with(OrderPolicy);
    let high = Ctx {
        allow_budget: true,
        ..Ctx::default()
    };
    let low = Ctx::default();
    let eu = Permit::from(Order::rule(|o| o.region == "EU"));
    let grant: Permit<'_, Order> = guard.on(&high).and(&eu);
    let query = Order::rule(|o| o.customer_note != "private").count();
    assert!(matches!(
        query.under(&grant),
        Err(Denied {
            usage: ColumnUsage::Filter,
            ..
        })
    ));
    let prices = Order::rule(|o| o.region != "private")
        .take(1)
        .select(|o| o.budget)
        .all();
    let checked = prices.under(&grant).unwrap();
    let summary = checked.describe();
    assert!(!summary.contains("private") && !summary.contains("EU"));
    assert!(summary.contains("[REDACTED]"));
    assert_eq!(high.order_audits.load(Ordering::SeqCst), 0);

    let calls = Arc::new(AtomicUsize::new(0));
    let db = AsyncMockSource::new(orders.clone(), calls.clone()).under(&guard.on(&low));
    let denied = block_on_ready(db.ask(&checked).into_future());
    assert!(matches!(
        denied,
        Err(GuardedError::Denied(Denied {
            usage: ColumnUsage::Project,
            ..
        }))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(high.order_audits.load(Ordering::SeqCst), 0);

    let restricted = orders.under(&guard.on(&high)).under(&grant);
    assert_eq!(restricted.ask(&checked).unwrap(), [orders[1].budget]);
    assert_eq!(high.order_audits.load(Ordering::SeqCst), 1);
    let owned = orders.clone().into_source().under(&eu);
    assert_eq!(owned.ask(&checked).unwrap(), [orders[1].budget]);
    let us = orders.under(&Order::rule(|o| o.region == "NA"));
    assert!(us.ask(&checked).unwrap().is_empty());
    let db = AsyncMockSource::new(orders.clone(), calls.clone());
    assert_eq!(
        block_on_ready(db.ask(&checked).into_future()).unwrap(),
        [orders[1].budget]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Checked is Copy/Clone and works with measure()/observe() while enforcing permits and scopes.
    let copied = checked;
    #[allow(clippy::clone_on_copy)]
    let cloned = copied.clone();
    let (measured, report) = orders.measure().ask(&copied).unwrap();
    assert_eq!(measured, [orders[1].budget]);
    assert_eq!(report.progress.yielded, 1);
    let (observed, _) = orders.observe(crate::Monitor::new()).ask(&cloned).unwrap();
    assert_eq!(observed, [orders[1].budget]);
    let (async_measured, async_report) = block_on_ready(
        AsyncMockSource::new(orders.clone(), calls.clone())
            .measure()
            .ask(&copied)
            .into_future(),
    )
    .unwrap();
    assert_eq!(async_measured, [orders[1].budget]);
    assert_eq!(async_report.progress.yielded, 1);
    let denied_sync = orders.under(guard.on(&low)).measure().ask(&copied);
    assert!(matches!(
        denied_sync,
        Err(GuardedError::Denied(Denied {
            usage: ColumnUsage::Project,
            ..
        }))
    ));

    // Reusable scoped & restricted handles auto-borrow without `(&handle)` and accept owned grants.
    let scoped = orders.under(Order::rule(|o| o.region == "EU"));
    assert_eq!(scoped.count().unwrap(), 1);
    assert_eq!(scoped.query(|o| o.id >= 2).count().unwrap(), 1);
    let narrower = scoped.under(Order::rule(|o| o.id > 2));
    assert_eq!(narrower.count().unwrap(), 0);

    let view = orders.under(guard.on(&high));
    assert_eq!(view.count().unwrap(), 2);
    assert_eq!(view.select(|o| o.id).all().unwrap(), [1, 2]);
    let stricter = view.under(Order::rule(|o| o.region == "EU"));
    assert_eq!(stricter.select(|o| o.id).all().unwrap(), [2]);
    assert_eq!(view.count().unwrap(), 2);
}
