# ADR 0045 — SQLite readers yield between batches

Accepted

## Context

A consumer can pause indefinitely after the first row. A producer that waits
for space in a bounded queue while holding the connection blocks any nested
query. With a 32-row queue, a 33-row result was enough to trigger this failure.

## Decision

A managed connection owns a session of suspended SQLite statements. Each
reader receives its first row immediately, then requests up to 32 rows per refill. The caller steps a synchronous
request directly. An asynchronous request uses the connection's single lazy
worker. Both paths release the session between batches, and the same cursor
can alternate between them.

A private pinned Rust future owns a statement and its borrowing `Rows`. The
session polls this frame only when the reader needs a batch. No SQL is replayed
to resume a reader. A pending refill belongs to the cursor, so dropping the
future for a single pull cannot skip a batch. A weak ticket lets the session
discard a closed reader even if its owner drops it during another operation.

## Safety and consequences

The SQLite session has a manual `Send` implementation. Its local reference
counts, statement frames and batch cells stay inside the session, which moves
as one unit behind a mutex. No borrowed SQLite object can cross the boundary.
Adding a new type of suspended task requires revisiting this invariant.

Ordinary queries can interleave. An active SQLite call still holds exclusive
access while it executes, and a suspended statement can retain a database
read lock. The raw `with_connection` callback requires mutable access and
returns an error if a reader still holds a statement.

The [cursor tests](../../adapters/linqr-sqlite/tests/checked_stages.rs)
alternate delivery modes and interleave a second reader, a count and an
explanation. The [driver tests](../../adapters/linqr-sqlite/src/driver/mod.rs)
check worker creation, cancellation and batch size.
