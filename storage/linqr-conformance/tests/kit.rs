//! The kit checked against itself: a driver that refuses everything must not be compliant,
//! and the reference physical-template evaluator verifies every capability and catches every mutant.

use linqr::Queryable;
use linqr_conformance::*;
use linqr_store::*;

#[derive(Clone)]
struct ReferenceDriver;

fn map_input_err(err: EvalError) -> StorageError {
    match err {
        EvalError::NonFiniteFloat | EvalError::InvalidValue(_) => StorageError::value(err),
        EvalError::UnsupportedJoin(msg) => StorageError::unsupported(msg),
        other => StorageError::Eval(other),
    }
}

fn map_eval_err(err: EvalError) -> StorageError {
    match err {
        EvalError::UnsupportedJoin(msg) => StorageError::unsupported(msg),
        other => StorageError::Eval(other),
    }
}

fn validate_seed<T: Queryable>(seed: &[T]) -> Result<(), StorageError> {
    for row in seed {
        for scalar in row.leaf_scalars() {
            scalar.validate().map_err(map_input_err)?;
        }
    }
    Ok(())
}

fn validate_params(params: &[Scalar]) -> Result<(), StorageError> {
    for param in params {
        param.validate().map_err(map_input_err)?;
    }
    Ok(())
}

/// Models how storage drivers store enums by variant name and rank them using the template's
/// `TypedNode` `EnumMeta` tables (so `LexicalEnumSortDriver` is exercised against the kit itself).
fn rebind_rows_to_template_enums(
    mut rows: Vec<Vec<Scalar>>,
    nodes: &[TypedNode],
) -> Vec<Vec<Scalar>> {
    for node in nodes {
        if let (ExprNode::Field(fid), ValueKind::Enum(meta)) = (&node.op, node.ty.kind) {
            let idx = fid.0 as usize;
            for row in &mut rows {
                if let Some(Scalar::Sym(sym)) = row.get(idx)
                    && let Some(rebound) = enum_value(meta, sym.name())
                {
                    row[idx] = rebound;
                }
            }
        }
    }
    rows
}

