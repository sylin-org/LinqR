use linqr::ir::{CmpOp, ExprNode, FieldId, Scalar};
use linqr::prelude::*;
use linqr::PlanAlgebraError;

#[derive(Queryable)]
struct Row {
    value: Option<i64>,
    open: bool,
}

fn above(limit: i64) -> Plan<Row> {
    Plan::try_filter_expr(|arena| {
        let value = arena.intern(ExprNode::Field(FieldId(0)));
        let limit = arena.bind_param(Scalar::I64(limit));
        arena.intern(ExprNode::Cmp(CmpOp::Ge, value, limit))
    })
    .unwrap()
}

#[test]
fn the_complement_includes_null_and_respects_set_algebra() {
    let rows = vec![
        Row {
            value: None,
            open: true,
        },
        Row {
            value: Some(9),
            open: true,
        },
        Row {
            value: Some(21),
            open: false,
        },
        Row {
            value: Some(25),
            open: true,
        },
    ];
    let value = above(20);
    let open = Row::plan().query(|row| row.open);
    let both = value.clone().then(&open);
    assert_eq!(rows.apply(&both).count().run().unwrap(), 1);
    assert_eq!(rows.apply(&both.clone().not()).count().run().unwrap(), 3);
    let de_morgan = value.clone().not().try_or_plan(&open.clone().not()).unwrap();
    assert_eq!(rows.apply(&de_morgan).count().run().unwrap(), 3);
    // Canonical De Morgan & commutative `or_plan` normalize to identical expressions:
    let commuted = open.not().try_or_plan(&value.not()).unwrap();
    let complemented = both.clone().not();
    assert_eq!(de_morgan.to_string(), commuted.to_string());
    assert_eq!(de_morgan.to_string(), complemented.to_string());
    assert_eq!(rows.apply(&Row::plan().not()).count().run().unwrap(), 0);
    assert!(matches!(
        both.clone().take(1).try_not(),
        Err(PlanAlgebraError::ExpectedFilterOnly)
    ));
    assert!(matches!(
        rows.apply(&both).take(1).try_or(|row| row.open),
        Err(PlanAlgebraError::TrailingStageBarrier)
    ));
    let query = rows
        .apply(&both)
        .skip_opt(None)
        .take_opt(Some(1))
        .apply_if(false, &Row::plan().not())
        .apply_when_some(None::<i64>, above);
    assert_eq!(query.count().run().unwrap(), 1);
}

#[derive(Queryable)]
struct Segment {
    a: i64,
    b: i64,
    c: i64,
    d: i64,
    e: i64,
    f: i64,
    g: i64,
    h: i64,
    i: i64,
    j: i64,
}
#[derive(Queryable)]
struct Wide {
    a: Segment,
    b: Segment,
    c: Segment,
    d: Segment,
    e: Segment,
    f: Segment,
    g: Segment,
    h: Segment,
}

#[test]
fn plans_mention_wide_fields_and_display_redacted_values() {
    let plan = Wide::plan().query(q!(|row| row.h.a == 123456789));
    assert!(plan.mentions(FieldId(70)));
    assert!(!plan.mentions(FieldId(6)));
    assert!(!plan.mentions(FieldId(u16::MAX)));
    let description = plan.to_string();
    assert!(description.contains("h.a"), "{description}");
    assert!(description.contains("[REDACTED]"));
    assert!(!description.contains("123456789"));
}

#[test]
fn typed_filter_composes_infallibly_and_widens_on_sort_or_window() {
    let rows = vec![
        Row {
            value: None,
            open: true,
        },
        Row {
            value: Some(9),
            open: true,
        },
        Row {
            value: Some(21),
            open: false,
        },
        Row {
            value: Some(25),
            open: true,
        },
    ];

    let open: Filter<Row> = Row::filter(|r| r.open);
    let high: Filter<Row> = Filter::try_from_expr(|arena| {
        let value = arena.intern(ExprNode::Field(FieldId(0)));
        let limit = arena.bind_param(Scalar::I64(20));
        arena.intern(ExprNode::Cmp(CmpOp::Ge, value, limit))
    })
    .unwrap();

    // Infallible `Filter<Row>::not()` and `or_plan()` — no Result unwrap or runtime check:
    let conj: Filter<Row> = high.clone().then(&open);
    let complement: Filter<Row> = conj.clone().not();
    let de_morgan: Filter<Row> = high.not().or_plan(&open.clone().not());
    assert_eq!(complement.to_string(), de_morgan.to_string());
    assert_eq!(rows.apply(&conj).count().run().unwrap(), 1);
    assert_eq!(rows.apply(&complement).count().run().unwrap(), 3);

    // Borrowing rows (`&Row`), `group_by`, and dead-sort pruning work directly on `Filter<Row>`:
    let borrowed: Vec<&Row> = rows.apply(&open).all().run().unwrap();
    assert_eq!(borrowed.len(), 3);
    let grouped: Vec<(bool, u64)> = rows
        .apply(&open)
        .group_by(|r| r.open)
        .select(|g| (g.key, g.count()))
        .all()
        .run()
        .unwrap();
    assert_eq!(grouped, vec![(true, 3)]);

    // Adding `.order_by` or `.take` widens `Filter<Row>` to `Plan<Row>` (`WholeRow` mode):
    let staged: Plan<Row> = conj.order_by(|r| r.open).take(1);
    assert!(Filter::<Row>::try_from(staged.clone()).is_err());
    assert!(Filter::<Row>::try_from(Plan::<Row>::from(open)).is_ok());
    assert_eq!(rows.apply(&staged).count().run().unwrap(), 1);

    // Dead-sort pruning on collections preserves exact count/existence and fallible sort errors:
    assert_eq!(rows.query(|r| r.open).order_by(|r| r.value).count().run().unwrap(), 3);
    assert!(rows.query(|r| r.open).order_by(|r| r.value).exists().run().unwrap());
}

