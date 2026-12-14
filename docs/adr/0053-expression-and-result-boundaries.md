# ADR 0053 - Expression types, cursor keys and provider capabilities

Accepted. Refines [ADR 0048](0048-binding-demands-and-presentation.md)
and [ADR 0050](0050-terminal-demand.md).

## Context

A valid expression handle identifies a node in the right arena. Its value may
still have the wrong type for its parent. A valid result row can also contain
a key that the caller may display only in masked form. Returning that key in a
cursor exposes its original value. At the storage boundary, two connections to
the same engine can support different operations.

## Decision

1. The expression arena checks references and operand types as each node is
   added. The same comparison and text builders normalize typed and dynamic
   predicates. A frontend translates its input and reports the first refusal.
2. A guard requires an explicit grant for each use by default. An application
   can opt into public unclassified columns. A cursor is an output containing
   reversible keys. Check each explicit and implicit key for projection and
   cursor use. A masked field cannot serve as a cursor key.
3. Translate only operations whose results and errors the target preserves.
   For example, the Cedar bridge accepts a presence path rooted at the resource.
   Looking up a potentially absent parent first can change the outcome under
   negation. The bridge refuses that form.
4. The relational compiler quotes identifiers and validates any supplied table
   mapping before emitting SQL. In PostgreSQL a scalar subquery binds a checked
   arithmetic result inside its branch. Referencing this result multiple times
   keeps SQL size proportional to expression size.
5. Certify each connection mode separately. Pagination and checked projection
   have independent tests. A plain SQLite connection can implement windows
   correctly while refusing arithmetic that needs registered functions.

## Consequences

A query that depends on an unavailable operation fails explicitly. A successful
certification lists the capabilities verified for that execution mode. The
[provider matrix](../PROVIDERS.md#conformance-matrix) distinguishes the two SQLite
modes and the in-process and live document engines.
