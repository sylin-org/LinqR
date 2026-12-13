# ADR 0042 — Preserve ownership and required work across composition

Accepted

## Context

A proxy field number is meaningful inside one capture. A source can run a
checked predicate while yielding its rows. A grouped measure can fail even when
a later projection discards its result. A watcher can lend a result many times
but can transfer ownership only once.

Local shortcuts lost those distinctions. Two fields numbered zero could alias
across captures. Pruning a trailing sort could discard required input reads.
The guard could miss a grouped computation. Installing a collector could replace
a consuming callback.

## Decision

* **Capture.** Ordinary proxy handles carry a thread-local capture identity,
  including the destination of native field lookup. A nested capture owns a
  distinct identity. Unwinding restores the parent. A foreign handle produces
  `CaptureError::ForeignCapture` before the engine indexes an arena. Relationship
  queries bring both inputs into one capture through `on`.
* **Sources.** A memory source validates upstream capture before a run can
  decide that it needs zero rows. A sort can omit ordering work when order is
  unobserved. Omitting consumption also requires evidence that the source is
  already materialized and the preceding selection cannot fail.
* **Columns.** `ColumnType::VALIDATES` records whether encoding can reject a
  value. Custom encoders default to validation. The field contributes this
  effect to the same typed nodes used for sorting and projection demand.
* **Groups.** `GroupSpec::aggregates` supplies the operations to the fold and
  the guard. Each measure input requires project access even if only the group
  key survives. Scope the source before attaching the guard. Core describes the
  operations and the guard owns access decisions and audit hooks.
* **Delivery.** `on_each` changes the observation's type. Only an observation
  with no consumer can install a collector or another consuming callback.
  `on_tap` borrows the result, including on a consuming observation. Both
  collection modes install their consumer through the same function.

## Consequences

Arbitrary correlated closures are unsupported. Explicit relationships keep
both inputs in the same binding. A caller collecting results uses `on_tap`.
An opaque source can require full input consumption at a sort barrier. The
[verification suite](../VERIFICATION.md#test-coverage) exercises these cases
and runs deterministic compositions alongside generated queries.