#[test]
fn dynamic_predicates_refuse_invalid_references_before_type_inference() {
    use linqr::ir::{CaptureError, ExprId, ParamId, PlanArena, ValueType};
    let invalid = Filter::<Row>::try_from_expr(|b| b.intern(ExprNode::Field(FieldId(99))));
    assert!(matches!(
        invalid,
        Err(PlanAlgebraError::Capture(CaptureError::InvalidReference))
    ));
    for node in [
        ExprNode::Field(FieldId(99)),
        ExprNode::Param(ParamId(0)),
        ExprNode::Not(ExprId(0)),
        ExprNode::GroupSlot {
            generation: 0,
            slot: 0,
            ty: ValueType::BOOL,
        },
    ] {
        let mut arena = PlanArena::for_schema(Row::schema());
        arena.intern(node);
        assert_eq!(arena.capture_error(), Some(CaptureError::InvalidReference));
    }
    let mut arena = PlanArena::for_schema(Row::schema());
    let field = arena.intern(ExprNode::Field(FieldId(0)));
    arena.intern(ExprNode::InSet(field, ParamId(0)));
    assert_eq!(arena.capture_error(), Some(CaptureError::InvalidReference));
}

#[test]
fn fallible_predicates_preserve_the_first_capture_refusal() {
    use linqr::ir::{CaptureError, MAX_ARENA_NODES};

    // A translator can reject the expression after the arena has already refused a node.
    let translate = |parameters: usize| {
        Filter::<Row>::try_build(|b| {
            b.intern(ExprNode::ConstBool(false));
            for i in 0..parameters {
                b.bind_param(Scalar::I64(i as i64));
            }
            Err(PlanAlgebraError::ExpectedBooleanExpression)
        })
    };
    assert!(matches!(
        translate(MAX_ARENA_NODES - 1),
        Err(PlanAlgebraError::ExpectedBooleanExpression)
    ));
    assert!(matches!(
        translate(MAX_ARENA_NODES),
        Err(PlanAlgebraError::Capture(CaptureError::ArenaNodes))
    ));
}

#[test]
fn a_reduction_is_never_an_embeddable_filter() {
    let count = Row::plan().query(|t| t.open).count();
    assert!(matches!(
        Filter::try_from(count.plan().clone()),
        Err(PlanAlgebraError::ExpectedFilterOnly)
    ));
}

#[test]
fn every_dynamic_operand_is_checked_before_simplification() {
    use linqr::ir::CaptureError;
    for bad in [
        Filter::<Row>::try_from_expr(|b| {
            let n = b.bind_param(Scalar::I64(7));
            b.intern(ExprNode::Not(n))
        }),
        Filter::<Row>::try_from_expr(|b| {
            let n = b.bind_param(Scalar::I64(7));
            let yes = b.intern(ExprNode::ConstBool(true));
            b.mk_and(yes, n)
        }),
        Filter::<Row>::try_from_expr(|b| {
            let n = b.bind_param(Scalar::I64(7));
            b.compare_literal(CmpOp::Eq, n, Scalar::Bool(true))
        }),
        Filter::<Row>::try_from_expr(|b| {
            let n = b.bind_param(Scalar::I64(7));
            b.ieq(n, "7")
        }),
    ] {
        assert!(matches!(bad, Err(PlanAlgebraError::Capture(CaptureError::InvalidOperands))));
    }
}

#[test]
fn disjunction_needs_a_trailing_filter_in_the_current_shape() {
    use linqr::ir::CaptureError;
    let rows = vec![
        Row { value: Some(1), open: true },
        Row { value: Some(2), open: true },
        Row { value: Some(2), open: false },
    ];
    assert_eq!(rows.query(|r| r.open).query(|r| r.value == Some(1))
        .or(|r| r.value == Some(2)).count().run(), Ok(2));
    assert!(matches!(rows.select(|r| r.value).try_or(|v| v.is_some()), Err(PlanAlgebraError::TrailingStageBarrier)));
    assert_eq!(rows.query(|r| r.open).select(|r| r.value).or(|v| v.is_some()).plan().capture_error(), Some(CaptureError::InvalidComposition));
    assert_eq!(Row::plan().take(1).not().capture_error(), Some(CaptureError::InvalidComposition));
    assert_eq!(Row::plan().or_plan(&Row::plan().take(1)).capture_error(), Some(CaptureError::InvalidComposition));
}

#[test]
fn text_order_works_with_both_inputs_and_ordered_vectors() {
    #[derive(Queryable, PartialEq, Eq, PartialOrd, Ord)]
    struct Name { value: String, alias: Option<String>, initial: char }
    let rows: Vec<_> = ["A", "M", "É"].into_iter().map(|s| Name {
        value: s.to_owned(), alias: None, initial: s.chars().next().unwrap(),
    }).collect();
    assert_eq!(rows.query(|r| r.value >= "M" && r.alias == None).count().run(), Ok(2));
    assert_eq!(rows.query(q!(|r| r.value >= "M")).count().run(), Ok(2));
    assert_eq!(rows.query(|r| r.initial >= 'M').max(|r| r.initial).run(), Ok(Some('É')));
    assert_eq!(LinqSource::min(&rows, |r| r.initial).run(), Ok(Some('A')));
}
