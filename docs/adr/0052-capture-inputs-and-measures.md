# ADR 0052 - Capture inputs and aggregate slots

Accepted. Refines [ADR 0051](0051-composing-questions.md).

## Context

Flat scalar and tuple inputs could lose their column offsets or the shared
arena when a join built separate proxies for `q!`. Optional presence checks
could also read a column from another capture. An aggregate slot from another
builder could name a valid local expression with a different meaning. Checking
the scalar type or the number of columns cannot detect that collision.

## Decision

1. Construct proxies from one flattened layout in both frontends. Only plain
   closures supply probe decisions. The explicit capture owns the arena.
   Each input supplies a checked column base, including secondary join inputs
   and optional rows.
2. Give each summary or group builder an identity from the capture sequence
   and the originating thread. A slot belongs to the builder that issued it,
   even during a nested invocation. Check the returned shape before reading
   any slot. Refuse a mismatch as `CaptureError::ForeignCapture`.
3. Use the same measure lowering for summaries and portable group projections.
   Member-retaining groups check the same ownership rule before folding rows.
4. Prepare the page order and its column requirements before validating the
   limit or binding a cursor. A prepared order requires the same key checks
   for valid and invalid requests.

## Consequences

The generic closure result stays independent of the borrow of the builder.
A runtime identity check allows callers to return ordinary typed tuples and
derived projections. Slots remain transferable across threads. No ownership
check runs per input row. Custom fields implement one proxy constructor for
each supported nullability. Adapters consume the completed logical plan.
