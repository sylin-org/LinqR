use super::*;

enum LoweredStage {
    Logical(LogicalStage),
    SemiJoin(PhysicalSemiJoin),
}

pub(super) fn subquery_can_error(sub: &PhysicalSubquery) -> bool {
    sub.groups.iter().any(|g| g.must_evaluate)
        || sub.blocks.iter().any(|block| block.can_error(&sub.nodes))
}

#[derive(Default)]
struct BlockBuilder {
    filter: Option<ExprId>,
    semi_joins: Vec<PhysicalSemiJoin>,
    sorts: Vec<SortSpec>,
    order_checks: Vec<ExprId>,
    skip: usize,
    take: Option<usize>,
}

impl BlockBuilder {
    fn has_window(&self) -> bool {
        self.skip > 0 || self.take.is_some()
    }

    fn is_noop(&self) -> bool {
        self.filter.is_none()
            && self.semi_joins.is_empty()
            && self.sorts.is_empty()
            && !self.has_window()
    }

    fn build(self, arena: &mut PlanArena) -> Result<QueryBlock, EvalError> {
        // Offset and limit are independent bindings even when equal.
        let mut bind = |n: usize| arena.push_binding(Scalar::U64(n as u64));
        let local_order_len = self.sorts.len();
        let ordering = if self.sorts.is_empty() {
            PhysicalOrdering::Unordered
        } else {
            PhysicalOrdering::By(self.sorts)
        };

        let window = match (self.skip, self.take) {
            (_, Some(0)) => PhysicalWindow::Empty,
            (0, None) => PhysicalWindow::Unbounded,
            (0, Some(take)) => PhysicalWindow::Take(bind(take)?),
            (skip, take) => PhysicalWindow::Offset {
                skip: bind(skip)?,
                take: take.map(bind).transpose()?,
            },
        };

        Ok(QueryBlock {
            requires_input: false,
            filter: self.filter,
            semi_joins: self.semi_joins,
            order_checks: self.order_checks,
            local_order_len,
            ordering,
            window,
            group_window: None,
        })
    }
}

fn normalize_sort_keys(
    arena: &PlanArena,
    keys: Vec<SortSpec>,
    domain: &UniqueDomain<'_>,
) -> Vec<SortSpec> {
    normalize_sort_keys_with_uniqueness(arena, keys, domain).0
}

