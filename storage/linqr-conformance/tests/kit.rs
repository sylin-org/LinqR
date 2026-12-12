//! The kit checked against itself: a driver that refuses everything must not be compliant,
//! and the reference physical-template evaluator verifies all 34 capabilities and catches every mutant.

use linqr::Queryable;
use linqr_conformance::*;
use linqr_storage::*;

#[derive(Clone)]
struct ReferenceDriver;

fn map_eval_err(err: EvalError) -> StorageError {
    match err {
        EvalError::NonFiniteFloat | EvalError::InvalidValue(_) => StorageError::value(err),
        EvalError::UnsupportedJoin(msg) => StorageError::unsupported(msg),
        other => StorageError::Eval(other),
    }
}

fn validate_seed<T: Queryable>(seed: &[T]) -> Result<(), StorageError> {
    for row in seed {
        for scalar in row.leaf_scalars() {
            scalar.validate().map_err(map_eval_err)?;
        }
    }
    Ok(())
}

fn validate_params(params: &[Scalar]) -> Result<(), StorageError> {
    for param in params {
        param.validate().map_err(map_eval_err)?;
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
                if let Some(Scalar::Sym(sym)) = row.get(idx) {
                    if let Some(rebound) = enum_value(meta, sym.name()) {
                        row[idx] = rebound;
                    }
                }
            }
        }
    }
    rows
}

fn rebind_params_to_template_enums(params: &[Scalar], nodes: &[TypedNode]) -> Vec<Scalar> {
    let mut out = params.to_vec();
    let field_enum = |fid: FieldId| -> Option<EnumMeta> {
        nodes.iter().find_map(|n| match (&n.op, n.ty.kind) {
            (ExprNode::Field(f), ValueKind::Enum(m)) if *f == fid => Some(m),
            _ => None,
        })
    };
    for node in nodes {
        match (&node.op, node.ty.kind) {
            (ExprNode::Param(pid), ValueKind::Enum(meta)) => {
                let idx = pid.0 as usize;
                if let Some(Scalar::Sym(sym)) = out.get(idx) {
                    if let Some(rebound) = enum_value(meta, sym.name()) {
                        out[idx] = rebound;
                    }
                }
            }
            (ExprNode::InSet(fid, pid), _) => {
                if let Some(meta) = field_enum(*fid) {
                    let idx = pid.0 as usize;
                    if let Some(Scalar::List(items)) = out.get_mut(idx) {
                        for item in items {
                            if let Scalar::Sym(sym) = item {
                                if let Some(rebound) = enum_value(meta, sym.name()) {
                                    *item = rebound;
                                }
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

fn restore_output_enums(rows: Vec<Vec<Scalar>>, schema: &'static linqr::entity::Schema) -> Vec<Vec<Scalar>> {
    rows.into_iter()
        .map(|mut row| {
            if row.len() == schema.columns.len() {
                for (val, col) in row.iter_mut().zip(&schema.columns) {
                    if let (Scalar::Sym(sym), Some(variants)) = (val.clone(), col.variants) {
                        if let Some(orig) = enum_value(EnumMeta { variants }, sym.name()) {
                            *val = orig;
                        }
                    }
                }
            }
            row
        })
        .collect()
}

impl ConformanceTarget for ReferenceDriver {
    const NAME: &'static str = "ReferenceDriver";

    fn execute_rows<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<T>, StorageError> {
        validate_seed(seed)?;
        validate_params(params)?;
        let rows = rebind_rows_to_template_enums(relation_rows(seed), &tpl.nodes);
        let rebound_params = rebind_params_to_template_enums(params, &tpl.nodes);
        let mut row_tpl = tpl.clone();
        row_tpl.demand = match &tpl.demand {
            TerminalDemand::First(_) => TerminalDemand::First(ProjectionShape::AllEntityColumns),
            _ => TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        };
        let out = eval_fused_multi_projected(&row_tpl, &rebound_params, &[rows])
            .map_err(map_eval_err)?;
        let restored = restore_output_enums(out, T::schema());
        Ok(restored
            .into_iter()
            .map(|r| T::from_row(&mut r.into_iter()))
            .collect())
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
                if let (Scalar::Sym(sym), Some(expr)) = (val.clone(), op.expr()) {
                    if let ExprNode::Field(fid) = tpl.node(expr) {
                        if let Some(variants) = T::schema().col(*fid).variants {
                            if let Some(orig) = enum_value(EnumMeta { variants }, sym.name()) {
                                *val = orig;
                            }
                        }
                    }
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
        let count = relation_slot_count(tpl);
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
fn reference_driver_is_certified_across_all_34_capabilities_and_every_mutant_is_caught() {
    assert_eq!(CapabilityTag::ALL.len(), 34);
    let report = certify(&ReferenceDriver).unwrap_or_else(|why| panic!("{why}"));
    assert!(report.is_compliant());
    assert!(report.missing_mandatory.is_empty());
    assert_eq!(
        report.verified_capabilities.len(),
        34,
        "ReferenceDriver must verify all 34/34 capabilities: {:#?}",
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
    use linqr_storage::OrderState::*;
    assert!(rows_match_by_order_state(&[1, 2, 2], &[2, 1, 2], UnorderedBag));
    assert!(rows_match_by_order_state(&[1, 2, 2], &[2, 1, 2], PartialOrder));
    assert!(!rows_match_by_order_state(&[1, 2, 2], &[2, 1, 2], TotalOrder));
    assert!(!rows_match_by_order_state(&[1, 2, 2], &[1, 1, 2], UnorderedBag));
    assert!(!rows_match_by_order_state(&[1, 2], &[1, 2, 2], UnorderedBag));
}
