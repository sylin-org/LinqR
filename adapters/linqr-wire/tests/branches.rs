#![forbid(unsafe_code)]
use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, Permit, Veil};
use linqr::ir::ColumnDef;
use linqr::prelude::*;
use linqr_wire::{Questions, WireError, WireExecError, WireLimits, WireQuery, WireResponse};
#[derive(Queryable, Clone, Debug)]
struct Ticket {
    id: i64,
    tenant: i64,
    active: bool,
}

fn rows() -> Vec<Ticket> {
    vec![
        Ticket {
            id: 1,
            tenant: 1,
            active: true,
        },
        Ticket {
            id: 2,
            tenant: 2,
            active: true,
        },
        Ticket {
            id: 3,
            tenant: 1,
            active: false,
        },
    ]
}

#[test]
fn typed_semi_joins_apply_scope_predicate_and_limit() {
    let parents = rows();
    let permit = Permit::new(
        Ticket::rule(|t| t.tenant == 1),
        Guard::allow_unclassified(),
        (),
    );
    let filter = serde_json::from_value(
        serde_json::json!({"filter":{"field":"active","op":"eq","value":true}}),
    )
    .unwrap();
    let rule = permit.compile(&filter).unwrap();
    let children = rule.matching_rows(&parents, &["id"], 1).unwrap();
    let (p, c) = locally((&parents, &children), 8);
    assert_eq!(
        p.with(c.on(|p, c| p.id == c.id))
            .select(|p| p.id)
            .all()
            .unwrap(),
        vec![1]
    );
    let (p, c) = locally((&parents, &children), 8);
    assert_eq!(
        p.without(c.on(|p, c| p.id == c.id))
            .select(|p| p.id)
            .all()
            .unwrap(),
        vec![2, 3]
    );
    assert_eq!(
        rule.matching_rows(&parents, &["id"], 0)
            .unwrap_err()
            .kind_label(),
        "limit_exceeded"
    );
}

struct Mask(bool);
impl GuardContributor<()> for Mask {
    fn check_column(&self, c: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
        if self.0 && c.path == ["id"] {
            AccessDecision::Deny("private".into())
        } else {
            AccessDecision::Abstain
        }
    }
    fn veil(&self, c: &ColumnDef, _: &()) -> Option<Veil<()>> {
        if !self.0 && c.path == ["id"] {
            Some(|_, _| "*".into())
        } else {
            None
        }
    }
}
#[test]
fn typed_key_checked_before_read() {
    for deny in [false, true] {
        let permit = Permit::<Ticket>::from_guard(Guard::allow_unclassified().with(Mask(deny)), ());
        let rule = permit.compile(&WireQuery::default()).unwrap();
        assert!(matches!(
            rule.matching_rows(&[], &["id"], 0),
            Err(WireExecError::Wire(WireError::AccessDenied(_)))
        ));
    }
}

#[test]
fn matching_keys_checks_only_requested_columns_and_bounds_matches() {
    #[derive(Queryable)]
    struct Entry {
        id: i64,
        tenant: i64,
        active: bool,
        private_note: String,
    }

    struct Privacy(Option<ColumnUsage>);
    impl GuardContributor<()> for Privacy {
        fn check_column(&self, c: &ColumnDef, usage: ColumnUsage, _: &()) -> AccessDecision {
            if c.path == ["private_note"] && self.0 == Some(usage) {
                AccessDecision::Deny("private".into())
            } else {
                AccessDecision::Abstain
            }
        }

        fn veil(&self, c: &ColumnDef, _: &()) -> Option<Veil<()>> {
            if c.path == ["private_note"] && self.0.is_none() {
                Some(|_, _| "masked".into())
            } else {
                None
            }
        }
    }

    let data =
        [(7, 1, true), (2, 2, true), (3, 1, false), (4, 1, true)].map(|(id, tenant, active)| {
            Entry {
                id,
                tenant,
                active,
                private_note: "sensitive".into(),
            }
        });
    let filter = serde_json::from_value(
        serde_json::json!({"filter":{"field":"active","op":"eq","value":true}}),
    )
    .unwrap();
    for denied in [None, Some(ColumnUsage::Filter), Some(ColumnUsage::Project)] {
        let permit = Permit::new(
            Entry::rule(|e| e.tenant == 1),
            Guard::allow_unclassified().with(Privacy(denied)),
            (),
        );
        let rule = permit.compile(&filter).unwrap();
        assert_eq!(
            rule.matching_keys(&data, &["id"], 8).unwrap(),
            vec![vec![Scalar::I64(7)], vec![Scalar::I64(4)]]
        );
        assert_eq!(
            rule.matching_keys(&data, &["active", "id"], 2).unwrap(),
            vec![
                vec![Scalar::Bool(true), Scalar::I64(7)],
                vec![Scalar::Bool(true), Scalar::I64(4)],
            ]
        );
        assert!(matches!(
            rule.matching_keys(&data, &["id"], 1),
            Err(WireExecError::Wire(WireError::SnapshotCapacityExceeded {
                max_rows: 1
            }))
        ));
        assert!(matches!(
            rule.matching_keys(&[], &["private_note"], 8),
            Err(WireExecError::Wire(WireError::AccessDenied(_)))
        ));
        assert!(matches!(
            rule.matching_keys(&data, &["id", "private_note"], 8),
            Err(WireExecError::Wire(WireError::AccessDenied(_)))
        ));
    }
}

