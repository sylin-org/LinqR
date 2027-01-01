# ADR 0061 — Reusing a bound selection across reads

Accepted. Refines [ADR 0048](0048-binding-demands-and-presentation.md) and
[ADR 0051](0051-composing-questions.md).

## Context

A search ranks eligible rows by a text calculation and then asks for the winning
rows. The first read needs only identity and text. The second must respect the
original window, current grants and any change to the text. A shared store may
also have columns for isolation or retention that have no place on the entity.

## Decision

1. Implement `Clone` for `Query<S, Out, Mode, I, D>` when the stored input `I`
   and delivery policy `D` implement `Clone`. Clone the handles and the plan.
   Do not resolve the input graph. The resolved source, entity, output and
   mode need no additional bounds. Each terminal starts a separate execution.
2. Capture a pure selection once with `T::plan().select(...)`. A detached
   question can run on a bound query and on `std::slice::from_ref(row)`.
   `T::value` types a closure. `needed_fields(false)` reports dependencies.
   Neither freezes the calculation by itself. Forwarded text can borrow through
   `FieldValue::read` when its local field and type are known. Preserve both
   closure frontends and the existing return-type bound on `IntoSelect`.
3. Keep row restrictions on sources. A checked question binds its permit to
   the source before executing the composed stages. Do not add pipeline
   `seal`, `under` or a source replacement hook. Winner keys are an ordinary
   filter after the caller's stages. Given ordered IDs 1 and 2, `take(1)`
   followed by a request for ID 2 yields no winner. A grant permitting only
   ID 2 before the same window yields ID 2.
4. Keep the domain schema intact. Providers can use `StorageRelation<M>`
   and the ordered metadata returned by lowering to constrain each input
   occurrence at execution. The provider owns physical names, typed bindings
   and enforcement. The host owns contributor selection, routing, authority,
   transaction continuity and writes. No host or storage vocabulary enters core.

## Consequences

Cloning provides neither a snapshot nor a fresh grant. Delivery rechecks
eligibility and score inputs. A changed or missing row can reduce the result.
A revoked grant or invalid execution context must stop delivery. A caller
requiring a single snapshot across reads must arrange one at the source.

Apply each physical restriction before matching, grouping, ranking or slicing.
Contributors intersect. Empty membership permits nothing. Missing required
bindings and unsupported enforcement refuse execution. A global input has
no additional restriction. Two permitted coordinates can share a local key,
so membership alone proves neither join correspondence nor key uniqueness.
Require suitable keys or refuse operations that depend on that proof.

Keep physical values and binding names out of cached templates and artifacts.
An opaque metadata binding requires a trusted provider that handles every
input and terminal it accepts. It cannot establish a general driver guarantee.
Never pass its raw input to local completion. The reference evaluator over
`&[T]` can only evaluate an already constrained input in this design.

We decline a second value handle, a generic key projection API and changes
to public template, request and driver shapes. A shared constraint contract
would require explicit native enforcement, parameter rebinding, independent
reference inputs, conformance mutants and a compatibility review. Adding
fields to public structs breaks consumers that construct them directly.