fn rebind_params_to_template_enums(params: &[Scalar], nodes: &[TypedNode]) -> Vec<Scalar> {
    let mut out = params.to_vec();
    for node in nodes {
        match (&node.op, node.ty.kind) {
            (ExprNode::Param(pid), ValueKind::Enum(meta)) => {
                let idx = pid.0 as usize;
                if let Some(Scalar::Sym(sym)) = out.get(idx)
                    && let Some(rebound) = enum_value(meta, sym.name())
                {
                    out[idx] = rebound;
                }
            }
            (ExprNode::InSet(fid, pid), _) => {
                if let ValueKind::Enum(meta) = nodes[fid.0 as usize].ty.kind {
                    let idx = pid.0 as usize;
                    if let Some(Scalar::List(items)) = out.get_mut(idx) {
                        for item in items {
                            if let Scalar::Sym(sym) = item
                                && let Some(rebound) = enum_value(meta, sym.name())
                            {
                                *item = rebound;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn restore_output_enums(
    rows: Vec<Vec<Scalar>>,
    schema: &'static linqr::entity::Schema,
) -> Vec<Vec<Scalar>> {
    rows.into_iter()
        .map(|mut row| {
            if row.len() == schema.columns.len() {
                for (val, col) in row.iter_mut().zip(&schema.columns) {
                    if let (Scalar::Sym(sym), Some(variants)) = (val.clone(), col.variants)
                        && let Some(orig) = enum_value(EnumMeta { variants }, sym.name())
                    {
                        *val = orig;
                    }
                }
            }
            row
        })
        .collect()
}

impl ConformanceTarget for ReferenceDriver {
    const NAME: &'static str = "ReferenceDriver";

    fn execute_template_rows<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<T>, StorageError> {
        let rows = self.execute_projected(seed, tpl, params)?;
        decode_rows(restore_output_enums(rows, T::schema()))
    }

    fn execute_count<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<usize, StorageError> {
        validate_seed(seed)?;
        validate_params(params)?;
        let rows = rebind_rows_to_template_enums(relation_rows(seed), &tpl.nodes);
        let rebound_params = rebind_params_to_template_enums(params, &tpl.nodes);
        eval_fused_multi_count(tpl, &rebound_params, &[rows]).map_err(map_eval_err)
    }

    fn execute_exists<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<bool, StorageError> {
        validate_seed(seed)?;
        validate_params(params)?;
        let rows = rebind_rows_to_template_enums(relation_rows(seed), &tpl.nodes);
        let rebound_params = rebind_params_to_template_enums(params, &tpl.nodes);
        eval_fused_multi_exists(tpl, &rebound_params, &[rows]).map_err(map_eval_err)
    }

    fn execute_aggregate<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Scalar>, StorageError> {
        validate_seed(seed)?;
        validate_params(params)?;
        let rows = rebind_rows_to_template_enums(relation_rows(seed), &tpl.nodes);
        let rebound_params = rebind_params_to_template_enums(params, &tpl.nodes);
        let mut vals = match eval_fused_multi_aggregate(tpl, &rebound_params, &[rows]) {
            Ok(vals) => vals,
            Err(StorageError::Eval(err)) => return Err(map_eval_err(err)),
            Err(other) => return Err(other),
        };
        // Restore canonical schema enum variants on aggregate outputs when original variants exist:
        if let TerminalDemand::Aggregate(ops) = &tpl.demand {
            for (val, op) in vals.iter_mut().zip(ops) {
                if let (Scalar::Sym(sym), Some(expr)) = (val.clone(), op.expr())
                    && let ExprNode::Field(fid) = tpl.node(expr)
                    && let Some(variants) = T::schema().col(*fid).variants
                    && let Some(orig) = enum_value(EnumMeta { variants }, sym.name())
                {
                    *val = orig;
                }
            }
        }
        Ok(vals)
    }

    fn execute_projected<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        validate_seed(seed)?;
        validate_params(params)?;
        let rows = rebind_rows_to_template_enums(relation_rows(seed), &tpl.nodes);
        let rebound_params = rebind_params_to_template_enums(params, &tpl.nodes);
        eval_fused_multi_projected(tpl, &rebound_params, &[rows]).map_err(map_eval_err)
    }

    fn execute_multi_projected<L: TckEntity, R: TckEntity>(
        &self,
        left_seed: &[L],
        right_seed: &[R],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        validate_seed(left_seed)?;
        validate_seed(right_seed)?;
        validate_params(params)?;
        let count = tpl.relation_slots();
        let mut relations = Vec::with_capacity(count);
        relations.push(rebind_rows_to_template_enums(
            relation_rows(left_seed),
            &tpl.nodes,
        ));
        for _ in 1..count {
            relations.push(relation_rows(right_seed));
        }
        let rebound_params = rebind_params_to_template_enums(params, &tpl.nodes);
        eval_fused_multi_projected(tpl, &rebound_params, &relations).map_err(map_eval_err)
    }
}

#[test]
fn reference_driver_is_certified_across_every_capability_and_mutant() {
    let report = certify(&ReferenceDriver).unwrap_or_else(|why| panic!("{why}"));
    assert!(report.is_compliant());
    assert!(report.missing_mandatory.is_empty());
    assert_eq!(
        report.verified_capabilities.len(),
        CapabilityTag::ALL.len(),
        "ReferenceDriver must verify every capability: {:#?}",
        report.outcomes
    );
    assert_eq!(
        report
            .verified_capabilities
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        CapabilityTag::ALL,
    );
}

#[test]
fn a_driver_that_rejects_everything_is_not_compliant() {
    let report = run_conformance_suite(&RejectAllDriver);
    assert!(!report.is_compliant());
    assert_eq!(report.missing_mandatory, MANDATORY_BASELINE_CAPABILITIES);
    // Refusing a value the engine cannot store is the one honest refusal the kit accepts.
    assert_eq!(
        report.verified_capabilities.into_iter().collect::<Vec<_>>(),
        [CapabilityTag::NulInText]
    );
    assert!(certify(&RejectAllDriver).is_err());
}

#[test]
fn a_total_order_is_compared_as_a_sequence_and_anything_else_as_a_bag() {
    use linqr_store::OrderState::*;
    assert!(rows_match_by_order_state(
        &[1, 2, 2],
        &[2, 1, 2],
        UnorderedBag
    ));
    assert!(rows_match_by_order_state(
        &[1, 2, 2],
        &[2, 1, 2],
        PartialOrder
    ));
    assert!(!rows_match_by_order_state(
        &[1, 2, 2],
        &[2, 1, 2],
        TotalOrder
    ));
    assert!(!rows_match_by_order_state(
        &[1, 2, 2],
        &[1, 1, 2],
        UnorderedBag
    ));
    assert!(!rows_match_by_order_state(
        &[1, 2],
        &[1, 2, 2],
        UnorderedBag
    ));
}

#[test]
fn partial_order_allows_only_permutations_within_ties() {
    let expected = [(1, "a"), (1, "b"), (2, "c")];
    let key = |r: &(i32, &str)| r.0;
    assert!(rows_match_partial_order(
        &expected,
        &[(1, "b"), (1, "a"), (2, "c")],
        key
    ));
    let wrong = [(2, "c"), (1, "a"), (1, "b")];
    assert!(!rows_match_partial_order(&expected, &wrong, key));
    assert!(!rows_match_partial_order(&wrong, &wrong, key));
    assert!(!rows_match_partial_order(
        &expected,
        &[(1, "a"), (1, "a"), (2, "c")],
        key
    ));
}

#[test]
fn an_unrun_optional_capability_is_not_a_refusal() {
    let mut report = run_conformance_suite(&ReferenceDriver);
    let tag = CapabilityTag::TextPattern;
    report
        .outcomes
        .retain(|o| !matches!(o, TckOutcome::Verified(c) if *c == tag));
    report.verified_capabilities.remove(&tag);
    assert!(!report.is_compliant());
    report.outcomes.push(TckOutcome::Unsupported(tag));
    assert!(report.is_compliant());
    report.verified_capabilities.insert(tag);
    assert!(!report.is_compliant());
}

#[path = "support/matrix.rs"]
mod matrix;

#[test]
fn published_profiles_reject_changed_results_and_stripped_conditions() {
    let mut report = run_conformance_suite(&ReferenceDriver);
    report.driver_name = "linqr-parquet";
    matrix::check(&report);
    // Identical answers under an explicit allowance cannot substantiate the native profile.
    report.local_budget = Some(256);
    assert!(matrix::compare(&report, matrix::MATRIX).is_err());
    report.local_budget = None;
    let stripped = matrix::MATRIX.replace("verified by rejecting the value", "verified");
    assert!(
        matrix::compare(&report, &stripped)
            .unwrap_err()
            .contains("NonFiniteFloatGuard")
    );
    let tag = CapabilityTag::TextPattern;
    report.outcomes.push(TckOutcome::Unsupported(tag));
    report.verified_capabilities.remove(&tag);
    assert!(report.is_compliant());
    assert!(
        matrix::compare(&report, matrix::MATRIX)
            .unwrap_err()
            .contains("TextPattern")
    );
}
