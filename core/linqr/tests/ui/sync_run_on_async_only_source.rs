use linqr::ir::{EvalError, LogicalPlan};
use linqr::prelude::*;
use linqr::{question::{Measures, Question}, AsyncAdapter, AsyncExecutor, Cardinality, Fetch};
use std::future::{ready, Ready};

#[derive(Queryable)]
struct Ticket {
    id: u64,
    open: bool,
}

struct AsyncTickets;

impl LinqSource for AsyncTickets {
    type Entity = Ticket;
    type Family = AsyncAdapter;
}

impl AsyncExecutor for AsyncTickets {
    type Error = EvalError;
    type FetchFuture<Out: FromRow> = Ready<Result<Vec<Out>, EvalError>>;
    type CountFuture = Ready<Result<usize, EvalError>>;
    type BoolFuture = Ready<Result<bool, EvalError>>;
    type AggregateFuture<Out: FromRow> = Ready<Result<Out, EvalError>>;

    fn fetch_async<Out: FromRow>(
        self,
        _plan: LogicalPlan<Ticket>,
        _fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        ready(Ok(Vec::new()))
    }

    fn count_async(self, _plan: LogicalPlan<Ticket>) -> Self::CountFuture {
        ready(Ok(0))
    }

    fn exists_async(self, _plan: LogicalPlan<Ticket>) -> Self::BoolFuture {
        ready(Ok(false))
    }

    fn cardinality_async(self, _plan: LogicalPlan<Ticket>, _q: Cardinality) -> Self::BoolFuture {
        ready(Ok(false))
    }

    fn aggregate_async<Out: FromRow>(
        self,
        _question: Question<Ticket, Measures<Out>>,
    ) -> Self::AggregateFuture<Out> {
        unreachable!()
    }
}

fn main() {
    // All async terminals are implemented, but this source cannot run synchronously.
    let _ = AsyncTickets.query(|t| t.open).all().run();
}