fn fuse_stage_slice(
    arena: &mut PlanArena,
    stages: Vec<LoweredStage>,
    domain: UniqueDomain<'_>,
    order_sensitive: bool,
) -> Result<Vec<QueryBlock>, EvalError> {
    let mut blocks: Vec<QueryBlock> = Vec::new();
    let mut cur = BlockBuilder::default();

    let ordered_prefix = if order_sensitive {
        stages.len()
    } else {
        LogicalStage::ordered_prefix(
            arena,
            stages
                .iter()
                .enumerate()
                .filter_map(|(i, stage)| match stage {
                    LoweredStage::Logical(stage) => Some((i, stage)),
                    LoweredStage::SemiJoin(_) => None,
                }),
        )
    };
    for (index, stage) in stages.into_iter().enumerate() {
        // Adjacent filters make one ordered decision per row. Sorts and windows
        // fix which rows the next checked operation can observe.
        let boundary = match &stage {
            // Skipping the entire bounded result still pulls that prefix. A
            // literal take(0), in contrast, never requests the first row.
            LoweredStage::Logical(LogicalStage::Skip(n)) => {
                cur.take.is_some_and(|k| k > 0 && *n >= k)
                    && cur.filter.is_some_and(|id| arena.can_error(id))
            }
            LoweredStage::Logical(LogicalStage::Take(_)) => false,
            LoweredStage::Logical(LogicalStage::GroupWindow(_)) => !cur.is_noop(),
            LoweredStage::Logical(stage) => {
                cur.has_window()
                    || !cur.order_checks.is_empty()
                    || (matches!(stage, LogicalStage::Sort(_))
                        && cur.filter.is_some_and(|id| arena.can_error(id)))
                    || (stage.checked(arena)
                        && (!cur.sorts.is_empty() || !cur.semi_joins.is_empty()))
            }
            LoweredStage::SemiJoin(sj) => {
                cur.has_window()
                    || !cur.order_checks.is_empty()
                    || cur.filter.is_some_and(|f| arena.can_error(f))
                    || (subquery_can_error(&sj.right) && !cur.is_noop())
            }
        };
        if boundary {
            blocks.push(std::mem::take(&mut cur).build(arena)?);
        }
        match stage {
            LoweredStage::Logical(LogicalStage::Filter(f)) => {
                cur.filter = Some(match cur.filter {
                    Some(prev) => arena.mk_and(prev, f),
                    None => f,
                });
            }
            LoweredStage::SemiJoin(sj) => cur.semi_joins.push(sj),
            LoweredStage::Logical(LogicalStage::Sort(new_keys)) => {
                if new_keys.is_empty() || index >= ordered_prefix {
                    continue;
                }
                cur.order_checks.extend(
                    new_keys
                        .iter()
                        .map(|k| k.expr)
                        .filter(|&id| arena.is_fallible(id)),
                );
                let mut merged = new_keys;
                merged.append(&mut cur.sorts);
                cur.sorts = normalize_sort_keys(arena, merged, &domain);
            }
            LoweredStage::Logical(LogicalStage::Skip(n)) => {
                if n == 0 {
                    continue;
                }
                match cur.take {
                    None => {
                        cur.skip = cur.skip.saturating_add(n);
                    }
                    Some(rem) => {
                        let new_rem = rem.saturating_sub(n);
                        if new_rem == 0 {
                            cur.take = Some(0);
                        } else {
                            cur.skip = cur.skip.saturating_add(n);
                            cur.take = Some(new_rem);
                        }
                    }
                }
            }
            LoweredStage::Logical(LogicalStage::Take(n)) => {
                cur.take = Some(cur.take.map_or(n, |rem| rem.min(n)));
            }
            LoweredStage::Logical(LogicalStage::GroupWindow(spec)) => {
                let mut bind = |n: usize| arena.push_binding(Scalar::U64(n as u64));
                let window = match (spec.skip, spec.take) {
                    (_, Some(0)) => PhysicalWindow::Empty,
                    (0, None) => PhysicalWindow::Unbounded,
                    (0, Some(take)) => PhysicalWindow::Take(bind(take)?),
                    (skip, take) => PhysicalWindow::Offset {
                        skip: bind(skip)?,
                        take: take.map(bind).transpose()?,
                    },
                };
                blocks.push(QueryBlock {
                    requires_input: false,
                    filter: None,
                    semi_joins: Vec::new(),
                    order_checks: Vec::new(),
                    local_order_len: 0,
                    ordering: PhysicalOrdering::Unordered,
                    window: PhysicalWindow::Unbounded,
                    group_window: Some(PhysicalGroupWindow {
                        keys: spec.keys,
                        order: spec.order,
                        window,
                    }),
                });
            }
            LoweredStage::Logical(LogicalStage::Group(_) | LogicalStage::Analytic(_)) => {
                unreachable!("Group/Analytic barriers split stage slices beforehand")
            }
        }
    }

    if !cur.is_noop() || blocks.is_empty() {
        blocks.push(cur.build(arena)?);
    }

    // Make inherited order explicit across inner-to-outer blocks within this segment.
    let mut inherited: Vec<SortSpec> = Vec::new();
    let last = blocks.len() - 1;
    let mut streaming_check = false;
    for (i, b) in blocks.iter_mut().enumerate() {
        if b.group_window.is_some() {
            inherited.clear();
            streaming_check = false;
            continue;
        }
        let establishes_order = b.local_order_len != 0;
        let mut effective: Vec<SortSpec> = match &b.ordering {
            PhysicalOrdering::By(keys) => keys.clone(),
            PhysicalOrdering::Unordered => Vec::new(),
        };
        effective.extend(inherited.iter().copied());
        let effective = normalize_sort_keys(arena, effective, &domain);
        let needs_order = b.window != PhysicalWindow::Unbounded
            || establishes_order
            || (i == last && order_sensitive);
        // A checked filter already consumes ordered input. Sorting again after
        // filtering would inspect rows beyond a downstream limit.
        streaming_check =
            !establishes_order && (streaming_check || b.checked_filter(arena.nodes()));
        if !effective.is_empty() && needs_order && !streaming_check {
            b.ordering = PhysicalOrdering::By(effective.clone());
        } else {
            b.ordering = PhysicalOrdering::Unordered;
        }
        inherited = effective;
    }

    Ok(blocks)
}

