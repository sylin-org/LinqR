# Spike: explicit `q!` capture vs concolic capture, on one plan type

Status: research spike, 2026-12-09. Not a public API, crate layout or release candidate.

## Question

Can an explicit proc-macro frontend (`q!(|p| ...)`) feed the same plan, evaluator, SQLite lowering
and conformance kit as the concolic `.query(|p| ...)` frontend, and how do the two compare on
correctness, coverage, diagnostics and cost? (Charter F02/F03; kit spikes E1/E2.)

## What is here

| Path | Content |
| --- | --- |
| `foundation/` | `linqr-executable-semantic-foundation.zip` (SHA-256 `f0dd6712…18958a`), made to build, plus the additions below |
| `foundation/src/explicit.rs` | Runtime support for `q!`: typed handles `Ex<T>`, captured values `Cap`, operator functions, `Predicate` |
| `q-macro/` | The `q!` proc macro (about 230 lines, `syn`/`quote`) |
| `foundation/tests/f5_explicit_frontend.rs` | Frontend comparison tests, including compile-fail cases in `tests/ui/` |
| `foundation/examples/bench_frontends.rs` | Timing comparison |

The archive had not been compiled before. Every change to it is marked `SPIKE PATCH n` or
`SPIKE ADDITION` in the source.

| Patch | File | Change | Kind |
| --- | --- | --- | --- |
| 1 | `capture.rs` | Define the missing `IntoScalar` trait | build fix |
| 2 | `sqlite.rs` | Inline a closure that held `&mut binds` across recursive calls | build fix |
| 3 | `tck.rs` | `RefCell` for outcomes shared by a closure and inline code | build fix |
| 4 | `query.rs` | Collect before reducing in `or_plan` (two `&mut` borrows) | build fix |
| 5 | `query.rs` | Drop by-value `LinqSource` impls for the DB handles, so `db.query(..)` borrows instead of consuming `db` | API fix; the tests assumed reuse |
| 6 | `tck.rs` | WindowedCount case uses `skip(3).take(2)`; `skip(1).take(2)` counted 2 with or without the offset, so the offset-ignoring mutant passed | test fix |
| 7 | `sqlite.rs`, `ir.rs` | SQL artifact cache keyed on the value-free template instead of the call site | correctness fix |
| 8 | `ir.rs` | `skip(0)` is the identity in the reference evaluator | semantics fix |
| 9 | `ir.rs` | Every windowed or final block carries its full effective ordering | correctness fix |

## Reproduce

```sh
cd spikes/frontend-comparison
cargo test                                             # 22 tests
PROPTEST_CASES=20000 cargo test --test f3_algebra proptest
cargo run --release --example bench_frontends
```

Environment: rustc 1.98.1 (48a229cea 2026-09-01), x86_64-pc-windows-msvc, Windows 11.
Dependencies resolve from crates.io with no lockfile pin beyond `Cargo.lock` in this folder
(rusqlite 0.32.1 bundled, proptest 1.12.0, tokio 1.54.1, syn 2, trybuild 1.0.127).

## How `q!` works

The macro reads the closure's tokens. Any sub-expression that does not mention the row parameter is
left as ordinary Rust and bound as a parameter; everything else is rewritten into builder calls:

```rust
q!(|p| purchasable(p) && p.price - p.discount.unwrap_or(0) >= min)
// expands (roughly) to a closure over the plan arena:
//   and( purchasable().build(arena),
//        ge( sub(fields.price(arena), fields.discount(arena).unwrap_or(arena, 0)), Cap(&min) ) )
```

It never runs the predicate and never sees resolved types. Field existence and operand types are
checked by rustc on the expanded code (`p.prise` is "no method named `prise`", with a suggestion).
Unsupported syntax is rejected by the macro at the offending token.

## Results

### Tests (22 pass)

| Suite | Tests | Covers |
| --- | --- | --- |
| F1 to F4 (from the archive, test code unchanged) | 15 | concolic capture, destination inference, stage algebra, SQLite, TCK |
| F5 (new) | 7 | the comparison below |

F5 checks, for 14 predicate bodies, that one body gives the same rows five ways: compiled as a plain
Rust closure over `&Product`, concolic to the reference evaluator, `q!` to the reference evaluator,
concolic to live SQLite, and `q!` to live SQLite. It also covers helper composition, repeated calls
at one call site with changing captures, and five compile-fail cases.

