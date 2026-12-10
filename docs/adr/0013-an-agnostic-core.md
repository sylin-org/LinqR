# ADR 0013: An agnostic core, a storage tier, and adapters that own their engine

## Status

Accepted. Implemented. Extends [ADR 0009](0009-core-and-adapters.md) from two tiers to three.
The logical execution boundary also covers [joins](0015-deferred-inner-joins.md) and
[checked sums](0016-checked-sum-execution.md).

## Context

After the core and the adapters were separated, `linqr` still contained a storage layer. About
a third of its largest module existed only because a plan might be run by an engine:

- the physical template and the lowering that fuses stages into blocks and makes inherited sort
  orders explicit, because engines do not sort stably;
- the compile contract and the artifact cache;
- an error type that listed individual engines' limits (an embedded NUL, an unsigned value too
  large, a timestamp too fine);
- decoders that accepted whatever some adapter stored: a `bool` from an integer, a UUID from
  text or from bytes, a calendar day from a midnight timestamp.

Each was added for a good local reason, and each made the core a place where an engine's
concern could land. The driver contract was exported as "everything in that module", so an
adapter could reach anything.

## Decision

1. **The core speaks only LinqR.** `linqr` holds the entity description, both frontends, the
   plan as written, the value types, the reference evaluator that defines what a plan means,
   and execution over Rust collections. It holds no physical plan, no compile contract, no
   storage error and no stored form.

2. **One seam.** A source that runs a plan elsewhere implements `linqr::query::Executor`: it is
   handed the finished plan and returns rows, a count or an existence check, with an error type
   it chooses. The core builds awaiting into containers on that and asks nothing more. The seam
   stays in the core because Rust lets only the crate that defines `Query` make it awaitable.

3. **A storage tier, `storage/`.** `linqr-storage` holds lowering, the physical template, the
   compile contract, the artifact cache and the reference evaluator for templates. The
   conformance kit moves here, since what it certifies is adapters. `linqr-relational` is here
   too: what engines of one kind share. Nothing in this tier names an engine.

4. **Errors: one type, the tier defines kinds, the adapter supplies the reason.**
   `StorageError` has four variants: `Unsupported(Reason)`, `Value(Reason)`, `Eval(EvalError)`,
   `Engine(Reason)`. A `Reason` is any `std::error::Error`, boxed. Each adapter defines its own
   error type for its engine's limits and passes it as the reason, which becomes the error's
   `source()`. A new engine adds its limits to its own crate and touches nothing shared. The
   kit, and code written against several adapters, look only at the kind; code that knows its
   engine asks for `reason::<SqliteRefusal>()`.

   A type per adapter (`StorageError<SqliteRefusal>`) was tried first. It makes the compiler
   check that every reason is handled, but two adapters then have two error types, and a layer
   between an adapter and its caller cannot add context without changing the type.

5. **Errors of meaning stay in the core.** Integer overflow, division by zero and reading a
   non-finite float are `EvalError`: they happen over a `Vec` with no storage involved.

6. **Stored forms belong to the adapter.** `ColumnType::from_scalar` accepts exactly the scalar
   `to_scalar` produces. Each adapter turns what its engine returns back into that scalar,
   against the template's output types.

7. **The core's tests depend on nothing outside the core.** The sample entities are a core
   crate, `linqr-fixture`, which the kit re-exports.

## Consequences

- `cargo tree` shows the line: `linqr` depends on `linqr-macros`; `linqr-storage` on `linqr`;
  an adapter on `linqr-storage` and its engine.
- Every adapter returns one error type, so a function that uses two of them needs no error of
  its own. A reason is found by asking for its type, not by an exhaustive match.
- `linqr-relational`, or any layer above an adapter, can wrap a reason in its own error; the
  adapter's reason stays reachable.
- The kit can no longer require a specific reason. Where it used to accept only "embedded NUL"
  or "non-finite float" as an honest refusal, it accepts any refusal of the right kind. An
  adapter that refuses for the wrong reason passes; one that returns a wrong answer still fails.
- Typed decoding found nothing wrong, but it now fails loudly where the lenient decoders
  guessed: a stored value that does not fit its expected type is an `Engine` error.
- A stored value out of range for a narrow integer still panics in `from_scalar` (roadmap).
- Not addressed, and recorded in [ADR 0012](0012-storage-names-belong-to-adapters.md):
  `#[linqr(val)]`, the capture machinery on `Queryable`, and the "column" and "row" vocabulary.
  In-memory queries are still made awaitable inside the core; that is settled with the
  asynchronous seam on the roadmap.
