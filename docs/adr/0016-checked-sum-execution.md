# ADR 0016: Preserve checked sums at the source

## Status

Accepted and implemented for collections and MongoDB.

## Context

A caller should be able to multiply two fields in an ordinary selector and ask the source
for the total. The explicit frontend could express that product, while the ordinary
proxy supported multiplication by an integer constant. MongoDB's native accumulator can
promote a signed overflow to a double. Checking only the final value also misses overflow
in a prefix such as `[i64::MAX, 1, -1]`.

## Decision

- Implement field-by-field `i64` multiplication on the symbolic proxy. Both capture frontends
  produce the same checked multiplication node. In a join, each operand retains its source
  occurrence through its field ID.
- Evaluate the selector and accumulate in encounter order. Check each product and addition.
  The sum of an empty input is zero.
- Execute a supported MongoDB sum on the server. For a direct signed measure, use decimal
  running totals and check the prefix range. A potentially fallible expression or a
  floating-point measure uses an ordered server-side fold over the referenced fields.
  Convert arithmetic failures into LinqR evaluation errors.

## Consequences

The same checked-sum translation serves a single collection and a joined pipeline.
The ordered fold buffers its input and is subject to MongoDB aggregation limits.
The joined path refuses explicit source sorts and fallible filters whose evaluation
contract it does not implement.

The Vec tests exercise equivalent plain and explicit multiplication, empty sums, product
overflow, and order-sensitive accumulation. Live tests compare the checked scalar results
and errors on MongoDB against Vec. [Vec tests](../../core/linqr/tests/vec_api.rs) · [MongoDB tests](../../adapters/linqr-mongodb/tests/live.rs)