fn demand_is_order_sensitive(arena: &PlanArena, demand: &TerminalDemand) -> bool {
    match demand {
        TerminalDemand::Count | TerminalDemand::Exists => false,
        TerminalDemand::Rows(_) | TerminalDemand::First(_) => true,
        TerminalDemand::Aggregate(ops) => ops.iter().any(|op| op.can_error(arena)),
    }
}

fn shift_local_params(
    nodes: &mut [TypedNode],
    groups: &mut [GroupSegment],
    blocks: &mut [QueryBlock],
    offset: u16,
) {
    if offset == 0 {
        return;
    }
    for node in nodes {
        match &mut node.op {
            ExprNode::Param(p)
            | ExprNode::StartsWith(_, p)
            | ExprNode::EndsWith(_, p)
            | ExprNode::Contains(_, p)
            | ExprNode::Matches(_, p, _)
            | ExprNode::InSet(_, p) => {
                p.0 += offset;
            }
            _ => {}
        }
    }
    let shift_win = |win: &mut PhysicalWindow| match win {
        PhysicalWindow::Unbounded | PhysicalWindow::Empty => {}
        PhysicalWindow::Take(take) => take.0 += offset,
        PhysicalWindow::Offset { skip, take } => {
            skip.0 += offset;
            if let Some(take) = take {
                take.0 += offset;
            }
        }
    };
    // The nested semi-join subqueries already use the shared parameter indexes.
    for block in groups.iter_mut().flat_map(|g| &mut g.blocks).chain(blocks) {
        shift_win(&mut block.window);
        if let Some(gw) = &mut block.group_window {
            shift_win(&mut gw.window);
        }
    }
}

fn map_demand<T: Queryable>(
    arena: &mut PlanArena,
    plan: &LogicalPlan<T>,
    fetch: Fetch,
) -> (TerminalDemand, Vec<ExprId>) {
    use linqr::question::Reduction;
    let demand = match plan.reduction() {
        Reduction::Rows => {
            let shape = match plan.projections() {
                [] => ProjectionShape::AllEntityColumns,
                exprs => ProjectionShape::Exprs(
                    exprs
                        .iter()
                        .map(|&id| arena.import_expr(plan.arena(), id))
                        .collect(),
                ),
            };
            return (
                match fetch {
                    Fetch::All => TerminalDemand::Rows(shape),
                    Fetch::First => TerminalDemand::First(shape),
                },
                Vec::new(),
            );
        }
        Reduction::Count(Some(1)) => TerminalDemand::Exists,
        Reduction::Count(_) => TerminalDemand::Count,
        Reduction::Measures(ops) => TerminalDemand::Aggregate(
            ops.as_slice()
                .iter()
                .map(|op| op.import_into(arena, plan.arena()))
                .collect(),
        ),
    };
    let checks = plan
        .projection_checks()
        .map(|id| arena.import_expr(plan.arena(), id))
        .collect();
    (demand, checks)
}

fn partition_and_fuse_stages(
    arena: &mut PlanArena,
    ordered_stages: Vec<LoweredStage>,
    unique_key: &'static [FieldId],
    final_order_sens: bool,
) -> Result<(Vec<GroupSegment>, Vec<QueryBlock>), EvalError> {
    let fuse = |arena: &mut PlanArena, stages, groups: &[GroupSegment], ordered| {
        let domain = match groups.last() {
            None => UniqueDomain::Entity(unique_key),
            Some(prev) => match &prev.op {
                SegmentOp::Group(g) => UniqueDomain::Group(g),
                SegmentOp::Analytic(_) => UniqueDomain::Entity(&[]),
            },
        };
        let mut blocks = fuse_stage_slice(arena, stages, domain, ordered)?;
        // A later filter may reject everything, including when its predicate is
        // constant only after parameters are bound. Carry the obligation across
        // every block and group, independent of the provider's execution strategy.
        let mut required = groups.last().is_some_and(|g| g.must_evaluate);
        for block in &mut blocks {
            block.requires_input = required;
            required |= block.can_error(arena.nodes());
        }
        Ok::<_, EvalError>((blocks, required))
    };
    let mut groups = Vec::new();
    let mut pending = Vec::new();
    for stage in ordered_stages {
        match stage {
            LoweredStage::Logical(LogicalStage::Group(spec)) => {
                let checked = spec.can_error(arena);
                let (seg_blocks, required) =
                    fuse(arena, std::mem::take(&mut pending), &groups, checked)?;
                let must_evaluate = checked || required;
                groups.push(GroupSegment {
                    must_evaluate,
                    blocks: seg_blocks,
                    op: SegmentOp::Group(spec),
                });
            }
            LoweredStage::Logical(LogicalStage::Analytic(spec)) => {
                let checked = spec.can_error(arena);
                let (seg_blocks, required) =
                    fuse(arena, std::mem::take(&mut pending), &groups, true)?;
                let must_evaluate = checked || required;
                groups.push(GroupSegment {
                    must_evaluate,
                    blocks: seg_blocks,
                    op: SegmentOp::Analytic(spec),
                });
            }
            other => pending.push(other),
        }
    }

    let (blocks, _) = fuse(arena, pending, &groups, final_order_sens)?;
    if let Some(error) = arena.capture_error() {
        return Err(EvalError::Capture(error));
    }
    Ok((groups, blocks))
}

