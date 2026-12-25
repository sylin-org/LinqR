use super::*;

/// One execution owns the count. Handles and saved questions never retain it.
/// Charge at native leaves only, including each disjoint right-side probe.
#[doc(hidden)]
#[derive(Clone)]
pub struct Budget {
    limit: usize,
    remaining: Arc<std::sync::atomic::AtomicUsize>,
    batch: usize,
}

impl Budget {
    pub(super) fn new(limit: usize, batch: usize) -> Self {
        Self {
            limit,
            batch,
            remaining: Arc::new(limit.into()),
        }
    }

    pub(super) fn pull_size(&self) -> usize {
        self.probe().min(self.batch)
    }

    pub(super) fn probe(&self) -> usize {
        self.remaining
            .load(std::sync::atomic::Ordering::Relaxed)
            .saturating_add(1)
    }

    pub(super) fn bounded<T: Queryable>(&self, mut plan: LogicalPlan<T>) -> LogicalPlan<T> {
        plan.data_mut()
            .stages
            .push(LogicalStage::Take(self.probe()));
        plan
    }

    pub(super) fn admit(&self, count: usize) -> Result<(), SeamError> {
        use std::sync::atomic::Ordering::Relaxed;
        // The tree drives one branch at a time. A pending async pull owns
        // that turn until it completes or the entire cursor is dropped.
        let remaining = self
            .remaining
            .load(Relaxed)
            .checked_sub(count)
            .ok_or(SeamError::RowLimit { limit: self.limit })?;
        self.remaining.store(remaining, Relaxed);
        Ok(())
    }

    pub(super) fn chunk(
        &self,
        rows: Option<Vec<ScalarRow>>,
    ) -> Result<Option<Vec<ScalarRow>>, SeamError> {
        if let Some(rows) = &rows {
            self.admit(rows.len())?;
        }
        Ok(rows)
    }
}
