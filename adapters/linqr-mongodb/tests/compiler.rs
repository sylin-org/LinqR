//! `MongoCompiler` checked without a server: emitted BSON pipelines, value-free caching,
//! `$expr` validators, PCRE prefix/suffix escaping, and wire-format refusals.

use linqr::ir::{AggregateOp, CaptureError, EvalError, TRIM_WHITESPACE};
use linqr::prelude::*;
use linqr::Decimal;
use linqr_conformance::fixture::*;
use linqr_mongodb::*;
use linqr_store::{
    lower_to_physical, PlanCompiler, ProjectionShape, Scalar, StorageError, TerminalDemand,
    ValueKind, ValueType,
};
use mongodb::bson::{doc, Document};

fn refused(error: &StorageError) -> Option<&MongoRefusal> {
    matches!(error, StorageError::Value(_))
        .then(|| error.reason::<MongoRefusal>())
        .flatten()
}

const ROWS: TerminalDemand = TerminalDemand::Rows(ProjectionShape::AllEntityColumns);

fn lower<T: Queryable>(plan: &Plan<T>, demand: TerminalDemand) -> (MongoArtifact, Vec<Scalar>) {
    let (tpl, params) = lower_to_physical(None, plan, demand).unwrap();
    (MongoCompiler::compile(&tpl).unwrap(), params)
}

fn pipeline<T: Queryable>(plan: &Plan<T>) -> Vec<Document> {
    let (art, params) = lower(plan, ROWS);
    art.bind(&params).unwrap()
}

#[test]
fn validator_binds_the_filter_and_refuses_other_plan_shapes() {
    let plan = Product::plan().query(|p| p.name.trim() == "$literal-looking");
    let validator = MongoArtifact::validator(&plan).unwrap();
    assert_eq!(&validator, pipeline(&plan)[0].get_document("$match").unwrap());
    assert_eq!(MongoArtifact::validator(&Product::plan()).unwrap(), doc! {});

    let projected = Product::plan().select(|p| p.name);
    for error in [
        MongoArtifact::validator(&plan.clone().skip(0)),
        MongoArtifact::validator(&plan.clone().take(1)),
        MongoArtifact::validator(&plan.order_by(|p| p.id)),
        MongoArtifact::validator(&projected),
    ]
    .map(Result::unwrap_err)
    {
        assert!(matches!(error, StorageError::Unsupported(_)));
        assert_eq!(
            error.reason::<MongoRefusal>(),
            Some(&MongoRefusal::FilterPlanRequired)
        );
    }

    let checked = Product::plan().query(|p| p.price + 1 > p.discount.unwrap_or(0));
    assert!(matches!(
        MongoArtifact::validator(&checked),
        Err(StorageError::Unsupported(_))
    ));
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
fn compiler_and_validator_refuse_exact_decimal_division_and_ascii_only_case_fold() {
    let plan = LedgerLine::plan().query(|l| l.unit_price / l.qty > Decimal::ZERO);
    let (template, _) = lower_to_physical(None, &plan, ROWS).unwrap();
    assert!(matches!(
        MongoCompiler::compile(&template),
        Err(MongoRefusal::Operator("exact Decimal division")),
    ));
    assert!(matches!(
        MongoArtifact::validator(&plan),
        Err(StorageError::Unsupported(_))
    ));

    let fold = Product::plan().query(|p| p.name.ieq("alpha"));
    let (fold_tpl, _) = lower_to_physical(None, &fold, ROWS).unwrap();
    assert!(matches!(
        MongoCompiler::compile(&fold_tpl),
        Err(MongoRefusal::Operator(_)),
    ));
    assert!(matches!(
        MongoArtifact::validator(&fold),
        Err(StorageError::Unsupported(_))
    ));
}

#[test]
fn binding_a_missing_parameter_or_relation_returns_a_value_error() {
    let (artifact, _) = lower(&Product::plan().query(|p| p.name.starts_with("A")), ROWS);
    assert_eq!(
        refused(&artifact.bind(&[]).unwrap_err()),
        Some(&MongoRefusal::MissingParameter { param_index: 0 }),
    );
}

#[test]
fn sort_window_prefix_suffix_and_case_fold_compile_cleanly() {
    let got = pipeline(
        &Product::plan().order_by(|p| ((p.price, SortDir::Desc), p.discount, p.id)),
    );
    assert_eq!(
        got,
        [
            doc! { "$sort": { "price": -1, "discount": 1, "id": 1, "_id": 1 } },
            doc! { "$project": { "_id": 0 } },
        ]
    );

    let barrier = pipeline(&Product::plan().take(3).query(|p| p.price >= 100).skip(1));
    assert_eq!(
        barrier,
        [
            doc! { "$sort": { "_id": 1 } },
            doc! { "$limit": 3i64 },
            doc! { "$match": { "price": { "$gte": 100i64 } } },
            doc! { "$skip": 1i64 },
            doc! { "$project": { "_id": 0 } },
        ]
    );

    let trimmed = pipeline(&Product::plan().query(|p| p.name.trim().len() == 3usize));
    assert_eq!(
        trimmed[0],
        doc! { "$match": { "$expr": { "$eq": [
            { "$strLenBytes": { "$trim": { "input": "$name", "chars": TRIM_WHITESPACE } } },
            { "$literal": 3i64 },
        ] } } }
    );

    assert_eq!(
        escape_regex_prefix("a.b*(c)[d]{e}^$|?+\\/-#"),
        "^a\\.b\\*\\(c\\)\\[d\\]\\{e\\}\\^\\$\\|\\?\\+\\\\\\/\\-\\#"
    );
    assert_eq!(escape_pcre_suffix("file.rs"), "file\\.rs\\z");
}

#[test]
fn the_artifact_holds_no_value_and_is_cached_by_shape() {
    let build = |min: i64, suffix: &'static str| {
        Product::plan()
            .query(move |p| p.price >= min && p.name.ends_with(suffix))
            .order_by(|p| p.tier)
            .take(2)
    };
    let (tpl_a, params_a) =
        lower_to_physical(None, &build(111_111, "secret.rs"), ROWS).unwrap();
    let (tpl_b, params_b) =
        lower_to_physical(None, &build(222_222, "other.txt"), ROWS).unwrap();
    let (first, _) = compile_cached_mongo(&tpl_a).unwrap();
    let (second, hit) = compile_cached_mongo(&tpl_b).unwrap();
    assert!(hit);
    assert!(std::sync::Arc::ptr_eq(&first, &second));

    let debug = format!("{first:?}");
    assert!(!debug.contains("111111") && !debug.contains("secret.rs"), "{debug}");

    let a = format!("{:?}", first.bind(&params_a).unwrap());
    let b = format!("{:?}", first.bind(&params_b).unwrap());
    assert!(a.contains("111111") && a.contains("secret\\\\.rs\\\\z") && !a.contains("222222"));
    assert!(b.contains("222222") && b.contains("other\\\\.txt\\\\z") && !b.contains("secret"));
}

