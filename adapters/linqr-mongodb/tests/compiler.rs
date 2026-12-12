//! `MongoCompiler` checked without a server: the pipeline it emits for a template, and what
//! binding refuses.

use linqr_storage::*;
use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_mongodb::*;

/// The adapter's reason, when the error is a refused value.
fn refused(error: &StorageError) -> Option<&MongoRefusal> {
    matches!(error, StorageError::Value(_)).then(|| error.reason::<MongoRefusal>()).flatten()
}
use mongodb::bson::{doc, Bson, Document};

const ROWS: TerminalDemand = TerminalDemand::Rows(ProjectionShape::AllEntityColumns);

fn lower<T: Queryable>(plan: &Plan<T>, demand: TerminalDemand) -> (MongoArtifact, Vec<Scalar>) {
    let (tpl, params) = lower_to_physical(None, plan, demand).unwrap();
    (MongoCompiler::compile(&tpl).unwrap(), params)
}

fn pipeline<T: Queryable>(plan: &Plan<T>) -> Vec<Document> {
    let (art, params) = lower(plan, ROWS);
    art.bind(&params).unwrap()
}

fn checked_integer(lhs: &str, rhs: Document, calculation: Document) -> Document {
    doc! { "$let": {
        "vars": { "l": { "$toDecimal": lhs }, "r": { "$toDecimal": rhs } },
        "in": { "$convert": {
            "input": calculation,
            "to": "long",
            "onError": { "$toLong": { "$concat": ["linqr.sum.overflow:", { "$type": "$_id" }] } },
        } },
    } }
}

#[test]
fn validator_binds_the_filter_and_refuses_other_plan_shapes() {
    let plan = Product::plan().query(|p| p.name.trim() == "$literal-looking");
    let validator = MongoArtifact::validator(&plan).unwrap();
    assert_eq!(&validator, pipeline(&plan)[0].get_document("$match").unwrap());
    assert_eq!(MongoArtifact::validator(&Product::plan()).unwrap(), doc! {});
    let projected = Product::plan().select(|p| p.name);
    let invalid = [
        MongoArtifact::validator(&plan.clone().skip(0)),
        MongoArtifact::validator(&plan.clone().take(1)),
        MongoArtifact::validator(&plan.order_by(|p| p.id)),
        MongoArtifact::validator(&projected),
    ];
    for error in invalid.map(Result::unwrap_err) {
        assert!(matches!(error, StorageError::Unsupported(_)));
        assert_eq!(error.reason::<MongoRefusal>(), Some(&MongoRefusal::FilterPlanRequired));
    }

    let checked = Product::plan().query(|p| p.price + 1 > p.discount.unwrap_or(0));
    assert!(matches!(MongoArtifact::validator(&checked), Err(StorageError::Unsupported(_))));
}

#[test]
fn validator_does_not_emit_a_filter_from_a_refused_capture() {
    let tick = std::cell::Cell::new(0);
    let plan = Product::plan().query(|p| {
        tick.set(tick.get() + 1);
        p.price >= tick.get() && p.discount.is_some()
    });
    assert!(matches!(
        MongoArtifact::validator(&plan),
        Err(StorageError::Eval(EvalError::Capture(CaptureError::ReplayDrift)))
    ));
}

#[test]
fn compiler_and_validator_refuse_exact_decimal_division() {
    let plan = LedgerLine::plan().query(|l| l.unit_price / l.qty > Decimal::ZERO);
    let (template, _) = lower_to_physical(None, &plan, ROWS).unwrap();
    assert!(matches!(
        MongoCompiler::compile(&template),
        Err(MongoRefusal::Operator("exact Decimal division")),
    ));
    assert!(matches!(MongoArtifact::validator(&plan), Err(StorageError::Unsupported(_))));
}

#[test]
fn binding_a_missing_parameter_returns_a_value_error() {
    let (artifact, _) = lower(&Product::plan().query(|p| p.name.starts_with("A")), ROWS);
    assert_eq!(
        refused(&artifact.bind(&[]).unwrap_err()),
        Some(&MongoRefusal::MissingParameter { param_index: 0 }),
    );
}

#[test]
fn plain_column_keys_sort_directly() {
    let got = pipeline(&Product::plan().order_by(|p| ((p.price, SortDir::Desc), p.discount, p.id)));
    assert_eq!(got, [
        doc! { "$sort": { "price": -1, "discount": 1, "id": 1, "_id": 1 } },
        doc! { "$project": { "_id": 0 } },
    ]);
}

