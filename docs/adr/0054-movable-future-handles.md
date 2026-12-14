# ADR 0054 — Sources own pinning

Accepted. Refines [ADR 0045](0045-suspended-sqlite-readers.md).

## Context

Execution, observation, decoding and presentation all poll a child future.
Supporting arbitrary inline pinned children required each wrapper to maintain
the same address-stability invariant. Cursor opening already accepted a
movable handle.

## Decision

A source returns a `Future + Unpin` handle for fetch, count, aggregate, cursor
opening and each pull. Question execution preserves that contract. A source
can return a ready result or borrow a cursor directly. It can pin an
address-sensitive computation once and return the movable pointer.

Wrappers poll with `Pin::new`. They make no pinning promise for their bindings,
data or observers. Dispatch starts once on the first poll. The cursor owns
pending work, so dropping an individual wait preserves its result. For live
refreshes, `Changes` pins one composed stream per subscription. The stream
waits for the running refresh before consuming another signal.

Core, storage and adapters inherit the workspace's `forbid(unsafe_code)`
lint, including their test targets. Managed SQLite uses `deny` with one
item-level exception for [Session](../../adapters/linqr-sqlite/src/driver/session.rs).

## Consequences

An adapter with an inline `!Unpin` future needs a movable handle. Boxing it
may cost an allocation. Existing driver boxes suffice, and cursor waits can
borrow state without allocating. The stream composition behind `watch_on` is
opaque. Callers can consume it through `Changes` without naming its type.

SQLite's private session transfers suspended statements between exclusive
owners. `Unpin` says nothing about thread transfer. Keeping every statement
on a dedicated thread would require dispatch even for synchronous refills
and a way to return the connection for borrowed `with_connection` callbacks.
The adapter retains direct synchronous execution and a lazy async worker.
The safety argument depends on the concrete reader state and the
[SQLite threading contract](https://www.sqlite.org/threadsafe.html).
Recheck both when changing the suspended task or upgrading rusqlite.
