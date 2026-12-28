use super::*;

mod aggregates;
pub(super) use aggregates::aggregates;
mod baseline;
pub(super) use baseline::baseline;
mod types;
pub(super) use types::types;
mod distinct;
pub(super) use distinct::distinct;
mod decimal;
pub(super) use decimal::decimal;
mod joins;
pub(super) use joins::joins;
mod expressions;
pub(super) use expressions::expressions;
mod pagination;
pub(super) use pagination::pagination;
mod left_join;
pub(super) use left_join::left_join;
mod vector;
pub(super) use vector::vector;
mod group_window;
pub(super) use group_window::group_window;
mod array;
pub(super) use array::array;
mod duration;
pub(super) use duration::duration;
mod analytic;
pub(super) use analytic::analytic;

fn matches_plan<T: Queryable>(
    plan: &LogicalPlan<T>,
    expected: &[Vec<Scalar>],
    actual: &[Vec<Scalar>],
    state: OrderState,
) -> bool {
    if state != OrderState::PartialOrder {
        return rows_match_by_order_state(expected, actual, state);
    }
    let order = plan.effective_order(OrderState::UnorderedBag);
    let projected = plan.projections();
    let positions: Option<Vec<_>> = order
        .keys
        .iter()
        .map(|sort| projected.iter().position(|&expr| expr == sort.expr))
        .collect();
    if !projected.is_empty() && positions.is_none() {
        // The output omits a key, so its tie boundaries cannot be recovered.
        return rows_match_by_order_state(expected, actual, state);
    }
    let arena = plan.arena();
    if projected.is_empty() && actual.iter().any(|row| row.len() != T::LEAVES) {
        return false;
    }
    let mut valid = true;
    let matches = rows_match_partial_order(expected, actual, |row| {
        order
            .keys
            .iter()
            .enumerate()
            .map(|(i, sort)| {
                let value = if let Some(indices) = &positions {
                    row.get(indices[i]).cloned()
                } else {
                    linqr::ir::eval_fields(arena.nodes(), arena.params(), sort.expr, &|field| {
                        FieldValue::borrowed(&row[usize::from(field.0)])
                    })
                    .ok()
                };
                valid &= value.is_some();
                match sort.dir {
                    SortDir::Asc => (value, None),
                    SortDir::Desc => (None, value.map(std::cmp::Reverse)),
                }
            })
            .collect::<Vec<_>>()
    });
    matches && valid
}

fn check_projected<D: ConformanceTarget, T: TckEntity>(
    driver: &D,
    outcomes: &mut Vec<TckOutcome>,
    seed: &[T],
    case_name: &'static str,
    cap: CapabilityTag,
    plan: &LogicalPlan<T>,
    order_state: OrderState,
) {
    let expected =
        eval_unfused_projected(None, plan, seed).expect("reference projected query succeeded");
    let (tpl, params) = lower_to_physical(None, plan, Fetch::All).unwrap();
    assert_eq!(
        eval_fused_projected(&tpl, &params, seed).expect("fused projected query succeeded"),
        expected,
    );
    outcomes.push(match driver.execute_projected(seed, &tpl, &params) {
        Ok(actual) if matches_plan(plan, &expected, &actual, order_state) => {
            TckOutcome::Verified(cap)
        }
        Err(e) if e.is_refusal() => TckOutcome::Unsupported(cap),
        other => TckOutcome::Failed {
            case_name,
            capability: cap,
            reason: format!("order_state={order_state:?}, expected {expected:?}, got {other:?}"),
        },
    });
}

fn check_projected_error<D: ConformanceTarget, T: TckEntity>(
    driver: &D,
    outcomes: &mut Vec<TckOutcome>,
    seed: &[T],
    case_name: &'static str,
    capability: CapabilityTag,
    plan: &LogicalPlan<T>,
    expected: EvalError,
) {
    let (tpl, params) = lower_to_physical(None, plan, Fetch::All).unwrap();
    assert_eq!(
        eval_unfused_projected(None, plan, seed),
        Err(expected.clone())
    );
    assert_eq!(
        eval_fused_projected(&tpl, &params, seed),
        Err(expected.clone())
    );
    outcomes.push(match driver.execute_projected(seed, &tpl, &params) {
        Err(StorageError::Eval(actual)) if actual == expected => TckOutcome::Verified(capability),
        Err(err) if err.is_refusal() => TckOutcome::Unsupported(capability),
        other => TckOutcome::Failed {
            case_name,
            capability,
            reason: format!("expected {expected:?}, got {other:?}"),
        },
    });
}

