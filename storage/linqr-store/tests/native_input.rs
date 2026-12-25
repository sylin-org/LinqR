//! One fixed native snapshot, using only the public interfaces.
//! cargo test --locked -p linqr-store --no-default-features --test native_input

use linqr::prelude::*;
use linqr_store::{
    Db, DriverBase, ExecutionPlan, FieldId, FieldValue, InputDriver, InputRow, InputRows,
    PhysicalRequest, PlanStep, Scalar, Schema, StepKind, StorageError,
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::Relaxed},
};

#[derive(Queryable)]
struct Ticket {
    id: u64,
    tenant: u64,
    open: bool,
    title: String,
}

// This source stores a byte buffer. Invalid UTF-8 only matters when the title is read.
#[derive(Clone, Copy)]
struct Record(u64, u64, bool, &'static [u8]);

impl InputRow for Record {
    fn read(&self, field: FieldId) -> Result<FieldValue<'_>, StorageError> {
        Ok(match field {
            Ticket::F_ID => FieldValue::owned(Scalar::U64(self.0)),
            Ticket::F_TENANT => FieldValue::owned(Scalar::U64(self.1)),
            Ticket::F_OPEN => FieldValue::owned(Scalar::Bool(self.2)),
            Ticket::F_TITLE => FieldValue::Text(
                std::str::from_utf8(self.3)
                    .map_err(|e| {
                        StorageError::Eval(linqr::EvalError::InvalidValue(
                            linqr::entity::EncodeError(e.to_string()),
                        ))
                    })?
                    .into(),
            ),
            _ => return Err(StorageError::engine("unknown field")),
        })
    }
}

#[derive(Clone)]
struct Snapshot {
    records: &'static [Record],
    opens: Arc<AtomicUsize>,
    reads: Arc<AtomicUsize>,
}

impl Snapshot {
    fn bind(request: &PhysicalRequest<'_>) -> Result<(), StorageError> {
        let template = &request.template;
        if template.schema != Ticket::schema()
            || template.is_multi_relation()
            || request.relations != ["tickets"]
        {
            return Err(StorageError::unsupported("one ticket snapshot required"));
        }
        Ok(())
    }
}

impl DriverBase for Snapshot {
    type Family = linqr::SyncAdapter;
    type Explanation = Result<ExecutionPlan, StorageError>;

    fn default_relation_name(&self, _: &'static Schema) -> String {
        "tickets".into()
    }

    fn same_database(&self, other: &Self) -> bool {
        std::ptr::eq(self.records, other.records)
    }

    fn explain_request(&self, mut req: PhysicalRequest<'_>, logical: String) -> Self::Explanation {
        req.prepare_inputs::<Self>()?;
        Self::bind(&req)?;
        Ok(req.explain_inputs(
            "snapshot",
            logical,
            false,
            vec![PlanStep::new("SCAN", StepKind::Scan)],
        ))
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Err(error)
    }
}

impl InputDriver for Snapshot {
    fn inputs(
        &self,
        req: &mut PhysicalRequest<'_>,
    ) -> Result<Vec<InputRows<impl InputRow + 'static>>, StorageError> {
        Self::bind(req)?;
        self.opens.fetch_add(1, Relaxed);
        let reads = self.reads.clone();
        let rows: InputRows<Record> = Box::new(self.records.iter().copied().map(move |r| {
            reads.fetch_add(1, Relaxed);
            Ok(r)
        }));
        Ok(vec![rows])
    }
}

#[test]
fn a_native_snapshot_inherits_the_query_language() -> Result<(), StorageError> {
    let reads = Arc::new(AtomicUsize::new(0));
    let db = Db::new(Snapshot {
        records: &[
            Record(1, 2, true, b"\xff"),
            Record(2, 1, true, b" urgent B "),
            Record(3, 1, false, b"\xff"),
            Record(4, 1, true, b"later"),
            Record(5, 1, true, b"urgent A"),
        ],
        opens: Arc::default(),
        reads: reads.clone(),
    });
    let urgent = Ticket::plan().query(|t| t.open && t.title.trim().starts_with("urgent"));
    let tickets = db.dataset::<Ticket>().scoped(|t| t.tenant == 1);
    let page = urgent
        .order_by(|t| t.title.trim())
        .skip(1)
        .take(1)
        .select(|t| t.title.trim());
    let explanation = page.on(&tickets).explain()?;
    assert!(explanation.sorts() && explanation.scans_table());
    assert!(!explanation.logical.contains("urgent"));
    let missing = db.dataset_named::<Ticket>("missing");
    assert!(urgent.on(&missing).explain().is_err());
    assert!(urgent.on(&missing).count().is_err());
    assert_eq!(db.driver().opens.load(Relaxed), 0);
    assert_eq!(reads.load(Relaxed), 0);

    assert!(urgent.on(&tickets).exists()?);
    assert_eq!(db.driver().opens.load(Relaxed), 1);
    assert_eq!(reads.swap(0, Relaxed), 2);
    assert_eq!(urgent.on(&tickets).count()?, 2);
    assert_eq!(reads.swap(0, Relaxed), 5);
    let titles = page.on(&tickets).all()?;
    // A different grant reaches the malformed title in the very first row.
    assert!(
        urgent
            .on(&db.dataset::<Ticket>().scoped(|t| t.tenant == 2))
            .exists()
            .is_err()
    );
    drop(tickets);
    drop(db);
    assert_eq!(titles, ["urgent B"]);
    Ok(())
}

#[test]
fn a_reader_can_inspect_demand_before_acquiring_a_snapshot() {
    let count = Ticket::plan().query(|t| t.tenant == 1 && t.open).count();
    let (template, params) =
        linqr_store::lower_to_physical(None, count.plan(), linqr::Fetch::All).unwrap();
    let mut req = PhysicalRequest {
        template,
        params,
        relations: &["tickets".into()],
        exact_output_total: false,
    };
    let prepared = req.prepare_inputs::<Snapshot>().unwrap();
    let inputs = prepared.map_inputs(|_, _, filter| filter.is_some());
    assert!(inputs[0].access);
    assert_eq!(inputs[0].demanded_columns, [1, 2]);
    req.params.clear();
    assert!(req.prepare_inputs::<Snapshot>().is_err());
    req.params.push(Scalar::U64(2));
    req.relations = &[];
    assert!(req.prepare_inputs::<Snapshot>().is_err());
}

#[test]
fn a_bad_binding_never_opens_a_reader() {
    use linqr_store::SyncDriver;
    let source = Snapshot {
        records: &[Record(1, 1, true, b"ok")],
        opens: Arc::default(),
        reads: Arc::default(),
    };
    let question = Ticket::rule(|t| t.tenant == 42).count();
    let (template, _) =
        linqr_store::lower_to_physical(None, question.plan(), linqr::Fetch::All).unwrap();
    let request = PhysicalRequest {
        template,
        params: vec![],
        relations: &["tickets".into()],
        exact_output_total: false,
    };
    assert!(source.query_count_sync(request.clone()).is_err());
    assert!(source.clone().open_cursor_sync(request).is_err());
    assert_eq!(source.opens.load(Relaxed), 0);
    assert_eq!(source.reads.load(Relaxed), 0);
}

#[test]
fn aggregate_classifies_invalid_values_like_other_terminals() {
    let db = Db::new(Snapshot {
        records: &[Record(1, 1, true, b"\xff")],
        opens: Arc::default(),
        reads: Arc::default(),
    });
    let result = db.dataset::<Ticket>().sum(|t| t.title.len());
    assert!(matches!(result, Err(StorageError::Value(_))), "{result:?}");
}
