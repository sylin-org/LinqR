use super::*;
use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError};
use linqr::ir::ColumnDef;
use linqr::prelude::*;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::task::Waker;

fn block_on_ready<F: std::future::IntoFuture>(fut: F) -> F::Output {
    let mut cx = Context::from_waker(Waker::noop());
    let mut pinned = Box::pin(fut.into_future());
    match pinned.as_mut().poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("mock test future did not resolve immediately"),
    }
}

#[guard]
#[derive(Queryable, Clone, Debug, PartialEq)]
struct Order {
    id: i64,
    tenant: i64,
    #[guard(class = "pii.secret", veil = "zero")]
    secret: String,
}

#[derive(Queryable, Clone, Debug, PartialEq)]
struct LineItem {
    id: i64,
    order_id: i64,
    sku: String,
}

#[derive(Clone, Debug)]
struct RecordedCall {
    kind: &'static str,
    relations: Vec<String>,
    params: Vec<Scalar>,
    has_filter: bool,
    has_semi_join: bool,
    has_join: bool,
    exact_output_total: bool,
}

#[derive(Clone)]
struct MockSyncDriver {
    db_id: u64,
    calls: Arc<Mutex<Vec<RecordedCall>>>,
    next_rows: Arc<Mutex<Vec<Vec<Scalar>>>>,
}

impl MockSyncDriver {
    fn new(db_id: u64, rows: Vec<Vec<Scalar>>) -> Self {
        Self {
            db_id,
            calls: Arc::new(Mutex::new(Vec::new())),
            next_rows: Arc::new(Mutex::new(rows)),
        }
    }

    fn record(&self, kind: &'static str, req: &PhysicalRequest<'_>) {
        let has_filter = req.template.blocks.iter().any(|b| b.filter.is_some());
        let has_semi_join = req.template.blocks.iter().any(|b| !b.semi_joins.is_empty());
        let has_join = req.template.join.is_some();
        self.calls.lock().unwrap().push(RecordedCall {
            kind,
            relations: req.relations.to_vec(),
            params: req.params.clone(),
            has_filter,
            has_semi_join,
            has_join,
            exact_output_total: req.exact_output_total,
        });
    }

    fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }
}

impl DriverBase for MockSyncDriver {
    type Family = SyncAdapter;
    type Explanation = Result<String, StorageError>;

    fn default_relation_name(&self, schema: &'static Schema) -> String {
        schema.entity.to_owned()
    }

    fn same_database(&self, other: &Self) -> bool {
        self.db_id == other.db_id
    }

    fn explain_request(&self, req: PhysicalRequest<'_>, description: String) -> Self::Explanation {
        self.record("explain", &req);
        Ok(format!("MockSync: {description}"))
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Err(error)
    }
}

struct MockSyncCursor {
    rows: VecDeque<Vec<Scalar>>,
    total: Option<u64>,
}

impl AppendSteps for Result<String, StorageError> {
    fn append_steps(self, _: Vec<crate::PlanStep>) -> Self {
        self
    }
}

impl SplitDriver for MockSyncDriver {
    fn check_native(&self, template: &PhysicalTemplate) -> Result<(), StorageError> {
        if template
            .nodes
            .iter()
            .any(|node| matches!(node.op, crate::ExprNode::Matches(..)))
        {
            return Err(StorageError::unsupported("wildcard"));
        }
        Ok(())
    }

    fn check_values(&self, _: &[Scalar]) -> Result<(), StorageError> {
        Ok(())
    }
}

#[test]
fn local_completion_never_opens_a_cursor_for_an_unpushable_scope() {
    let driver = MockSyncDriver::new(1, vec![]);
    let table = Db::new(driver.clone()).table::<Order>();
    let hidden = Order::rule(|o| o.secret.matches_pattern("sealed*", None));
    let local = table.locally(10);
    let scoped = local.under(&hidden);
    assert!(matches!(
        scoped.take(1).count(),
        Err(StorageError::Unsupported(_))
    ));
    assert!(matches!(
        scoped.take(0).select(|o| o.id).all(),
        Err(StorageError::Unsupported(_))
    ));
    assert!(matches!(
        scoped.query(|o| o.id > 3).explain(),
        Err(StorageError::Unsupported(_))
    ));
    let restricted = Permit::from(hidden);
    assert!(matches!(
        local.under(&restricted).count(),
        Err(GuardedError::Source(StorageError::Unsupported(_)))
    ));
    let opaque = table
        .scoped(|o| o.tenant == 42)
        .locally(10)
        .opaque(&[crate::FieldId(1)]);
    assert!(matches!(opaque.count(), Err(StorageError::Unsupported(_))));
    let permit = Permit::from(Order::rule(|o| o.tenant == 42));
    let masked = table.locally(10).opaque(&[crate::FieldId(1)]);
    assert!(matches!(
        masked.under(&permit).take(1).count(),
        Err(GuardedError::Source(StorageError::Unsupported(_)))
    ));
    assert!(driver.calls().is_empty());
}