/// Lowers `(optional mandatory row scope + ordered user LogicalPlan + Fetch)` into `(PhysicalTemplate, Vec<Scalar>)`.
pub fn lower_to_physical<T: Queryable>(
    mandatory_scope: Option<&LogicalPlan<T>>,
    user_plan: &LogicalPlan<T>,
    fetch: Fetch,
) -> Result<(PhysicalTemplate, Vec<Scalar>), EvalError> {
    if let Some(scope) = mandatory_scope {
        scope.validate()?;
    }
    let relation = StorageRelation::from_table::<T>((), mandatory_scope);
    let (template, values, _) = lower_relation_to_physical(&relation, user_plan, fetch)?;
    Ok((template, values))
}
fn lower_residual(
    residual: Option<JoinExpression>,
    left_width: usize,
    shared_params: &mut Vec<Scalar>,
) -> Result<Option<PhysicalResidual>, EvalError> {
    match residual {
        Some(res) => {
            let (mut res_nodes, res_params) = (*res.arena).clone().into_parts();
            let offset = next_slot(shared_params.len(), res_params.len())?.0;
            shift_local_params(&mut res_nodes, &mut [], &mut [], offset);
            shared_params.extend(res_params);
            Ok(Some(PhysicalResidual {
                schema: res.schema,
                left_width: left_width as u16,
                nodes: res_nodes,
                root: res.root,
            }))
        }
        None => Ok(None),
    }
}

// Only a sort or a group can require earlier work before a zero take.
// Semi-joins reserve contiguous runs of slots in encounter order, including
// descendants. Drop the cancelled suffix before assigning the next slot.
fn push_logical<Meta>(
    stages: &mut Vec<LoweredStage>,
    stage: LogicalStage,
    relations: &mut Vec<Meta>,
) {
    if matches!(stage, LogicalStage::Take(0)) {
        while let Some(last) = stages.last() {
            if matches!(
                last,
                LoweredStage::Logical(
                    LogicalStage::Sort(_)
                        | LogicalStage::Group(_)
                        | LogicalStage::GroupWindow(_)
                        | LogicalStage::Analytic(_),
                )
            ) {
                break;
            }
            if let Some(LoweredStage::SemiJoin(sj)) = stages.pop() {
                relations.truncate(usize::from(sj.relation_slot.0));
            }
        }
    }
    stages.push(LoweredStage::Logical(stage));
}

struct RelationStages {
    stages: Vec<LoweredStage>,
    mandatory_scope: Vec<ExprId>,
    unique_key: &'static [FieldId],
}

