use super::*;

/// Silently ignores every filter, both before and after grouping.
pub(super) fn drop_filters(t: &mut PhysicalTemplate) {
    t.mandatory_scope.clear();
    for seg in &mut t.groups {
        for b in &mut seg.blocks {
            b.filter = None;
        }
    }
    for b in &mut t.blocks {
        b.filter = None;
    }
}

/// Silently ignores post-group (`HAVING`) filters while preserving pre-group `WHERE` filters.
pub(super) fn drop_having(t: &mut PhysicalTemplate) {
    if !t.groups.is_empty() {
        for b in &mut t.blocks {
            b.filter = None;
        }
    }
}

/// Ignores membership predicates over ordinary columns.
pub(super) fn ignore_membership(t: &mut PhysicalTemplate) {
    for i in 0..t.nodes.len() {
        if let ExprNode::InSet(operand, _) = t.nodes[i].op
            && !matches!(
                t.nodes[operand.0 as usize].ty.kind,
                linqr::ir::ValueKind::Enum(_)
            )
        {
            t.nodes[i].op = ExprNode::ConstBool(true);
        }
    }
}

/// Reverses each sort key.
pub(super) fn reverse_sort(t: &mut PhysicalTemplate) {
    for seg in &mut t.groups {
        for b in &mut seg.blocks {
            if let PhysicalOrdering::By(keys) = &mut b.ordering {
                for k in keys {
                    k.dir = if k.dir == SortDir::Asc {
                        SortDir::Desc
                    } else {
                        SortDir::Asc
                    };
                }
            }
        }
    }
    for b in &mut t.blocks {
        if let PhysicalOrdering::By(keys) = &mut b.ordering {
            for k in keys {
                k.dir = if k.dir == SortDir::Asc {
                    SortDir::Desc
                } else {
                    SortDir::Asc
                };
            }
        }
    }
}

/// Honors `Take` while silently dropping the `skip` of an `Offset`.
pub(super) fn ignore_offset(t: &mut PhysicalTemplate) {
    for seg in &mut t.groups {
        for b in &mut seg.blocks {
            if let PhysicalWindow::Offset { take, .. } = b.window {
                b.window = take.map_or(PhysicalWindow::Unbounded, PhysicalWindow::Take);
            }
        }
    }
    for b in &mut t.blocks {
        if let PhysicalWindow::Offset { take, .. } = b.window {
            b.window = take.map_or(PhysicalWindow::Unbounded, PhysicalWindow::Take);
        }
    }
}

/// Drops windows before the final block of a count.
pub(super) fn drop_earlier_count_windows(t: &mut PhysicalTemplate) {
    if matches!(t.demand, TerminalDemand::Count)
        && let Some((_, preceding)) = t.blocks.split_last_mut()
    {
        for block in preceding {
            block.window = PhysicalWindow::Unbounded;
        }
    }
}

