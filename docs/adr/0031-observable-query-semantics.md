# 0031. Observable query semantics

**Status** Accepted

## Context

The independent consumer at `b3a7ed9` showed that five providers could agree and
still give a wrong answer. Importing a membership test after grouping replaced a
null member with a comparison that could never match. Capture reduced a checked
decision when both outcomes led to the same Boolean. A count discarded every
output expression. SQL optimizers could remove required evaluations even when
the logical plan contained them.

Existing PostgreSQL tables also exposed a mismatch between the types expected by
the adapter and the types used in a service schema.

## Decision

1. Preserve null membership on expression substitution with the existing null test.
   Keep the ordinary set representation when the target is a field.
2. A fallible comparison carries an evaluation obligation. Preserve the reachable
   decision order, including a checked condition with identical branches.
   Boolean simplification may remove unreachable operands.
3. Keep final projection checks in logical output order. Count consumes the full
   selected sequence, existence consumes at most one projected row, and bounded
   cardinality consumes its decisive prefix. Checked filters and checked ordering
   still apply to their own inputs. The guard authorizes each required reference.
4. Storage imports the same expression IDs into a value-free template. The
   relational and document compilers preserve checked work with ordered branches,
   full-frame windows where early termination would change semantics, and
   terminal expressions that the server consumes. Ordinary counts keep their
   direct implementation. The database returns a scalar decision or a count.
5. PostgreSQL binds and reads UUID, DATE and TIMESTAMPTZ natively. PostgreSQL wire
   epochs, representable ranges, arrays and infinity handling belong to the SQLx
   adapter. The application owns its transaction and appends a bound fragment
   through the existing structured SQL chunks.
6. Verify compositions against ordinary Rust as well as cross-provider agreement.
   A standalone consumer compares a changing rule with a separate SQL query and a
   Rust loop. This comparison belongs in the test harness.

## Consequences

Checked predicates can require a full scan even for an existence query. A final
checked projection can still stop at the first result. The compiler may have to
materialize a window or forgo an index optimization to preserve the answer.
The operator surface and the dependencies of the core remain unchanged.

PostgreSQL tables using BYTEA for UUIDs or integer epochs for dates and instants
need migration or a view exposing native types. The adapter does not rewrite
a caller's schema.