impl SyncCursor for MockSyncCursor {
    type Item = Vec<Scalar>;
    type Error = StorageError;

    fn output_total(&self) -> Option<u64> {
        self.total
    }

    fn next_item(&mut self) -> Result<Option<Self::Item>, Self::Error> {
        Ok(self.rows.pop_front())
    }
}

impl SyncDriver for MockSyncDriver {
    type Cursor<'a> = MockSyncCursor;

    fn query_rows_sync(&self, req: PhysicalRequest<'_>) -> Result<Vec<Vec<Scalar>>, StorageError> {
        self.record("rows", &req);
        Ok(self.next_rows.lock().unwrap().clone())
    }

    fn query_count_sync(&self, req: PhysicalRequest<'_>) -> Result<usize, StorageError> {
        self.record("count", &req);
        Ok(self.next_rows.lock().unwrap().len())
    }

    fn query_exists_sync(&self, req: PhysicalRequest<'_>) -> Result<bool, StorageError> {
        self.record("exists", &req);
        Ok(!self.next_rows.lock().unwrap().is_empty())
    }

    fn open_cursor_sync<'a>(
        self,
        req: PhysicalRequest<'_>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), StorageError>
    where
        Self: 'a,
    {
        self.record("cursor", &req);
        let rows = self.next_rows.lock().unwrap().clone();
        let len = rows.len() as u64;
        let facts = if req.exact_output_total {
            RunFacts::output(len)
        } else {
            RunFacts::unknown()
        };
        Ok((
            facts,
            MockSyncCursor {
                rows: rows.into(),
                total: req.exact_output_total.then_some(len),
            },
        ))
    }
}

#[derive(Clone)]
struct MockAsyncDriver<'a> {
    db_id: u64,
    rows: Vec<Vec<Scalar>>,
    calls: Arc<Mutex<Vec<RecordedCall>>>,
    tag: &'a str,
    delivery: Arc<Mutex<Delivery>>,
}

#[derive(Default)]
struct Delivery {
    refuse: bool,
    checks: usize,
    pause_after_first: bool,
}

impl<'a> MockAsyncDriver<'a> {
    fn new(db_id: u64, tag: &'a str, rows: Vec<Vec<Scalar>>) -> Self {
        Self {
            db_id,
            rows,
            calls: Arc::new(Mutex::new(Vec::new())),
            tag,
            delivery: Arc::default(),
        }
    }

    fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }

    fn record(
        &self,
        kind: &'static str,
        template: &PhysicalTemplate,
        params: &[Scalar],
        relations: &[String],
        exact_output_total: bool,
    ) {
        self.calls.lock().unwrap().push(RecordedCall {
            kind,
            relations: relations.to_vec(),
            params: params.to_vec(),
            has_filter: template.blocks.iter().any(|b| b.filter.is_some()),
            has_semi_join: template.blocks.iter().any(|b| !b.semi_joins.is_empty()),
            has_join: template.join.is_some(),
            exact_output_total,
        });
    }
}

impl DriverBase for MockAsyncDriver<'_> {
    type Family = AsyncAdapter;
    type Explanation = BoxFuture<'static, Result<String, StorageError>>;

    fn default_relation_name(&self, schema: &'static Schema) -> String {
        schema.entity.to_owned()
    }

    fn same_database(&self, other: &Self) -> bool {
        self.db_id == other.db_id
    }

    fn explain_request(&self, req: PhysicalRequest<'_>, description: String) -> Self::Explanation {
        self.record(
            "explain",
            &req.template,
            &req.params,
            req.relations,
            req.exact_output_total,
        );
        Box::pin(ready(Ok(format!("MockAsync: {description}"))))
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Box::pin(ready(Err(error)))
    }
}

