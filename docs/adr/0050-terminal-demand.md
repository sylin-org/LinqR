# ADR 0050 — Terminal demand and expression ownership

> [Current API](../QUICKSHEET.md) · Use `Rule::try_build` for dynamic expressions and `T::try_rule` for a checked closure.
>
> The decision below retains its original terminology.

Accepted. Refines [ADR 0046](0046-question-binding-run.md) and
[ADR 0049](0049-expression-ownership.md).

## Context

A cursor used the predicted output size to skip checked work. Five paths
interpreted a zero count bound independently. A projected query could materialize
its entire input before a saved question requested the first row. Inspection
could miss measure operands, and adapters could exchange raw arena indices.

## Decision

1. **Construction.** Each dynamic predicate gets a fresh Rust lifetime.
   Expression and parameter handles are invariant in that lifetime. The
   builder validates indices before type inference. Stored plans retain
   compact indices and share operand mapping with composition.
2. **Intent.** The logical plan owns the row sequence and its final reduction.
   A count carries an optional upper bound. A global fold owns its operands.
   The question supplies the Rust decoder. Attaching a saved question to a
   projection imports the suffix through the same substitution as `then`.
   Column uses come from the finished plan, including group operands and
   cursor keys. This removes manual field-mask refreshes on every edit.
3. **Binding.** A binding checks the plan and its source capabilities.
   A backend may implement a bound with a native probe or final window.
   It must preserve the selected prefix, ordered errors and earlier
   materialization boundaries. Storage applies the bound before stage fusion.
4. **Execution.** A run owns facts, observations and progress. An exact zero
   output can still require input. A final fold observes its result once.
   A rolling fold observes each emitted prefix. Policy selection uses the
   same required predicate in a slice and on a source. A failed evaluation
   stops selection. Explanations describe rows after the decision.

## Consequences

The count executor replaces separate existence and cardinality hooks. Typed
aggregate dispatch stays separate so a driver can decode one scalar row and
a feed can fold without materializing rows. Native first-match scans remain
available. Policy validation returns the input with either violations or an
evaluation error. Dynamic adapter code uses `Filter::try_build`.

The [local terminal matrix](../VERIFICATION.md#local-checks-for-reusable-questions)
compares each observation with its own demanded prefix and first error.
