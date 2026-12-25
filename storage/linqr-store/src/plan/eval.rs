use super::*;
use linqr::collections::prepared::{RowSelection, try_retain};
use std::borrow::Cow;

mod joins;
use joins::Inputs;

// ============================================================================
// Reference evaluators (single-relation & multi-relation)
// ============================================================================

/// Converts a slice of entities into leaf-scalar rows suitable for [`eval_fused_multi_projected`].
pub fn relation_rows<T: Queryable>(dataset: &[T]) -> Vec<Vec<Scalar>> {
    dataset.iter().map(Queryable::leaf_scalars).collect()
}

/// Align enum parameters and list members with each arena's variant tables.
/// Expression IDs are local to an arena. Parameter slots address the shared
/// bindings, which stay borrowed until a different ordering needs remapping.
pub fn align_enum_params<'a>(
    template: &PhysicalTemplate,
    params: &'a [Scalar],
) -> (std::borrow::Cow<'a, [Scalar]>, bool) {
    let mut aligned = Cow::Borrowed(params);
    let mut align = |nodes: &[TypedNode]| {
        for node in nodes {
            let (pid, ty) = match node.op {
                ExprNode::Param(pid) => (pid, node.ty),
                ExprNode::InSet(lhs, pid) => (pid, nodes[usize::from(lhs.0)].ty),
                _ => continue,
            };
            let meta = match ty.enum_meta() {
                Some(m) => m,
                None => match ty.kind {
                    ValueKind::Array(linqr::ir::ArrayElemKind::Enum(m)) => m,
                    _ => continue,
                },
            };
            let i = usize::from(pid.0);
            let differs = |v: &Scalar| {
                matches!(v, Scalar::Sym(s)
                if !std::ptr::eq(s.variants, meta.variants) && s.variants != meta.variants)
            };
            let remap = |v: &mut Scalar| {
                if let Scalar::Sym(s) = v
                    && let Some(mapped) = enum_value(meta, s.name())
                {
                    *v = mapped;
                }
            };
            match params.get(i) {
                Some(Scalar::List(items)) if items.iter().any(differs) => {
                    if let Scalar::List(items) = &mut aligned.to_mut()[i] {
                        items.iter_mut().for_each(remap);
                    }
                }
                Some(Scalar::Array(items)) if items.iter().any(differs) => {
                    if let Scalar::Array(items) = &mut aligned.to_mut()[i] {
                        items.iter_mut().for_each(remap);
                    }
                }
                Some(v) if differs(v) => remap(&mut aligned.to_mut()[i]),
                _ => {}
            }
        }
    };
    template.visit_subqueries(|_, sub| {
        align(&sub.nodes);
        for sj in blocks(&sub.groups, &sub.blocks).flat_map(|b| &b.semi_joins) {
            if let Some(res) = &sj.residual {
                align(&res.nodes);
            }
        }
    });
    if let Some(join) = &template.join {
        for step in &join.steps {
            if let Some(res) = &step.residual {
                align(&res.nodes);
            }
        }
    }
    align(&template.nodes);
    for sj in blocks(&template.groups, &template.blocks).flat_map(|b| &b.semi_joins) {
        if let Some(res) = &sj.residual {
            align(&res.nodes);
        }
    }
    let changed = matches!(aligned, Cow::Owned(_));
    (aligned, changed)
}