### Coverage differences observed

| Case | Concolic `.query` | `q!` |
| --- | --- | --- |
| `!p.adult_only` (a `#[linq(val)]` bool column) | does not compile; needs `.is_false()` | works as written |
| `p.available == p.featured` | not attempted | works |
| Helper predicate functions | the helper must take the proxy and is re-run per probe | `helper(p, args)` composes any `impl Predicate` |
| User code executed per capture | 15 to 96 closure runs in the benchmark predicates | each captured expression once |
| `if`/`match` in the predicate | supported (branches are probed) | rejected with a spanned error |
| Opaque function of a column, e.g. `discounted(p.price)` | type error from the proxy | rejected with a spanned error |
| String ordering (`p.name >= "M"`) | not offered | rejected: `String: OrdSem` not satisfied |

### Timing

Release build, same machine, two runs agreeing within a few percent.

Capture only (build a plan; `min` changes on every call; 100,000 iterations):

| Predicate | Closure runs per concolic capture | Concolic | `q!` | Ratio |
| --- | --- | --- | --- | --- |
| 1 comparison | 24 | 6.7 us | 0.21 us | 31x |
| 2 bools + 1 comparison | 15 | 7.0 us | 1.8 us | 3.9x |
| 2 bools + 3 comparisons | 21 | 15.6 us | 6.6 us | 2.4x |
| 2 bools + enum + 3 comparisons | 21 | 19.5 us | 12.5 us | 1.6x |
| or-heavy, 4 comparisons | 96 | 45.3 us | 8.0 us | 5.7x |

End to end (capture, lower, cached SQL, execute a count on in-memory SQLite with 200 rows; 20,000 iterations):

| Predicate | Concolic | `q!` | Ratio |
| --- | --- | --- | --- |
| 2 bools + 2 comparisons | 23.8 us | 16.2 us | 1.5x |

Reading: `q!` is always cheaper, but the gap narrows as predicates grow because both frontends pay
the same arena cost. `PlanArena::mk_and` sorts conjuncts by `canonical_sort_key`, which builds a
`String` per node; that dominates `q!` capture beyond a couple of terms. Neither frontend is
expensive next to a real database round trip. Performance is not the deciding factor.

## Findings

1. **An explicit frontend fits the existing plan with no change to the IR.** Only two entry points
   were added (`Plan::filter`, `LinqSource::filter`). This supports the "capture is replaceable"
   layering claim.
2. **The call-site SQL cache was unsound for both frontends** (patch 7). One call site can produce
   several plan shapes: equal captured values dedup into one parameter, a captured `bool` changes
   the tree, and two calls expanded from one macro invocation share a `Location`. Observed: wrong
   rows returned, and an index-out-of-bounds panic in parameter binding.
3. **The stage algebra had two real disagreements that only property testing found** (patches 8
   and 9). They surfaced on roughly one run in four at the default 256 cases. After the fixes,
   20,000 cases pass.
4. **`q!` gives better failure behaviour for what it does not support**: a compile error at the
   token, instead of a probe-budget panic or a silent re-run of side effects at run time.
5. **Concolic capture keeps one real advantage**: `if`/`match` and arbitrary pure control flow
   inside the predicate. `q!` would need explicit rules for each form.

## Limitations

- One hand-written entity (`Product`) with a hand-written `ProductFields`; no derive macro yet.
- `q!` covers predicates only: no `order_by`, `select` or aggregate capture.
- `q!` type errors on a captured value point at the whole macro call, not the operand.
- SQLite in memory is the only real provider. No document store, no second SQL engine.
- Timings are from one Windows machine, single-threaded, small data.
- Patch 8 picks one of two possible meanings for `order_by(a).skip(0).order_by(b)`. The underlying
  rule (a later `order_by` refines within a run but re-sorts after a window) differs from LINQ,
  where a second `OrderBy` always re-sorts and `ThenBy` refines. That is an open design decision.

## Next decision

Whether `q!` becomes the primary frontend with concolic capture as an optional layer. The evidence
here favours that on correctness and diagnostics, not on speed. Before deciding, the smallest useful
follow-ups are a `#[derive(Queryable)]` that emits both the proxy and the typed fields, `q!`-style
capture for `order_by`/`select`, and a second provider with different semantics (a document store).