struct MockAsyncCursor {
    rows: VecDeque<Vec<Scalar>>,
    delivery: Arc<Mutex<Delivery>>,
    pending: bool,
}

impl AsyncCursor for MockAsyncCursor {
    type Item = Vec<Scalar>;
    type Error = StorageError;

    fn check_delivery(&self) -> Result<(), Self::Error> {
        let mut state = self.delivery.lock().unwrap();
        state.checks += 1;
        if state.refuse {
            return Err(StorageError::engine("delivery refused"));
        }
        Ok(())
    }

    fn poll_next_item(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Item>, Self::Error>> {
        if std::mem::take(&mut self.pending) {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        self.pending = std::mem::take(&mut self.delivery.lock().unwrap().pause_after_first);
        Poll::Ready(Ok(self.rows.pop_front()))
    }
}

impl<'a> AsyncDriver<'a> for MockAsyncDriver<'a> {
    type Cursor<'c>
        = MockAsyncCursor
    where
        Self: 'c;

    fn query_rows_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact_output_total: bool,
    ) -> BoxFuture<'a, Result<Vec<Vec<Scalar>>, StorageError>> {
        self.record("rows", &template, &params, &relations, exact_output_total);
        Box::pin(ready(Ok(self.rows)))
    }

    fn query_count_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'a, Result<usize, StorageError>> {
        self.record("count", &template, &params, &relations, false);
        Box::pin(ready(Ok(self.rows.len())))
    }

    fn query_exists_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'a, Result<bool, StorageError>> {
        self.record("exists", &template, &params, &relations, false);
        Box::pin(ready(Ok(!self.rows.is_empty())))
    }

    fn open_cursor_async<'c>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact_output_total: bool,
    ) -> BoxFuture<'c, Result<(RunFacts, Self::Cursor<'c>), StorageError>>
    where
        Self: 'c,
    {
        self.record("cursor", &template, &params, &relations, exact_output_total);
        let len = self.rows.len() as u64;
        let facts = if exact_output_total {
            RunFacts::output(len)
        } else {
            RunFacts::unknown()
        };
        Box::pin(ready(Ok((
            facts,
            MockAsyncCursor {
                rows: self.rows.into(),
                delivery: self.delivery,
                pending: false,
            },
        ))))
    }
}

impl SplitDriver for MockAsyncDriver<'_> {
    fn check_native(&self, _: &PhysicalTemplate) -> Result<(), StorageError> {
        Ok(())
    }

    fn check_values(&self, _: &[Scalar]) -> Result<(), StorageError> {
        Ok(())
    }
}

impl AppendSteps for BoxFuture<'static, Result<String, StorageError>> {
    fn append_steps(self, _: Vec<crate::PlanStep>) -> Self {
        self
    }
}

#[test]
fn guarded_decoding_rechecks_an_interrupted_pull_before_delivery() {
    for refuse in [false, true] {
        let driver = MockAsyncDriver::new(
            1,
            "guarded",
            vec![vec![Scalar::I64(41)], vec![Scalar::I64(42)]],
        );
        driver.delivery.lock().unwrap().pause_after_first = true;
        let table = Db::new(driver.clone()).table::<Order>();
        let permit = Permit::from(Order::rule(|o| o.tenant == 1));
        let guarded = table.under(&permit);
        let mut rows = guarded.select(|o| o.id).stream();
        let mut cx = Context::from_waker(Waker::noop());
        assert!(Box::pin(rows.pull(2)).as_mut().poll(&mut cx).is_pending());
        assert_eq!(driver.delivery.lock().unwrap().checks, 0);
        driver.delivery.lock().unwrap().refuse = refuse;
        let resumed = block_on_ready(rows.pull(1));
        assert_eq!(driver.delivery.lock().unwrap().checks, 1);
        if refuse {
            assert!(matches!(
                resumed,
                Err(PageError::Source(GuardedError::Source(
                    StorageError::Engine(_)
                )))
            ));
            assert_eq!(rows.position(), 0);
            assert!(matches!(
                block_on_ready(rows.next()),
                Err(PageError::Closed)
            ));
        } else {
            assert_eq!(resumed.unwrap(), Some(vec![41]));
            assert_eq!(block_on_ready(rows.next()).unwrap(), Some(42));
            assert_eq!(block_on_ready(rows.next()).unwrap(), None);
            assert_eq!(driver.delivery.lock().unwrap().checks, 2);
        }
    }
}

