# ADR 0051 - Composing questions before preparation

Accepted. Refines [ADR 0050](0050-terminal-demand.md).

## Context

Preparing a saved page in isolation could make a projected field look unique
or change the direction of an inherited tie-breaker. A refused prefix could
also lose its requested reduction. A summary could discard the checked output
that a count observed. A nested explicit predicate could reuse an expression
number from its caller.

## Decision

1. A saved page retains its input, cursor and limit. Each complete question
   prepares its order, tie-breaker, cursor comparison and lookahead together.
   Clones share the result. Prepending stages creates a distinct input.
2. Composition carries the terminal reduction even after a refused prefix.
   Only completed expressions cross into the destination arena.
3. The final projection supplies the checked expressions for every reduction.
   Consume them in output order on each selected row before stepping measures.
   The same expressions participate in column discovery and storage lowering.
   Storage derives the physical demand from the completed plan and row fetch mode.
4. Both closure frontends scope typed handles to the capture that built them.
   Resolve the owner, slot and scalar kind before consuming a handle. Dynamic
   predicate builders retain their scoped lifetimes.

## Consequences

Only a page retains an unprepared input alongside a cached result. A direct
field fold requires an empty list of output checks. A driver must preserve
checks across projection pruning and window placement. Tests compare composed
questions with inline forms and assert exact result rows, cursors and errors.
