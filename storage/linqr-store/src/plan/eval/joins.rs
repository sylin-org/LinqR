//! Fused joins keep ordered match buckets on their key's source branch.
//! Only a predicate or key spanning independent branches needs their combinations.
use super::*;
use std::collections::HashMap;
use std::rc::Rc;

// Each physical slot has exactly one consumer, including nested memberships.
pub(super) struct Inputs<'a, I> {
    params: &'a [Scalar],
    slots: Vec<std::cell::Cell<Option<I>>>,
}

impl<'a, T: InputRow<E>, E: From<EvalError>, I: Iterator<Item = Result<T, E>>> Inputs<'a, I> {
    pub(super) fn new(params: &'a [Scalar], slots: impl IntoIterator<Item = I>) -> Self {
        Self {
            params,
            slots: slots
                .into_iter()
                .map(|i| std::cell::Cell::new(Some(i)))
                .collect(),
        }
    }

    fn take(&self, slot: RelationSlot) -> I {
        self.slots[usize::from(slot.0)]
            .take()
            .expect("one source per physical slot")
    }

    fn visit(
        &self,
        sub: &PhysicalSubquery,
        slot: RelationSlot,
        visit: impl FnMut(Row<T>) -> Result<(), E>,
    ) -> Result<(), E> {
        Scan {
            nodes: &sub.nodes,
            groups: &sub.groups,
            blocks: &sub.blocks,
            start: 0,
            params: self.params,
            members: &|sj| self.keys(sj),
        }
        .visit(self.take(slot).map(|r| r.map(Row::single)), false, visit)
    }

    fn keys(&self, sj: &PhysicalSemiJoin) -> Result<SemiJoinMembers, E> {
        if let Some(res) = &sj.residual {
            let width = sj.right.schema.columns.len();
            let mut needed = vec![false; width];
            for (_, right_slot) in sj.key_slots() {
                needed[right_slot] = true;
            }
            let mut rlive = vec![false; res.nodes.len()];
            rlive[usize::from(res.root.0)] = true;
            for (f, _, used) in input_fields(&res.nodes, rlive) {
                if used && f.0 >= res.left_width {
                    needed[usize::from(f.0 - res.left_width)] = true;
                }
            }
            let mut rows = Vec::new();
            self.visit(&sj.right, sj.relation_slot, |row| {
                let mut cells = vec![Scalar::Null; width];
                for (i, &need) in needed.iter().enumerate() {
                    if need {
                        cells[i] = row.read(FieldId(i as u16))?.checked()?.into_owned();
                    }
                }
                rows.push(cells);
                Ok(())
            })?;
            return Ok(SemiJoinMembers::Rows(rows));
        }
        let mut keys = HashSet::new();
        self.visit(&sj.right, sj.relation_slot, |row| {
            let key = sj
                .key_slots()
                .map(|(_, i)| Ok(row.read(FieldId(i as u16))?.checked()?.into_owned()))
                .collect::<Result<Vec<_>, E>>()?;
            if !key.contains(&Scalar::Null) {
                keys.insert(key);
            }
            Ok(())
        })?;
        Ok(SemiJoinMembers::Keys(keys))
    }

    pub(super) fn root<O>(
        &self,
        tpl: &PhysicalTemplate,
        run: impl FnOnce(
            &Scan<'_, E>,
            &mut dyn Iterator<Item = Result<Row<Root<'_, T>>, E>>,
        ) -> Result<O, E>,
    ) -> Result<O, E> {
        let members = |sj: &PhysicalSemiJoin| self.keys(sj);
        let mut scan = Scan::new(tpl, self.params, &members);
        let Some(join) = &tpl.join else {
            return run(
                &scan,
                &mut self
                    .take(RelationSlot(0))
                    .map(|row| row.map(Root::Single).map(Row::single)),
            );
        };

        let collect = |query: &PhysicalSubquery, slot| {
            let mut rows = Vec::new();
            self.visit(query, slot, |row| {
                rows.push(row);
                Ok(())
            })?;
            Ok::<_, E>(rows)
        };
        let base = collect(&join.base, RelationSlot(0))?;
        let mut tree = Topology {
            join,
            layers: vec![Layer::base(base.len())],
            inputs: vec![base],
            prefix: Vec::new(),
        };
        for step in &join.steps {
            tree.attach(&scan, step, collect(&step.right, step.relation_slot)?)?;
        }
        let (window, required) = tree.demand(&mut scan, tpl);
        let mut rows = tree
            .paths(window, required)
            .map(|(row, n)| Ok(Row::Base(Root::Joined(&tree, row), n)));
        run(&scan, &mut rows)
    }
}

