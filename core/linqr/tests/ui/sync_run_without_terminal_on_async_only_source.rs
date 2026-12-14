use linqr::ir::{EvalError, LogicalPlan};
use linqr::prelude::*;
use linqr::{question::{Measures, Question}, AsyncAdapter, AsyncExecutor, Fetch};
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

    fn aggregate_async<Out: FromRow>(
        self,
        _question: Question<Ticket, Measures<Out>>,
    ) -> Self::AggregateFuture<Out> {
        unreachable!()
    }
}

fn main() {
    // A query with no terminal asks for all rows, which this source cannot fetch synchronously.
    let _ = AsyncTickets.query(|t| t.open).run();
}