/// Restores output `Scalar::Sym` values on whole-entity (`AllEntityColumns`) queries back to
/// `template.schema`'s canonical variant tables when a template ranked enum nodes with an
/// alternate variant ordering. Projected/grouped outputs keep `template.output_types()`'s
/// variant table, matching SQL and document decoders.
pub fn restore_output_enums(template: &PhysicalTemplate, rows: &mut [Vec<Scalar>]) {
    let is_whole_entity = template.groups.is_empty()
        && matches!(
            template.demand,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns)
                | TerminalDemand::First(ProjectionShape::AllEntityColumns)
        );
    if !is_whole_entity {
        return;
    }
    let columns = &template.schema.columns;
    if columns.iter().all(|col| col.variants.is_none()) {
        return;
    }
    for row in rows {
        for (cell, col) in row.iter_mut().zip(columns) {
            let Some(variants) = col.variants else {
                continue;
            };
            match cell {
                Scalar::Sym(s) if !std::ptr::eq(s.variants, variants) && s.variants != variants => {
                    if let Some(restored) = enum_value(EnumMeta { variants }, s.name()) {
                        *cell = restored;
                    }
                }
                Scalar::Array(items) => {
                    for item in items.iter_mut() {
                        if let Scalar::Sym(s) = item
                            && !std::ptr::eq(s.variants, variants)
                            && s.variants != variants
                            && let Some(restored) = enum_value(EnumMeta { variants }, s.name())
                        {
                            *item = restored;
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

// Native rows carry join multiplicity. Group slots acquire a generation only on delivery.
enum Row<T> {
    Base(T, u64),
    Group(u16, Vec<Scalar>),
}

impl<T> Row<T> {
    fn single(row: T) -> Self {
        Self::Base(row, 1)
    }

    fn copies(&self) -> u64 {
        match self {
            Self::Base(_, n) => *n,
            Self::Group(..) => 1,
        }
    }
}

fn projection(tpl: &PhysicalTemplate) -> Option<&[ExprId]> {
    match &tpl.demand {
        TerminalDemand::First(ProjectionShape::Exprs(ids))
        | TerminalDemand::Rows(ProjectionShape::Exprs(ids)) => Some(ids),
        _ => None,
    }
}

fn local_keys(block: &QueryBlock) -> &[SortSpec] {
    match &block.ordering {
        PhysicalOrdering::By(keys) => &keys[..block.local_order_len],
        PhysicalOrdering::Unordered => &[],
    }
}

fn barrier(block: &QueryBlock) -> bool {
    !block.semi_joins.is_empty() || !local_keys(block).is_empty() || block.group_window.is_some()
}

fn window_index(count: u64) -> usize {
    usize::try_from(count).unwrap_or(usize::MAX)
}

fn bind_selection<E>(
    blocks: &[QueryBlock],
    params: &[Scalar],
    mut buffer: impl FnMut(&QueryBlock, RowSelection<ExprId>) -> Result<(), E>,
) -> Result<RowSelection<ExprId>, E> {
    let mut selection = RowSelection::default();
    for block in blocks {
        if let Some(id) = block.filter {
            selection.filter(id);
        }
        if barrier(block) {
            buffer(block, std::mem::take(&mut selection))?;
        }
        let WindowBounds { skip, take } = block.window.resolve(params);
        if skip > 0 {
            selection.skip(window_index(skip));
        }
        if let Some(n) = take {
            selection.take(window_index(n));
        }
    }
    Ok(selection)
}

type KeySet = HashSet<Vec<Scalar>>;

pub(super) enum SemiJoinMembers {
    Keys(KeySet),
    Rows(Vec<Vec<Scalar>>),
}

struct Scan<'a, E> {
    nodes: &'a [TypedNode],
    params: &'a [Scalar],
    groups: &'a [GroupSegment],
    blocks: &'a [QueryBlock],
    // Leading blocks already consumed by the input.
    start: usize,
    members: &'a dyn Fn(&PhysicalSemiJoin) -> Result<SemiJoinMembers, E>,
}

impl<'a, E: From<EvalError>> Scan<'a, E> {
    fn single(tpl: &'a PhysicalTemplate, params: &'a [Scalar]) -> Self {
        assert!(
            !tpl.is_multi_relation(),
            "multiple inputs require a multi-relation evaluator"
        );
        Self::new(tpl, params, &|_| unreachable!("single-relation scan"))
    }

    fn new(
        tpl: &'a PhysicalTemplate,
        params: &'a [Scalar],
        members: &'a dyn Fn(&PhysicalSemiJoin) -> Result<SemiJoinMembers, E>,
    ) -> Self {
        Self {
            nodes: &tpl.nodes,
            params,
            groups: &tpl.groups,
            blocks: &tpl.blocks,
            start: 0,
            members,
        }
    }

    fn eval_base<T: InputRow<E>>(&self, row: &T, id: ExprId) -> Result<Scalar, E> {
        try_eval_fields(self.nodes, self.params, id, &|f| row.read(f))
    }

    fn eval<T: InputRow<E>>(&self, row: &Row<T>, id: ExprId) -> Result<Scalar, E> {
        match row {
            Row::Base(row, _) => self.eval_base(row, id),
            Row::Group(g, row) => {
                eval_group_row(self.nodes, self.params, id, *g, row).map_err(E::from)
            }
        }
    }

    fn membership<T: InputRow<E>>(
        &self,
        sj: &PhysicalSemiJoin,
        rows: &mut Vec<Row<T>>,
    ) -> Result<(), E> {
        match (self.members)(sj)? {
            SemiJoinMembers::Keys(keys) => {
                let mut key = Vec::with_capacity(sj.key_pairs.len());
                try_retain(rows, |row| {
                    key.clear();
                    for &(left, _) in &sj.key_pairs {
                        key.push(row.read(left)?.checked()?.into_owned());
                    }
                    Ok(keys.contains(&key) == sj.presence)
                })
            }
            SemiJoinMembers::Rows(right_rows) => {
                let res = sj.residual.as_ref().expect("rows index requires residual");
                let left_width = res.left_width;
                try_retain(rows, |left_row| {
                    let mut left_key = Vec::with_capacity(sj.key_pairs.len());
                    let mut left_has_null = false;
                    for &(lk, _) in &sj.key_pairs {
                        let s = left_row.read(lk)?.checked()?.into_owned();
                        left_has_null |= s == Scalar::Null;
                        left_key.push(s);
                    }
                    let mut matched = false;
                    if !left_has_null {
                        for right_row in &right_rows {
                            let mut keys_match = true;
                            for (idx, (_, right_slot)) in sj.key_slots().enumerate() {
                                let rk = &right_row[right_slot];
                                if *rk == Scalar::Null || *rk != left_key[idx] {
                                    keys_match = false;
                                    break;
                                }
                            }
                            if !keys_match {
                                continue;
                            }
                            let ok = try_eval_fields(&res.nodes, self.params, res.root, &|f| {
                                if f.0 < left_width {
                                    left_row.read(f)
                                } else {
                                    Ok(FieldValue::borrowed(
                                        &right_row[usize::from(f.0 - left_width)],
                                    ))
                                }
                            })? == Scalar::Bool(true);
                            if ok {
                                matched = true;
                                break;
                            }
                        }
                    }
                    Ok(matched == sj.presence)
                })
            }
        }
    }

    // Ungrouped rows can stream. A completed fold already owns the whole result.
    fn scan<T: InputRow<E>>(
        &self,
        rows: impl Iterator<Item = Result<Row<T>, E>>,
        exists: bool,
        mut visit: impl FnMut(Row<T>) -> Result<(), E>,
    ) -> Result<(Option<u16>, Vec<Vec<Scalar>>), E> {
        let mut source = Some(rows);
        let mut buffer = Vec::new();
        let test = |id: &ExprId, row: &Row<T>| self.eval(row, *id).map(|v| v == Scalar::Bool(true));
        let mut groups = self.groups.iter();
        let first = groups.next();
        let blocks = first.map_or(self.blocks, |seg| &seg.blocks);
        let mut selection =
            bind_selection(&blocks[self.start..], self.params, |block, mut pending| {
                if let Some(mut rows) = source.take() {
                    while let Some(row) = pending.try_next(&mut rows, test)? {
                        buffer.push(row);
                    }
                } else {
                    pending.retain(&mut buffer, test)?;
                }
                for sj in &block.semi_joins {
                    self.membership(sj, &mut buffer)?;
                }
                sort_by_keys(&mut buffer, local_keys(block), |id, row| self.eval(row, id))?;
                if let Some(gw) = &block.group_window {
                    let WindowBounds { skip, take } = gw.window.resolve(self.params);
                    let spec = GroupWindowSpec {
                        keys: gw.keys.clone(),
                        order: gw.order.clone(),
                        skip: window_index(skip),
                        take: take.map(window_index),
                    };
                    buffer =
                        window_by_group::<_, E>(std::mem::take(&mut buffer), &spec, |id, row| {
                            self.eval(row, id)
                        })?;
                }
                Ok::<(), E>(())
            })?;
        let mut rows = source
            .into_iter()
            .flatten()
            .chain(buffer.into_iter().map(Ok));
        let Some(first) = first else {
            if exists {
                selection.take(1);
            }
            while let Some(row) = selection.try_next(&mut rows, test)? {
                visit(row)?;
            }
            return Ok((None, Vec::new()));
        };
        let mut current_rows: Vec<Vec<Scalar>> = match &first.op {
            SegmentOp::Group(spec) => {
                let mut fold = GroupFold::new(self.nodes, self.params, spec);
                while let Some(row) = selection.try_next(&mut rows, test)? {
                    fold.observe_run(row.copies(), |id| self.eval(&row, id))?;
                }
                drop(rows);
                fold.finish()?
            }
            SegmentOp::Analytic(spec) => {
                let mut buffered: Vec<Row<T>> = Vec::new();
                let mut indices: Vec<usize> = Vec::new();
                while let Some(row) = selection.try_next(&mut rows, test)? {
                    let copies = usize::try_from(row.copies())
                        .map_err(|_| E::from(EvalError::ArithmeticOverflow))?;
                    let idx = buffered.len();
                    buffered.push(row);
                    indices.extend(std::iter::repeat_n(idx, copies));
                }
                drop(rows);
                eval_analytic_by(indices, spec, |id, &idx| self.eval(&buffered[idx], id))?
            }
        };

        // Group and analytic slots stay in their own vectors, independent of the native row
        // width. Finish filtering before the next barrier or projection can fail.
        let mut generation = first.generation();
        loop {
            let mut rows = current_rows;
            let next = groups.next();
            let blocks = next.map_or(self.blocks, |seg| &seg.blocks);
            let value = |id, row: &Vec<Scalar>| {
                eval_group_row(self.nodes, self.params, id, generation, row)
            };
            let test =
                |id: &ExprId, row: &Vec<Scalar>| value(*id, row).map(|v| v == Scalar::Bool(true));
            let mut selection = bind_selection(blocks, self.params, |block, mut pending| {
                assert!(block.semi_joins.is_empty(), "semi-join after grouping");
                pending.retain(&mut rows, test)?;
                sort_by_keys(&mut rows, local_keys(block), value)?;
                if let Some(gw) = &block.group_window {
                    let WindowBounds { skip, take } = gw.window.resolve(self.params);
                    let spec = GroupWindowSpec {
                        keys: gw.keys.clone(),
                        order: gw.order.clone(),
                        skip: window_index(skip),
                        take: take.map(window_index),
                    };
                    rows =
                        window_by_group::<_, EvalError>(std::mem::take(&mut rows), &spec, value)?;
                }
                Ok::<(), EvalError>(())
            })?;
            if exists && next.is_none() {
                selection.take(1);
            }
            selection.retain(&mut rows, test)?;
            let Some(seg) = next else {
                return Ok((Some(generation), rows));
            };
            current_rows = match &seg.op {
                SegmentOp::Group(spec) => {
                    let mut fold = GroupFold::new(self.nodes, self.params, spec);
                    for row in rows {
                        fold.observe_by(|id| value(id, &row))?;
                    }
                    fold.finish()?
                }
                SegmentOp::Analytic(spec) => eval_analytic_by(rows, spec, value)?,
            };
            generation = seg.generation();
        }
    }

    fn visit<T: InputRow<E>>(
        &self,
        rows: impl Iterator<Item = Result<Row<T>, E>>,
        exists: bool,
        mut visit: impl FnMut(Row<T>) -> Result<(), E>,
    ) -> Result<(), E> {
        if let (Some(generation), groups) = self.scan(rows, exists, &mut visit)? {
            for row in groups {
                visit(Row::Group(generation, row))?;
            }
        }
        Ok(())
    }

    fn terminal<T: InputRow<E>>(
        &self,
        rows: impl Iterator<Item = Result<Row<T>, E>>,
        tpl: &PhysicalTemplate,
        visit: impl FnMut(Row<T>) -> Result<(), E>,
    ) -> Result<(), E> {
        self.visit(rows, tpl.demand == TerminalDemand::Exists, visit)
    }

    fn project_row<T: InputRow<E>>(
        &self,
        tpl: &PhysicalTemplate,
        row: &T,
    ) -> Result<Vec<Scalar>, E> {
        match projection(tpl) {
            None => (0..tpl.schema.columns.len())
                .map(|i| Ok(row.read(FieldId(i as u16))?.checked()?.into_owned()))
                .collect(),
            Some(ids) => ids.iter().map(|&id| self.eval_base(row, id)).collect(),
        }
    }

    fn project<T: InputRow<E>>(
        &self,
        rows: impl Iterator<Item = Result<Row<T>, E>>,
        tpl: &PhysicalTemplate,
    ) -> Result<Vec<Vec<Scalar>>, E> {
        let mut out = Vec::new();
        let grouped = self.scan(rows, tpl.demand == TerminalDemand::Exists, |row| {
            out.push(self.project_row(tpl, &row)?);
            Ok(())
        })?;
        if let (Some(generation), rows) = grouped {
            return Ok(project_group_rows(
                self.nodes,
                self.params,
                generation,
                rows,
                projection(tpl).unwrap_or_default(),
            )?);
        }
        Ok(out)
    }

    fn count<T: InputRow<E>>(
        &self,
        rows: impl Iterator<Item = Result<Row<T>, E>>,
        tpl: &PhysicalTemplate,
    ) -> Result<usize, E> {
        let mut count = 0usize;
        self.terminal(rows, tpl, |row| {
            for &id in &tpl.projection_checks {
                self.eval(&row, id)?;
            }
            let n = usize::try_from(row.copies()).map_err(|_| EvalError::ArithmeticOverflow)?;
            count = count.checked_add(n).ok_or(EvalError::ArithmeticOverflow)?;
            Ok(())
        })?;
        Ok(count)
    }

    fn aggregate<T: InputRow<E>>(
        &self,
        rows: impl Iterator<Item = Result<Row<T>, E>>,
        tpl: &PhysicalTemplate,
        ops: &[AggregateOp],
    ) -> Result<Vec<Scalar>, E> {
        let mut accs: Vec<_> = ops.iter().copied().map(AggregateAcc::from_op).collect();
        self.terminal(rows, tpl, |row| {
            AggregateAcc::step_run(
                &mut accs,
                ops,
                tpl.projection_checks.iter().copied(),
                row.copies(),
                |id| self.eval(&row, id),
            )
        })?;
        Ok(accs
            .into_iter()
            .map(AggregateAcc::finish)
            .collect::<Result<_, _>>()?)
    }
}

/// An input supplies one physical field at a time. Reads may repeat or
/// arrive out of schema order. Keep each field stable while sorting and
/// joining retain the input. Lend an existing cell, or return a freshly
/// decoded value by ownership. Several matches can share a single key read.
pub trait InputRow<E = StorageError> {
    /// Reads the value of physical leaf `field` from this row.
    fn read(&self, field: FieldId) -> Result<FieldValue<'_>, E>;
}

impl<T: Queryable> InputRow<EvalError> for &T {
    fn read(&self, field: FieldId) -> Result<FieldValue<'_>, EvalError> {
        Ok(FieldValue::read(*self, field))
    }
}

impl InputRow<EvalError> for &[Scalar] {
    fn read(&self, field: FieldId) -> Result<FieldValue<'_>, EvalError> {
        Ok(FieldValue::borrowed(&self[usize::from(field.0)]))
    }
}

impl<T: InputRow<E>, E> InputRow<E> for Row<T> {
    fn read(&self, field: FieldId) -> Result<FieldValue<'_>, E> {
        match self {
            Row::Base(row, _) => row.read(field),
            Row::Group(_, cells) => Ok(FieldValue::borrowed(&cells[usize::from(field.0)])),
        }
    }
}

/// An owned source keeps its snapshot alive until completion or cancellation.
pub type InputRows<T> = Box<dyn Iterator<Item = Result<T, StorageError>> + Send>;

/// A physical row source shared by synchronous scalar adapters.
pub struct FusedCursor {
    rows: InputRows<Vec<Scalar>>,
    total: Option<u64>,
}

impl linqr::SyncCursor for FusedCursor {
    type Item = Vec<Scalar>;
    type Error = StorageError;

    fn output_total(&self) -> Option<u64> {
        self.total
    }
    fn next_item(&mut self) -> Result<Option<Self::Item>, Self::Error> {
        self.rows.next().transpose()
    }
}

impl FusedCursor {
    /// Expose a completed native batch with the same optional totals as a local scan.
    pub fn buffered(rows: Vec<Vec<Scalar>>, exact: bool) -> (linqr::RunFacts, Self) {
        let total = exact.then_some(rows.len() as u64);
        let facts = total.map_or_else(linqr::RunFacts::unknown, linqr::RunFacts::output);
        (
            facts,
            Self {
                rows: Box::new(rows.into_iter().map(Ok)),
                total,
            },
        )
    }

    /// Decode as rows arrive so only the caller's typed result needs collecting.
    pub fn decode<Out: linqr::FromRow>(self) -> Result<Vec<Out>, StorageError> {
        self.rows
            .map(|row| row.and_then(crate::decode_row))
            .collect()
    }
}

/// A synchronous source of native candidates. The shared evaluator owns
/// terminal dispatch, short reads, typed decoding and exact output totals.
/// The returned iterators keep their snapshots alive until dropped.
pub trait InputDriver: crate::DriverBase<Family = linqr::SyncAdapter> {
    /// Parameter failures can have a more specific native representation.
    fn invalid_parameter(error: EvalError) -> StorageError {
        Self::runtime_error(error)
    }

    /// Supply one iterator per relation in slot order. The store validates
    /// bindings and aligns enums before acquisition. Only consume a window
    /// when the source supplies the corresponding complete ordered page.
    fn inputs(
        &self,
        request: &mut crate::PhysicalRequest<'_>,
    ) -> Result<Vec<InputRows<impl InputRow + 'static>>, StorageError>;

    /// Map evaluator failures without changing source or decoding errors.
    fn runtime_error(error: EvalError) -> StorageError {
        match error {
            EvalError::InvalidValue(e) => StorageError::value(e),
            other => StorageError::Eval(other),
        }
    }
}

impl<D: InputDriver> crate::SyncDriver for D {
    type Cursor<'a>
        = FusedCursor
    where
        Self: 'a;

    fn query_decoded_sync<Out: FromRow>(
        &self,
        req: crate::PhysicalRequest<'_>,
    ) -> Result<Vec<Out>, StorageError> {
        self.clone().open_cursor_sync(req)?.1.decode()
    }

    fn query_count_sync(&self, mut req: crate::PhysicalRequest<'_>) -> Result<usize, StorageError> {
        req.prepare_inputs::<Self>()?;
        let inputs = self.inputs(&mut req)?;
        req.count_inputs(inputs, Self::runtime_error)
    }

    fn open_cursor_sync<'a>(
        self,
        mut req: crate::PhysicalRequest<'_>,
    ) -> Result<(linqr::RunFacts, Self::Cursor<'a>), StorageError>
    where
        Self: 'a,
    {
        req.prepare_inputs::<Self>()?;
        let inputs = self.inputs(&mut req)?;
        req.open_inputs(inputs, Self::runtime_error)
    }
}

impl crate::PhysicalRequest<'_> {
    /// Check this run's inputs before acquiring resources. The cached artifact
    /// sees only the template. Both explanation and execution use this binding.
    pub fn prepare_inputs<D: InputDriver>(&mut self) -> Result<&PhysicalTemplate, StorageError> {
        if self.relations.len() != self.template.relation_slots() {
            return Err(StorageError::engine(
                "expected one binding per physical relation",
            ));
        }
        if self.params.len() != self.template.param_kinds.len() {
            return Err(StorageError::engine("expected one value per parameter"));
        }
        for value in &self.params {
            value.validate().map_err(D::invalid_parameter)?;
        }
        self.align_enums();
        Ok(&self.template)
    }

    /// Report the same local ordering barriers used by selection. Native steps
    /// describe planned access, without reading the source or exposing values.
    pub fn explain_inputs(
        &self,
        engine: &'static str,
        logical: String,
        cache_hit: bool,
        mut steps: Vec<crate::PlanStep>,
    ) -> crate::ExecutionPlan {
        use crate::{PlanStep, StepKind};
        let mut local = |groups: &[GroupSegment], tail: &[QueryBlock]| {
            for (blocks, grouped) in groups
                .iter()
                .map(|g| (g.blocks.as_slice(), true))
                .chain(std::iter::once((tail, false)))
            {
                for block in blocks {
                    if !local_keys(block).is_empty() {
                        steps.push(PlanStep::new("SORT", StepKind::Sort));
                    }
                }
                if grouped {
                    steps.push(PlanStep::new("GROUP", StepKind::Other));
                }
            }
        };
        self.template
            .visit_subqueries(|_, sub| local(&sub.groups, &sub.blocks));
        local(&self.template.groups, &self.template.blocks);
        crate::ExecutionPlan {
            engine,
            logical,
            cache_hit,
            steps,
        }
    }

    fn check_inputs<T>(&self, inputs: &[InputRows<T>]) -> Result<(), StorageError> {
        if inputs.len() != self.template.relation_slots() {
            return Err(StorageError::engine(
                "expected one input per physical relation",
            ));
        }
        Ok(())
    }

    /// Use the same enum ranks when restricting the source and evaluating its rows.
    pub fn align_enums(&mut self) {
        if let (Cow::Owned(params), _) = align_enum_params(&self.template, &self.params) {
            self.params = params;
        }
    }

    /// Count selected rows. An existence request stops at its first accepted row.
    pub fn count_inputs<T: InputRow>(
        self,
        inputs: Vec<InputRows<T>>,
        map: fn(EvalError) -> StorageError,
    ) -> Result<usize, StorageError> {
        self.check_inputs(&inputs)?;
        let tpl = &self.template;
        let count = Inputs::new(&self.params, inputs).root(tpl, |scan, rows| scan.count(rows, tpl));
        count.map_err(|err| match err {
            StorageError::Eval(e) => map(e),
            other => other,
        })
    }

    /// Pull flat results lazily. An exact output total requires completing the
    /// query once before exposing the cursor.
    pub fn open_inputs<T: InputRow + 'static>(
        self,
        mut inputs: Vec<InputRows<T>>,
        map: fn(EvalError) -> StorageError,
    ) -> Result<(linqr::RunFacts, FusedCursor), StorageError> {
        self.check_inputs(&inputs)?;
        let Self {
            template: tpl,
            params,
            exact_output_total: exact,
            ..
        } = self;
        let classify = move |err| match err {
            StorageError::Eval(e) => map(e),
            other => other,
        };
        if let TerminalDemand::Aggregate(ops) = &tpl.demand {
            let row = Inputs::new(&params, inputs)
                .root(&tpl, |scan, rows| scan.aggregate(rows, &tpl, ops))
                .map_err(classify)?;
            return Ok(FusedCursor::buffered(vec![row], exact));
        }
        if tpl.join.is_some() || !tpl.groups.is_empty() || tpl.blocks.iter().any(barrier) {
            let mut output = Inputs::new(&params, inputs)
                .root(&tpl, |scan, rows| scan.project(rows, &tpl))
                .map_err(classify)?;
            restore_output_enums(&tpl, &mut output);
            return Ok(FusedCursor::buffered(output, exact));
        }
        let mut rows = inputs.remove(0);
        let mut selection =
            bind_selection::<StorageError>(&tpl.blocks, &params, |_, _| unreachable!())?;
        let output = std::iter::from_fn(move || {
            let scan = Scan::<StorageError>::new(&tpl, &params, &|_| unreachable!("flat scan"));
            let row = selection
                .try_next(&mut rows, |id, row| {
                    scan.eval_base(row, *id)
                        .map(|v| v == Scalar::Bool(true))
                        .map_err(classify)
                })
                .transpose()?;
            Some(row.and_then(|row| {
                let mut out = scan.project_row(&tpl, &row).map_err(classify)?;
                restore_output_enums(&tpl, std::slice::from_mut(&mut out));
                Ok(out)
            }))
        });
        if exact {
            Ok(FusedCursor::buffered(
                output.collect::<Result<_, _>>()?,
                true,
            ))
        } else {
            Ok((
                linqr::RunFacts::unknown(),
                FusedCursor {
                    rows: Box::new(output),
                    total: None,
                },
            ))
        }
    }
}