// A match is already an index into its input. Only a correlated prefix
// needs a separate mapping from a surviving combination to its input rows.
pub(super) struct Topology<'a, T> {
    join: &'a PhysicalJoinSpec,
    inputs: Vec<Vec<Row<T>>>,
    layers: Vec<Layer>,
    prefix: Vec<usize>,
}

struct Layer {
    // Dense index range, including the absent row of a left join.
    slots: usize,
    parent: usize,
    links: Vec<usize>,
    buckets: Vec<Vec<usize>>,
    sizes: Vec<u128>,
}

impl Layer {
    fn base(n: usize) -> Self {
        Self {
            slots: n,
            parent: 0,
            links: vec![0],
            buckets: vec![(0..n).collect()],
            sizes: Vec::new(),
        }
    }

    fn size(&self, bucket: usize) -> u128 {
        self.sizes
            .get(bucket)
            .copied()
            .unwrap_or_else(|| self.buckets[bucket].len() as u128)
    }

    fn matches(&self, i: usize) -> &[usize] {
        &self.buckets[self.links[i]]
    }

    fn retain(&mut self, keep: impl Fn(usize) -> bool) {
        for bucket in &mut self.buckets {
            bucket.retain(|&i| keep(i));
        }
    }
}

impl<T> Topology<'_, T> {
    fn owner(&self, branch: usize) -> usize {
        branch.saturating_sub(self.inputs.len() - self.layers.len())
    }

    // When independent layers collapse, all their branches share the first
    // coordinate. Only those branches need a lookup to recover the input row.
    fn index(&self, branch: usize, row: impl FnOnce(usize) -> usize) -> usize {
        let at = self.owner(branch);
        let i = row(at);
        if at == 0 && !self.prefix.is_empty() {
            let width = self.inputs.len() - self.layers.len() + 1;
            self.prefix[i * width + branch]
        } else {
            i
        }
    }

    fn read<E>(&self, field: FieldId, row: impl FnOnce(usize) -> usize) -> Result<FieldValue<'_>, E>
    where
        T: InputRow<E>,
    {
        let (branch, _, local) = self.join.source_column(field);
        let i = self.index(branch, row);
        let input = &self.inputs[branch];
        if i == input.len() {
            Ok(FieldValue::owned(Scalar::Null))
        } else {
            input[i].read(local)
        }
    }

    fn attach<E: From<EvalError>>(
        &mut self,
        scan: &Scan<'_, E>,
        step: &PhysicalJoinStep,
        right: Vec<Row<T>>,
    ) -> Result<(), E>
    where
        T: InputRow<E>,
    {
        if let Some(res) = &step.residual {
            self.collapse(scan, &[])?;
            let left_len = self.layers[0].slots;
            let mut buckets = vec![match step.kind {
                PhysicalJoinKind::Inner => vec![],
                PhysicalJoinKind::Left => vec![right.len()],
            }];
            let mut links = vec![0; left_len];
            let has_float_key = step
                .key_pairs
                .iter()
                .any(|&(lf, _)| matches!(res.schema.col(lf).ty, ColType::F64));

            if step.key_pairs.is_empty() || has_float_key {
                let mut r_keys = Vec::with_capacity(step.key_pairs.len());
                for (i, link) in links.iter_mut().enumerate() {
                    let mut l_keys = Vec::with_capacity(step.key_pairs.len());
                    let mut left_null = false;
                    for &(lf, _) in &step.key_pairs {
                        let v = self.read(lf, |_| i)?.checked()?;
                        left_null |= v.is_null();
                        l_keys.push(v);
                    }
                    let mut matched = Vec::new();
                    if !left_null {
                        for (ri, rrow) in right.iter().enumerate() {
                            if !step.key_pairs.is_empty() {
                                r_keys.clear();
                                let mut right_null = false;
                                for &(_, rf) in &step.key_pairs {
                                    let v = rrow.read(rf)?.checked()?;
                                    right_null |= v.is_null();
                                    r_keys.push(v);
                                }
                                if right_null || l_keys != r_keys {
                                    continue;
                                }
                            }
                            let ok = try_eval_fields(&res.nodes, scan.params, res.root, &|f| {
                                if f.0 < res.left_width {
                                    self.read(f, |_| i)
                                } else {
                                    rrow.read(FieldId(f.0 - res.left_width))
                                }
                            })? == Scalar::Bool(true);
                            if ok {
                                matched.push(ri);
                            }
                        }
                    }
                    if !matched.is_empty() {
                        *link = buckets.len();
                        buckets.push(matched);
                    }
                }
            } else {
                let mut index: HashMap<Vec<FieldValue<'_>>, Vec<usize>> = HashMap::new();
                for (ri, row) in right.iter().enumerate() {
                    let key = step
                        .key_pairs
                        .iter()
                        .map(|&(_, f)| Ok(row.read(f)?.checked()?))
                        .collect::<Result<Vec<_>, E>>()?;
                    if !key.iter().any(FieldValue::is_null) {
                        index.entry(key).or_default().push(ri);
                    }
                }
                let mut key = Vec::with_capacity(step.key_pairs.len());
                for (i, link) in links.iter_mut().enumerate() {
                    key.clear();
                    let mut left_null = false;
                    for &(lf, _) in &step.key_pairs {
                        let v = self.read(lf, |_| i)?.checked()?;
                        left_null |= v.is_null();
                        key.push(v);
                    }
                    if !left_null && let Some(candidates) = index.get(&key) {
                        let mut matched = Vec::new();
                        for &ri in candidates {
                            let rrow = &right[ri];
                            let ok = try_eval_fields(&res.nodes, scan.params, res.root, &|f| {
                                if f.0 < res.left_width {
                                    self.read(f, |_| i)
                                } else {
                                    rrow.read(FieldId(f.0 - res.left_width))
                                }
                            })? == Scalar::Bool(true);
                            if ok {
                                matched.push(ri);
                            }
                        }
                        if !matched.is_empty() {
                            *link = buckets.len();
                            buckets.push(matched);
                        }
                    }
                }
            }

            self.layers.push(Layer {
                slots: right.len() + usize::from(step.kind == PhysicalJoinKind::Left),
                parent: 0,
                links,
                buckets,
                sizes: Vec::new(),
            });
            self.inputs.push(right);
            self.prune(self.layers.len() - 1);
        } else {
            // Each right row belongs to exactly one bucket. Missing keys share
            // bucket zero, including the absent row of a left join.
            let mut index = HashMap::new();
            let mut buckets = vec![match step.kind {
                PhysicalJoinKind::Inner => vec![],
                PhysicalJoinKind::Left => vec![right.len()],
            }];
            for (i, row) in right.iter().enumerate() {
                let key = step
                    .key_pairs
                    .iter()
                    .map(|&(_, f)| Ok(row.read(f)?.checked()?))
                    .collect::<Result<Vec<_>, E>>()?;
                if !key.iter().any(FieldValue::is_null) {
                    let bucket = index.entry(key).or_insert_with(|| {
                        buckets.push(Vec::new());
                        buckets.len() - 1
                    });
                    buckets[*bucket].push(i);
                }
            }

            let sources = step
                .key_pairs
                .iter()
                .map(|&(f, _)| self.owner(self.join.source_column(f).0));
            let parent = match single(sources) {
                Some(parent) => parent,
                None => {
                    self.collapse(scan, &[])?;
                    0
                }
            };
            let mut key = Vec::with_capacity(step.key_pairs.len());
            let mut links = vec![0; self.layers[parent].slots];
            self.visit(parent, &mut |i| {
                key.clear();
                for &(field, _) in &step.key_pairs {
                    key.push(self.read(field, |_| i)?.checked()?);
                }
                links[i] = index.get(&key).copied().unwrap_or(0);
                Ok::<_, E>(())
            })?;
            self.layers.push(Layer {
                slots: right.len() + usize::from(step.kind == PhysicalJoinKind::Left),
                parent,
                links,
                buckets,
                sizes: Vec::new(),
            });
            self.inputs.push(right);
            self.prune(self.layers.len() - 1);
        }

        let filters = &step.filters;
        if !filters.is_empty() {
            let at = single(self.sources(scan.nodes, filters.iter().copied()));
            let Some(at) = at else {
                return self.collapse(scan, filters);
            };
            let mut keep = vec![false; self.layers[at].slots];
            self.visit(at, &mut |i| {
                keep[i] = self.passes(scan, filters, |_| i)?;
                Ok::<_, E>(())
            })?;
            self.layers[at].retain(|i| keep[i]);
            self.prune(at);
        }
        Ok(())
    }

    fn sources<'a>(
        &'a self,
        nodes: &'a [TypedNode],
        ids: impl Iterator<Item = ExprId>,
    ) -> impl Iterator<Item = usize> + 'a {
        let mut live = vec![false; nodes.len()];
        for id in ids {
            live[usize::from(id.0)] = true;
        }
        input_fields(nodes, live)
            .filter(|&(_, _, used)| used)
            .map(|(f, _, _)| self.owner(self.join.source_column(f).0))
    }

    // Only bindings with a surviving continuation may supply a later key.
    // Prune existing buckets without manufacturing nulls for rejected matches.
    fn prune(&mut self, mut child: usize) {
        while child != 0 {
            let (earlier, later) = self.layers.split_at_mut(child);
            let edge = &later[0];
            child = edge.parent;
            earlier[child].retain(|i| !edge.matches(i).is_empty());
        }
    }

    // Project a key link or a predicate decision once per surviving row,
    // in first match order. A sibling can change that order after pruning.
    fn visit<E>(&self, at: usize, each: &mut dyn FnMut(usize) -> Result<(), E>) -> Result<(), E> {
        let layer = &self.layers[at];
        if at == 0 {
            return layer.buckets[0].iter().copied().try_for_each(each);
        }
        let mut seen = vec![false; layer.buckets.len()];
        self.visit(layer.parent, &mut |i| {
            let bucket = layer.links[i];
            if !std::mem::replace(&mut seen[bucket], true) {
                for &r in &layer.buckets[bucket] {
                    each(r)?;
                }
            }
            Ok(())
        })
    }

    fn demand<E>(
        &mut self,
        scan: &mut Scan<'_, E>,
        tpl: &PhysicalTemplate,
    ) -> (WindowBounds, usize) {
        // Only the first consumer can use repetitions. An unconsumed block
        // or an ordinary projection needs every binding in encounter order.
        let blocks = scan
            .groups
            .first()
            .map_or(scan.blocks, |g| g.blocks.as_slice());
        let window = blocks
            .first()
            .filter(|b| b.filter.is_none() && !barrier(b) && !b.checked_order());
        scan.start = usize::from(window.is_some());
        let mut window = window
            .map_or(PhysicalWindow::Unbounded, |b| b.window)
            .resolve(scan.params);
        let through = |last: Option<usize>| last.map_or(0, |i| i + 1);
        let required = if scan.start != blocks.len() {
            self.layers.len()
        } else if let Some(group) = scan.groups.first() {
            through(self.sources(scan.nodes, group.inputs().into_iter()).max())
        } else if matches!(
            tpl.demand,
            TerminalDemand::Rows(_) | TerminalDemand::First(_)
        ) {
            self.layers.len()
        } else {
            if tpl.demand == TerminalDemand::Exists {
                window.take = Some(window.take.unwrap_or(1).min(1));
            }
            through(self.sources(scan.nodes, tpl.reduction_inputs()).max())
        };

        // A surviving root guarantees at least one complete path. A small
        // bound can therefore be satisfied entirely from the root list.
        let roots = self.layers[0].buckets[0].len() as u128;
        let limit = window.take.map_or(u128::MAX, u128::from);
        let enough = required == 0 && roots.saturating_sub(u128::from(window.skip)) >= limit;
        if !enough && roots != 0 && limit != 0 && (window.skip != 0 || required < self.layers.len())
        {
            // A seek or non-empty prefix only needs sizes below the root.
            for depth in (usize::from(required != 0)..self.layers.len()).rev() {
                let (prefix, later) = self.layers.split_at_mut(depth + 1);
                if later.iter().any(|child| child.parent == depth) {
                    let layer = &mut prefix[depth];
                    layer.sizes = layer
                        .buckets
                        .iter()
                        .map(|bucket| {
                            let counts = bucket
                                .iter()
                                .map(|&i| span(later, |p| (p == depth).then_some(i)));
                            counts.fold(0, u128::saturating_add)
                        })
                        .collect();
                }
            }
        }
        (window, required)
    }

    // Advance the last branch fastest. Only a downstream barrier that retains
    // a binding forces the iterator to copy its selected indices.
    fn paths(
        &self,
        WindowBounds { mut skip, take }: WindowBounds,
        required: usize,
    ) -> impl Iterator<Item = (Rc<[usize]>, u64)> + '_ {
        let layers = &self.layers;
        let mut left = take.map_or(u128::MAX, u128::from);
        let mut offsets = vec![0; layers.len()];
        let mut indices: Rc<[usize]> = vec![0; layers.len()].into();
        let mut depth = 0;
        let mut whole = (required == 0).then(|| layers[0].size(0));
        std::iter::from_fn(move || {
            if left == 0 {
                return None;
            }
            loop {
                let size = if let Some(n) = whole.take() {
                    n
                } else {
                    let layer = &layers[depth];
                    let matches = layer.matches(if depth == 0 { 0 } else { indices[layer.parent] });
                    if skip > 0 && depth + 1 == layers.len() {
                        offsets[depth] = window_index(std::mem::take(&mut skip));
                    }
                    let Some(&i) = matches.get(offsets[depth]) else {
                        offsets[depth] = 0;
                        depth = depth.checked_sub(1)?;
                        continue;
                    };
                    offsets[depth] += 1;
                    Rc::make_mut(&mut indices)[depth] = i;
                    depth += 1;
                    if skip == 0 && depth < required {
                        continue;
                    }
                    span(&layers[depth..], |p| indices[..depth].get(p).copied())
                };
                if size <= u128::from(skip) {
                    skip -= size as u64;
                    depth = depth.checked_sub(1)?;
                    continue;
                }
                // Oversized runs descend another level until they fit.
                if depth >= required
                    && let Ok(n) = u64::try_from((size - u128::from(skip)).min(left))
                {
                    skip = 0;
                    left -= u128::from(n);
                    if depth == 0 {
                        left = 0;
                    } else {
                        depth -= 1;
                    }
                    return Some((indices.clone(), n));
                }
            }
        })
    }

    fn passes<E: From<EvalError>>(
        &self,
        scan: &Scan<'_, E>,
        filters: &[ExprId],
        index: impl Fn(usize) -> usize,
    ) -> Result<bool, E>
    where
        T: InputRow<E>,
    {
        for &id in filters {
            if try_eval_fields(scan.nodes, scan.params, id, &|f| self.read(f, &index))?
                != Scalar::Bool(true)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn collapse<E: From<EvalError>>(
        &mut self,
        scan: &Scan<'_, E>,
        filters: &[ExprId],
    ) -> Result<(), E>
    where
        T: InputRow<E>,
    {
        let mut rows = Vec::new();
        for (path, _) in self.paths(
            PhysicalWindow::Unbounded.resolve(scan.params),
            self.layers.len(),
        ) {
            if self.passes(scan, filters, |p| path[p])? {
                rows.extend((0..self.inputs.len()).map(|b| self.index(b, |p| path[p])));
            }
        }
        self.layers.clear();
        self.layers
            .push(Layer::base(rows.len() / self.inputs.len()));
        self.prefix = rows;
        Ok(())
    }
}

fn single(mut owners: impl Iterator<Item = usize>) -> Option<usize> {
    let first = owners.next().unwrap_or(0);
    owners.all(|i| i == first).then_some(first)
}

// Multiply the subtrees whose parents are bound. A bucket contains all
// descendants, including siblings interleaved in the physical join order.
fn span(layers: &[Layer], bound: impl Fn(usize) -> Option<usize>) -> u128 {
    layers
        .iter()
        .filter_map(|child| Some(child.size(child.links[bound(child.parent)?])))
        .fold(1, u128::saturating_mul)
}

pub(super) enum Root<'a, T> {
    Single(T),
    Joined(&'a Topology<'a, T>, Rc<[usize]>),
}

impl<T: InputRow<E>, E> InputRow<E> for Root<'_, T> {
    fn read(&self, field: FieldId) -> Result<FieldValue<'_>, E> {
        match self {
            Self::Single(row) => row.read(field),
            Self::Joined(tree, row) => tree.read(field, |p| row[p]),
        }
    }
}
