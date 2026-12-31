//! Single-relation test source shared with the streaming benchmark.
//! The provider generates a row only when the store asks for it.
use linqr::prelude::*;
use linqr_store::{
    DriverBase, ExecutionPlan, FieldId, FieldValue, InputDriver, InputRow, InputRows,
    PhysicalRequest, PlanStep, Scalar, Schema, StepKind, StorageError,
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::Relaxed},
};

#[derive(Queryable)]
pub struct Sample {
    #[linqr(key)]
    pub id: u64,
    pub site: u64,
    pub payload: String,
}

impl InputRow for Sample {
    fn read(&self, field: FieldId) -> Result<FieldValue<'_>, StorageError> {
        match field {
            Self::F_ID => Ok(FieldValue::owned(Scalar::U64(self.id))),
            Self::F_SITE => Ok(FieldValue::owned(Scalar::U64(self.site))),
            Self::F_PAYLOAD => Ok(FieldValue::Text(self.payload.as_str().into())),
            _ => Err(StorageError::engine("unknown sample column")),
        }
    }
}

#[derive(Default)]
struct Counters {
    reads: AtomicUsize,
    open: AtomicUsize,
}

#[derive(Clone)]
pub struct Samples {
    count: usize,
    sites: usize,
    width: usize,
    counters: Arc<Counters>,
}

impl Samples {
    pub fn new(count: usize, sites: usize, width: usize) -> Self {
        assert!(sites > 0);
        Self {
            count,
            sites,
            width,
            counters: Arc::default(),
        }
    }

    pub fn reads(&self) -> usize {
        self.counters.reads.load(Relaxed)
    }

    pub fn open_readers(&self) -> usize {
        self.counters.open.load(Relaxed)
    }

    fn check(req: &PhysicalRequest<'_>) -> Result<(), StorageError> {
        if req.template.schema != Sample::schema()
            || req.relations != ["samples"]
            || req.template.is_multi_relation()
        {
            return Err(StorageError::unsupported("one sample stream required"));
        }
        Ok(())
    }
}

impl DriverBase for Samples {
    type Family = linqr::SyncAdapter;
    type Explanation = Result<ExecutionPlan, StorageError>;

    fn default_relation_name(&self, _: &'static Schema) -> String {
        "samples".into()
    }

    fn same_database(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.counters, &other.counters)
    }

    fn explain_request(&self, mut req: PhysicalRequest<'_>, logical: String) -> Self::Explanation {
        req.prepare_inputs::<Self>()?;
        Self::check(&req)?;
        Ok(req.explain_inputs(
            "samples",
            logical,
            false,
            vec![PlanStep::new("SCAN", StepKind::Scan)],
        ))
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Err(error)
    }
}

struct Reader {
    source: Samples,
    ids: std::ops::Range<usize>,
}

impl Iterator for Reader {
    type Item = Result<Sample, StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        let i = self.ids.next()?;
        self.source.counters.reads.fetch_add(1, Relaxed);
        Some(Ok(Sample {
            id: (i + 1) as u64,
            site: (i % self.source.sites) as u64,
            payload: "x".repeat(self.source.width),
        }))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.source.counters.open.fetch_sub(1, Relaxed);
    }
}

impl InputDriver for Samples {
    fn inputs(
        &self,
        req: &mut PhysicalRequest<'_>,
    ) -> Result<Vec<InputRows<impl InputRow + 'static>>, StorageError> {
        Self::check(req)?;
        self.counters.open.fetch_add(1, Relaxed);
        let reader: InputRows<Sample> = Box::new(Reader {
            source: self.clone(),
            ids: 0..self.count,
        });
        Ok(vec![reader])
    }
}
