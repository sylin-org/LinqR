//! Runs against a real `mongod`. The server is taken from `LINQR_TEST_MONGODB_URI`, or from
//! `127.0.0.1:27017` if something listens there. Without one, each test prints a notice and
//! passes; `cargo test -p linqr-mongodb --test live -- --ignored` fails instead.

use linqr_storage::*;
use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_conformance::*;
use linqr_mongodb::*;

/// The adapter's reason, when the error is a refused value.
fn refused(error: &StorageError) -> Option<&MongoRefusal> {
    matches!(error, StorageError::Value(_)).then(|| error.reason::<MongoRefusal>()).flatten()
}
use mongodb::bson::{doc, Document};
use std::future::Future;

use live::{database, Scratch};

/// The adapter the conformance kit drives: a fresh collection per case.
#[derive(Clone)]
struct MongoTarget(&'static mongodb::sync::Database);

impl ConformanceTarget for MongoTarget {
    const NAME: &'static str = "linqr-mongodb";

    fn execute_rows<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<T>, StorageError> {
        Scratch::seeded(self.0, seed)?.0.exec_rows(&MongoCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }
    fn execute_count<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<usize, StorageError> {
        Scratch::seeded(self.0, seed)?.0.exec_count(&MongoCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }
    fn execute_exists<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<bool, StorageError> {
        Scratch::seeded(self.0, seed)?.0.exec_exists(&MongoCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }
}

#[test]
#[ignore = "fails when no MongoDB server is reachable; run with --ignored to enforce the live suite"]
fn a_mongodb_server_is_reachable() {
    let uri = live::discover_uri()
        .unwrap_or_else(|| panic!("no MongoDB at {} and {} is not set", live::LOCAL_URI, live::URI_ENV));
    live::scratch_database(&uri).unwrap_or_else(|why| panic!("MongoDB at {uri} is unusable: {why}"));
}

#[test]
fn mongodb_is_certified_and_every_mutant_wrapped_around_it_is_caught() {
    let Some(db) = database() else { return };
    let report = certify(&MongoTarget(db)).unwrap_or_else(|why| panic!("{why}"));
    // The server orders binary data by length before content, and its dates hold milliseconds;
    // the adapter refuses that sort and those instants.
    let refused = [CapabilityTag::BytesOrder, CapabilityTag::SubMillisecondTimestamps];
    let expected: Vec<CapabilityTag> = CapabilityTag::ALL.iter().copied().filter(|c| !refused.contains(c)).collect();
    assert_eq!(report.verified_capabilities.iter().copied().collect::<Vec<_>>(), expected, "{:#?}", report.outcomes);
}

fn product(id: u64, tenant_id: u64, name: &str, price: i64, discount: Option<i64>, tag: Option<&str>) -> Product {
    Product {
        id,
        tenant_id,
        name: name.into(),
        category: "GPU".into(),
        available: true,
        featured: id % 2 == 0,
        adult_only: false,
        tier: Tier::ALL[(id % 3) as usize],
        price,
        discount,
        tag: tag.map(str::to_owned),
    }
}

fn catalog() -> Vec<Product> {
    vec![
        product(1, 1, "Alpha", 100, Some(10), Some("INTERNAL")),
        product(2, 2, "$name", 900, None, None),
        product(3, 1, "a.b*c", 300, Some(70), Some("VIP")),
        product(4, 2, "Alpha Two", 50, Some(0), Some("INTERNAL")),
        product(5, 1, "Zeta", 700, None, None),
        product(6, 2, "a\0b", 20, Some(60), Some("VIP")),
    ]
}

fn block_on<F: std::future::IntoFuture>(f: F) -> F::Output {
    struct Noop;
    impl std::task::Wake for Noop {
        fn wake(self: std::sync::Arc<Self>) {}
    }
    // The handles' futures are ready on first poll.
    let mut f = std::pin::pin!(f.into_future());
    let waker = std::task::Waker::from(std::sync::Arc::new(Noop));
    match f.as_mut().poll(&mut std::task::Context::from_waker(&waker)) {
        std::task::Poll::Ready(v) => v,
        std::task::Poll::Pending => panic!("a provider future is ready immediately"),
    }
}

#[test]
fn a_scoped_collection_cannot_see_or_reach_another_tenant() {
    let Some(db) = database() else { return };
    let all = Scratch::seeded(db, &catalog()).unwrap();
    let tenant = all.0.scoped(|p| p.tenant_id == 1u64);
    let ids = |rows: Vec<Product>| rows.into_iter().map(|p| p.id).collect::<Vec<_>>();

    let everything: Vec<Product> = block_on(tenant.order_by(|p| p.id)).unwrap();
    assert_eq!(ids(everything), [1, 3, 5]);

    // A caller's own predicate cannot widen the scope, whatever it says about the tenant.
    let widened: Vec<Product> = block_on(tenant.query(|p| p.tenant_id == 2u64 || p.price > 0).order_by(|p| p.id)).unwrap();
    assert_eq!(ids(widened), [1, 3, 5]);

    // The scope is applied before the window: the cheapest two of tenant 1, not of the collection.
    let cheapest: Vec<Product> = block_on(tenant.order_by(|p| p.price).take(2)).unwrap();
    assert_eq!(ids(cheapest), [1, 3]);
    let after_window: Vec<Product> = block_on(tenant.order_by(|p| p.price).take(2).query(q!(|p| p.price > 100))).unwrap();
    assert_eq!(ids(after_window), [3]);

    assert_eq!(block_on(tenant.query(|p| p.price > 0).count()).unwrap(), 3);
    assert!(!block_on(tenant.query(|p| p.id == 2u64).exists()).unwrap());
    assert_eq!(block_on(all.0.query(|p| p.price > 0).count()).unwrap(), 6);

    // The pipeline starts with the scope, ahead of everything the caller wrote.
    let scope = Product::plan().query(|p| p.tenant_id == 1u64);
    let user = Product::plan().order_by(|p| p.price).take(2);
    let (tpl, params) = lower_to_physical(Some(&scope), &user, TerminalDemand::Rows(ProjectionShape::AllEntityColumns));
    let pipeline = MongoCompiler::compile(&tpl).unwrap().bind(&params).unwrap();
    assert_eq!(pipeline[0], doc! { "$match": { "tenant_id": { "$eq": 1i64 } } });
}

#[test]
fn nulls_parameters_and_text_behave_as_rust_values_on_the_server() {
    let Some(db) = database() else { return };
    let c = Scratch::seeded(db, &catalog()).unwrap();
    let c = &c.0;
    let ids = |q: Result<Vec<Product>, StorageError>| q.unwrap().into_iter().map(|p| p.id).collect::<Vec<_>>();
    macro_rules! run {
        ($q:expr) => {
            ids(block_on($q.order_by(|p| p.id)))
        };
    }

    // Two-valued comparisons, through query operators and through `$expr`.
    // The public frontends do not write an ordered comparison on an `Option`, but the template
    // can hold one, so these two are built node by node.
    let compare = |right: ExprNode, params: &[Scalar]| {
        let schema = Product::schema();
        let typed = |op: ExprNode, ty: ValueType| TypedNode { ty, op };
        let right_ty = match right {
            ExprNode::Field(f) => schema.col(f).value_type(),
            _ => ValueType::of(ValueKind::I64, false),
        };
        let tpl = PhysicalTemplate {
            schema,
            nodes: vec![
                typed(ExprNode::Field(Product::F_DISCOUNT), schema.col(Product::F_DISCOUNT).value_type()),
                typed(right, right_ty),
                typed(ExprNode::Cmp(CmpOp::Lt, ExprId(0), ExprId(1)), ValueType::BOOL),
            ],
            param_kinds: params.iter().map(Scalar::kind).collect(),
            blocks: vec![QueryBlock { filter: Some(ExprId(2)), ordering: PhysicalOrdering::Unordered, window: PhysicalWindow::Unbounded }],
            demand: TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        };
        let mut got = ids(c.exec_rows(&MongoCompiler::compile(&tpl).unwrap(), params));
        got.sort_unstable();
        got
    };
    assert_eq!(compare(ExprNode::Param(ParamId(0)), &[Scalar::I64(50)]), [1, 4], "a null discount is not below 50");
    assert_eq!(compare(ExprNode::Field(Product::F_PRICE), &[]), [1, 3, 4], "nor below the price, inside $expr");

    // Two-valued comparisons as the frontends write them.
    assert_eq!(run!(c.query(|p| p.discount.unwrap_or(1000) < 50)), [1, 4]);
    assert_eq!(run!(c.query(|p| p.discount != Some(10))), [2, 3, 4, 5, 6], "Option inequality counts None");
    assert_eq!(run!(c.query(|p| p.tag != Some("INTERNAL"))), [2, 3, 5, 6], "Option inequality counts None");
    assert_eq!(run!(c.query(|p| p.tag == None::<&str>)), [2, 5]);
    assert_eq!(run!(c.query(|p| p.price - p.discount.unwrap_or(0) >= 600)), [2, 5]);
    assert_eq!(run!(c.query(|p| p.price / 7 == 14)), [1], "integer division truncates");

    // Null ordering: first ascending, last descending.
    let by_discount: Vec<Product> = block_on(c.order_by(|p| (p.discount, p.id))).unwrap();
    assert_eq!(ids(Ok(by_discount)), [2, 5, 4, 1, 6, 3]);
    let by_discount_desc: Vec<Product> = block_on(c.order_by(|p| ((p.discount, SortDir::Desc), p.id))).unwrap();
    assert_eq!(ids(Ok(by_discount_desc)), [3, 6, 1, 4, 2, 5]);

    // A string parameter that looks like a field path or a pattern is still a string.
    assert_eq!(run!(c.query(|p| p.name == "$name")), [2]);
    assert_eq!(run!(c.query(|p| p.name.trim() == "$name")), [2], "inside $expr a bare \"$name\" would be a path");
    assert_eq!(run!(c.query(|p| p.name.starts_with("a.b*"))), [3], "regex metacharacters are escaped");
    assert_eq!(run!(c.query(|p| p.name.starts_with("Alpha"))), [1, 4]);
    assert_eq!(run!(c.query(|p| p.name.trim().starts_with("$na"))), [2]);
    assert_eq!(run!(c.query(|p| p.name.starts_with(""))), [1, 2, 3, 4, 5, 6]);

    // Text lengths and an embedded NUL in a stored string.
    assert_eq!(run!(c.query(|p| p.name.len() == 3usize)), [6], "\"a\\0b\" is three bytes on the server");
    assert_eq!(run!(c.query(|p| p.name.chars().count() == 3usize)), [6]);
    assert_eq!(run!(c.query(|p| p.name == "a\0b")), [6], "a NUL inside a string parameter is compared exactly");
    let stored: Vec<String> = block_on(c.query(|p| p.id == 6u64).select(|p| p.name)).unwrap();
    assert_eq!(stored, ["a\0b"], "and round-trips");

    // A regular expression cannot carry a NUL, so the prefix is refused before it is sent.
    let refused: Result<Vec<Product>, StorageError> = block_on(c.query(|p| p.name.starts_with("a\0")));
    assert!(matches!(refused.as_ref().err().and_then(self::refused), Some(MongoRefusal::EmbeddedNul { .. })), "{refused:?}");

    // BSON integers are signed 64-bit.
    let too_big: Result<Vec<Product>, StorageError> = block_on(c.query(|p| p.id == u64::MAX));
    assert!(matches!(too_big.as_ref().err().and_then(self::refused), Some(MongoRefusal::UnsignedOverflow { .. })), "{too_big:?}");
    let mut unstorable = catalog();
    unstorable[0].id = u64::MAX;
    assert!(matches!(
        Scratch::seeded(db, &unstorable).err().as_ref().and_then(self::refused),
        Some(MongoRefusal::UnsignedOverflow { value: u64::MAX })
    ));

    // Projections, containers and scalar terminals.
    let cheap: std::collections::BTreeMap<u64, i64> =
        block_on(c.query(|p| p.price < 200).select(|p| (p.id, p.price))).unwrap();
    assert_eq!(cheap.into_iter().collect::<Vec<_>>(), [(1, 100), (4, 50), (6, 20)]);
    let first: Option<Product> = block_on(c.order_by(|p| (p.tier, SortDir::Desc))).unwrap();
    assert_eq!(first.map(|p| p.id), Some(2), "Vip is the highest tier; id breaks the tie");
    assert_eq!(block_on(c.take(0).count()).unwrap(), 0);
    assert_eq!(block_on(c.skip(4).count()).unwrap(), 2);

    // A detached plan runs here as it does on a slice.
    let spec = Product::plan().query(|p| p.discount.is_some()).order_by(|p| (p.price, SortDir::Desc)).take(2);
    let from_server: Vec<Product> = block_on(c.apply(&spec)).unwrap();
    let local = catalog();
    let from_slice: Vec<&Product> = local.apply(&spec).into();
    assert_eq!(ids(Ok(from_server)), from_slice.iter().map(|p| p.id).collect::<Vec<_>>());
}

/// What the server does with the raw operators, without this crate's lowering in between. Each
/// fact is the reason for one rule in `MongoCompiler`; if a server release changes one, this
/// test says which rule to revisit.
#[test]
fn the_server_behaviours_the_lowering_is_built_around() {
    let Some(db) = database() else { return };
    let c = Scratch::seeded(db, &catalog()).unwrap();
    let raw = c.0.collection();
    let ids = |pipeline: Vec<Document>| -> Result<Vec<i64>, String> {
        let mut pipeline = pipeline;
        pipeline.push(doc! { "$sort": { "_id": 1 } });
        let cursor = raw.aggregate(pipeline).run().map_err(|e| e.to_string())?;
        cursor.map(|d| d.map(|d| d.get_i64("id").unwrap()).map_err(|e| e.to_string())).collect()
    };

    // 1. In `$expr`, null is less than every number; a query operator compares within one type.
    assert_eq!(ids(vec![doc! { "$match": { "$expr": { "$lt": ["$discount", 50] } } }]).unwrap(), [1, 2, 4, 5]);
    assert_eq!(ids(vec![doc! { "$match": { "discount": { "$lt": 50 } } }]).unwrap(), [1, 4]);
    // 2. `$ne` as a query operator matches null.
    assert_eq!(ids(vec![doc! { "$match": { "discount": { "$ne": 10 } } }]).unwrap(), [2, 3, 4, 5, 6]);
    // 3. A string starting with `$` is a field path inside `$expr`.
    assert_eq!(ids(vec![doc! { "$match": { "$expr": { "$eq": ["$name", "$name"] } } }]).unwrap().len(), 6);
    assert_eq!(ids(vec![doc! { "$match": { "$expr": { "$eq": ["$name", { "$literal": "$name" }] } } }]).unwrap(), [2]);
    // 4. `$limit` refuses zero, and `$sort` refuses an expression as a key.
    assert!(ids(vec![doc! { "$limit": 0 }]).is_err());
    assert!(raw.aggregate(vec![doc! { "$sort": { "k": { "$strLenCP": "$name" } } }]).run().is_err());
    // 5. The length operators raise an error on null.
    assert!(ids(vec![doc! { "$match": { "$expr": { "$gt": [{ "$strLenBytes": "$tag" }, 0] } } }]).is_err());
    // 6. Sorting puts null first ascending.
    let by_discount = raw.aggregate(vec![doc! { "$sort": { "discount": 1, "_id": 1 } }]).run().unwrap();
    let order: Vec<i64> = by_discount.map(|d| d.unwrap().get_i64("id").unwrap()).collect();
    assert_eq!(order, [2, 5, 4, 1, 6, 3]);
    // 7. A stored string keeps an embedded NUL: three bytes, three code points.
    let lens = raw
        .aggregate(vec![
            doc! { "$match": { "id": 6 } },
            doc! { "$project": { "b": { "$strLenBytes": "$name" }, "c": { "$strLenCP": "$name" } } },
        ])
        .run()
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!((lens.get_i32("b").unwrap(), lens.get_i32("c").unwrap()), (3, 3));
    // 8. Integer overflow does not fail: the result silently becomes a double.
    let sum = raw
        .aggregate(vec![doc! { "$limit": 1 }, doc! { "$project": { "v": { "$add": [i64::MAX, 1i64] } } }])
        .run()
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert!(sum.get_f64("v").is_ok(), "{sum:?}");
    // 9. `$divide` of two integers is a double, and dividing by zero is an error.
    let quotient = raw
        .aggregate(vec![doc! { "$limit": 1 }, doc! { "$project": { "v": { "$divide": [7i64, 2i64] } } }])
        .run()
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(quotient.get_f64("v").unwrap(), 3.5);
    assert!(ids(vec![doc! { "$match": { "$expr": { "$gt": [{ "$divide": ["$price", 0] }, 0] } } }]).is_err());
}

#[test]
fn arithmetic_at_the_limits_is_an_error_or_a_recorded_gap() {
    let Some(db) = database() else { return };
    let c = Scratch::seeded(db, &catalog()).unwrap();
    let c = &c.0;

    // Division by zero is an error here as in the reference evaluator (the server raises it).
    let by_zero: Result<Vec<Product>, StorageError> = block_on(c.query(|p| p.price / 0 > 0));
    assert!(matches!(by_zero, Err(StorageError::Engine(_))), "{by_zero:?}");

    // Overflow is not: the server continues in floating point. A projected overflow is refused
    // when the row is decoded, because a double is not an integer column value.
    let overflow: Result<Vec<i64>, StorageError> = block_on(c.select(|p| p.price + i64::MAX));
    assert!(matches!(overflow, Err(StorageError::Engine(_))), "{overflow:?}");
    // Inside a predicate it is not detected. The reference evaluator reports an error here.
    let undetected: Result<Vec<Product>, StorageError> = block_on(c.query(|p| p.price + i64::MAX > 0));
    assert_eq!(undetected.map(|rows| rows.len()).ok(), Some(6), "known gap: see docs/ROADMAP.md");
}
