use super::*;

// A selection can pause between any two native candidates. Keep its window
// counters across pulls and leave the first blocking operation to Scan.
pub(crate) struct StreamingInput {
    tpl: PhysicalTemplate,
    params: Vec<Scalar>,
    selection: RowSelection<ExprId>,
    pub buffered: bool,
}

impl StreamingInput {
    pub fn new(mut tpl: PhysicalTemplate, params: Vec<Scalar>) -> Result<Self, StorageError> {
        let blocks = tpl
            .groups
            .first_mut()
            .map_or(&mut tpl.blocks, |g| &mut g.blocks);
        let end = blocks.iter().position(barrier).unwrap_or(blocks.len());
        let mut selection =
            bind_selection::<StorageError>(&blocks[..end], &params, |_, _| unreachable!())?;
        let buffered = end < blocks.len() || !tpl.groups.is_empty();
        if buffered {
            let blocks = tpl
                .groups
                .first_mut()
                .map_or(&mut tpl.blocks, |g| &mut g.blocks);
            blocks.drain(..end);
            if let Some(id) = blocks.first_mut().and_then(|b| b.filter.take()) {
                selection.filter(id);
            }
        } else if matches!(tpl.demand, TerminalDemand::Exists) {
            selection.take(1);
        }
        Ok(Self {
            tpl,
            params,
            selection,
            buffered,
        })
    }

    pub fn exhausted(&self) -> bool {
        self.selection.exhausted()
    }

    pub fn next<T: InputRow>(
        &mut self,
        rows: &mut impl Iterator<Item = Result<T, StorageError>>,
    ) -> Result<Option<T>, StorageError> {
        let scan = Scan::new(&self.tpl, &self.params, &|_| unreachable!("flat scan"));
        self.selection.try_next(rows, |id, row| {
            scan.eval_base(row, *id).map(|v| v == Scalar::Bool(true))
        })
    }

    pub fn project(&self, row: &impl InputRow) -> Result<Vec<Scalar>, StorageError> {
        let mut out = Scan::single(&self.tpl, &self.params).project_row(&self.tpl, row)?;
        restore_output_enums(&self.tpl, std::slice::from_mut(&mut out));
        Ok(out)
    }

    pub fn demand(&self) -> &TerminalDemand {
        &self.tpl.demand
    }

    pub fn schema(&self) -> &'static crate::Schema {
        self.tpl.schema
    }

    pub fn step(&self, row: &impl InputRow, accs: &mut [AggregateAcc]) -> Result<(), StorageError> {
        let scan = Scan::single(&self.tpl, &self.params);
        let ops = match self.demand() {
            TerminalDemand::Aggregate(ops) => ops.as_slice(),
            _ => &[],
        };
        AggregateAcc::step_run(
            accs,
            ops,
            self.tpl.projection_checks.iter().copied(),
            1,
            |id| scan.eval_base(row, id),
        )
    }

    pub fn remaining(self) -> crate::PhysicalRequest<'static> {
        crate::PhysicalRequest {
            template: self.tpl,
            params: self.params,
            relations: &[],
            exact_output_total: false,
        }
    }
}