fn scalar_inputs<'a>(
    params: &'a [Scalar],
    relations: &'a [Vec<Vec<Scalar>>],
) -> Inputs<'a, impl Iterator<Item = Result<&'a [Scalar], EvalError>>> {
    Inputs::new(
        params,
        relations
            .iter()
            .map(|rows| rows.iter().map(|row| Ok(row.as_slice()))),
    )
}

/// Multi-relation Oracle B (projected/grouped/entity scalar rows): evaluates `template` over
/// `relations` (indexed by [`RelationSlot`]) and returns one `Vec<Scalar>` per output row.
pub fn eval_fused_multi_projected(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    scalar_inputs(params, relations).root(template, |scan, rows| scan.project(rows, template))
}

/// Multi-relation Oracle B (count).
pub fn eval_fused_multi_count(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<usize, EvalError> {
    scalar_inputs(params, relations).root(template, |scan, rows| scan.count(rows, template))
}

/// Multi-relation Oracle B (exists).
pub fn eval_fused_multi_exists(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<bool, EvalError> {
    Ok(eval_fused_multi_count(template, params, relations)? > 0)
}

fn aggregate_ops(template: &PhysicalTemplate) -> Result<&[AggregateOp], StorageError> {
    match &template.demand {
        TerminalDemand::Aggregate(ops) => Ok(ops),
        _ => Err(StorageError::unsupported("expected an aggregate demand")),
    }
}

/// Multi-relation Oracle B (whole-query aggregates).
pub fn eval_fused_multi_aggregate(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<Vec<Scalar>, StorageError> {
    let ops = aggregate_ops(template)?;
    Ok(scalar_inputs(params, relations)
        .root(template, |scan, rows| scan.aggregate(rows, template, ops))?)
}

/// Oracle B (whole-entity): evaluates an ungrouped single-relation `PhysicalTemplate` + `&[Scalar]` block by block.
pub fn eval_fused_rows<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<Vec<T>, EvalError> {
    assert!(
        template.groups.is_empty(),
        "grouped templates yield projected rows"
    );
    let mut out = Vec::new();
    Scan::<EvalError>::single(template, params).terminal(
        dataset.iter().map(Row::single).map(Ok::<_, EvalError>),
        template,
        |row| {
            let Row::Base(r, _) = row else { unreachable!() };
            out.push(r.duplicate());
            Ok(())
        },
    )?;
    Ok(out)
}

/// Oracle B (count): counts surviving rows of a single-relation `template` across ungrouped and grouped pipelines.
pub fn eval_fused_count<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<usize, EvalError> {
    Scan::<EvalError>::single(template, params)
        .count(dataset.iter().map(Row::single).map(Ok), template)
}

/// Oracle B (projected/grouped rows): evaluates a single-relation `template` over `dataset` and returns one
/// `Vec<Scalar>` per output row according to the template's [`ProjectionShape`].
pub fn eval_fused_projected<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    Scan::<EvalError>::single(template, params)
        .project(dataset.iter().map(Row::single).map(Ok), template)
}

/// Oracle B (aggregates): evaluates `TerminalDemand::Aggregate(ops)` over the population left by
/// the fused blocks (ungrouped or grouped), in its resulting order.
pub fn eval_fused_aggregate<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<Vec<Scalar>, StorageError> {
    let ops = aggregate_ops(template)?;
    Ok(Scan::<EvalError>::single(template, params).aggregate(
        dataset.iter().map(Row::single).map(Ok),
        template,
        ops,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use linqr::prelude::*;
    use std::cell::Cell;

    #[test]
    fn window_counts_larger_than_the_address_space_do_not_wrap() {
        // A physical request can carry wider bindings than a local usize.
        let rows = [1_u64, 2];
        let count = |plan: &linqr::Plan<u64>| {
            let (tpl, _) = lower_to_physical(None, plan, Fetch::All).unwrap();
            eval_fused_count(&tpl, &[Scalar::U64(1 << 32)], &rows).unwrap()
        };
        assert_eq!(count(&u64::plan().skip(1)), 0);
        assert_eq!(count(&u64::plan().take(1)), 2);
    }

    #[test]
    fn aggregate_refuses_a_row_plan_before_reading_inputs() {
        let (tpl, params) = lower_to_physical(None, &u64::plan(), Fetch::All).unwrap();
        assert!(matches!(
            eval_fused_multi_aggregate(&tpl, &params, &[]),
            Err(StorageError::Unsupported(_))
        ));
    }

    #[test]
    fn cursor_reads_only_the_selected_arm_and_repeats_explicit_reads() {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        #[derive(Queryable)]
        struct Record {
            id: u64,
            flag: bool,
            a: u64,
            b: u64,
        }
        struct Probe {
            reads: Arc<[AtomicUsize; 4]>,
            id: u64,
        }
        impl InputRow for Probe {
            fn read(&self, field: FieldId) -> Result<FieldValue<'_>, StorageError> {
                self.reads[usize::from(field.0)].fetch_add(1, Relaxed);
                Ok(FieldValue::owned(match field.0 {
                    0 => Scalar::U64(self.id),
                    1 => Scalar::Bool(self.id.is_multiple_of(2)),
                    2 => Scalar::U64(10),
                    3 => Scalar::U64(20),
                    _ => unreachable!(),
                }))
            }
        }
        let run = |template: PhysicalTemplate, params| {
            let reads = Arc::new(std::array::from_fn(|_| AtomicUsize::new(0)));
            let counters = reads.clone();
            let rows = (0..1000).map(move |id| {
                Ok(Probe {
                    reads: counters.clone(),
                    id,
                })
            });
            let req = crate::PhysicalRequest {
                template,
                params,
                relations: &[],
                exact_output_total: false,
            };
            let (_, cursor) = req
                .open_inputs(vec![Box::new(rows)], StorageError::Eval)
                .unwrap();
            let output = cursor.rows.collect::<Result<Vec<_>, _>>().unwrap();
            (output, reads.each_ref().map(|n| n.load(Relaxed)))
        };
        let plan = Record::plan()
            .query(|r| r.id < 100)
            .select(|r| if r.flag { r.a } else { r.b });
        let (tpl, params) = lower_to_physical(None, &plan, Fetch::All).unwrap();
        assert_eq!(
            tpl.map_inputs(|_, _, _| ())[0].demanded_columns,
            [0, 1, 2, 3]
        );
        let (rows, reads) = run(tpl, params);
        assert_eq!(rows.len(), 100);
        assert_eq!(rows[..2], [vec![Scalar::U64(10)], vec![Scalar::U64(20)]]);
        assert_eq!(reads, [1000, 100, 50, 50]);

        let plan = Record::plan().take(1).select(|r| (r.a, r.a));
        let (tpl, params) = lower_to_physical(None, &plan, Fetch::All).unwrap();
        assert_eq!(run(tpl, params).1, [0, 0, 2, 0]);
    }

    #[test]
    fn stable_windows_only_read_surviving_payloads() {
        #[derive(Queryable)]
        struct Record {
            rank: u64,
            bucket: u64,
            payload: u64,
        }
        struct Candidate<'a> {
            id: u64,
            reads: &'a [Cell<usize>; 3],
            payload: [u64; 64],
        }
        impl InputRow<EvalError> for Candidate<'_> {
            fn read(&self, field: FieldId) -> Result<FieldValue<'_>, EvalError> {
                let n = &self.reads[usize::from(field.0)];
                n.set(n.get() + 1);
                Ok(FieldValue::owned(Scalar::U64(match field.0 {
                    0 => self.id,
                    1 => self.id % 4,
                    2 => self.payload[63],
                    _ => unreachable!(),
                })))
            }
        }

        const N: usize = 65_536;
        let reads = std::array::from_fn(|_| Cell::new(0));
        let rows = (0..N as u64).rev().map(|id| {
            Ok(Candidate {
                id,
                reads: &reads,
                payload: [id; 64],
            })
        });
        let plan = Record::plan()
            .order_by(|r| r.rank)
            .skip(3)
            .order_by(|r| r.bucket)
            .skip(N / 4 - 2)
            .take(3)
            .select(|r| r.payload);
        let (tpl, params) = lower_to_physical(None, &plan, Fetch::All).unwrap();
        let output = Inputs::new(&params, [rows])
            .root(&tpl, |scan, rows| scan.project(rows, &tpl))
            .unwrap();
        assert_eq!(output, [N as u64 - 4, 5, 9].map(|i| vec![Scalar::U64(i)]));
        assert_eq!(reads.map(Cell::into_inner), [N, N - 3, 3]);
    }

    #[test]
    fn demand_only_reads_reached_fields() {
        #[derive(Queryable)]
        struct Record {
            id: u64,
            text: String,
        }

        let filter = Record::plan().query(|r| r.id > 0);
        struct Probe(u64, Cell<i32>);
        impl InputRow<EvalError> for &Probe {
            fn read(&self, field: FieldId) -> Result<FieldValue<'_>, EvalError> {
                assert_eq!(field, FieldId(0));
                self.1.set(self.1.get() + 1);
                Ok(FieldValue::owned(Scalar::U64(self.0)))
            }
        }
        let inputs = [0, 1, 2].map(|id| Probe(id, Cell::new(0)));
        let (tpl, params) = lower_to_physical(None, filter.exists().plan(), Fetch::All).unwrap();
        let scan = Scan::single(&tpl, &params);
        assert_eq!(
            scan.count(inputs.iter().map(Row::single).map(Ok::<_, EvalError>), &tpl),
            Ok(1)
        );
        assert_eq!(inputs.each_ref().map(|row| row.1.get()), [1, 1, 0]);

        let (tpl, params) =
            lower_to_physical(None, Record::plan().count().plan(), Fetch::All).unwrap();
        let scan = Scan::single(&tpl, &params);
        assert_eq!(
            scan.count(inputs.iter().map(Row::single).map(Ok::<_, EvalError>), &tpl),
            Ok(3)
        );
        assert_eq!(inputs.each_ref().map(|row| row.1.get()), [1, 1, 0]);
    }
}