#[test]
fn enum_and_computed_keys_are_added_sorted_and_removed() {
    let got = pipeline(&WorkItem::plan().order_by(|w| ((w.meta.priority, SortDir::Desc), w.title.len(), w.id)));
    assert_eq!(got, [
        doc! { "$addFields": {
            "__linqr_s0": { "$indexOfArray": [["Low", "Medium", "High", "Critical"], "$meta.priority"] },
            "__linqr_s1": { "$strLenBytes": "$title" },
        } },
        doc! { "$sort": { "__linqr_s0": -1, "__linqr_s1": 1, "id": 1, "_id": 1 } },
        doc! { "$unset": ["__linqr_s0", "__linqr_s1"] },
        doc! { "$project": { "_id": 0 } },
    ]);
}

#[test]
fn stages_after_a_window_stay_after_it() {
    let got = pipeline(&Product::plan().take(3).query(|p| p.price >= 100).skip(1));
    assert_eq!(got, [
        doc! { "$sort": { "_id": 1 } },
        doc! { "$limit": 3i64 },
        doc! { "$match": { "price": { "$gte": 100i64 } } },
        doc! { "$skip": 1i64 },
        doc! { "$project": { "_id": 0 } },
    ]);
}

#[test]
fn a_later_sort_keeps_the_established_order_as_its_tiebreak() {
    let got = pipeline(&Product::plan().order_by(|p| p.price).take(5).order_by(|p| p.category));
    assert_eq!(got, [
        doc! { "$sort": { "price": 1, "_id": 1 } },
        doc! { "$limit": 5i64 },
        doc! { "$sort": { "category": 1, "price": 1, "_id": 1 } },
        doc! { "$project": { "_id": 0 } },
    ]);
}

#[test]
fn predicates_use_query_operators_where_those_are_two_valued() {
    let got = pipeline(&Product::plan().query(|p| {
        p.available && p.price >= 10 && p.tag != Some("INTERNAL") && p.name.starts_with("Al") && p.name != "x"
    }));
    let Bson::Array(parts) = got[0].get_document("$match").unwrap().get("$and").unwrap() else { panic!("{got:?}") };
    let has = |want: Document| assert!(parts.contains(&Bson::Document(want.clone())), "missing {want} in {parts:?}");
    has(doc! { "available": true });
    has(doc! { "price": { "$gte": 10i64 } });
    has(doc! { "tag": { "$ne": "INTERNAL" } });
    has(doc! { "name": { "$regex": Bson::RegularExpression(mongodb::bson::Regex { pattern: "^Al".into(), options: String::new() }) } });
    has(doc! { "name": { "$nin": ["x", Bson::Null] } });
    assert_eq!(parts.len(), 5);
}

#[test]
fn expressions_wrap_parameters_in_literal_and_rank_enums() {
    let arithmetic = pipeline(&Product::plan().query(|p| p.price - p.discount.unwrap_or(0) >= 600));
    let subtract = checked_integer(
        "$price",
        doc! { "$ifNull": ["$discount", { "$literal": 0i64 }] },
        doc! { "$subtract": ["$$l", "$$r"] },
    );
    assert_eq!(arithmetic[0], doc! { "$match": { "$expr": { "$gte": [
        subtract,
        { "$literal": 600i64 },
    ] } } });

    let ranked = pipeline(&Product::plan().query(q!(|p| p.tier >= Tier::Standard)));
    let tiers = vec!["Clearance", "Standard", "Vip"];
    assert_eq!(ranked[0], doc! { "$match": { "$expr": { "$gte": [
        { "$indexOfArray": [tiers.clone(), "$tier"] },
        { "$indexOfArray": [tiers, { "$literal": "Standard" }] },
    ] } } });

    let trimmed = pipeline(&Product::plan().query(|p| p.name.trim().len() == 3usize));
    assert_eq!(trimmed[0], doc! { "$match": { "$expr": { "$eq": [
        { "$strLenBytes": { "$trim": { "input": "$name", "chars": linqr::ir::TRIM_WHITESPACE } } },
        { "$literal": 3i64 },
    ] } } });
}

#[test]
fn a_set_of_enum_values_is_one_list_parameter() {
    let got = pipeline(&Product::plan().query(|p| matches!(p.tier, Tier::Clearance | Tier::Vip) && p.price > 0));
    let text = format!("{:?}", got[0]);
    assert!(got[0].get_document("$match").is_ok() && text.contains("$in") && text.contains("Clearance") && text.contains("Vip"), "{text}");
}

