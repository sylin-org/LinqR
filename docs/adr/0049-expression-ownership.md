# ADR 0049 — Expression ownership across query stages and execution

Accepted. Refines [ADR 0046](0046-question-binding-run.md) and
[ADR 0048](0048-binding-demands-and-presentation.md).

## Context

A field number identifies a column of one row shape. An expression number
identifies a node in one arena. Both numbers can remain in bounds when the
meaning changes. A lookup after a projection could therefore read the wrong
key. After a group it could try to read a source field from a group row.

A similar mistake was possible when a source applied a scope and evaluated an
aggregate against the resulting plan with expression IDs from the original.
Separately, the field mask for a refused query depended on when composition
recorded the failure.

## Decision

1. Resolve predicates against the current output. Key lookup uses the same
   capture and projection mapping as caller predicates, then requests one row.
2. Give each logical stage one mapping of all its expression references.
   Composition also shifts group generations and imports the cursor keys and
   final projection. A refusal stops further capture. The field mask describes
   the completed work independently of the refusal.
3. Pass the existing `Question` through synchronous and asynchronous aggregate
   dispatch. Keep measures with the arena that built them until lowering or
   evaluation. A streaming selector can use a scoped plan while the fold owns
   or borrows the original question. Buffered filesystem queries delegate to
   the collection executor.
4. Let the incremental selector identify the first operation requiring
   buffering. A feed reports the unsupported operation. The filesystem can
   run the query over its inventory. Both use the same projection logic.
   A feed collects from its pull cursor so a failed decode cannot be delayed
   indefinitely by an open source.
5. Test the same intent expressed through different call paths. Use independent
   Rust results where multiple providers share the code under test. Include
   failures, empty inputs, interruptions and same-typed columns with different
   values. See [local checks](../VERIFICATION.md#local-checks-for-reusable-questions).

## Consequences

The executor, synchronous terminal and rolling reducer traits change for
adapter authors. Streaming constructors return a typed barrier on refusal.
Query syntax stays the same. Saved synchronous questions can still be borrowed.
An owned question can move into a future. Feed collection keeps decoded values
across polls. Sending that future between threads requires a `Send` output.

Branding every ID with a generative lifetime would also affect stored plans,
clones and futures. Keeping the question intact addresses the execution
boundary with the types already present. Low-level code that constructs or
lowers expressions still has to map IDs into the destination arena.