// Root and nested relations import the same sealed prefix and interleaved
// operations. The caller chooses the arena and the terminal order demand.
fn lower_stages<Meta: Clone>(
    rel: &StorageRelation<Meta>,
    assume_unique: bool,
    arena: &mut PlanArena,
    shared_params: &mut Vec<Scalar>,
    relations: &mut Vec<Meta>,
) -> Result<RelationStages, EvalError> {
    let mut stages = Vec::new();
    let mut mandatory_scope = Vec::new();
    for (source, id) in &rel.mandatory_scope {
        let filter = arena.import_expr(source, *id);
        mandatory_scope.push(filter);
        stages.push(LoweredStage::Logical(LogicalStage::Filter(filter)));
    }
    for op in &rel.ops {
        match op {
            RelationOp::Logical {
                arena: source,
                stage,
            } => {
                push_logical(&mut stages, stage.import_into(arena, source), relations);
            }
            RelationOp::SemiJoin {
                presence,
                right,
                on,
            } => {
                let on = on.as_ref().map_err(Clone::clone)?;
                let left_width = rel.schema.columns.len();
                let (key_pairs, residual) = on.split_semi_join_predicate(left_width)?;
                let residual = lower_residual(residual, left_width, shared_params)?;
                let (relation_slot, right) =
                    lower_subquery_relation(right, assume_unique, shared_params, relations, false)?;
                stages.push(LoweredStage::SemiJoin(PhysicalSemiJoin {
                    relation_slot,
                    presence: *presence,
                    key_pairs,
                    residual,
                    right,
                }));
            }
        }
    }
    Ok(RelationStages {
        stages,
        mandatory_scope,
        unique_key: if assume_unique && rel.has_unique_keys() {
            rel.schema.key
        } else {
            &[]
        },
    })
}

fn lower_subquery_relation<Meta: Clone>(
    rel: &StorageRelation<Meta>,
    assume_unique: bool,
    shared_params: &mut Vec<Scalar>,
    relations: &mut Vec<Meta>,
    order_sensitive: bool,
) -> Result<(RelationSlot, PhysicalSubquery), EvalError> {
    if let Some(error) = rel.capture_error {
        return Err(EvalError::Capture(error));
    }
    let slot = RelationSlot(
        u16::try_from(relations.len())
            .map_err(|_| EvalError::UnsupportedJoin("too many input relations"))?,
    );
    relations.push(rel.meta.clone());
    let mut arena = PlanArena::for_execution(rel.schema);
    let input = lower_stages(rel, assume_unique, &mut arena, shared_params, relations)?;
    let (mut groups, mut blocks) =
        partition_and_fuse_stages(&mut arena, input.stages, input.unique_key, order_sensitive)?;
    let (mut nodes, params) = arena.into_parts();
    let offset = next_slot(shared_params.len(), params.len())?.0;
    shift_local_params(&mut nodes, &mut groups, &mut blocks, offset);
    shared_params.extend(params);

    Ok((
        slot,
        PhysicalSubquery {
            mandatory_scope: input.mandatory_scope,
            schema: rel.schema,
            nodes,
            groups,
            blocks,
        },
    ))
}

/// Lowers a [`StorageRelation`] (carrying any chained `.with(..)` / `.without(..)` semi-joins and
/// sealed mandatory scopes) plus a trailing `LogicalPlan<T>` and `TerminalDemand` into a value-free
/// [`PhysicalTemplate`], unified parameter vector, and ordered `Vec<Meta>` per [`RelationSlot`].
pub fn lower_relation_to_physical<T: Queryable, Meta: Clone>(
    relation: &StorageRelation<Meta>,
    trailing_plan: &LogicalPlan<T>,
    fetch: Fetch,
) -> Result<(PhysicalTemplate, Vec<Scalar>, Vec<Meta>), EvalError> {
    lower_dataset(relation, trailing_plan, fetch, true)
}

pub(crate) fn lower_dataset<T: Queryable, Meta: Clone>(
    relation: &StorageRelation<Meta>,
    trailing_plan: &LogicalPlan<T>,
    fetch: Fetch,
    assume_unique: bool,
) -> Result<(PhysicalTemplate, Vec<Scalar>, Vec<Meta>), EvalError> {
    debug_assert_eq!(relation.schema, T::schema());
    if let Some(error) = relation.capture_error {
        return Err(EvalError::Capture(error));
    }
    let prepared = trailing_plan.prepare()?;
    let mut shared_params: Vec<Scalar> = Vec::new();
    let mut relations: Vec<Meta> = vec![relation.meta.clone()];

    let mut arena = prepared.execution_arena();
    let stages = lower_stages(
        relation,
        assume_unique,
        &mut arena,
        &mut shared_params,
        &mut relations,
    )?;
    let (template, params) = finish_relation(
        prepared,
        fetch,
        arena,
        stages,
        shared_params,
        &mut relations,
        None,
    )?;
    Ok((template, params, relations))
}