#[test]
fn scalar_terminals_and_projections_have_their_own_tails() {
    let plan = Product::plan().query(|p| p.available).take(4);
    let tail = |demand| {
        let (art, params) = lower(&plan, demand);
        art.bind(&params).unwrap().split_off(3)
    };
    assert_eq!(tail(TerminalDemand::Count), [doc! { "$count": "n" }]);
    assert_eq!(tail(TerminalDemand::Exists), [doc! { "$limit": 1i64 }, doc! { "$project": { "_id": 1 } }]);

    let nothing: Vec<Product> = Vec::new();
    let projected: Query<_, _, (), _> = nothing.select(|p| (p.id, p.price * 2, p.tag));
    let (tpl, params) = lower_to_physical(None, &projected.plan(), ROWS).unwrap();
    let art = MongoCompiler::compile(&tpl).unwrap();
    assert_eq!(art.projected(), Some(3));
    let multiply = checked_integer(
        "$price",
        doc! { "$literal": 2i64 },
        doc! { "$multiply": ["$$l", "$$r"] },
    );
    assert_eq!(art.bind(&params).unwrap(), [doc! { "$project": {
        "_id": 0,
        "c0": "$id",
        "c1": multiply,
        "c2": "$tag",
    } }]);

    // `$limit` refuses zero, so an empty window is a filter that nothing passes.
    let none = pipeline(&Product::plan().take(0));
    assert!(none.contains(&doc! { "$match": { "_id": { "$exists": false } } }), "{none:?}");
    assert!(!none.iter().any(|stage| stage.contains_key("$limit")));
}

#[test]
fn the_artifact_holds_no_value_and_is_cached_by_shape() {
    let build = |min: i64, prefix: &'static str| {
        Product::plan().query(move |p| p.price >= min && p.name.starts_with(prefix)).order_by(|p| p.tier).take(2)
    };
    let (tpl_a, params_a) = lower_to_physical(None, &build(111_111, "secret-prefix"), ROWS).unwrap();
    let (tpl_b, params_b) = lower_to_physical(None, &build(222_222, "other"), ROWS).unwrap();
    let (first, _) = compile_cached_mongo(&tpl_a).unwrap();
    let (second, hit) = compile_cached_mongo(&tpl_b).unwrap();
    assert!(hit, "the second shape-equal query reuses the artifact");
    assert!(std::sync::Arc::ptr_eq(&first, &second));

    let debug = format!("{first:?}");
    assert!(!debug.contains("111111") && !debug.contains("secret-prefix"), "{debug}");

    // The values arrive at bind time, and differ per call.
    let (a, b) = (format!("{:?}", first.bind(&params_a).unwrap()), format!("{:?}", first.bind(&params_b).unwrap()));
    assert!(a.contains("111111") && a.contains("^secret\\\\-prefix") && !a.contains("222222"), "{a}");
    assert!(b.contains("222222") && b.contains("^other") && !b.contains("secret"), "{b}");
}

#[test]
fn a_prefix_is_bound_as_an_anchored_escaped_pattern() {
    assert_eq!(escape_regex_prefix("a.b*(c)[d]{e}^$|?+\\/-#"), "^a\\.b\\*\\(c\\)\\[d\\]\\{e\\}\\^\\$\\|\\?\\+\\\\\\/\\-\\#");
    assert_eq!(escape_regex_prefix("Café 100%_GPU"), "^Café 100%_GPU");
    assert_eq!(escape_regex_prefix(""), "^");
}

#[test]
fn values_the_wire_format_cannot_carry_are_refused_at_bind() {
    let bind = |plan: Plan<Product>| {
        let (art, params) = lower(&plan, ROWS);
        art.bind(&params)
    };
    // A regular expression is a C string.
    assert_eq!(
        refused(&bind(Product::plan().query(|p| p.name.starts_with("a\0b"))).unwrap_err()),
        Some(&MongoRefusal::EmbeddedNul { param_index: 0 })
    );
    // A string value is length-prefixed and may hold a NUL.
    assert_eq!(bind(Product::plan().query(|p| p.name == "a\0b")).unwrap(), [
        doc! { "$match": { "name": { "$eq": "a\0b" } } },
        doc! { "$project": { "_id": 0 } },
    ]);
    // There is no unsigned 64-bit integer.
    assert_eq!(
        refused(&bind(Product::plan().query(|p| p.id == u64::MAX)).unwrap_err()),
        Some(&MongoRefusal::UnsignedOverflow { value: u64::MAX })
    );
    assert!(bind(Product::plan().query(|p| p.id == i64::MAX as u64)).is_ok());

    let mut row = Product {
        id: u64::MAX,
        tenant_id: 1,
        name: "n".into(),
        category: "c".into(),
        available: true,
        featured: false,
        adult_only: false,
        tier: Tier::Vip,
        price: 1,
        discount: Some(2),
        tag: Some("t".into()),
    };
    assert_eq!(refused(&to_document(&row).unwrap_err()), Some(&MongoRefusal::UnsignedOverflow { value: u64::MAX }));
    row.id = 7;
    row.tag = None;
    assert_eq!(to_document(&row).unwrap().get("tag"), Some(&Bson::Null), "None is stored as an explicit null");
}

