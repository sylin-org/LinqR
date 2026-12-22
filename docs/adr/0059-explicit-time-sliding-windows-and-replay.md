# ADR 0059: Explicit-time sliding windows and replay equivalence (M5)

## Context

Wall-clock time inside a query engine breaks determinism between live runs and replays, couples
query semantics to runtime timers, and leaves late arrivals and unclosed streams ambiguous.
[ROADMAP.md](../ROADMAP.md#m5-give-time-an-explicit-meaning) specifies starting with one focused
experiment in `linqr-stream`: counting qualifying arrivals in a sliding explicit-time window
`(t - window, t]` using caller-supplied UTC timestamps and monotonic evaluation ticks, verified
against both `Feed::replay` and fresh bounded collection queries.

## Decisions

### 1. Zero clocks in `core/linqr` and `linqr-stream`

- `core/linqr` adds no clock, timer, or temporal stage.
- `linqr-stream` accepts explicit UTC instants as LinqR's existing [`Timestamp`] (microseconds
  since `1970-01-01T00:00:00Z`) via `TimedInput<T>`:
  - `TimedInput::Arrival { at, row }`
  - `TimedInput::Tick(at)`
- Wall-clock scheduling and historical event retention remain the application's responsibility.

### 2. Half-open window `(t - window, t]` on `Feed::sliding_window_count`

- `Feed<S>::sliding_window_count(&filter, window, max_rows)` returns a pull-based
  `SlidingWindowCount<S, T>` (`Stream<Item = Result<WindowCount, TimeWindowError>>`, `IntoFuture`,
  `.take(n)`) sharing `Feed`'s `RowStream::poll_open` lifecycle and `PollBudgetGuard` fairness.
- Both live streams (`Feed::new`) and deterministic replays (`Feed::replay`) execute through the
  exact same state machine.
- Window durations must be positive whole microseconds within `i64::MAX`; invalid durations and
  invalid filter captures fail on first poll with zero upstream polls (`take(0)` completes
  immediately with zero upstream polls).
- Cutoff arithmetic uses `i128` (`at_us > tick_us - window_us && at_us <= tick_us`), preventing
  boundary overflow near `i64::MIN`.
- Equal timestamps are evaluated in input order. Ticks may expire active rows without any arrival.

### 3. Strict temporal and resource refusals

- **Late arrivals (`TimeWindowError::LateArrival`):** any arrival with `at <= completed_tick` is
  refused because the right-closed window `(t - window, t]` at `completed_tick` has already
  emitted; accepting it later would disagree with a fresh bounded collection query at that tick.
- **Clock regression (`TimeWindowError::ClockRegression`):** any arrival behind a previous arrival
  or any tick behind the previous tick or arrival is refused.
- **Bounded state (`TimeWindowError::CapacityExceeded`):** only qualifying timestamps (`VecDeque<Timestamp>`,
  8 bytes per qualifying arrival) are retained. Entries provably unreachable by any future
  monotonic tick (`entry_at <= arrival_at - window`) are evicted before checking `max_rows`;
  exceeding `max_rows` terminates cleanly with `CapacityExceeded`.
- **Explicit final tick (`TimeWindowError::MissingFinalTick`):** reaching EOF with zero emitted
  ticks or with arrivals after the last tick fails explicitly instead of synthesizing a final tick
  or silently dropping unclosed arrivals.

### 4. Scope boundary

- Out-of-order watermarking, sustained-duration conditions, and database provider translation remain
  deferred until explicit-time workloads require them.

## Verification

- `adapters/linqr-stream/tests/window.rs`: exact microsecond boundary tests (`t - 60s`,
  `t - 60s + 1µs`, `t`), equal-timestamp input-order error precedence, tick-only expiry, live
  channel vs `Feed::replay` identity, every `TimeWindowError` variant, zero-poll startup refusals,
  `take(0)`, poll-budget fairness, and drop cancellation.
- `integration/tests/time_window.rs`: 128-case `proptest` verifying that live async `Feed::new`,
  `Feed::replay`, and fresh bounded `Vec<TimedTicket>` collection queries agree on every tick count
  and checked evaluation error.