#[test]
fn local_completion_checks_the_native_cursor_after_input_exhaustion() {
    let driver = MockAsyncDriver::new(
        1,
        "local",
        vec![vec![Scalar::I64(42)], vec![Scalar::I64(41)]],
    );
    let table = Db::new(driver.clone()).table::<Order>();
    let local = table.locally(8).opaque(&[crate::FieldId(0)]);
    let mut rows = local.order_by(|o| o.id).select(|o| o.id).stream();
    assert_eq!(block_on_ready(rows.next()).unwrap(), Some(41));
    driver.delivery.lock().unwrap().refuse = true;
    assert!(matches!(
        block_on_ready(rows.pull(3)),
        Err(PageError::Source(StorageError::Engine(_)))
    ));
    assert_eq!(rows.position(), 1);
    assert!(matches!(
        block_on_ready(rows.next()),
        Err(PageError::Closed)
    ));
    assert_eq!(driver.delivery.lock().unwrap().checks, 2);
}

struct DenySecret;
impl GuardContributor<bool> for DenySecret {
    fn check_column(
        &self,
        column: &ColumnDef,
        _usage: ColumnUsage,
        allow_secret: &bool,
    ) -> AccessDecision {
        if column.note("guard", "class") == Some("pii.secret") && !*allow_secret {
            AccessDecision::Deny("secret denied".into())
        } else {
            AccessDecision::Abstain
        }
    }
}

#[test]
fn db_table_row_scope_and_rows_work_sync_and_async() {
    let driver = MockSyncDriver::new(
        1,
        vec![
            vec![Scalar::I64(1), Scalar::I64(7), Scalar::Str("alpha".into())],
            vec![Scalar::I64(2), Scalar::I64(7), Scalar::Str("beta".into())],
        ],
    );
    let db = Db::new(driver.clone());
    let orders: Table<'_, _, Order> = db.table();
    let items: Collection<'_, _, LineItem> = db.collection_named("items");
    assert_eq!(orders.name(), "Order");
    assert_eq!(items.name(), "items");

    // A table is a source through a borrow, so neither call consumes `orders`.
    let got = orders.all().unwrap();
    assert_eq!(got.len(), 2);
    // A saved question and an inline call send the same request.
    let question = Order::plan().query(|o| o.id > 0).all();
    let named = orders.ask(&question).unwrap();
    let named_call = driver.calls().pop().unwrap();
    let direct = orders.query(|o| o.id > 0).all().unwrap();
    let call = driver.calls().pop().unwrap();
    assert_eq!(direct, named);
    {
        assert_eq!(call.kind, named_call.kind);
        assert_eq!(call.relations, named_call.relations);
        assert_eq!(call.params, named_call.params);
        assert_eq!(call.has_filter, named_call.has_filter);
        assert_eq!(call.exact_output_total, named_call.exact_output_total);
    }

    // `.scoped(..)` pushes mandatory filter ahead of stage 0 even with `.take(1)`
    let scoped = (&orders).scoped(|o| o.tenant == 7);
    let scoped_got = scoped.take(1).all().unwrap();
    assert_eq!(scoped_got.len(), 2);
    let last = driver.calls().pop().unwrap();
    assert_eq!(last.kind, "rows");
    assert!(!last.exact_output_total);
    assert!(last.has_filter);
    assert!(last.params.contains(&Scalar::I64(7)));

    // `.under(&permit)` checks column access before hitting the driver and pushes row scope
    let guard = Guard::allow_unclassified().with(DenySecret);
    let permit = Permit::new(Order::rule(|o| o.tenant == 9), guard, false);
    let before = driver.calls().len();
    let denied = orders.under(&permit).all();
    assert!(matches!(denied, Err(GuardedError::Denied(_))));

    let restricted = orders.under(&permit);
    let mut denied_rows = restricted.with_total().stream();
    assert!(matches!(
        denied_rows.next(),
        Err(PageError::Source(GuardedError::Denied(_)))
    ));
    assert!(matches!(denied_rows.next(), Err(PageError::Closed)));
    assert!(matches!(orders.chunks(0), Err(PageError::ZeroSize)));
    drop(orders.stream());
    assert_eq!(driver.calls().len(), before);

    let permitted = orders
        .under(&permit)
        .query(|o| o.id > 0)
        .select(|o| (o.id, o.tenant))
        .all()
        .unwrap();
    assert_eq!(permitted.len(), 2);
    let permit_call = driver.calls().pop().unwrap();
    assert!(permit_call.has_filter);
    assert!(permit_call.params.contains(&Scalar::I64(9)));
    // `o.id > 0` canonicalizes to `o.id >= 1`
    assert!(permit_call.params.contains(&Scalar::I64(1)));

    let mut rows = orders.stream();
    assert_eq!(rows.next().unwrap().unwrap().id, 1);
    assert_eq!(rows.next().unwrap().unwrap().id, 2);
    assert_eq!(rows.next().unwrap(), None);
    assert!(!driver.calls().pop().unwrap().exact_output_total);

    let mut counted = restricted
        .select(|o| (o.id, o.tenant))
        .with_total()
        .stream();
    assert_eq!(counted.next().unwrap().unwrap().0, 1);
    assert_eq!(counted.total(), Some(2));
    let opened = driver.calls().pop().unwrap();
    assert!(opened.exact_output_total && opened.has_filter);

    // `.explain()` works on `Query`
    let explained = (&orders).query(|o| o.tenant == 7).explain().unwrap();
    assert!(explained.starts_with("MockSync: "));
}

