use linqr::prelude::*;
use linqr_store::{
    eval_fused_count, eval_fused_multi_exists, lower_to_physical,
    relation_rows, PhysicalOrdering, Fetch,
};

#[test]
fn checked_outputs_reuse_the_template_but_bind_each_invocation() {
    let plan = |offset: i64| i64::plan().select(|n| (*n, *n + offset));
    let (first, a) = lower_to_physical(None, plan(1).count().plan(), Fetch::All).unwrap();
    let (second, b) = lower_to_physical(None, plan(2).count().plan(), Fetch::All).unwrap();
    assert_eq!(first.projection_checks.len(), 1);
    assert_eq!(first, second);
    assert_ne!(a, b);
    let rows = [i64::MAX - 1];
    assert_eq!(eval_fused_count(&first, &a, &rows), Ok(1));
    assert_eq!(
        eval_fused_count(&first, &b, &rows),
        Err(EvalError::ArithmeticOverflow)
    );

    let plain = i64::plan().order_by(|n| *n).select(|n| *n);
    let (template, _) = lower_to_physical(None, plain.exists().plan(), Fetch::All).unwrap();
    assert!(template.projection_checks.is_empty());
    assert_eq!(template.blocks[0].ordering, PhysicalOrdering::Unordered);
}

#[test]
fn the_fused_evaluator_checks_the_consumed_prefix_in_order() {
    let rows = [i64::MAX, 0];
    let direct = i64::plan().order_by(|n| *n).select(|n| *n + 1);
    let grouped = i64::plan()
        .group_by(|n| *n)
        .select(|g| g.key)
        .order_by(|n| *n)
        .select(q!(|n| *n + 1));
    for plan in [direct, grouped] {
        let (all, params) = lower_to_physical(None, plan.clone().count().plan(), Fetch::All).unwrap();
        assert_eq!(
            eval_fused_count(&all, &params, &rows),
            Err(EvalError::ArithmeticOverflow)
        );
        let (first, p) = lower_to_physical(None, plan.clone().exists().plan(), Fetch::All).unwrap();
        assert_eq!(
            eval_fused_multi_exists(&first, &p, &[relation_rows(&rows)]),
            Ok(true)
        );
        let (prefix, p) = lower_to_physical(None, plan.at_least(1).plan(), Fetch::All).unwrap();
        assert_eq!(first, prefix);
        assert_eq!(eval_fused_count(&prefix, &p, &rows), Ok(1));
    }
}

#[test]
fn checked_work_belongs_to_its_producing_stage() {
    let fold = i64::plan().group_by(|n| *n).select(|g| g.sum(|n| *n)).take(0);
    let key = i64::plan().select(|n| *n + 1).distinct().take(0);
    let plain = i64::plan().distinct().take(0);
    for limit in [None, Some(1)] {
        for (plan, checked) in [(&*fold, true), (&*key, true), (&*plain, false)] {
            let (tpl, _) = lower_to_physical(None, &plan.clone().counting(limit), Fetch::All).unwrap();
            assert_eq!(tpl.groups[0].must_evaluate, checked);
            assert!(tpl.projection_checks.is_empty());
        }
    }
}