// Every input topology becomes a stream of rows before applying the
// caller's stages. Keep fetch, grouping, ordering and parameter offsets here.
fn finish_relation<T: Queryable, Meta>(
    prepared: PreparedPlan<'_, T>,
    fetch: Fetch,
    mut arena: PlanArena,
    input: RelationStages,
    mut shared_params: Vec<Scalar>,
    relations: &mut Vec<Meta>,
    join: Option<PhysicalJoinSpec>,
) -> Result<(PhysicalTemplate, Vec<Scalar>), EvalError> {
    let mut ordered_stages = input.stages;
    for st in prepared.plan().stages() {
        push_logical(
            &mut ordered_stages,
            st.import_into(&mut arena, prepared.plan().arena()),
            relations,
        );
    }

    let (demand, projection_checks) = map_demand(&mut arena, prepared.plan(), fetch);
    // A bound is a logical take. Fusion needs it before splitting the pipeline
    // into blocks so a zero take can cancel streaming work up to the last barrier.
    let bound = match demand {
        TerminalDemand::First(_) => Some(1),
        TerminalDemand::Count => prepared.plan().count_limit(),
        _ => None,
    };
    if let Some(n) = bound.filter(|&n| i64::try_from(n).is_ok()) {
        push_logical(&mut ordered_stages, LogicalStage::Take(n), relations);
    }

    let final_order_sens =
        !projection_checks.is_empty() || demand_is_order_sensitive(&arena, &demand);
    let (mut groups, mut blocks) = partition_and_fuse_stages(
        &mut arena,
        ordered_stages,
        input.unique_key,
        final_order_sens,
    )?;
    let (mut nodes, params) = arena.into_parts();
    let offset = next_slot(shared_params.len(), params.len())?.0;
    shift_local_params(&mut nodes, &mut groups, &mut blocks, offset);
    shared_params.extend(params);
    let param_kinds = shared_params.iter().map(Scalar::kind).collect();

    Ok((
        PhysicalTemplate {
            mandatory_scope: input.mandatory_scope,
            schema: T::schema(),
            nodes,
            param_kinds,
            join,
            groups,
            blocks,
            projection_checks,
            demand,
        },
        shared_params,
    ))
}

fn lower_join_tree<'a, Leaf, Meta: Clone + 'a, E: From<EvalError>>(
    tree: &'a JoinTree<Leaf>,
    assume_unique: bool,
    relation: &impl Fn(&'a Leaf) -> &'a StorageRelation<Meta>,
    check: &impl Fn(&'a Leaf, &'a Leaf) -> Result<(), E>,
    root_arena: &mut PlanArena,
    shared_params: &mut Vec<Scalar>,
    relations: &mut Vec<Meta>,
) -> Result<(&'a Leaf, PhysicalSubquery, Vec<PhysicalJoinStep>), E> {
    match tree {
        JoinTree::Invalid(err) => Err(err.clone().into()),
        JoinTree::Source(first) => {
            let (_, base) = lower_subquery_relation(
                relation(first),
                assume_unique,
                shared_params,
                relations,
                true,
            )?;
            Ok((first, base, Vec::new()))
        }
        JoinTree::Inner {
            left,
            right,
            on,
            left_width,
        }
        | JoinTree::Left {
            left,
            right,
            on,
            left_width,
            ..
        } => {
            let (first, base, mut steps) = lower_join_tree(
                left,
                assume_unique,
                relation,
                check,
                root_arena,
                shared_params,
                relations,
            )?;
            check(first, right)?;
            let (key_pairs, residual) = on.split_semi_join_predicate(*left_width)?;
            let residual = lower_residual(residual, *left_width, shared_params)?;
            let (relation_slot, right) = lower_subquery_relation(
                relation(right),
                assume_unique,
                shared_params,
                relations,
                true,
            )?;
            steps.push(PhysicalJoinStep {
                kind: if matches!(tree, JoinTree::Left { .. }) {
                    PhysicalJoinKind::Left
                } else {
                    PhysicalJoinKind::Inner
                },
                relation_slot,
                right,
                key_pairs,
                residual,
                left_width: *left_width as u16,
                filters: Vec::new(),
            });
            Ok((first, base, steps))
        }
        JoinTree::Filter(inner, expr) => {
            if let Some(error) = expr.arena.capture_error() {
                return Err(EvalError::Capture(error).into());
            }
            let (first, base, mut steps) = lower_join_tree(
                inner,
                assume_unique,
                relation,
                check,
                root_arena,
                shared_params,
                relations,
            )?;
            let fid = root_arena.import_expr(&expr.arena, expr.root);
            let step = steps
                .last_mut()
                .ok_or(EvalError::UnsupportedJoin("filter without join step"))?;
            step.filters.push(fid);
            Ok((first, base, steps))
        }
    }
}

/// Lowers an unbound join and its post-join plan. Leaves may be [`StorageRelation`]s
/// or wrappers that borrow one. The metadata vector is indexed by [`RelationSlot`].
/// Use [`lower_bound_join`] when leaves carry execution handles that must agree.
pub fn lower_join_to_physical<Shape: Queryable, Meta: Clone>(
    tree: &JoinTree<impl std::borrow::Borrow<StorageRelation<Meta>>>,
    post_plan: &LogicalPlan<Shape>,
    fetch: Fetch,
) -> Result<(PhysicalTemplate, Vec<Scalar>, Vec<Meta>), EvalError> {
    let (_, template, params, slots) = lower_join(
        tree,
        post_plan,
        fetch,
        true,
        std::borrow::Borrow::borrow,
        |_, _| Ok::<_, EvalError>(()),
    )?;
    Ok((template, params, slots))
}

/// Lower directly from adapter leaves, borrowing each relation in encounter order.
/// Lowered multi-relation join: first leaf handle, value-free template, bindings, and relation metadata.
pub type LoweredBoundJoin<'a, Leaf, Meta> = (&'a Leaf, PhysicalTemplate, Vec<Scalar>, Vec<Meta>);

