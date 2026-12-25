# 0036. Single-source query semantics

> [Current API](../QUICKSHEET.md) · Use `T::rule(|row| row.open)` or `T::rule(q!(|row| row.open))`. See [the two frontends](../QUERY.md#differences-between-the-frontends).
>
> The decision below retains its original terminology.

**Status** Accepted

## Context

Two equivalent enum comparisons gave different counts on every provider. A closure
received a native enum and followed its Rust discriminants. The macro used the
column's declaration ranks. More testing of provider agreement alone could never
catch that difference.

An unbounded SQLite fetch could skip a checked key after an indexed key. Merging
two checked sorts reversed which error was reported on every storage provider.
Vec could discard an infallible sort before a checked filter when counting. A mask
reader could use a placeholder after capture had already failed.

## Decision

Every semantic decision has one owner. Downstream components consume the decision
and choose how to implement it.

1. A unit enum is an ordinary symbolic column. Its declaration rank governs all
   query comparisons. The derive supplies variant metadata and scalar conversion.
   Native Boolean fields are the only static dimensions in closure capture.
2. `LogicalPlan::prepare` borrows a successfully captured snapshot. Recipe binding
   and storage demand mapping require that evidence. Raw plans remain inspectable
   for diagnostics, including capture failures.
3. `LogicalStage::ordered_prefix` determines which earlier sorts a window or
   fallible stage observes. A stable sort gives the newest key highest priority
   for ordering ties. Checked stages still run in written order. A terminal can
   ignore final ordering only after preserving the order observed inside the plan.
4. Storage separates checked stages where fusion would reorder work. Each block
   carries its own ordered `order_checks` alongside the effective ordering. A key
   inherited for tie breaking creates no new evaluation obligation. Projection
   checks keep their existing terminal-specific consumption rules.
5. The relational compiler makes the server consume required keys even if an
   index supplies the result order. The document compiler uses the block's
   effective order directly and protects it across a movable checked stage.
   The database owns the physical strategy. A provider unable to satisfy the
   contract must refuse the shape.
6. A consumer test exercises decimal bindings against a caller-owned SQLite
   table. CI checks workspace libraries on the Rust version declared in Cargo.

## Consequences

Enum-heavy entities no longer multiply closure probe states. Enum pattern matching uses `q!` or a supported `#[queries]` predicate. Plain equality, ordering, membership and field
selection need no additional enum traits or attributes.

A checked sequence can cost an extra sort or a full-frame window. Ordinary
infallible cardinality queries can still discard unobserved ordering. No extra
query language, execution graph, result cache or public execution step is required.

The independent Rust oracle varies the fault, stage order and terminal. A
conformance mutant drops checked sort work. These tests exercise equivalent
spellings and expected errors independently of provider agreement.

## Verification

The live property suite ran 20,000 cases for each of eight properties with
PostgreSQL and MongoDB required. The paired `open_tickets --plan-reuse`
benchmark alternated the executable from `ab08f58` and the implementation
of this decision. Each column reports the median of three release processes
on the same Windows host with 100,000 tickets. Each process checks its
result and takes the median of seven timed batches.

| Operation | `ab08f58` | Shared semantics |
| --- | ---: | ---: |
| First hit, fresh | 894.2 ns | 889.5 ns |
| First hit, saved | 33.4 ns | 38.4 ns |
| No match, fresh | 17.91 µs | 19.00 µs |
| No match, saved | 16.25 µs | 16.18 µs |
| Checked sum, fresh | 80.50 µs | 79.22 µs |
| Checked sum, saved | 82.13 µs | 80.33 µs |
| Native checked sum | 38.30 µs | 39.16 µs |

The saved first hit costs about five additional nanoseconds on this machine.
Full-scan differences are small relative to variation between processes.
The checked sum returns 412,899 in both builds.

A separate release run of `frontends` compared the archived revision and the
current implementation with no database tests running. On the fixture with
two native flags and a three-variant enum, capturing a single comparison
requires eight closure invocations instead of 24. It took 1.36 µs versus
3.05 µs. Capturing the enum, flag and ID sort took 1.36 µs versus 3.49 µs.
The compound filter with two explicit enum alternatives took 8.74 µs versus
7.52 µs for the original pattern. Each symbolic comparison can introduce
another dynamic branch. A separate run measured 5.79 µs for a single
membership test and 8.81 µs for the equivalent disjunction.

A count over 200 documents took 296 µs versus 313 µs on the same two
builds. These timings include provider execution. The capture benchmark
alone cannot predict that cost.