#[test]
fn joins_and_semi_joins_lower_and_enforce_same_database() {
    let driver = MockSyncDriver::new(1, vec![vec![Scalar::I64(10), Scalar::Str("sku-1".into())]]);
    let db = Db::new(driver.clone());
    let orders: Table<'_, _, Order> = db.table();
    let items: Table<'_, _, LineItem> = db.table_named("line_items");

    // `.join(..)`
    let joined = (&orders)
        .join(items.on(|o, i| o.id == i.order_id))
        .select(|o, i| (o.id, i.sku))
        .all()
        .unwrap();
    assert_eq!(joined, vec![(10, "sku-1".to_owned())]);
    let join_call = driver.calls().pop().unwrap();
    assert!(join_call.has_join);
    assert_eq!(join_call.relations, vec!["Order", "line_items"]);

    // `.left_join(..)`
    let left_res = (&orders)
        .left_join(items.on(|o, i| o.id == i.order_id))
        .select(|o, i| (o.id, i.sku))
        .all();
    match left_res {
        Ok(rows) => assert_eq!(rows, vec![(10, Some("sku-1".to_owned()))]),
        Err(StorageError::Eval(EvalError::UnsupportedJoin(_))) => {}
        Err(other) => panic!("unexpected left_join error: {other}"),
    }

    // `.with(..)` semi-join
    let related_driver = MockSyncDriver::new(
        1,
        vec![vec![
            Scalar::I64(10),
            Scalar::I64(7),
            Scalar::Str("ok".into()),
        ]],
    );
    let rdb = Db::new(related_driver.clone());
    let r_orders: Table<'_, _, Order> = rdb.table();
    let r_items: Table<'_, _, LineItem> = rdb.table_named("line_items");
    let has_rows = r_orders
        .with(r_items.on(|o, i| o.id == i.order_id))
        .all()
        .unwrap();
    assert_eq!(has_rows.len(), 1);
    let has_call = related_driver.calls().pop().unwrap();
    assert!(has_call.has_semi_join);
    assert_eq!(has_call.relations, vec!["Order", "line_items"]);

    // Cross-database join & semi-join fail with `DriverBase::cross_database_error`
    let other_db = Db::new(MockSyncDriver::new(2, vec![]));
    let other_items: Table<'_, _, LineItem> = other_db.table();
    let cross_join_err = (&orders)
        .join(other_items.on(|o, i| o.id == i.order_id))
        .count()
        .unwrap_err();
    assert!(cross_join_err.is_refusal());

    let cross_has_err = orders
        .with(other_items.on(|o, i| o.id == i.order_id))
        .exists()
        .unwrap_err();
    assert!(cross_has_err.is_refusal());
}