#[test]
fn a_mandatory_scope_is_the_first_stage() {
    let scope = Product::plan().query(|p| p.tenant_id == 7u64);
    let user = Product::plan().order_by(|p| p.price).take(2).query(|p| p.tenant_id == 9u64);
    let (tpl, params) = lower_to_physical(Some(&scope), &user, ROWS).unwrap();
    let got = MongoCompiler::compile(&tpl).unwrap().bind(&params).unwrap();
    assert_eq!(got[0], doc! { "$match": { "tenant_id": { "$eq": 7i64 } } });
    let limit = got.iter().position(|s| s.contains_key("$limit")).unwrap();
    let later = got.iter().position(|s| *s == doc! { "$match": { "tenant_id": { "$eq": 9i64 } } }).unwrap();
    assert!(later > limit, "the caller's filter stays where it was written: {got:?}");
}

#[test]
fn sum_rebinds_parameters_and_returns_only_the_scalar() {
    let spec = |limit: i64| Product::plan().query(move |p| p.price >= limit).select(|p| p.price);
    let scope = Product::plan().query(|p| p.tenant_id == 42);
    let plan = |limit| {
        let selected = spec(limit);
        lower_to_physical(
            Some(&scope),
            &selected,
            TerminalDemand::Aggregate(vec![AggregateOp::Sum {
                expr: selected.projections()[0],
                total: ValueKind::I64,
            }]),
        ).unwrap()
    };
    let (first, p1) = plan(100);
    let (second, p2) = plan(200);
    assert!(first == second);
    let (art, _) = compile_cached_mongo(&first).unwrap();
    assert!(compile_cached_mongo(&second).unwrap().1);
    let stages = art.bind(&p1).unwrap();
    assert_ne!(stages[0], art.bind(&p2).unwrap()[0]);
    assert!(stages[0].contains_key("$match"));
    assert!(stages.iter().any(|stage| stage.contains_key("$group")));
    let output = stages.last().unwrap().get_document("$project").unwrap();
    assert_eq!(output.get_i32("_id").unwrap(), 0);
    assert_eq!(output.keys().collect::<Vec<_>>(), ["_id", "c0"]);
}

#[test]
fn summary_reuses_its_artifact_and_binds_current_parameters() {
    let physical = |threshold, offset, skip, take, summarize| {
        let plan = Product::plan()
            .query(q!(|p| p.price >= threshold))
            .order_by(q!(|p| p.id))
            .skip(skip)
            .take(take)
            .select(q!(|p| p.price + offset));
        let expr = plan.projections()[0];
        let total = ValueKind::I64;
        let demand = if summarize {
            TerminalDemand::Aggregate(vec![
                AggregateOp::Count,
                AggregateOp::Sum { expr, total },
            ])
        } else {
            TerminalDemand::Aggregate(vec![AggregateOp::Sum { expr, total }])
        };
        lower_to_physical(None, &plan, demand).unwrap()
    };
    let (first, params1) = physical(100i64, 5i64, 2, 2, true);
    let (rebound, params2) = physical(200i64, 10i64, 3, 1, true);
    let (sum, _) = physical(100i64, 5i64, 2, 2, false);
    assert!(first == rebound && first != sum);
    assert_eq!(
        first.output_types(),
        [
            ValueType::of(ValueKind::U64, false),
            ValueType::of(ValueKind::I64, false),
        ]
    );
    let (artifact, _) = compile_cached_mongo(&first).unwrap();
    let (cached, hit) = compile_cached_mongo(&rebound).unwrap();
    assert!(hit && std::sync::Arc::ptr_eq(&artifact, &cached));
    let stages1 = artifact.bind(&params1).unwrap();
    let stages2 = cached.bind(&params2).unwrap();
    assert_ne!(stages1.first(), stages2.first());
    assert_ne!(stages1.last(), stages2.last());
    let group = stages1.iter().position(|s| s.contains_key("$group")).unwrap();
    assert!(stages1[..group].contains(&doc! { "$skip": 2i64 }));
    assert!(stages1[..group].contains(&doc! { "$limit": 2i64 }));
    assert!(stages2[..group].contains(&doc! { "$skip": 3i64 }));
    assert!(stages2[..group].contains(&doc! { "$limit": 1i64 }));
    assert!(stages1[group].get_document("$group").unwrap().contains_key("__a0"));
    let output = stages1.last().unwrap().get_document("$project").unwrap();
    assert_eq!(output.keys().collect::<Vec<_>>(), ["_id", "c0", "c1"]);
}