#[test]
fn values_the_wire_format_cannot_carry_are_refused_at_bind() {
    let bind = |plan: Plan<Product>| {
        let (art, params) = lower(&plan, ROWS);
        art.bind(&params)
    };
    assert_eq!(
        refused(&bind(Product::plan().query(|p| p.name.starts_with("a\0b"))).unwrap_err()),
        Some(&MongoRefusal::EmbeddedNul { param_index: 0 })
    );
    assert_eq!(
        refused(&bind(Product::plan().query(|p| p.name.ends_with("a\0b"))).unwrap_err()),
        Some(&MongoRefusal::EmbeddedNul { param_index: 0 })
    );
    assert_eq!(
        refused(&bind(Product::plan().query(|p| p.id == u64::MAX)).unwrap_err()),
        Some(&MongoRefusal::UnsignedOverflow { value: u64::MAX })
    );
    assert!(bind(Product::plan().query(|p| p.id == i64::MAX as u64)).is_ok());

    let scope = Product::plan().query(|p| p.tenant_id == 7u64);
    let user = Product::plan()
        .order_by(|p| p.price)
        .take(2)
        .query(|p| p.tenant_id == 9u64);
    let (tpl, params) = lower_to_physical(Some(&scope), &user, ROWS).unwrap();
    let got = MongoCompiler::compile(&tpl).unwrap().bind(&params).unwrap();
    assert_eq!(got[0], doc! { "$match": { "tenant_id": { "$eq": 7i64 } } });

    let selected = Product::plan().query(|p| p.price >= 10).select(|p| p.price);
    let (agg_tpl, _) = lower_to_physical(
        None,
        &selected,
        TerminalDemand::Aggregate(vec![
            AggregateOp::Count,
            AggregateOp::Sum {
                expr: selected.projections()[0],
                total: ValueKind::I64,
            },
        ]),
    )
    .unwrap();
    assert_eq!(
        agg_tpl.output_types(),
        [
            ValueType::of(ValueKind::U64, false),
            ValueType::of(ValueKind::I64, false),
        ]
    );
}