#[test]
fn async_driver_works_across_borrowed_lifetime() {
    let marker = String::from("borrowed");
    let driver = MockAsyncDriver::new(
        1,
        marker.as_str(),
        vec![vec![
            Scalar::I64(42),
            Scalar::I64(1),
            Scalar::Str("secret".into()),
        ]],
    );
    let db = Db::new(driver.clone());
    assert_eq!(db.driver().tag, "borrowed");
    let orders: Table<'_, _, Order> = db.table();

    let all = block_on_ready((&orders).all()).unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].id, 42);

    let mut rows = orders.with_total().stream();
    assert_eq!(block_on_ready(rows.next()).unwrap().unwrap().id, 42);
    assert_eq!(block_on_ready(rows.next()).unwrap(), None);
    assert_eq!(rows.total(), Some(1));

    let explained = block_on_ready((&orders).query(|o| o.id == 42).explain()).unwrap();
    assert!(explained.starts_with("MockAsync: "));

    let calls = driver.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].kind, "rows");
    assert_eq!(calls[1].kind, "cursor");
    assert!(calls[1].exact_output_total);
    assert_eq!(calls[2].kind, "explain");
}

#[test]
fn scoped_and_permitted_datasets_seal_predicates_ahead_of_stages_and_joins() {
    #[guard]
    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct CostLine {
        id: i64,
        order_id: i64,
        sku: String,
        #[guard(class = "fin.cost")]
        unit_cost: i64,
    }

    struct DenyClassified;
    impl GuardContributor<()> for DenyClassified {
        fn check_column(
            &self,
            column: &ColumnDef,
            _usage: ColumnUsage,
            _ctx: &(),
        ) -> AccessDecision {
            if column.note("guard", "class").is_some() {
                AccessDecision::Deny("classified".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }

    let driver = MockSyncDriver::new(1, vec![vec![Scalar::I64(10), Scalar::Str("sku-1".into())]]);
    let db = Db::new(driver.clone());
    let orders: Table<'_, _, Order> = db.table();
    let lines: Table<'_, _, CostLine> = db.table();

    let guard = Guard::allow_unclassified().with(DenyClassified);

    // 1. Boundary `.under(..)` on base datasets refuses classified columns
    //    before hitting the driver, and seals mandatory predicates once per distinct grant.
    let denied_line = lines
        .under(&guard.on(&()))
        .query(|l| l.unit_cost > 0)
        .count();
    assert!(matches!(
        denied_line,
        Err(GuardedError::Denied(ref d)) if d.field == "unit_cost" && d.usage == ColumnUsage::Filter
    ));
    assert!(driver.calls().is_empty());

    let order_permit = Permit::new(Order::rule(|o| o.tenant == 42), guard.clone(), ());
    let narrowed = order_permit.and(&Permit::from(Order::rule(|o| o.id >= 5)));
    let permitted = orders.under(&order_permit).under(&narrowed);
    let ids: Vec<i64> = (&permitted).select(|o| o.id).all().unwrap();
    assert_eq!(ids, vec![10]);
    let call = driver.calls().pop().unwrap();
    assert_eq!(
        call.params
            .iter()
            .filter(|p| **p == Scalar::I64(42))
            .count(),
        1,
        "narrowing a permit must not duplicate its inherited mandatory predicate"
    );
    assert!(call.params.contains(&Scalar::I64(5)));

    // 2. Multi-relation joins and semi-joins compose row-scoped datasets natively (`scoped` / `row_scope`).
    let driver2 = MockSyncDriver::new(1, vec![vec![Scalar::I64(10), Scalar::Str("sku-1".into())]]);
    let db2 = Db::new(driver2.clone());
    let s_orders = db2
        .table::<Order>()
        .under(&Order::rule(|o| o.tenant == 42 && o.id >= 5));
    let s_lines = db2.table::<CostLine>().scoped(|l| l.id > 0);
    let joined = (&s_orders)
        .join(s_lines.on(|o, l| o.id == l.order_id))
        .select(|o, l| (o.id, l.sku))
        .all()
        .unwrap();
    assert_eq!(joined, vec![(10, "sku-1".to_owned())]);
    let call2 = driver2.calls().pop().unwrap();
    assert!(call2.has_join);
    assert!(call2.params.contains(&Scalar::I64(42)));
    assert!(call2.params.contains(&Scalar::I64(5)));
}
