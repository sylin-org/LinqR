use super::*;

pub(super) fn validate_join_key(ty: ColType) -> Result<(), DocShapeRefusal> {
    match ty {
        ColType::I64
        | ColType::U64
        | ColType::Text
        | ColType::Bool
        | ColType::Sym
        | ColType::Decimal
        | ColType::Uuid
        | ColType::Date
        | ColType::Timestamp
        | ColType::Duration
        | ColType::Bytes
        | ColType::F64 => Ok(()),
        _ => Err(DocShapeRefusal::UnsupportedJoinKey(ty)),
    }
}

pub(super) fn validate_nodes(
    nodes: &[TypedNode],
    dialect: DocDialect,
) -> Result<(), DocShapeRefusal> {
    for n in nodes {
        match n.op {
            ExprNode::Matches(..) => {
                return Err(DocShapeRefusal::Operator("wildcard text predicate"));
            }
            ExprNode::Lower(_) | ExprNode::Upper(_) if !dialect.unicode_case_fold => {
                return Err(DocShapeRefusal::Operator(
                    "Unicode case folding (MongoDB $toLower/$toUpper are ASCII-only)",
                ));
            }
            ExprNode::Arith(ArithOp::Div, ..)
                if !dialect.exact_decimal_div && n.ty.kind == ValueKind::Decimal =>
            {
                return Err(DocShapeRefusal::Operator("exact Decimal division"));
            }
            ExprNode::VectorDistance { .. } if !dialect.vector_distance => {
                return Err(DocShapeRefusal::Operator("vector distance"));
            }
            _ if !dialect.vector_distance && matches!(n.ty.kind, ValueKind::Vector(_)) => {
                return Err(DocShapeRefusal::Operator("vector column"));
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn compile_subquery(
    sub: &PhysicalSubquery,
    dialect: DocDialect,
    bytes_order_op: &Cell<Option<&'static str>>,
    out: &mut Vec<DocVal>,
) -> Result<(), DocShapeRefusal> {
    validate_nodes(&sub.nodes, dialect)?;
    let syn_prefix = crate::conflict_free_prefix_for_schema(sub.schema);
    let cx = Cx {
        schema: sub.schema,
        nodes: &sub.nodes,
        strip_left_prefix: 0,
        fold: None,
        semi_join_left: None,
        bytes_order_op,
        syn: &syn_prefix,
        dialect,
        array_depth: 0,
    };
    cx.compile_groups(&sub.groups, out)?;
    let _ = cx.compile_block_slice(&sub.blocks, out)?;
    Ok(())
}

pub(super) fn comparison_name(op: CmpOp) -> &'static str {
    match op {
        CmpOp::Eq => "$eq",
        CmpOp::Ne => "$ne",
        CmpOp::Lt => "$lt",
        CmpOp::Le => "$lte",
        CmpOp::Gt => "$gt",
        CmpOp::Ge => "$gte",
    }
}

/// Engine-agnostic compiler lowering [`PhysicalTemplate`] to [`DocPipeline`].
pub struct DocumentCompiler;

impl PlanCompiler for DocumentCompiler {
    type Artifact = DocPipeline;
    type Refusal = DocShapeRefusal;

    fn compile(tpl: &PhysicalTemplate) -> Result<DocPipeline, DocShapeRefusal> {
        Self::compile_with_output_total(tpl, false)
    }
}

/// Variant of [`DocumentCompiler`] that attaches an exact output total via `$setWindowFields`
/// for watched and paged cursor executions.
pub struct CountedDocumentCompiler;

impl PlanCompiler for CountedDocumentCompiler {
    type Artifact = DocPipeline;
    type Refusal = DocShapeRefusal;

    fn compile(tpl: &PhysicalTemplate) -> Result<DocPipeline, DocShapeRefusal> {
        DocumentCompiler::compile_with_output_total(tpl, true)
    }
}

impl DocumentCompiler {
    /// Compiles `tpl` for [`DocDialect::JSONDOC`], optionally wrapping output rows with an exact total count.
    pub fn compile_with_output_total(
        tpl: &PhysicalTemplate,
        exact_output_total: bool,
    ) -> Result<DocPipeline, DocShapeRefusal> {
        Self::compile_with_dialect(tpl, DocDialect::JSONDOC, exact_output_total)
    }

    /// Compiles `tpl` for the given [`DocDialect`], optionally attaching an exact output total.
    pub fn compile_with_dialect(
        tpl: &PhysicalTemplate,
        dialect: DocDialect,
        exact_output_total: bool,
    ) -> Result<DocPipeline, DocShapeRefusal> {
        validate_nodes(&tpl.nodes, dialect)?;
        let bytes_order_op = Cell::new(None);
        let mut out = Vec::new();

        // 1. Multi-relation `INNER JOIN` / `LEFT JOIN` tree (if any).
        if let Some(join) = &tpl.join {
            compile_subquery(&join.base, dialect, &bytes_order_op, &mut out)?;
            let total_steps = join.steps.len();
            for (step_idx, step) in join.steps.iter().enumerate() {
                let strip_left = (total_steps - 1) - step_idx;
                let mut let_vars = Vec::with_capacity(step.key_pairs.len());
                let mut match_preds = Vec::with_capacity(step.key_pairs.len() * 3);

                for (i, &(left_key, right_key)) in step.key_pairs.iter().enumerate() {
                    let left_col = tpl.schema.col(left_key);
                    validate_join_key(left_col.ty)?;
                    let right_col = step.right.schema.col(right_key);
                    validate_join_key(right_col.ty)?;

                    // After `$replaceWith: { left: "$$ROOT" }`, the left document has the
                    // `"left"` wrapper for this step, so stripping `strip_left` leading `"left"`
                    // segments from `tpl.schema` yields the exact path at this step.
                    debug_assert!(left_col.path.len() > strip_left);
                    debug_assert!(left_col.path[..strip_left].iter().all(|&s| s == "left"));
                    let left_path = left_col.path[strip_left..].join(".");
                    let right_path = right_col.path.join(".");

                    let var_name = format!("k{i}");
                    let var_ref = lit_str(format!("$${var_name}"));
                    let right_ref = lit_str(format!("${right_path}"));
                    let_vars.push((Cow::Owned(var_name), lit_str(format!("${left_path}"))));
                    match_preds.push(present(var_ref.clone()));
                    match_preds.push(present(right_ref.clone()));
                    match_preds.push(d([("$eq", arr([right_ref, var_ref]))]));
                }

                let mut foreign = Vec::new();
                compile_subquery(&step.right, dialect, &bytes_order_op, &mut foreign)?;
                if !match_preds.is_empty() {
                    foreign.push(d([(
                        "$match",
                        d([("$expr", d([("$and", DocVal::Arr(match_preds))]))]),
                    )]));
                }
                if let Some(res) = &step.residual {
                    validate_nodes(&res.nodes, dialect)?;
                    let left_captures = RefCell::new(BTreeSet::new());
                    let res_syn = crate::conflict_free_prefix_for_schema(res.schema);
                    let res_cx = Cx {
                        schema: res.schema,
                        nodes: &res.nodes,
                        strip_left_prefix: 0,
                        fold: None,
                        semi_join_left: Some(SemiJoinLeft {
                            left_width: res.left_width,
                            right_schema: step.right.schema,
                            captures: &left_captures,
                        }),
                        bytes_order_op: &bytes_order_op,
                        syn: &res_syn,
                        dialect,
                        array_depth: 0,
                    };
                    let res_expr = res_cx.test(res.root);
                    for lf in left_captures.into_inner() {
                        let left_col = tpl.schema.col(lf);
                        debug_assert!(left_col.path.len() > strip_left);
                        debug_assert!(left_col.path[..strip_left].iter().all(|&s| s == "left"));
                        let left_path = left_col.path[strip_left..].join(".");
                        let_vars.push((
                            Cow::Owned(format!("l{}", lf.0)),
                            lit_str(format!("${left_path}")),
                        ));
                    }
                    foreign.push(d([("$match", d([("$expr", res_expr)]))]));
                }

                out.push(d([("$replaceWith", d([("left", lit_str("$$ROOT"))]))]));
                out.push(d([(
                    "$lookup",
                    d([
                        ("from", DocVal::Relation(step.relation_slot)),
                        ("let", DocVal::Doc(let_vars)),
                        ("pipeline", DocVal::Arr(foreign)),
                        ("as", lit_str("right")),
                    ]),
                )]));
                let unwind_stage = match step.kind {
                    PhysicalJoinKind::Inner => d([("$unwind", lit_str("$right"))]),
                    PhysicalJoinKind::Left => d([(
                        "$unwind",
                        d([
                            ("path", lit_str("$right")),
                            ("preserveNullAndEmptyArrays", lit_bool(true)),
                        ]),
                    )]),
                };
                out.push(unwind_stage);
                out.push(d([(
                    "$set",
                    d([(
                        "_id",
                        d([
                            ("left", lit_str("$left._id")),
                            ("right", lit_str("$right._id")),
                        ]),
                    )]),
                )]));

                let syn_prefix = crate::conflict_free_prefix(tpl);
                if !step.filters.is_empty() {
                    let step_cx = Cx {
                        schema: tpl.schema,
                        nodes: &tpl.nodes,
                        strip_left_prefix: strip_left,
                        fold: None,
                        semi_join_left: None,
                        bytes_order_op: &bytes_order_op,
                        syn: &syn_prefix,
                        dialect,
                        array_depth: 0,
                    };
                    for &fid in &step.filters {
                        out.push(d([("$match", step_cx.matcher(fid))]));
                    }
                }
            }
        }

        // 2. Root groups (`$group` / `.distinct()`) and post-group / ungrouped blocks.
        let syn_prefix = crate::conflict_free_prefix(tpl);
        let cx = Cx {
            schema: tpl.schema,
            nodes: &tpl.nodes,
            strip_left_prefix: 0,
            fold: None,
            semi_join_left: None,
            bytes_order_op: &bytes_order_op,
            syn: &syn_prefix,
            dialect,
            array_depth: 0,
        };
        cx.compile_groups(&tpl.groups, &mut out)?;
        let established = if matches!(tpl.demand, TerminalDemand::Aggregate(_)) {
            Vec::new()
        } else {
            cx.compile_block_slice(&tpl.blocks, &mut out)?
        };

        // 3. Terminal demand stage.
        let last_group: Option<&GroupSegment> = tpl.groups.last();
        let result = match &tpl.demand {
            TerminalDemand::Rows(shape) | TerminalDemand::First(shape) => {
                if matches!(tpl.demand, TerminalDemand::First(_)) {
                    out.push(d([("$limit", lit_i64(1))]));
                }
                let mut projected = None;
                if exact_output_total {
                    projected = cx.counted_projection(last_group, shape, &established, &mut out);
                } else {
                    match shape {
                        ProjectionShape::AllEntityColumns => {
                            if let Some(last_seg) = last_group {
                                let g = last_seg.generation();
                                let width = last_seg.slot_count();
                                let mut fields = vec![(Cow::Borrowed("_id"), lit_i32(0))];
                                for i in 0..width {
                                    fields.push((
                                        Cow::Owned(format!("c{i}")),
                                        lit_str(format!("${}g{g}_{i}", cx.syn)),
                                    ));
                                }
                                out.push(d([("$project", DocVal::Doc(fields))]));
                                projected = Some(width);
                            } else {
                                out.push(d([("$project", d([("_id", lit_i32(0))]))]));
                            }
                        }
                        ProjectionShape::Exprs(es) => {
                            let mut fields = vec![(Cow::Borrowed("_id"), lit_i32(0))];
                            fields.extend(cx.projected_fields(es));
                            out.push(d([("$project", DocVal::Doc(fields))]));
                            projected = Some(es.len());
                        }
                    }
                }
                if projected.is_some() {
                    DocumentResult::Projected
                } else {
                    DocumentResult::Documents
                }
            }
            TerminalDemand::Aggregate(ops) => {
                cx.compile_aggregate_demand(ops, &tpl.projection_checks, &tpl.blocks, &mut out)?;
                let defaults = ops
                    .iter()
                    .map(|op| op.empty_scalar())
                    .collect::<Result<_, _>>()
                    .map_err(|_| DocShapeRefusal::Operator("non-numeric sum total"))?;
                DocumentResult::Aggregate(defaults)
            }
            TerminalDemand::Count => {
                if tpl.projection_checks.is_empty() {
                    out.push(d([("$count", lit_str("n"))]));
                } else {
                    // A bare count lets the engine discard a preceding projection.
                    // Consume every checked expression in the same constant-space fold.
                    let mut fields = vec![
                        (Cow::Borrowed("_id"), null()),
                        (Cow::Borrowed("n"), d([("$sum", lit_i32(1))])),
                    ];
                    fields.extend(
                        cx.projected_fields(&tpl.projection_checks)
                            .map(|(name, value)| (name, d([("$min", present(value))]))),
                    );
                    out.push(d([("$group", DocVal::Doc(fields))]));
                }
                DocumentResult::Count
            }
            TerminalDemand::Exists => {
                out.push(d([("$limit", lit_i64(1))]));
                let mut fields = vec![(Cow::Borrowed("_id"), lit_i32(1))];
                fields.extend(
                    cx.projected_fields(&tpl.projection_checks)
                        .map(|(name, value)| (name, present(value))),
                );
                out.push(d([("$project", DocVal::Doc(fields))]));
                DocumentResult::Exists
            }
        };

        let bytes_order_op = bytes_order_op.get();
        if !dialect.bytes_order
            && let Some(op) = bytes_order_op
        {
            return Err(DocShapeRefusal::Operator(op));
        }

        Ok(DocPipeline {
            stages: out,
            result,
            outputs: tpl.output_types(),
            bytes_order_op,
            relation_slots: tpl.relation_slots(),
        })
    }
}

/// Compiles a filter expression from `tpl` into a `$match` [`DocVal`] (for collection validators).
/// Also returns whether byte-string ordering was encountered.
pub fn compile_filter_matcher(
    tpl: &PhysicalTemplate,
    filter: ExprId,
) -> Result<(DocVal, Option<&'static str>), DocShapeRefusal> {
    compile_filter_matcher_with_dialect(tpl, filter, DocDialect::JSONDOC)
}

/// Compiles a filter expression from `tpl` into a `$match` [`DocVal`] for a specific [`DocDialect`].
pub fn compile_filter_matcher_with_dialect(
    tpl: &PhysicalTemplate,
    filter: ExprId,
    dialect: DocDialect,
) -> Result<(DocVal, Option<&'static str>), DocShapeRefusal> {
    validate_nodes(&tpl.nodes, dialect)?;
    let bytes_order_op = Cell::new(None);
    let syn_prefix = crate::conflict_free_prefix(tpl);
    let cx = Cx {
        schema: tpl.schema,
        nodes: &tpl.nodes,
        strip_left_prefix: 0,
        fold: None,
        semi_join_left: None,
        bytes_order_op: &bytes_order_op,
        syn: &syn_prefix,
        dialect,
        array_depth: 0,
    };
    let doc = cx.matcher(filter);
    let bytes_op = bytes_order_op.get();
    if !dialect.bytes_order
        && let Some(op) = bytes_op
    {
        return Err(DocShapeRefusal::Operator(op));
    }
    Ok((doc, bytes_op))
}

static DOC_CACHE: ArtifactCache<DocPipeline> = ArtifactCache::new();
static COUNTED_DOC_CACHE: ArtifactCache<DocPipeline> = ArtifactCache::new();

/// Cache activity for ordinary document pipelines, shared by document adapters.
pub fn document_cache_stats() -> ArtifactCacheStats {
    DOC_CACHE.stats()
}

/// Cache activity for document pipelines that attach exact output totals.
pub fn counted_document_cache_stats() -> ArtifactCacheStats {
    COUNTED_DOC_CACHE.stats()
}

/// Compiles or retrieves a cached value-free [`DocPipeline`] for `tpl`.
pub fn compile_cached_document(
    tpl: &PhysicalTemplate,
) -> Result<(Arc<DocPipeline>, bool), DocShapeRefusal> {
    DOC_CACHE.get_or_compile::<DocumentCompiler>(tpl)
}

/// Compiles or retrieves a cached value-free [`DocPipeline`] with `$setWindowFields` exact output totals.
pub fn compile_cached_counted_document(
    tpl: &PhysicalTemplate,
) -> Result<(Arc<DocPipeline>, bool), DocShapeRefusal> {
    COUNTED_DOC_CACHE.get_or_compile::<CountedDocumentCompiler>(tpl)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{
        AggregateOp, ArithOp, PhysicalJoinSpec, PhysicalJoinStep, PlanArena, Real, ScalarKind,
    };
    use linqr::join::Pair;
    use linqr::prelude::*;

    #[derive(Queryable)]
    struct UserAccount {
        id: u64,
        region: Option<String>,
        score: i64,
        weight: f64,
    }

    #[derive(Queryable)]
    struct Line {
        order_id: u64,
        tenant: u64,
        sku: String,
    }

    #[derive(Queryable)]
    struct SkuInfo {
        tenant: u64,
        sku: String,
    }

    fn empty_block() -> QueryBlock {
        QueryBlock {
            requires_input: false,
            filter: None,
            semi_joins: Vec::new(),
            order_checks: Vec::new(),
            local_order_len: 0,
            ordering: PhysicalOrdering::Unordered,
            window: PhysicalWindow::Unbounded,
            group_window: None,
        }
    }

    #[test]
    fn default_collection_name_uses_snake_case_plural() {
        assert_eq!(collection_name(UserAccount::schema()), "user_accounts");
        assert_eq!(collection_name(Line::schema()), "lines");
    }

    #[test]
    fn document_pipeline_holds_no_values_or_collection_names_and_is_cached() {
        let build = |needle: &str| {
            let mut arena = PlanArena::for_schema(UserAccount::schema());
            let region = arena.intern(ExprNode::Field(FieldId(1)));
            let lowered = arena.intern(ExprNode::Lower(region));
            let pat = arena.alloc_param_id(Scalar::Str(needle.to_owned()));
            let ends = arena.intern(ExprNode::EndsWith(lowered, pat));
            let score = arena.intern(ExprNode::Field(FieldId(2)));
            let id = arena.intern(ExprNode::Field(FieldId(0)));
            let weight = arena.intern(ExprNode::Field(FieldId(3)));
            let two_u64 = arena.bind_param(Scalar::U64(2));
            let half_w = arena.bind_param(Scalar::F64(Real(0.5)));
            let id_div = arena.intern(ExprNode::Arith(ArithOp::Div, id, two_u64));
            let w_div = arena.intern(ExprNode::Arith(ArithOp::Div, weight, half_w));
            let (nodes, params) = arena.into_parts();
            let param_kinds: Vec<ScalarKind> = params.iter().map(Scalar::kind).collect();
            let mut block = empty_block();
            block.filter = Some(ends);
            let tpl = PhysicalTemplate {
                mandatory_scope: Vec::new(),
                schema: UserAccount::schema(),
                nodes,
                param_kinds,
                join: None,
                groups: Vec::new(),
                blocks: vec![block],
                projection_checks: Vec::new(),
                demand: TerminalDemand::Rows(ProjectionShape::Exprs(vec![score, id_div, w_div])),
            };
            (tpl, params)
        };

        let (tpl_a, params_a) = build("secret-suffix");
        let (tpl_b, params_b) = build("other-suffix");
        assert_eq!(tpl_a, tpl_b);
        assert_ne!(params_a, params_b);

        let (p1, _) = compile_cached_document(&tpl_a).unwrap();
        let (p2, hit) = compile_cached_document(&tpl_b).unwrap();
        assert!(hit && Arc::ptr_eq(&p1, &p2));

        let dbg = format!("{p1:?}");
        assert!(!dbg.contains("secret-suffix"), "{dbg}");
        assert!(dbg.contains("$toLower"), "{dbg}");
        assert!(dbg.contains("SuffixRegex(ParamId(0))"), "{dbg}");
        assert!(dbg.contains("$trunc"), "{dbg}");
        assert!(
            dbg.contains(OVERFLOW_TAG) && dbg.contains(ZERO_DIVISOR_TAG),
            "{dbg}"
        );
    }

    #[test]
    fn associative_i64_sum_skips_window_barrier_and_checks_bounds_at_completion() {
        let mut arena = PlanArena::for_schema(UserAccount::schema());
        let score = arena.intern(ExprNode::Field(FieldId(2)));
        let tpl = PhysicalTemplate {
            mandatory_scope: Vec::new(),
            schema: UserAccount::schema(),
            nodes: arena.into_parts().0,
            param_kinds: Vec::new(),
            join: None,
            groups: Vec::new(),
            blocks: vec![empty_block()],
            projection_checks: Vec::new(),
            demand: TerminalDemand::Aggregate(vec![AggregateOp::Sum {
                expr: score,
                total: ValueKind::I64,
            }]),
        };
        let pipe = DocumentCompiler::compile(&tpl).unwrap();
        let dbg = format!("{pipe:?}");
        assert!(!dbg.contains("$setWindowFields"), "{dbg}");
        assert!(dbg.contains("$toDecimal"), "{dbg}");
        assert!(dbg.contains("$convert"), "{dbg}");
        assert!(dbg.contains(OVERFLOW_TAG), "{dbg}");
    }

    #[test]
    fn composite_left_join_and_semi_join_use_relation_slot_holes() {
        type Joined = Pair<Line, SkuInfo>;
        let mut arena = PlanArena::for_schema(Joined::schema());
        // Post-join filter on `right.sku` (`FieldId(Line::LEAVES + 1)`)
        let r_sku = arena.intern(ExprNode::Field(FieldId((Line::LEAVES + 1) as u16)));
        let is_not_null = arena.intern(ExprNode::IsNotNull(r_sku));

        let base = PhysicalSubquery {
            mandatory_scope: Vec::new(),
            schema: Line::schema(),
            nodes: Vec::new(),
            groups: Vec::new(),
            blocks: vec![empty_block()],
        };
        let right = PhysicalSubquery {
            mandatory_scope: Vec::new(),
            schema: SkuInfo::schema(),
            nodes: Vec::new(),
            groups: Vec::new(),
            blocks: vec![empty_block()],
        };
        let step = PhysicalJoinStep {
            kind: PhysicalJoinKind::Left,
            relation_slot: RelationSlot(1),
            right: right.clone(),
            key_pairs: vec![(FieldId(1), FieldId(0)), (FieldId(2), FieldId(1))],
            residual: None,
            left_width: Line::LEAVES as u16,
            filters: vec![is_not_null],
        };
        let tpl = PhysicalTemplate {
            mandatory_scope: Vec::new(),
            schema: Joined::schema(),
            nodes: arena.into_parts().0,
            param_kinds: Vec::new(),
            join: Some(PhysicalJoinSpec {
                base,
                steps: vec![step],
            }),
            groups: Vec::new(),
            blocks: vec![empty_block()],
            projection_checks: Vec::new(),
            demand: TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        };
        let pipe = DocumentCompiler::compile(&tpl).unwrap();
        assert_eq!(pipe.relation_slots, 2);
        let dbg = format!("{pipe:?}");
        assert!(dbg.contains("Relation(RelationSlot(1))"), "{dbg}");
        assert!(dbg.contains("preserveNullAndEmptyArrays"), "{dbg}");
        assert!(dbg.contains("\"k0\"") && dbg.contains("\"k1\""), "{dbg}");

        let mut sj_block = empty_block();
        sj_block.semi_joins.push(PhysicalSemiJoin {
            relation_slot: RelationSlot(1),
            presence: true,
            key_pairs: vec![(FieldId(1), FieldId(0)), (FieldId(2), FieldId(1))],
            residual: None,
            right,
        });
        let stpl = PhysicalTemplate {
            mandatory_scope: Vec::new(),
            schema: Line::schema(),
            nodes: Vec::new(),
            param_kinds: Vec::new(),
            join: None,
            groups: Vec::new(),
            blocks: vec![sj_block],
            projection_checks: Vec::new(),
            demand: TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        };
        let spipe = DocumentCompiler::compile(&stpl).unwrap();
        assert_eq!(spipe.relation_slots, 2);
        let sdbg = format!("{spipe:?}");
        assert!(sdbg.contains("Relation(RelationSlot(1))"), "{sdbg}");
        assert!(sdbg.contains("\"k0\"") && sdbg.contains("\"k1\""), "{sdbg}");
    }
}