/// The first leaf supplies the execution handle. The adapter defines binding identity
/// and the error for mixing execution contexts. No mapped tree or cloned plans are needed.
pub fn lower_bound_join<'a, Shape: Queryable, Leaf, Meta: Clone + 'a>(
    tree: &'a JoinTree<Leaf>,
    post_plan: &LogicalPlan<Shape>,
    fetch: Fetch,
    relation: impl Fn(&'a Leaf) -> &'a StorageRelation<Meta>,
    compatible: impl Fn(&'a Leaf, &'a Leaf) -> bool,
    refusal: impl Fn() -> StorageError,
) -> Result<LoweredBoundJoin<'a, Leaf, Meta>, StorageError> {
    lower_join(tree, post_plan, fetch, true, relation, |first, next| {
        compatible(first, next).then_some(()).ok_or_else(&refusal)
    })
}

pub(crate) fn lower_join<'a, Shape: Queryable, Leaf, Meta: Clone + 'a, E: From<EvalError>>(
    tree: &'a JoinTree<Leaf>,
    post_plan: &LogicalPlan<Shape>,
    fetch: Fetch,
    assume_unique: bool,
    relation: impl Fn(&'a Leaf) -> &'a StorageRelation<Meta>,
    check: impl Fn(&'a Leaf, &'a Leaf) -> Result<(), E>,
) -> Result<LoweredBoundJoin<'a, Leaf, Meta>, E> {
    let mut shared_params: Vec<Scalar> = Vec::new();
    let mut relations: Vec<Meta> = Vec::new();
    let prepared = post_plan.prepare().map_err(EvalError::from)?;
    let mut root_arena = PlanArena::for_execution(Shape::schema());

    let (first, base, mut steps) = lower_join_tree(
        tree,
        assume_unique,
        &relation,
        &check,
        &mut root_arena,
        &mut shared_params,
        &mut relations,
    )?;
    if steps.is_empty() {
        return Err(EvalError::UnsupportedJoin("expected at least one join step").into());
    }

    // After the last match the pair is an ordinary row. Its predicates
    // share short-circuiting, window demand and checked evaluation with
    // all subsequent stages. Earlier steps stay on their own join inputs.
    let ordered_stages: Vec<_> = steps
        .last_mut()
        .unwrap()
        .filters
        .drain(..)
        .map(|f| LoweredStage::Logical(LogicalStage::Filter(f)))
        .collect();
    let (template, params) = finish_relation(
        prepared,
        fetch,
        root_arena,
        RelationStages {
            stages: ordered_stages,
            mandatory_scope: Vec::new(),
            unique_key: if assume_unique { Shape::KEY } else { &[] },
        },
        shared_params,
        &mut relations,
        Some(PhysicalJoinSpec { base, steps }),
    )?;
    Ok((first, template, params, relations))
}
