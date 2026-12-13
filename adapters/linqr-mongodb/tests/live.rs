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

use live::{database, Scratch};

#[path = "live/watch.rs"]
mod watch;
#[path = "live/summary.rs"]
mod summary;
#[path = "live/relationships.rs"]
mod relationships;
#[path = "live/interop.rs"]
mod interop;

/// Certification runs cases sequentially. The entire run, including its mutants,
/// shares one pair of collections. Separate tests have their own fixtures.
struct MongoTarget {
    left: live::Fixture,
    right: live::Fixture,
}

impl ConformanceTarget for MongoTarget {
    const NAME: &'static str = "linqr-mongodb";

    fn execute_rows<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<T>, StorageError> {
        self.left.load(seed)?.exec_rows(&MongoCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }
    fn execute_aggregate<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<Scalar>, StorageError> {
        self.left.load(seed)?.exec_aggregate(&MongoCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }
    fn execute_projected<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<Vec<Scalar>>, StorageError> {
        self.left.load(seed)?.exec_projected(&MongoCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }
    fn execute_count<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<usize, StorageError> {
        self.left.load(seed)?.exec_count(&MongoCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }
    fn execute_exists<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<bool, StorageError> {
        self.left.load(seed)?.exec_exists(&MongoCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }
    fn execute_multi_projected<L: TckEntity, R: TckEntity>(
        &self,
        left_seed: &[L],
        right_seed: &[R],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let art = MongoCompiler::compile(tpl).map_err(StorageError::unsupported)?;
        let left = self.left.load(left_seed)?;
        let right = self.right.load(right_seed)?;
        let slots = relation_slot_count(tpl);
        let mut relations = Vec::with_capacity(slots);
        relations.push(left.collection().name().to_owned());
        for _ in 1..slots {
            relations.push(right.collection().name().to_owned());
        }
        left.exec_multi_projected(&art, params, &relations)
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
    let db = MongoDatabase::new(db.clone());
    let target = MongoTarget { left: live::Fixture::new(&db), right: live::Fixture::new(&db) };
    let report = certify(&target).unwrap_or_else(|why| panic!("{why}"));
    // The server orders binary data by length before content, and its dates hold milliseconds;
    // the adapter refuses that sort and those instants.
    let refused = [
        CapabilityTag::BytesOrder,
        CapabilityTag::SubMillisecondTimestamps,
        CapabilityTag::ExactDecimalDivision,
        CapabilityTag::TextPattern,
    ];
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

#[test]
fn a_scoped_collection_cannot_see_or_reach_another_tenant() {
    let Some(db) = database() else { return };
    let all = Scratch::seeded(db, &catalog()).unwrap();
    let tenant = all.0.scoped(|p| p.tenant_id == 1u64);
    let ids = |rows: Vec<Product>| rows.into_iter().map(|p| p.id).collect::<Vec<_>>();

    let everything: Vec<Product> = tenant.order_by(|p| p.id).to_vec().unwrap();
    assert_eq!(ids(everything), [1, 3, 5]);

    // A caller's own predicate cannot widen the scope, whatever it says about the tenant.
    let widened: Vec<Product> = tenant.query(|p| p.tenant_id == 2u64 || p.price > 0).order_by(|p| p.id).to_vec().unwrap();
    assert_eq!(ids(widened), [1, 3, 5]);

    // The scope is applied before the window: the cheapest two of tenant 1, not of the collection.
    let cheapest: Vec<Product> = tenant.order_by(|p| p.price).take(2).to_vec().unwrap();
    assert_eq!(ids(cheapest), [1, 3]);
    let after_window: Vec<Product> = tenant.order_by(|p| p.price).take(2).query(q!(|p| p.price > 100)).to_vec().unwrap();
    assert_eq!(ids(after_window), [3]);

    assert_eq!(tenant.query(|p| p.price > 0).count().unwrap(), 3);
    assert!(!tenant.query(|p| p.id == 2u64).exists().unwrap());
    assert_eq!(all.0.query(|p| p.price > 0).count().unwrap(), 6);

    // The pipeline starts with the scope, ahead of everything the caller wrote.
    let scope = Product::plan().query(|p| p.tenant_id == 1u64);
    let user = Product::plan().order_by(|p| p.price).take(2);
    let (tpl, params) = lower_to_physical(Some(&scope), &user, TerminalDemand::Rows(ProjectionShape::AllEntityColumns)).unwrap();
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
            ids($q.order_by(|p| p.id).to_vec())
        };
    }

    // Two-valued comparisons, through query operators and through `$expr`.
    // The public frontends do not write an ordered comparison on an `Option`, but the template
    // can hold one, so these two are built node by node.
    let compare = |right: ExprNode, params: &[Scalar]| {
        let schema = Product::schema();
        let typed = |op: ExprNode, ty: ValueType| TypedNode { ty, op, effects: Default::default() };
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
            join: None,
            groups: Vec::new(),
            projection_checks: Vec::new(),
            blocks: vec![QueryBlock { requires_input: false, filter: Some(ExprId(2)), order_checks: Vec::new(), semi_joins: Vec::new(), ordering: PhysicalOrdering::Unordered, window: PhysicalWindow::Unbounded }],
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
    let by_discount: Vec<Product> = c.order_by(|p| (p.discount, p.id)).to_vec().unwrap();
    assert_eq!(ids(Ok(by_discount)), [2, 5, 4, 1, 6, 3]);
    let by_discount_desc: Vec<Product> = c.order_by(|p| ((p.discount, SortDir::Desc), p.id)).to_vec().unwrap();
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
    let stored: Vec<String> = c.query(|p| p.id == 6u64).select(|p| p.name).to_vec().unwrap();
    assert_eq!(stored, ["a\0b"], "and round-trips");

    // A regular expression cannot carry a NUL, so the prefix is refused before it is sent.
    let refused: Result<Vec<Product>, StorageError> = c.query(|p| p.name.starts_with("a\0")).to_vec();
    assert!(matches!(refused.as_ref().err().and_then(self::refused), Some(MongoRefusal::EmbeddedNul { .. })), "{refused:?}");

    // BSON integers are signed 64-bit.
    let too_big: Result<Vec<Product>, StorageError> = c.query(|p| p.id == u64::MAX).to_vec();
    assert!(matches!(too_big.as_ref().err().and_then(self::refused), Some(MongoRefusal::UnsignedOverflow { .. })), "{too_big:?}");
    let mut unstorable = catalog();
    unstorable[0].id = u64::MAX;
    assert!(matches!(
        Scratch::seeded(db, &unstorable).err().as_ref().and_then(self::refused),
        Some(MongoRefusal::UnsignedOverflow { value: u64::MAX })
    ));

    // Projections, containers and scalar terminals.
    let cheap: std::collections::BTreeMap<u64, i64> =
        c.query(|p| p.price < 200).select(|p| (p.id, p.price)).collect_into().unwrap();
    assert_eq!(cheap.into_iter().collect::<Vec<_>>(), [(1, 100), (4, 50), (6, 20)]);
    let first: Option<Product> = c.order_by(|p| (p.tier, SortDir::Desc)).first().unwrap();
    assert_eq!(first.map(|p| p.id), Some(2), "Vip is the highest tier; id breaks the tie");
    assert_eq!(c.take(0).count().unwrap(), 0);
    assert_eq!(c.skip(4).count().unwrap(), 2);

    // A detached plan runs here as it does on a slice.
    let spec = Product::plan().query(|p| p.discount.is_some()).order_by(|p| (p.price, SortDir::Desc)).take(2);
    let from_server: Vec<Product> = c.apply(&spec).to_vec().unwrap();
    let local = catalog();
    let from_slice: Vec<&Product> = local.apply(&spec).to_vec().unwrap();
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
fn checked_integer_arithmetic_at_the_limits_reports_evaluation_errors() {
    let Some(db) = database() else { return };
    let c = Scratch::seeded(db, &catalog()).unwrap();
    let c = &c.0;

    let by_zero: Result<Vec<Product>, StorageError> = c.query(|p| p.price / 0 > 0).to_vec();
    assert!(matches!(by_zero, Err(StorageError::Eval(EvalError::DivisionByZero))), "{by_zero:?}");

    let overflow: Result<Vec<i64>, StorageError> = c.select(|p| p.price + i64::MAX).to_vec();
    assert!(matches!(overflow, Err(StorageError::Eval(EvalError::ArithmeticOverflow))), "{overflow:?}");
    let overflow: Result<Vec<Product>, StorageError> = c.query(|p| p.price + i64::MAX > 0).to_vec();
    assert!(matches!(overflow, Err(StorageError::Eval(EvalError::ArithmeticOverflow))), "{overflow:?}");

    let limits = Scratch::seeded(db, &[i64::MIN, i64::MAX]).unwrap();
    let quotient: Vec<i64> = limits.0.order_by(|v| *v).select(|v| *v / 3).to_vec().unwrap();
    assert_eq!(quotient, [i64::MIN / 3, i64::MAX / 3]);
    let overflow: Result<Vec<i64>, StorageError> = limits.0.select(q!(|v| *v / -1)).to_vec();
    assert!(matches!(overflow, Err(StorageError::Eval(EvalError::ArithmeticOverflow))), "{overflow:?}");
}

#[test]
fn compact_filters_bind_current_values_and_preserve_scope_on_saved_sums() -> Result<(), StorageError> {
    let Some(db) = database() else { return Ok(()) };
    #[derive(Queryable)]
    struct Ticket { tenant: u64, score: i64, points: i64 }
    let scratch = Scratch::seeded(db, &[
        Ticket { tenant: 1, score: 1, points: 4 },
        Ticket { tenant: 1, score: 5, points: 7 },
        Ticket { tenant: 1, score: 9, points: -2 },
        Ticket { tenant: 2, score: 15, points: 1000 },
    ])?;
    let all = &scratch.0;
    let tenant = all.scoped(q!(|t| t.tenant == 1u64));
    let plan = |floor: i64| Ticket::plan().query(q!(|t| t.score >= floor));
    let saved = plan(6);
    let checked = |floor: i64| tenant.query(q!(|t| t.score >= floor)).sum(q!(|t| t.points));
    let native = |floor: i64| {
        all.collection().aggregate([
            doc! { "$match": { "tenant": 1i64, "score": { "$gte": floor } } },
            doc! { "$group": { "_id": null, "total": { "$sum": "$points" } } },
        ]).run().unwrap().next().transpose().unwrap().map_or(0, |d| d.get_i64("total").unwrap())
    };
    // At 10 the only match belongs to the other tenant.
    for (floor, scoped_total, all_total) in [(6, -2, 998), (1, 9, 1009), (10, 0, 1000), (6, -2, 998)] {
        let filter = plan(floor);
        assert_eq!(native(floor), scoped_total);
        assert_eq!(checked(floor)?, scoped_total);
        assert_eq!(tenant.apply(&filter).sum(q!(|t| t.points))?, scoped_total);
        assert_eq!(all.apply(&filter).sum(q!(|t| t.points))?, all_total);
        assert_eq!(tenant.apply(&filter).exists()?, floor < 10);
    }
    assert_eq!(tenant.apply(&saved).sum(q!(|t| t.points))?, -2);
    all.insert_ordered(&[Ticket { tenant: 1, score: 7, points: 12 }])?;
    assert_eq!(native(6), 10);
    assert_eq!(checked(6)?, 10);
    assert_eq!(tenant.apply(&saved).sum(q!(|t| t.points))?, 10);
    assert_eq!(all.apply(&saved).sum(q!(|t| t.points))?, 1010);
    Ok(())
}

#[test]
fn checked_sums_match_vec_including_intermediate_errors() -> Result<(), StorageError> {
    let Some(db) = database() else { return Ok(()) };
    #[derive(Queryable)]
    struct Ticket { open: bool, points: Option<i64>, tenant: u64 }
    let tickets = vec![
        Ticket { open: true, points: Some(5), tenant: 1 },
        Ticket { open: false, points: Some(30), tenant: 1 },
        Ticket { open: true, points: None, tenant: 1 },
        Ticket { open: true, points: Some(-2), tenant: 1 },
        Ticket { open: true, points: Some(20), tenant: 2 },
    ];
    let scratch = Scratch::seeded(db, &tickets)?;
    let c = &scratch.0;
    assert_eq!(c.query(|t| t.open).sum(|t| t.points)?, tickets.query(|t| t.open).sum(|t| t.points)?);
    assert_eq!(c.scoped(|t| t.tenant == 1).query(q!(|t| t.open)).sum(q!(|t| t.points))?, 3);
    assert_eq!(c.query(|t| t.points == None).sum(|t| t.points)?, 0);
    assert_eq!(c.take(0).sum(|t| t.points)?, 0);
    c.collection().update_one(doc! { "_id": 2 }, doc! { "$unset": { "points": "" } }).run().unwrap();
    assert_eq!(c.query(|t| t.open).sum(|t| t.points)?, 23);
    let absent: Option<i64> = None;
    assert_eq!(c.sum(q!(|t| if t.open { absent } else { absent }))?, 0);
    let sorted = Ticket::plan().order_by(|t| t.points.desc()).skip(1).take(2).select(|t| t.points);
    assert_eq!(c.apply(&sorted).sum(|p| *p)?, tickets.apply(&sorted).sum(|p| *p)?);

    // Reuse the compiled query shape while the tenant parameter and persisted data change.
    let for_tenant = |tenant| c.query(|t| t.open && t.tenant == tenant).sum(|t| t.points);
    assert_eq!(for_tenant(1)?, 3);
    assert_eq!(for_tenant(2)?, 20);
    c.collection().update_one(doc! { "_id": 0 }, doc! { "$set": { "points": 7i64 } }).run().unwrap();
    assert_eq!(for_tenant(1)?, 5);

    let ints = vec![i64::MAX, 1, -1];
    let signed = Scratch::seeded(db, &ints)?;
    assert!(matches!(signed.0.sum(|v| *v), Err(StorageError::Eval(EvalError::ArithmeticOverflow))));
    assert_eq!(signed.0.order_by(|v| *v).sum(|v| *v)?, i64::MAX);
    assert_eq!(signed.0.take(1).sum(q!(|v| *v / 3))?, i64::MAX / 3);
    assert!(matches!(signed.0.sum(q!(|v| (*v + 1) - 1)), Err(StorageError::Eval(EvalError::ArithmeticOverflow))));
    assert!(matches!(signed.0.sum(q!(|v| *v / 0)), Err(StorageError::Eval(EvalError::DivisionByZero))));

    // The expression and the accumulator fail in input order. A later zero divisor
    // cannot mask an earlier overflowing sum. A short-circuited divisor is never read.
    let inputs = vec![i64::MAX, 1, 0];
    let mixed = Scratch::seeded(db, &inputs)?;
    assert!(matches!(mixed.0.sum(q!(|n| if *n == 0 { 1 / *n } else { *n })),
        Err(StorageError::Eval(EvalError::ArithmeticOverflow))));
    assert_eq!(mixed.0.query(q!(|n| *n == 0 || 1 / *n >= 0))
        .sum(q!(|n| if *n == 0 { 0i64 } else { 1i64 }))?, 2);
    // MAX + 1 fails on the second match. Reversing the order puts division
    // by zero first. The server and the borrowed collection must agree.
    for (plan, expected) in [
        (i64::plan().order_by(|n| n.desc()), EvalError::ArithmeticOverflow),
        (i64::plan().order_by(|n| *n), EvalError::DivisionByZero),
    ] {
        let sum = plan.query(q!(|n| 1 / *n >= 0)).sum(|n| *n);
        assert_eq!(inputs.run(&sum), Err(expected.clone()));
        let actual = mixed.0.run(&sum);
        assert!(matches!(&actual, Err(StorageError::Eval(error)) if *error == expected), "{actual:?}");
    }

    let unsigned = Scratch::seeded(db, &[i64::MAX as u64, i64::MAX as u64, 1, 1])?;
    assert_eq!(unsigned.0.take(3).sum(|v| *v)?, u64::MAX);
    assert!(matches!(unsigned.0.sum(|v| *v), Err(StorageError::Eval(EvalError::ArithmeticOverflow))));

    let floats = vec![1.0e16, 1.0, -1.0e16, f64::MAX, f64::MAX];
    let fp = Scratch::seeded(db, &floats)?;
    assert_eq!(fp.0.take(3).sum(|v| *v)?, floats.take(3).sum(|v| *v)?);
    assert!(matches!(fp.0.sum(|v| *v), Err(StorageError::Eval(EvalError::ArithmeticOverflow))));
    Ok(())
}

#[test]
fn paid_order_sum_and_chaining_execute_on_mongodb() -> Result<(), StorageError> {
    let Some(db) = database() else { return Ok(()) };
    let binding = MongoDatabase::new(db.clone());
    #[derive(Queryable, PartialEq)]
    enum Status { Paid, Pending }
    #[derive(Queryable)]
    struct Order { id: i64, tenant: i64, status: Status }
    #[derive(Queryable)]
    struct Item { order_id: i64, tenant: i64, item_value: i64, item_count: i64 }
    #[derive(Queryable)]
    struct Product { id: i64 }

    let order_rows = vec![
        Order { id: 1, tenant: 2, status: Status::Paid },
        Order { id: 1, tenant: 1, status: Status::Paid },
        Order { id: 2, tenant: 1, status: Status::Pending },
        Order { id: 3, tenant: 1, status: Status::Paid },
    ];
    let item_rows = vec![
        Item { order_id: 1, tenant: 2, item_value: i64::MAX, item_count: 2 },
        Item { order_id: 1, tenant: 1, item_value: 10, item_count: 2 },
        Item { order_id: 1, tenant: 1, item_value: 5, item_count: 3 },
        Item { order_id: 2, tenant: 1, item_value: 100, item_count: 1 },
        Item { order_id: 99, tenant: 1, item_value: 50, item_count: 1 },
    ];
    let left = Scratch::seeded(db, &order_rows)?;
    let right = Scratch::seeded(db, &item_rows)?;
    let product = Scratch::seeded(db, &[Product { id: 10 }, Product { id: 5 }])?;
    let orders: MongoCollection<Order> = binding.collection(left.0.collection().name());
    let items: MongoCollection<Item> = binding.collection(right.0.collection().name());
    let products: MongoCollection<Product> = binding.collection(product.0.collection().name());
    let visible_orders = orders.scoped(|o| o.tenant == 1);
    let visible_items = items.scoped(|i| i.tenant == 1);
    let total = || visible_orders.query(|o| o.status == Status::Paid)
        .join(visible_items.on(|o, i| o.id == i.order_id))
        .sum(|_, i| i.item_value * i.item_count);
    let local = order_rows.query(|o| o.tenant == 1 && o.status == Status::Paid)
        .join(item_rows.query(|i| i.tenant == 1).on(|o, i| o.id == i.order_id))
        .sum(|_, i| i.item_value * i.item_count)?;
    assert_eq!(local, 35);
    assert_eq!(total()?, local);
    assert_eq!(visible_orders.query(|o| o.status == Status::Paid)
        .join(visible_items.take(2).on(|o, i| o.id == i.order_id))
        .sum(|_, i| i.item_value * i.item_count)?, 35);
    assert_eq!(visible_orders.query(|o| o.status == Status::Pending)
        .join(visible_items.take(2).on(|o, i| o.id == i.order_id))
        .sum(|_, i| i.item_value * i.item_count)?, 0);
    assert_eq!(visible_orders.take(0)
        .join(visible_items.on(|o, i| o.id == i.order_id))
        .sum(|_, i| i.item_value * i.item_count)?, 0);
    items.insert_ordered(&[Queryable::duplicate(&item_rows[1])])?;
    assert_eq!(total()?, 55);
    assert_eq!(visible_orders.query(|o| o.status == Status::Paid)
        .join(visible_items.on(|o, i| o.id == i.order_id))
        .join(products.on(|_, i, p| i.item_value == p.id))
        .query(|_, _, p| p.id > 5)
        .sum(|_, i, p| p.id * i.item_count)?, 40);

    assert!(matches!(visible_orders.query(|o| o.status == Status::Paid)
        .join(items.on(|o, i| o.id == i.order_id))
        .sum(|_, i| i.item_value * i.item_count),
        Err(StorageError::Eval(EvalError::ArithmeticOverflow))));
    assert!(matches!(visible_orders.join(right.0.on(|o, i| o.id == i.order_id))
        .sum(|_, i| i.item_value), Err(StorageError::Unsupported(_))));

    let signed_rows = |middle, last| [
        Item { order_id: 1, tenant: 1, item_value: i64::MAX, item_count: 1 },
        Item { order_id: 1, tenant: 1, item_value: middle, item_count: 1 },
        Item { order_id: 1, tenant: 1, item_value: last, item_count: 1 },
    ];
    let overflow = Scratch::seeded(db, &signed_rows(1, -1))?;
    let fits = Scratch::seeded(db, &signed_rows(-1, 1))?;
    let sum_order = |name| {
        let source: MongoCollection<Item> = binding.collection(name);
        visible_orders.join(source.on(|o, i| o.id == i.order_id))
            .sum(|_, i| i.item_value * i.item_count)
    };
    assert!(matches!(sum_order(overflow.0.collection().name()),
        Err(StorageError::Eval(EvalError::ArithmeticOverflow))));
    assert_eq!(sum_order(fits.0.collection().name())?, i64::MAX);
    Ok(())
}

#[test]
fn out_of_range_bson_values_return_engine_error_instead_of_panicking() -> Result<(), StorageError> {
    #[derive(Queryable, Debug)]
    struct NarrowSensor {
        id: i64,
        tiny: i8,
        grade: char,
    }

    let Some(db) = database() else { return Ok(()) };
    let scratch = Scratch::seeded(
        db,
        &[NarrowSensor {
            id: 1,
            tiny: 7,
            grade: 'A',
        }],
    )?;
    scratch
        .0
        .collection()
        .insert_one(doc! {
            "_id": 99_i64,
            "id": 2_i64,
            "tiny": 300_i64,
            "grade": "A",
        })
        .run()
        .map_err(|e| StorageError::engine(e.to_string()))?;

    let err = scratch.0.query(|s| s.id == 2).to_vec().unwrap_err();
    assert!(matches!(err, StorageError::Engine(_)), "{err:?}");
    assert!(err.reason::<linqr::DecodeError>().is_some(), "{err:?}");

    let proj_err = scratch.0.query(|s| s.id == 2).select(|s| s.tiny).to_vec().unwrap_err();
    assert!(matches!(proj_err, StorageError::Engine(_)), "{proj_err:?}");
    assert!(proj_err.reason::<linqr::DecodeError>().is_some(), "{proj_err:?}");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn async_mongo_database_supports_decimal128_joins_semi_joins_grouping_watch_and_paging(
) -> anyhow::Result<()> {
    let Some(uri) = live::discover_uri() else {
        return Ok(());
    };
    let db_name = format!("linqr_test_async_join_{}", std::process::id());
    let async_db = AsyncMongoDatabase::connect(&uri, &db_name).await?;

    let orders_seed = vec![
        LedgerOrder {
            id: 1,
            tenant_id: 7,
            region: "NA".into(),
            customer: "APPROVED: Alpha".into(),
            tier: Tier::Vip,
            tax_rate: linqr::Decimal::new(8, 2),
            credit: Some(linqr::Decimal::new(500, 2)),
        },
        LedgerOrder {
            id: 2,
            tenant_id: 7,
            region: "EU".into(),
            customer: "Beta".into(),
            tier: Tier::Standard,
            tax_rate: linqr::Decimal::new(20, 2),
            credit: None,
        },
        LedgerOrder {
            id: 3,
            tenant_id: 99,
            region: "NA".into(),
            customer: "APPROVED: Other".into(),
            tier: Tier::Vip,
            tax_rate: linqr::Decimal::new(8, 2),
            credit: None,
        },
    ];
    let lines_seed = vec![
        LedgerLine {
            id: 10,
            order_id: 1,
            line_no: 1,
            sku: "PRO-A".into(),
            qty: linqr::Decimal::new(2, 0),
            unit_price: linqr::Decimal::new(12550, 2),
            rebate: None,
        },
        LedgerLine {
            id: 11,
            order_id: 1,
            line_no: 2,
            sku: "PRO-B".into(),
            qty: linqr::Decimal::new(1, 0),
            unit_price: linqr::Decimal::new(4900, 2),
            rebate: None,
        },
        LedgerLine {
            id: 12,
            order_id: 3,
            line_no: 1,
            sku: "PRO-A".into(),
            qty: linqr::Decimal::new(5, 0),
            unit_price: linqr::Decimal::new(10000, 2),
            rebate: None,
        },
    ];

    let orders = async_db.collection::<LedgerOrder>("orders");
    let lines = async_db.collection::<LedgerLine>("lines");
    let _ = orders.collection().drop().await;
    let _ = lines.collection().drop().await;
    orders.insert_ordered(&orders_seed).await?;
    lines.insert_ordered(&lines_seed).await?;

    let t7_orders = orders.scoped(|o| o.tenant_id == 7);
    let ranked = (&t7_orders)
        .query(|o| o.customer.contains_at_least(["APPROVED", ": ", "unlisted"], 2))
        .order_by(|o| o.id).take(2).select(|o| o.id);
    let evidence = ranked.explain().await?;
    assert_eq!(evidence.engine, "MongoDB");
    assert!(evidence.scans_table() || evidence.uses_index(), "{evidence:?}");
    assert!(!format!("{evidence:?}").contains("APPROVED"));
    assert!(ranked.explain().await?.cache_hit);
    let saved = LedgerOrder::plan().query(|o| o.customer.starts_with("APPROVED")).sum(|o| o.id);
    let bounded = LedgerOrder::plan().query(|o| o.id > 0).is_unique();
    assert_eq!((&t7_orders).explain(&bounded).await?.logical, bounded.describe());
    let evidence = (&t7_orders).explain(&saved).await?;
    assert!(evidence.logical.contains("sum(id)"));
    assert!(!format!("{evidence:?}").contains("APPROVED"));
    let expected = (&t7_orders).run(&saved).await?;
    let mut observed = None;
    let delivery = (&t7_orders).observe(&saved).on_each(|v| observed = Some(v)).await?;
    assert_eq!((observed, delivery.yielded), (Some(expected), 1));
    let mut report = None;
    let ids = ranked.on_finish(|r| report = Some(r)).all().await?;
    assert_eq!(ids, [1]);
    let report = report.unwrap();
    assert_eq!(report.progress.yielded, 1);
    assert!(report.opened_after <= report.first_row_after.unwrap());
    assert!(report.first_row_after.unwrap() <= report.elapsed);

    let paired = (&t7_orders)
        .join((&lines).on(|o, l| o.id == l.order_id))
        .select(|o, l| (o.id, l.id));
    assert!(!paired.explain().await?.steps.is_empty());
    assert_eq!(paired.count().await?, 2);


    let joined_total = (&t7_orders)
        .join((&lines).on(|o, l| o.id == l.order_id))
        .sum(|_, l| l.qty * l.unit_price)
        .await?;
    assert_eq!(joined_total, linqr::Decimal::new(300, 0));

    let invalid = (&t7_orders)
        .join((&lines).on(|o, l| o.id < l.order_id))
        .sum(|_, l| l.qty * l.unit_price)
        .await;
    assert!(matches!(
        invalid,
        Err(StorageError::Eval(EvalError::UnsupportedJoin(_)))
    ));

    // Async semi-joins `.with` / `.without`:
    let with_ids: Vec<u64> = (&t7_orders)
        .with((&lines).on(|o, l| o.id == l.order_id))
        .select(|o| o.id)
        .await?;
    assert_eq!(with_ids, vec![1]);
    let without_ids: Vec<u64> = (&t7_orders)
        .without((&lines).on(|o, l| o.id == l.order_id))
        .select(|o| o.id)
        .await?;
    assert_eq!(without_ids, vec![2]);

    for (order_id, expected) in [(1u64, 1), (2, 0)] {
        let related = || {
            (&t7_orders)
                .with((&lines).on(|o, l| o.id == l.order_id))
                .query(|o| o.id == order_id)
        };
        assert_eq!(related().count().await?, expected);
        assert_eq!(related().exists().await?, expected > 0);
    }

    for (order_id, expected) in [(1u64, vec![10u64, 11]), (2, vec![])] {
        let joined = || {
            (&t7_orders)
                .join((&lines).on(|o, l| o.id == l.order_id))
                .query(|o, _| o.id == order_id)
        };
        let rows: Vec<u64> = joined().select(|_, l| l.id).order_by(|id| *id).await?;
        assert_eq!(rows, expected);
        assert_eq!(joined().select(|_, l| l.id).count().await?, expected.len());
        assert_eq!(joined().select(|_, l| l.id).exists().await?, !expected.is_empty());
    }

    // Async projected `.join` -> `.group_by` -> `.select` with `Bson::Decimal128` product sum:
    let rollup: Vec<(String, u64, linqr::Decimal)> = (&t7_orders)
        .join((&lines).query(|l| l.sku.contains("PRO")).on(|o, l| o.id == l.order_id))
        .select(|o, l| (o.region, l.qty * l.unit_price))
        .group_by(|r| r.0)
        .select(|g| (g.key, g.count(), g.sum(|r| r.1)))
        .order_by(|r| r.0)
        .await?;
    assert_eq!(
        rollup,
        vec![("NA".to_owned(), 2, linqr::Decimal::new(300, 0))]
    );

    // Watched & paged async joined stream:
    let mut watched_skus = Vec::new();
    let progress = (&t7_orders)
        .join((&lines).on(|o, l| o.id == l.order_id))
        .select(|_, l| l.sku)
        .order_by(|s| *s)
        .watch()
        .on_each(|s| watched_skus.push(s))
        .await?;
    assert_eq!(progress.yielded, 2);
    assert_eq!(watched_skus, vec!["PRO-A".to_owned(), "PRO-B".to_owned()]);

    let mut pager = (&t7_orders)
        .join((&lines).on(|o, l| o.id == l.order_id))
        .select(|_, l| l.sku)
        .order_by(|s| *s)
        .paging();
    assert_eq!(pager.pull(1).await?, Some(vec!["PRO-A".to_owned()]));
    assert_eq!(pager.pull(2).await?, Some(vec!["PRO-B".to_owned()]));
    assert_eq!(pager.pull(1).await?, None);

    let _ = async_db.database().drop().await;
    Ok(())
}
