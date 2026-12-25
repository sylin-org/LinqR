use linqr::PlanAlgebraError;
use linqr::ir::{CmpOp, ExprNode, FieldId, Scalar};
use linqr::prelude::*;

#[derive(Queryable)]
struct Row {
    value: Option<i64>,
    open: bool,
}

fn above(limit: i64) -> Rule<Row> {
    Rule::try_from_expr(|arena| {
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
    let open = Row::rule(|row| row.open);
    let both = &value & &open;
    assert_eq!(rows.query(both.test()).count().unwrap(), 1);
    assert_eq!(rows.query((!&both).test()).count().unwrap(), 3);
    let de_morgan = !&value | !&open;
    assert_eq!(rows.query(de_morgan.test()).count().unwrap(), 3);
    let commuted = !&open | !&value;
    let complemented = !&both;
    assert_eq!(de_morgan.to_string(), commuted.to_string());
    assert_eq!(de_morgan.to_string(), complemented.to_string());
    assert_eq!(
        rows.query((!Rule::<Row>::empty()).test()).count().unwrap(),
        0
    );
    assert!(matches!(
        Rule::try_from(both.take(1)),
        Err(PlanAlgebraError::ExpectedFilterOnly)
    ));
    let query = rows
        .query(both.test())
        .skip(None)
        .take(Some(1))
        .when(false, |_| false)
        .when_some(None::<i64>, |r, n| r.value == Some(n));
    assert_eq!(query.count().unwrap(), 1);
}

#[test]
fn optional_windows_omit_absent_stages_and_keep_zero() {
    let rows = vec![
        Row {
            value: Some(2),
            open: true,
        },
        Row {
            value: Some(5),
            open: true,
        },
    ];
    let open = Row::rule(|r| r.open);
    let unbounded = open.skip(None).take(None);
    assert_eq!(unbounded.stages().len(), open.stages().len());
    assert_eq!(rows.ask(&unbounded.count()).unwrap(), 2);
    assert_eq!(rows.take(Some(0)).count().unwrap(), 0);
    let values = open.select(|r| r.value);
    let page = values.skip(Some(1)).take(Some(1)).all();
    assert_eq!(rows.ask(&page).unwrap(), [Some(5)]);
    assert_eq!(
        rows.ask(&page).unwrap(),
        rows.ask(&values.skip(1).take(1).all()).unwrap()
    );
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

    let open: Rule<Row> = Row::rule(|r| r.open);
    let high: Rule<Row> = Rule::try_from_expr(|arena| {
        let value = arena.intern(ExprNode::Field(FieldId(0)));
        let limit = arena.bind_param(Scalar::I64(20));
        arena.intern(ExprNode::Cmp(CmpOp::Ge, value, limit))
    })
    .unwrap();

    // Only conditions support Boolean composition.
    let conj: Rule<Row> = high.then(&open);
    let complement: Rule<Row> = !&conj;
    let de_morgan: Rule<Row> = !high | !&open;
    assert_eq!(complement.to_string(), de_morgan.to_string());
    assert_eq!(rows.query(conj.test()).count().unwrap(), 1);
    assert_eq!(rows.query(complement.test()).count().unwrap(), 3);

    // Borrowing rows (`&Row`), `group_by`, and dead-sort pruning work directly on `Rule<Row>`:
    let borrowed: Vec<&Row> = rows.query(open.test()).all().unwrap();
    assert_eq!(borrowed.len(), 3);
    let grouped: Vec<(bool, u64)> = rows
        .query(open.test())
        .group_by(|r| r.open)
        .select(|g| (g.key(), g.count()))
        .all()
        .unwrap();
    assert_eq!(grouped, vec![(true, 3)]);

    // Adding `.order_by` or `.take` widens `Rule<Row>` to `Plan<Row>` (`WholeRow` mode):
    let staged: Plan<Row> = conj.order_by(|r| r.open).take(1);
    assert!(Rule::<Row>::try_from(staged.clone()).is_err());
    assert!(Rule::<Row>::try_from(Plan::<Row>::from(open)).is_ok());
    assert_eq!(staged.on(&rows).count().unwrap(), 1);

    // Dead-sort pruning on collections preserves exact count/existence and fallible sort errors:
    assert_eq!(
        rows.query(|r| r.open)
            .order_by(|r| r.value)
            .count()
            .unwrap(),
        3
    );
    assert!(
        rows.query(|r| r.open)
            .order_by(|r| r.value)
            .exists()
            .unwrap()
    );
}

#[test]
fn dynamic_predicates_refuse_invalid_references_before_type_inference() {
    use linqr::ir::{CaptureError, ExprId, ParamId, PlanArena, ValueType};
    let invalid = Rule::<Row>::try_from_expr(|b| b.intern(ExprNode::Field(FieldId(99))));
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
        Rule::<Row>::try_build(|b| {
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
        Rule::try_from(count.plan().clone()),
        Err(PlanAlgebraError::ExpectedFilterOnly)
    ));
}

#[test]
fn every_dynamic_operand_is_checked_before_simplification() {
    use linqr::ir::CaptureError;
    for bad in [
        Rule::<Row>::try_from_expr(|b| {
            let n = b.bind_param(Scalar::I64(7));
            b.intern(ExprNode::Not(n))
        }),
        Rule::<Row>::try_from_expr(|b| {
            let n = b.bind_param(Scalar::I64(7));
            let yes = b.intern(ExprNode::ConstBool(true));
            b.mk_and(yes, n)
        }),
        Rule::<Row>::try_from_expr(|b| {
            let n = b.bind_param(Scalar::I64(7));
            b.compare_literal(CmpOp::Eq, n, Scalar::Bool(true))
        }),
        Rule::<Row>::try_from_expr(|b| {
            let n = b.bind_param(Scalar::I64(7));
            b.ieq(n, "7")
        }),
    ] {
        assert!(matches!(
            bad,
            Err(PlanAlgebraError::Capture(CaptureError::InvalidOperands))
        ));
    }
}

#[test]
fn disjunction_is_part_of_a_rule_before_it_joins_the_query() {
    let rows = vec![
        Row {
            value: Some(1),
            open: true,
        },
        Row {
            value: Some(2),
            open: true,
        },
        Row {
            value: Some(2),
            open: false,
        },
    ];
    let either = Row::rule(|r| r.value == Some(1)).or(|r| r.value == Some(2));
    let open = Row::rule(|r| r.open);
    assert_eq!(rows.query((&open & &either).test()).count(), Ok(2));
    assert_eq!(rows.query(open.test()).then(&either).count(), Ok(2));
    assert_eq!(rows.query(open.test()).take(1).then(&either).count(), Ok(1));
    assert_eq!(
        rows.query(open.or(|r| r.value == Some(2)).test()).count(),
        Ok(3)
    );
}

#[test]
fn text_order_works_with_both_inputs_and_ordered_vectors() {
    #[derive(Queryable, PartialEq, Eq, PartialOrd, Ord)]
    struct Name {
        value: String,
        alias: Option<String>,
        initial: char,
    }
    let rows: Vec<_> = ["A", "M", "É"]
        .into_iter()
        .map(|s| Name {
            value: s.to_owned(),
            alias: None,
            initial: s.chars().next().unwrap(),
        })
        .collect();
    assert_eq!(
        rows.query(|r| r.value >= "M" && r.alias == None).count(),
        Ok(2)
    );
    assert_eq!(rows.query(q!(|r| r.value >= "M")).count(), Ok(2));
    assert_eq!(
        rows.query(|r| r.initial >= 'M').max(|r| r.initial),
        Ok(Some('É'))
    );
    assert_eq!(LinqSource::min(&rows, |r| r.initial), Ok(Some('A')));
}