#[test]
fn matching_keys_rejects_invalid_projections_before_reading() {
    let rule = Permit::<Ticket>::unrestricted()
        .compile(&WireQuery::default())
        .unwrap();
    assert!(matches!(
        rule.matching_keys(&rows(), &[], 8),
        Err(WireExecError::Wire(WireError::EmptyProjection))
    ));
    assert!(matches!(
        rule.matching_keys(&[], &["id", "id"], 8),
        Err(WireExecError::Wire(WireError::DuplicateProjection(field))) if field == "id"
    ));
    assert!(matches!(
        rule.matching_keys(&[], &["missing"], 8),
        Err(WireExecError::Wire(WireError::UnknownField(field))) if field == "missing"
    ));
}

#[test]
fn measured_prefix_is_checked_before_execution() {
    let prepared = Permit::<Ticket>::unrestricted()
        .answers(WireLimits::default())
        .compile(&WireQuery::default())
        .unwrap();
    let data = rows();
    let (r, report) = data
        .as_slice()
        .query(|t| t.id == 1)
        .measure()
        .ask(&prepared)
        .unwrap();
    assert!(matches!(r, WireResponse::Rows(r) if r.len()==1));
    assert_eq!(report.progress.yielded, 1);
    assert_eq!(
        data.take(1)
            .measure()
            .ask(&prepared)
            .unwrap_err()
            .kind_label(),
        "unsupported"
    );
    let permit = Permit::from_guard(Guard::allow_unclassified().with(Mask(false)), ());
    assert_eq!(
        data.under(&permit)
            .query(|t| t.id == 1)
            .measure()
            .ask(&prepared)
            .unwrap_err()
            .kind_label(),
        "access_denied"
    );
}

mod asynchronous {
    use super::*;
    use linqr::{
        AsyncAdapter, AsyncExecutor, Executor, Fetch, Rule,
        ir::{EvalError, LogicalPlan},
        question::{Measures, Question},
        scoped::NarrowScope,
    };
    use std::{
        future::{Future, Ready, ready},
        task::{Context, Poll, Waker},
    };
    struct Source(Rule<Ticket>);
    impl LinqSource for Source {
        type Entity = Ticket;
        type Family = AsyncAdapter;
    }
    impl linqr::ScopeExt for Source {
        type Scoped = Self;
        fn seal(self, filter: &Rule<Ticket>) -> Self {
            self.narrow(filter)
        }
    }
    impl NarrowScope for Source {
        type Entity = Ticket;
        type OwnedSource = Self;
        fn narrow(self, filter: &Rule<Ticket>) -> Self {
            Self(self.0.then(filter))
        }
        fn into_owned_source(self) -> Self {
            self
        }
    }
    impl AsyncExecutor for Source {
        type Error = EvalError;
        type FetchFuture<O: FromRow> = Ready<Result<Vec<O>, EvalError>>;
        type CountFuture = Ready<Result<usize, EvalError>>;
        type AggregateFuture<O: FromRow> = Ready<Result<O, EvalError>>;
        fn fetch_async<O: FromRow>(self, p: LogicalPlan<Ticket>, f: Fetch) -> Self::FetchFuture<O> {
            ready((&rows().under(&self.0)).exec_fetch(&p, f))
        }
        fn count_async(self, p: LogicalPlan<Ticket>) -> Self::CountFuture {
            ready((&rows().under(&self.0)).exec_count(&p))
        }
        fn aggregate_async<O: FromRow>(
            self,
            q: Question<Ticket, Measures<O>>,
        ) -> Self::AggregateFuture<O> {
            ready((&rows().under(&self.0)).exec_aggregate(&q))
        }
    }
    fn run<F: Future>(future: F) -> F::Output {
        let Poll::Ready(out) = std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!()
        };
        out
    }
    #[test]
    fn observe_and_measure() {
        let q = Permit::<Ticket>::unrestricted()
            .answers(WireLimits::default())
            .compile(&WireQuery::default())
            .unwrap();
        let source = || Source(Ticket::rule(|t| t.id == 1));
        let mut finished = false;
        let monitor = Monitor::new().on_finish(|_| finished = true);
        let (r, report) = run(source().observe(monitor).ask(&q)).unwrap();
        assert!(finished);
        assert!(matches!(r,WireResponse::Rows(r) if r.len()==1));
        assert_eq!(report.progress.yielded, 1);
        assert_eq!(
            run(source().measure().ask(&q)).unwrap().1.progress.yielded,
            1
        );
    }
}