/// Interns sorted variant tables so repeated mutant runs allocate each unique
/// sorted enum slice at most once per process instead of leaking on every call.
fn intern_sorted_variants(variants: &[&'static str]) -> &'static [&'static str] {
    static CACHE: OnceLock<Mutex<HashMap<Vec<&'static str>, &'static [&'static str]>>> =
        OnceLock::new();
    let mut sorted = variants.to_vec();
    sorted.sort_unstable();
    let mut map = CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(&interned) = map.get(&sorted) {
        return interned;
    }
    let leaked: &'static [&'static str] = Box::leak(sorted.clone().into_boxed_slice());
    map.insert(sorted, leaked);
    leaked
}

/// Orders enums by their stored name. It hands the wrapped driver a
/// schema whose variant tables are sorted alphabetically, which is exactly what a provider
/// does when it sorts the text column (or the JSON string) directly.
pub(super) fn sort_enums_lexically(t: &mut PhysicalTemplate) {
    // Node types carry the variant tables drivers rank by; sorting them by name is what a
    // provider does when it orders the stored text directly.
    for node in &mut t.nodes {
        if let ValueKind::Enum(meta) = node.ty.kind {
            node.ty.kind = ValueKind::Enum(EnumMeta {
                variants: intern_sorted_variants(meta.variants),
            });
        }
    }
}

/// Replaces substring `.contains(..)` predicates with `true`.
pub(super) fn ignore_contains(t: &mut PhysicalTemplate) {
    for node in &mut t.nodes {
        if matches!(node.op, ExprNode::Contains(_, _)) {
            node.op = ExprNode::ConstBool(true);
        }
    }
}

/// Drops unwindowed, unsorted `.distinct()` stages into duplicate-preserving projections or counts.
pub(super) fn drop_distinct(t: &mut PhysicalTemplate) {
    let is_distinct = matches!(t.groups.as_slice(), [seg] if matches!(&seg.op, SegmentOp::Group(g) if g.distinct));
    if is_distinct
        && t.blocks.iter().all(|b| {
            b.filter.is_none()
                && matches!(b.ordering, PhysicalOrdering::Unordered)
                && b.window == PhysicalWindow::Unbounded
        })
    {
        match t.demand {
            TerminalDemand::Rows(_) => {
                let keys = match &t.groups[0].op {
                    SegmentOp::Group(g) => g.keys.clone(),
                    SegmentOp::Analytic(_) => unreachable!(),
                };
                t.demand = TerminalDemand::Rows(ProjectionShape::Exprs(keys));
                t.blocks = std::mem::take(&mut t.groups[0].blocks);
                t.groups.clear();
            }
            TerminalDemand::Count | TerminalDemand::Exists => {
                t.blocks = std::mem::take(&mut t.groups[0].blocks);
                t.groups.clear();
            }
            _ => {}
        }
    }
}

/// Inverts `.with(..)` (`EXISTS`) <-> `.without(..)` (`NOT EXISTS`) semi-join predicates.
pub(super) fn invert_semi_joins(t: &mut PhysicalTemplate) {
    fn flip_blocks(blocks: &mut [QueryBlock]) {
        for b in blocks {
            for sj in &mut b.semi_joins {
                sj.presence = !sj.presence;
                for seg in &mut sj.right.groups {
                    flip_blocks(&mut seg.blocks);
                }
                flip_blocks(&mut sj.right.blocks);
            }
        }
    }
    for seg in &mut t.groups {
        flip_blocks(&mut seg.blocks);
    }
    flip_blocks(&mut t.blocks);
}

/// Silently drops post-step join predicates and right-input filters on inner joins.
pub(super) fn drop_join_filters(t: &mut PhysicalTemplate) {
    if let Some(join) = &mut t.join {
        for step in &mut join.steps {
            step.filters.clear();
            step.right.mandatory_scope.clear();
            for seg in &mut step.right.groups {
                for b in &mut seg.blocks {
                    b.filter = None;
                }
            }
            for b in &mut step.right.blocks {
                b.filter = None;
            }
        }
    }
}

/// Silently drops the filters of a join's left input and of every semi-join's right input.
pub(super) fn drop_input_filters(t: &mut PhysicalTemplate) {
    fn clear(input: &mut PhysicalSubquery) {
        // Simulate losing the predicate completely. Leaving a sealed root
        // would instead exercise the adapter's refusal of incomplete pushdown.
        input.mandatory_scope.clear();
        let grouped = input.groups.iter_mut().flat_map(|seg| &mut seg.blocks);
        for block in grouped.chain(&mut input.blocks) {
            block.filter = None;
        }
    }
    fn clear_right_inputs(blocks: &mut [QueryBlock]) {
        for sj in blocks.iter_mut().flat_map(|block| &mut block.semi_joins) {
            clear(&mut sj.right);
        }
    }
    if let Some(join) = &mut t.join {
        clear(&mut join.base);
    }
    for seg in &mut t.groups {
        clear_right_inputs(&mut seg.blocks);
    }
    clear_right_inputs(&mut t.blocks);
}

enum Grafted {
    Node(ExprNode),
    Existing(ExprId),
}

/// Copies the expression `id` of `from` to the end of `to`, rewriting each field and group
/// slot with `leaf`. `None` when the expression holds a node this helper does not copy.
fn graft(
    from: &[TypedNode],
    id: ExprId,
    to: &mut Vec<TypedNode>,
    leaf: &dyn Fn(&ExprNode) -> Option<Grafted>,
) -> Option<ExprId> {
    let source = &from[usize::from(id.0)];
    let mut copy = |child: &ExprId| graft(from, *child, to, leaf);
    let op = match &source.op {
        node @ (ExprNode::Field(_) | ExprNode::GroupSlot { .. }) => match leaf(node)? {
            Grafted::Existing(id) => return Some(id),
            Grafted::Node(node) => node,
        },
        node @ (ExprNode::Param(_) | ExprNode::ConstBool(_)) => node.clone(),
        ExprNode::Not(x) => ExprNode::Not(copy(x)?),
        ExprNode::IsNull(x) => ExprNode::IsNull(copy(x)?),
        ExprNode::IsNotNull(x) => ExprNode::IsNotNull(copy(x)?),
        ExprNode::And(items) => ExprNode::And(items.iter().map(&mut copy).collect::<Option<_>>()?),
        ExprNode::Or(items) => ExprNode::Or(items.iter().map(&mut copy).collect::<Option<_>>()?),
        ExprNode::Cmp(op, a, b) => ExprNode::Cmp(*op, copy(a)?, copy(b)?),
        ExprNode::Arith(op, a, b) => ExprNode::Arith(*op, copy(a)?, copy(b)?),
        ExprNode::EqNullable(a, b) => ExprNode::EqNullable(copy(a)?, copy(b)?),
        ExprNode::NeNullable(a, b) => ExprNode::NeNullable(copy(a)?, copy(b)?),
        _ => return None,
    };
    to.push(TypedNode {
        op,
        ..source.clone()
    });
    Some(ExprId(u16::try_from(to.len() - 1).ok()?))
}

/// `first && rest..`, tested in that order.
fn conjunction(
    nodes: &mut Vec<TypedNode>,
    first: ExprId,
    rest: impl IntoIterator<Item = ExprId>,
) -> ExprId {
    let mut node = nodes[usize::from(first.0)].clone();
    node.op = ExprNode::And(std::iter::once(first).chain(rest).collect());
    nodes.push(node);
    ExprId((nodes.len() - 1) as u16)
}

/// Tests a filter over group keys below the grouping and ahead of the filter that chose the
/// grouped rows, as a planner does when it merges the two levels and orders them by cost.
pub(super) fn sink_group_key_filter(t: &mut PhysicalTemplate) {
    let [seg] = &mut t.groups[..] else { return };
    let [input] = &mut seg.blocks[..] else { return };
    let (Some(below), Some(above)) = (input.filter, t.blocks[0].filter) else {
        return;
    };
    if !expression_is_fallible(&t.nodes, above) {
        return;
    }
    let SegmentOp::Group(group) = &seg.op else {
        return;
    };
    let key = |node: &ExprNode| match node {
        ExprNode::GroupSlot {
            generation, slot, ..
        } if *generation == group.generation => match group.slots.get(usize::from(*slot))? {
            GroupSlot::Key(key) => Some(Grafted::Existing(group.keys[*key])),
            GroupSlot::Aggregate(_) => None,
        },
        _ => None,
    };
    let source = t.nodes.clone();
    let Some(sunk) = graft(&source, above, &mut t.nodes, &key) else {
        return;
    };
    input.filter = Some(conjunction(&mut t.nodes, sunk, [below]));
}

/// Tests each inner-join input's own filter after the filter that reads the join, as a
/// planner does when it merges an input into the join and orders the predicates by cost.
pub(super) fn defer_join_input_filters(t: &mut PhysicalTemplate) {
    let PhysicalTemplate {
        nodes: root,
        join: Some(join),
        groups,
        blocks,
        ..
    } = t
    else {
        return;
    };
    if join
        .steps
        .iter()
        .any(|step| !matches!(step.kind, PhysicalJoinKind::Inner))
    {
        return;
    }
    let reader = &mut groups.first_mut().map_or(blocks, |seg| &mut seg.blocks)[0];
    let Some(above) = reader
        .filter
        .filter(|&filter| expression_is_fallible(root, filter))
    else {
        return;
    };
    let rights = join
        .steps
        .iter_mut()
        .map(|step| (&mut step.right, step.left_width));
    let mut deferred = Vec::new();
    for (input, offset) in std::iter::once((&mut join.base, 0)).chain(rights) {
        let PhysicalSubquery {
            nodes,
            groups,
            blocks,
            ..
        } = input;
        let ([], [block]) = (&groups[..], &mut blocks[..]) else {
            continue;
        };
        let plain = block.semi_joins.is_empty()
            && block.window == PhysicalWindow::Unbounded
            && matches!(block.ordering, PhysicalOrdering::Unordered);
        let Some(filter) = block.filter.filter(|_| plain) else {
            continue;
        };
        let shifted = |node: &ExprNode| match node {
            ExprNode::Field(field) => {
                Some(Grafted::Node(ExprNode::Field(FieldId(field.0 + offset))))
            }
            _ => None,
        };
        if let Some(moved) = graft(nodes, filter, root, &shifted) {
            block.filter = None;
            input.mandatory_scope.clear();
            deferred.push(moved);
        }
    }
    if !deferred.is_empty() {
        reader.filter = Some(conjunction(root, above, deferred));
    }
}

/// Swaps suffix `.ends_with(..)` into prefix `.starts_with(..)`.
pub(super) fn swap_ends_with_to_starts_with(t: &mut PhysicalTemplate) {
    for node in &mut t.nodes {
        if let ExprNode::EndsWith(expr, pid) = node.op {
            node.op = ExprNode::StartsWith(expr, pid);
        }
    }
}

/// Replaces `Lower(x)` and `Upper(x)` with `x`, dropping case folding.
pub(super) fn drop_case_fold(t: &mut PhysicalTemplate) {
    for i in 0..t.nodes.len() {
        match t.nodes[i].op {
            ExprNode::Lower(x) | ExprNode::Upper(x) => {
                t.nodes[i] = t.nodes[x.0 as usize].clone();
            }
            _ => {}
        }
    }
}

/// Swaps `ArithOp::Add` <-> `ArithOp::Sub` on `U64` and `F64` arithmetic nodes.
pub(super) fn swap_u64_f64_add_sub(t: &mut PhysicalTemplate) {
    for node in &mut t.nodes {
        if matches!(node.ty.kind, ValueKind::U64 | ValueKind::F64) {
            match &mut node.op {
                ExprNode::Arith(op @ ArithOp::Add, _, _) => *op = ArithOp::Sub,
                ExprNode::Arith(op @ ArithOp::Sub, _, _) => *op = ArithOp::Add,
                _ => {}
            }
        }
    }
}

/// Flips `SortDir::Asc` <-> `SortDir::Desc` on nullable sort keys.
pub(super) fn flip_nullable_sort_dir(t: &mut PhysicalTemplate) {
    for seg in &mut t.groups {
        for b in &mut seg.blocks {
            if let PhysicalOrdering::By(keys) = &mut b.ordering {
                for k in keys {
                    if t.nodes[k.expr.0 as usize].ty.nullable {
                        k.dir = if k.dir == SortDir::Asc {
                            SortDir::Desc
                        } else {
                            SortDir::Asc
                        };
                    }
                }
            }
        }
    }
    for b in &mut t.blocks {
        if let PhysicalOrdering::By(keys) = &mut b.ordering {
            for k in keys {
                if t.nodes[k.expr.0 as usize].ty.nullable {
                    k.dir = if k.dir == SortDir::Asc {
                        SortDir::Desc
                    } else {
                        SortDir::Asc
                    };
                }
            }
        }
    }
}

/// Turns `PhysicalJoinKind::Left` into `PhysicalJoinKind::Inner`.
pub(super) fn left_join_to_inner(t: &mut PhysicalTemplate) {
    if let Some(join) = &mut t.join {
        for step in &mut join.steps {
            if step.kind == PhysicalJoinKind::Left {
                step.kind = PhysicalJoinKind::Inner;
            }
        }
    }
}

/// Drops the second equijoin key from composite join steps.
pub(super) fn drop_second_join_key(t: &mut PhysicalTemplate) {
    if let Some(join) = &mut t.join {
        for step in &mut join.steps {
            if step.key_pairs.len() > 1 {
                step.key_pairs.truncate(1);
            }
        }
    }
}

/// Drops per-group top-K / window barriers (`QueryBlock::group_window`).
pub(super) fn drop_group_window(t: &mut PhysicalTemplate) {
    for seg in &mut t.groups {
        for b in &mut seg.blocks {
            b.group_window = None;
        }
    }
    for b in &mut t.blocks {
        b.group_window = None;
    }
}

/// Drops correlated residual predicates from semi-joins.
pub(super) fn drop_semi_join_residual(t: &mut PhysicalTemplate) {
    fn clear_blocks(blocks: &mut [QueryBlock]) {
        for b in blocks {
            for sj in &mut b.semi_joins {
                sj.residual = None;
                for seg in &mut sj.right.groups {
                    clear_blocks(&mut seg.blocks);
                }
                clear_blocks(&mut sj.right.blocks);
            }
        }
    }
    for seg in &mut t.groups {
        clear_blocks(&mut seg.blocks);
    }
    clear_blocks(&mut t.blocks);
}

/// Drops non-equijoin residual `ON` predicates from `INNER JOIN` / `LEFT JOIN` steps.
pub(super) fn drop_join_residual(t: &mut PhysicalTemplate) {
    if let Some(join) = &mut t.join {
        for step in &mut join.steps {
            step.residual = None;
        }
    }
}

/// Flips the sign of every `Scalar::Duration` cell/parameter to test duration fidelity.
pub(super) fn flip_duration_sign(scalar: &mut Scalar) {
    match scalar {
        Scalar::Duration(us) => *us = us.saturating_neg(),
        Scalar::List(items) | Scalar::Array(items) => {
            for item in items {
                flip_duration_sign(item);
            }
        }
        _ => {}
    }
}

/// Simulate a checked sum accidentally evaluated inside a one-row subquery.
pub(super) fn isolate_unsigned_window(t: &mut PhysicalTemplate) {
    for seg in &mut t.groups {
        if let SegmentOp::Analytic(spec) = &mut seg.op {
            for slot in &mut spec.slots {
                if let linqr::ir::AnalyticSlot::Window(linqr::ir::WindowOp::Sum {
                    total: linqr::ir::ValueKind::U64,
                    frame,
                    ..
                }) = slot
                {
                    *frame = linqr::WindowFrame::rows(
                        linqr::FrameBound::CurrentRow,
                        linqr::FrameBound::CurrentRow,
                    );
                }
            }
        }
    }
}

/// Drops partition keys and widens sliding frames on analytic window segments.
pub(super) fn sabotage_analytic_window(t: &mut PhysicalTemplate) {
    for seg in &mut t.groups {
        if let SegmentOp::Analytic(spec) = &mut seg.op {
            spec.partition_by.clear();
            for slot in &mut spec.slots {
                if let linqr::ir::AnalyticSlot::Window(op) = slot {
                    match op {
                        linqr::ir::WindowOp::Rank => *op = linqr::ir::WindowOp::RowNumber,
                        linqr::ir::WindowOp::DenseRank => *op = linqr::ir::WindowOp::Rank,
                        linqr::ir::WindowOp::Sum { frame, .. }
                        | linqr::ir::WindowOp::Avg { frame, .. }
                        | linqr::ir::WindowOp::Min { frame, .. }
                        | linqr::ir::WindowOp::Max { frame, .. }
                        | linqr::ir::WindowOp::Count(frame) => {
                            *frame = linqr::ir::WindowFrame::PARTITION;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}
