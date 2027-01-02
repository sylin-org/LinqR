# ADR 0063 — Key requests and ordered lookups

Accepted. Refines [ADR 0055](0055-prelude-consolidation-composite-keys-and-explicit-seams.md)
and [ADR 0061](0061-reusing-bound-selections.md).

## Context

A caller requests tickets 7, 2, 7 and 4. The source returns 4 and 7.
A membership filter alone cannot reconstruct either request order or gaps.
Some callers want just the visible tickets. Others need to query the missing
keys. A host also wants a single-key call to return a different type from a
batch call, even when the argument is a byte vector.

## Decision

`lookup::KeyRequest<K, C>` selects a caller-supplied result through
`dispatch(single, batch)`. The entity fixes `K` and the argument infers
`C`. Separate `One` and `Many` implementations avoid overlapping blanket
implementations for a column and an iterable. Both rely on the existing
`KeyArg<K>` conversion. A binary key can be borrowed as a byte slice.
Shared references to composite keys and batches of borrowed strings work
without generating a dispatch table on each model.

`Lookup::try_new(keys, rows)` reconciles already authorized rows with the
request. It compares validated scalar sequences in declared key order.
A missing or out-of-scope row yields the same absence. Reject null, invalid
and malformed identities, duplicate answers and unrequested answers.
Repeated requests share their first position. Input iteration order determines
the result, including when a set has unspecified iteration order.

The example yields three entries in order, with no value at 2.
`contains_key(2)` is true, `get(2)` is absent and `entry(2)` retains the gap.
`try_entry` distinguishes invalid arguments from unrequested keys.
`into_values()` yields 7 and 4. `into_entries()` preserves all three entries.
Neither requires a clone of the model.

## Consequences

A host owns scheduling, empty-request short circuiting, key selection,
permissions and the public result of each operation. An empty key batch
must never become an unrestricted read. Positional requests with repeated
answers need a separate record of positions. Directly awaiting a bound query
still means `all().await` as in [ADR 0062](0062-awaiting-and-refining-bound-queries.md).
Detached plans, rules and questions do not acquire execution behavior.

`lookup::Entry<K, T>` exposes the key and optional value to both frontends.
A value needs a non-null witness to distinguish a missing row. Scalar keys
have path `key` and tuple components have paths such as `key.item0`.
A sequence of standalone entries carries no uniqueness guarantee.
Borrowing a lookup lends entries. Consuming it as a source moves entries
and releases the index. The scalar index requires no Rust equality or
hashing implementations on keys. No adapter protocol changes.
