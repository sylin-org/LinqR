# ADR 0015: Attach relationships to deferred inner-join inputs

## Status

Accepted for non-null equijoins, with Vec and MongoDB execution of joined sums.

## Context

An early spelling used separate key selectors. A relationship predicate keeps both bindings
visible in one expression and leaves room for composite keys and residual conditions.
Rust could not infer the left closure parameter in the first generic descriptor experiment.
An expected descriptor type carrying the right proxy and a concrete function-pointer
signature made the exact inline spelling compile. Offering the single and tuple forms
on the same receiver lost that inference in the tested design.

## Decision

- Use `.join(items.on(|o, i| o.id == i.order_id))`. The descriptor holds a deferred
  right-hand input and a captureless predicate. The consuming join supplies the expected
  signature. Ordinary chaining exposes up to four flat row bindings in introduction order.
- Give each occurrence its own range of field IDs, including two occurrences of the same
  type. The logical tree carries inputs and a captured predicate. The joined filter and
  sum use the same typed expression arena as single-source queries.
- Require equality of two non-null fields across the inputs. Emit every matching pair.
  A right-side filter or window runs before matching, and provider-bound mandatory filters
  apply before user stages on their own source.
- Treat encounter order as observable. Vec visits left rows in order and right matches in
  order. Hash buckets retain right-hand order. MongoDB applies native lookup and uses both
  document identities to order the checked fold. Compatibility and translation checks stay
  in the MongoDB adapter. Collections from one `MongoDatabase` binding share the provider
  identity used by the check.

## Consequences

The Vec executor reads original rows and streams matches into the fold. The MongoDB adapter
assembles one aggregate command, including the two sealed inputs and the sum. Tuple
descriptors, captured relationship predicates, multi-binding `q!`, and joined row
destinations remain roadmap items.

The paid-order fixture returns 35 and then 55 after duplicating an item. Tests exercise
both executors, tenant-local key collisions, windows and overflow that depends on encounter
order. The generated Vec property compares the hash join with a stable nested loop.
[Vec tests](../../core/linqr/tests/join_api.rs) · [MongoDB tests](../../adapters/linqr-mongodb/tests/live.rs) · [Algebra tests](../../integration/tests/algebra.rs)