#[allow(clippy::too_many_arguments)]
fn check_multi_projected<D: ConformanceTarget, L: TckEntity, R: TckEntity>(
    driver: &D,
    outcomes: &mut Vec<TckOutcome>,
    left_seed: &[L],
    right_seed: &[R],
    case_name: &'static str,
    cap: CapabilityTag,
    tpl: &PhysicalTemplate,
    params: &[Scalar],
    slot_count: usize,
    order_state: OrderState,
    mem_expected: Option<&[Vec<Scalar>]>,
) {
    assert_eq!(slot_count, tpl.relation_slots());
    let mut relations_vec = Vec::with_capacity(slot_count);
    relations_vec.push(relation_rows(left_seed));
    for _ in 1..slot_count {
        relations_vec.push(relation_rows(right_seed));
    }
    let expected = eval_fused_multi_projected(tpl, params, &relations_vec)
        .expect("fused multi-relation reference oracle succeeded");
    if let Some(mem) = mem_expected {
        assert!(
            rows_match_by_order_state(mem, &expected, order_state),
            "case {case_name}: fused multi-relation oracle {expected:?} disagreed with in-memory oracle {mem:?}"
        );
    }
    outcomes.push(
        match driver.execute_multi_projected(left_seed, right_seed, tpl, params) {
            Ok(actual) if rows_match_by_order_state(&expected, &actual, order_state) => {
                TckOutcome::Verified(cap)
            }
            Err(e) if e.is_refusal() => TckOutcome::Unsupported(cap),
            other => TckOutcome::Failed {
                case_name,
                capability: cap,
                reason: format!(
                    "order_state={order_state:?}, expected {expected:?}, got {other:?}"
                ),
            },
        },
    );
}

fn key_ids<T: TckEntity>(rows: &[T]) -> Vec<Scalar> {
    match T::KEY {
        [k] => rows.iter().map(|r| r.field_scalar(*k)).collect(),
        _ => Vec::new(),
    }
}

/// One row-returning check against Oracle A (`eval_unfused_rows`).
fn check_rows<D: ConformanceTarget, T: TckEntity>(
    driver: &D,
    outcomes: &mut Vec<TckOutcome>,
    seed: &[T],
    case_name: &'static str,
    cap: CapabilityTag,
    plan: Plan<T>,
) {
    let expected = eval_unfused_rows(None, &plan, seed).expect("reference oracle succeeded");
    let order_state = plan.order_state(OrderState::UnorderedBag);
    outcomes.push(match driver.execute_rows(seed, &plan) {
        Ok(actual)
            if matches_plan(
                &plan,
                &relation_rows(&expected),
                &relation_rows(&actual),
                order_state,
            ) =>
        {
            TckOutcome::Verified(cap)
        }
        Ok(actual) => TckOutcome::Failed {
            case_name,
            capability: cap,
            reason: format!(
                "order_state={order_state:?}, expected IDs {:?}, got IDs {:?}",
                key_ids(&expected),
                key_ids(&actual)
            ),
        },
        Err(e) if e.is_refusal() => TckOutcome::Unsupported(cap),
        Err(other) => TckOutcome::Failed {
            case_name,
            capability: cap,
            reason: format!("unexpected engine error: {other:?}"),
        },
    });
}

fn check_bounded_count<D: ConformanceTarget>(
    driver: &D,
    seed: &[Product],
    case_name: &'static str,
    scope: Option<&Plan<Product>>,
    plan: &Plan<Product>,
    bound: usize,
) -> TckOutcome {
    let expected = eval_unfused_rows(scope, plan, seed)
        .unwrap()
        .len()
        .min(bound);
    let question = plan.at_least(bound);
    let (template, params) =
        lower_to_physical(scope.map(|v| &**v), question.plan(), Fetch::All).unwrap();
    match driver.execute_count(seed, &template, &params) {
        Ok(actual) if actual == expected => TckOutcome::Verified(CapabilityTag::BoundedCount),
        Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::BoundedCount),
        other => TckOutcome::Failed {
            case_name,
            capability: CapabilityTag::BoundedCount,
            reason: format!("expected bounded count {expected}, got {other:?}"),
        },
    }
}
