# Spike: explicit `q!` capture vs concolic capture, on one plan type

Status: research spike, third iteration, 2026-12-09. Not a public API, crate layout or release
candidate. The first iteration is commit `ba2fa76`; everything described under "Iteration 2" and
"Iteration 3" is uncommitted in this folder.

## Question

Can an explicit proc-macro frontend (`q!(|p| ...)`) feed the same plan, evaluator, SQLite lowering
and conformance kit as the concolic `.query(|p| ...)` frontend, and how do the two compare on
correctness, coverage, diagnostics and cost? (Charter F02/F03; kit spikes E1/E2.)

Iteration 2 adds: can both frontends sit behind **one** `.query` / `.order_by` / `.select` without
costing the unadorned closure its type inference, and can one single-entity vertical slice (derive,
capture, plan, evaluator, SQLite) run for an entity nobody wrote boilerplate for?

Iteration 3 adds: does the value-free `PhysicalTemplate` carry any SQL or flat-table assumption?
Tested by a nested `1:1` value struct and a second provider family (an in-process document-tree
engine over `serde_json::Value`), plus four parity gaps left by iteration 2.

## What is here

| Path | Content |
| --- | --- |
| `foundation/` | `linqr-executable-semantic-foundation.zip` (SHA-256 `f0dd6712…18958a`), made to build, then generalized |
| `foundation/src/entity.rs` | The `Queryable` contract the engine is generic over (schema, proxy, row <-> scalar) |
| `foundation/src/fixture.rs` | `Product`/`Tier`, and the nested `WorkItem { meta: WorkMeta }` with a non-alphabetical `Priority`; derive declarations only |
| `foundation/src/jsondoc.rs` | The document-tree provider: template -> Mongo-style pipeline artifact, interpreter, store, conformance target |
| `foundation/src/explicit.rs` | Runtime for `q!`: typed handles `Ex<T>`, captured values `Cap`, operator functions, `Q<..>` |
| `foundation/src/query.rs` | The unified API and the three frontend traits |
| `q-macro/` | `q!`, `#[derive(Queryable)]`, `#[derive(QueryableEnum)]`, `#[derive(Projection)]` |
| `foundation/tests/f5_explicit_frontend.rs`, `f6_unified_frontend.rs` | Frontend comparison, order law, second entity |
| `foundation/tests/f7_portability.rs` | Iteration 3: enum order, closure parity, projections, nested struct, document provider |
| `foundation/tests/ui/` | 12 compile-fail cases with recorded compiler output |
| `foundation/examples/bench_frontends.rs` | Timing comparison |

Nothing in the kit had been compiled before this spike. Every change to the archive is marked
`SPIKE PATCH n`, `SPIKE ADDITION` or `SPIKE CHANGE` in the source.

| Patch | File | Change | Kind |
| --- | --- | --- | --- |
| 1 | `capture.rs` | Define the missing `IntoScalar` trait | build fix |
| 2 | `sqlite.rs` | Inline a closure that held `&mut binds` across recursive calls | build fix |
| 3 | `tck.rs` | `RefCell` for outcomes shared by a closure and inline code | build fix |
| 4 | `query.rs` | Collect before reducing in `or_plan` (two `&mut` borrows) | build fix |
| 5 | `query.rs` | Drop by-value `LinqSource` impls for the DB handles, so `db.query(..)` borrows instead of consuming `db` | API fix; the tests assumed reuse |
| 6 | `tck.rs` | WindowedCount case uses `skip(3).take(2)`; `skip(1).take(2)` counted 2 with or without the offset, so the offset-ignoring mutant passed | test fix |
| 7 | `sqlite.rs`, `ir.rs` | SQL artifact cache keyed on the value-free template instead of the call site | correctness fix |
| 8 | `ir.rs` | `skip(0)` is the identity in the reference evaluator (now true by construction, see the order law) | semantics fix |
| 9 | `ir.rs` | Every windowed or final block carries its full effective ordering | correctness fix |

## Reproduce

```sh
cd spikes/frontend-comparison
cargo test                                             # 38 tests
PROPTEST_CASES=20000 cargo test --test f3_algebra proptest   # both property tests, 20,000 cases each
cargo run --release --example bench_frontends
```

Environment: rustc 1.98.1 (48a229cea 2026-09-01), x86_64-pc-windows-msvc, Windows 11.
Dependencies resolve from crates.io, pinned by `Cargo.lock` in this folder (rusqlite 0.32.1 bundled,
proptest 1.12.0, tokio 1.54.1, syn 2, trybuild 1.0.127, serde / serde_json 1).
`foundation/cargo-test-output.txt` is the last full run.

## Iteration 2: the three locked decisions

### 1. One entry point for both frontends, and what keeps `|p|` annotation-free

```rust
db.query(|p| p.available && p.price >= min)            // unadorned closure, concolic capture
db.query(q!(|p| !p.adult_only && p.price >= min))      // explicit capture, runs once
```

Both go through the same method. There is no `.filter(..)` any more.

**The pattern that works** (`foundation/src/query.rs`):

```rust
pub trait IntoFilter<T: Queryable>: Sized {
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> ExprId;
}
impl<T: Queryable> IntoFilter<T> for bool        { /* concolic probing of f */ }
impl<T: Queryable> IntoFilter<T> for Q<Ex<bool>> { /* call f once          */ }

fn query<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(self, f: F) -> Self
```

The argument is bounded by `Fn(&T::Proxy) -> R` directly, and the frontend trait is implemented by
the closure's **return type**. `q!(|p| ..)` expands to a real closure `|p: &T::Proxy| -> Q<..>`, so
it satisfies the same bound. `IntoOrder<T>` and `IntoSelect<T>` follow the same shape (proxy-field
keys or `Q<keys>`; a projection shape or `Q<shape>`; see iteration 3 for what a shape is).

**The pattern that does not work**, and why. The obvious design makes the *argument* implement the
trait: one impl for `F: Fn(&T::Proxy) -> bool`, one for the `q!` value. Both impls are accepted, and
then every untyped closure breaks. rustc gives `|p|` its parameter type by reading an `Fn*` bound
off the expected type; with only `A: IntoFilter<M>` to look at, it has none. Reduced to plain Rust
with no LinqR types in `tests/ui/naive_arg_trait_loses_closure_inference.rs`:

```text
error[E0282]: type annotations needed
23 |     query(|p| p.available && p.price >= 10);
   |            ^  - type must be known at this point
```

**Observed with the working pattern** (all in the test suite, no annotation on any `|p|`):

- Unadorned closures and `q!` in `.query`, `.and`, `.or`, `.unless`, `.when`, `.order_by`,
  `.select`, `db.scoped(..)`, on `Plan`, on slices and on the SQLite handles, freely mixed in one
  chain. The archive's F1 to F4 closures compile unchanged.
- The return type is inferred from the closure body, then picks the impl. A wrong body is a trait
  error with a written message: `.query(|p| p.price)` reports "a filter closure must return `bool`,
  or be written with `q!(|p| ..)`; this one returns `Val<i64>`".
- One place needs a type: a `q!` value with no call around it to supply the signature.
  `let cheap = q!(|p| ..);` is E0282 (`tests/ui/q_bound_to_let_needs_type.rs`);
  `let cheap = q!(|p: &ProductProxy| ..);` works and `db.query(&cheap)` reuses it. Helper
  predicates are the same case: `fn purchasable(p: &ProductProxy) -> Pred { q!(|p: &ProductProxy| ..)(p) }`,
  then `q!(|p| purchasable(p) && ..)`.
- Unchanged from the archive: a source-level query that never reaches a destination or terminal
  (for example `rows.order_by(..).plan()`) leaves `Dest` open and needs a turbofish. Normal use
  always ends in one.

How the single call works without a thread-local: the generated proxy carries a hidden context
cell. For an unadorned closure it is empty. For `q!`, `.query` moves the plan's arena into an inert
proxy, calls the closure once, and takes the arena back. The closure reads typed column accessors
from the proxy's *type* and builds into the lent arena.

### 2. `order_by` law: stable stream precedence

`.order_by(A).order_by(B)` is a stable sort by `B` of a sequence already ordered by `A`: `B` is
primary, `A` breaks its ties. There is no `.then_by()`. Inside one tuple, keys read left to right,
primary to secondary.

- **Reference evaluator** (`eval_unfused_rows`): `Sort(keys)` is one stable `sort_by`. The
  accumulated sort chain and the `Skip(0)` special case are gone; `skip(0)` is an identity because
  no stage keeps state.
- **Stage fuser**: within a block the new keys are **prepended** (`ORDER BY B, A`). Repeated keys
  are dropped, and so is everything after the entity's unique key. Fallible keys are never dropped.
- **Across a window**: `Sort(A) -> Take(k) -> Sort(B)` lowers to an inner block `ORDER BY A LIMIT k`
  and an outer block `ORDER BY B, A`. Every windowed or final block carries its full effective
  ordering, since SQL promises neither a stable sort nor the row order of a derived table.

Regression tests (`f6_*`, each asserted on all three oracles as exact sequences, plus the block
shapes): `order_by(id).order_by(category)` gives categories with ids ascending inside;
`order_by(A).order_by(B)` equals `order_by(A).skip(0).order_by(B)`;
`order_by(price desc).take(4).order_by(category)` gives `[8, 6, 7, 5]` with block orderings of 1 and
2 keys. No existing F1 to F4 expectation had to change for the new law.

### 3. Containers by destination, scalars by name

`IntoFuture` / `From` / `IntoIterator` remain for `Vec<Out>`, `Option<Out>`, `HashMap<K, V>` and
`for` loops. `let n: usize = q.await?` and `let b: bool = q.await?` are removed; awaiting into
`usize` now reports "a query cannot be awaited into `usize`" with a note naming `.count()` and
`.exists()` (`tests/ui/usize_destination_removed.rs`).

```rust
let n = db.query(|p| p.available).count().await?;          // no annotation
if db.query(q!(|p| p.price > 10_000)).exists().await? { .. }
let n = rows.query(|p| p.available).count();               // sync source: a plain usize
```

`count`/`exists` are defined where `Dest = ()`, so the call itself pins `Dest` and nothing is left
to infer. A source decides what they return through one trait (`Terminals`): `usize`/`bool` for
slices, a `Send` future for the SQLite handles.

## Iteration 2: implementation tasks

### `q!` beyond predicates

| Source | Lowering |
| --- | --- |
| `(a, b)` | projection pair |
| `p.id`, `(p.price, SortDir::Desc)`, tuples of up to three | sort keys |
| `if c { a } else if d { b } else { e }` | one `CaseWhen` (`CASE WHEN c THEN a WHEN d THEN b ELSE e END`) |
| `match x { A \| B => a, C if g => b, _ => c }` on a unit-enum or literal column | one `CaseWhen`, arms in source order |
| `{ let v = ..; .. }` | bindings usable in the rest of the block |

A `match` also emits a never-called real `match` over the column's Rust type, so a missing arm is
rustc's own E0004 at the user's `match` keyword (`tests/ui/match_not_exhaustive.rs`) and an unknown
variant is an ordinary path error. The archive's F2 `select` body (a `let`, a `match` with a guard
and `_`, arithmetic) is run token for token as an unadorned closure and inside `q!`; both match
plain Rust over `&Product`, in memory and on SQLite.

### Allocation-free canonical ordering and cache key

`canonical_repr` built a `String` per node on every comparison of `mk_and`'s sort. It is replaced by
`PlanArena::cmp_canonical`: the same (lowest field, operator rank, field mask) prefix, then a
lockstep structural walk of the two trees comparing variants, operators, field ids and parameter
values. It allocates nothing and still ignores `ExprId`/`ParamId` numbering (the F1 test that three
differently written closures produce identical SQL and binds still passes). The MDD variable order
uses the same comparison. The SQLite artifact cache is `HashMap<PhysicalTemplate, Arc<SqliteArtifact>>`:
the template (schema, nodes, parameter kinds, blocks, demand) is the whole key. The call-site
`Location`, the demand tag and every `#[track_caller]` are removed.

### `#[derive(Queryable)]` and `#[derive(QueryableEnum)]`

One declaration generates `<Name>Proxy` (for unadorned closures), `<Name>Fields` (typed accessors
for `q!`), field ids, the schema, proxy construction and row <-> scalar conversion. The engine was
hard-coded to `Product`/`Tier` in the arena, tracer, evaluator and SQLite provider; all four are
generic over `Queryable` now, including the MDD (an enum node has one branch per variant of
whichever enum it is). `Product` and `Tier` are themselves two derive declarations
(`foundation/src/fixture.rs`); no entity implements the traits by hand.

`bool` and enum fields are native values in the proxy and are enumerated by the tracer, so the
derive emits a compile-time assertion that their state product is at most 64
(`tests/ui/too_many_native_fields.rs`: seven bools fail with a message naming `#[linq(val)]`).

Second entity, declared in the test file only (`Ticket`: two enums, a bool, two `Option`s, a custom
table name and key): nine predicate bodies each checked five ways (plain Rust, each frontend in
memory, each frontend on SQLite) plus `.count()`/`.exists()` sync and async; ordering by plain
and enum columns; the order law across a window; projections with
`if`/`match`; a sealed scope.

## Iteration 3: parity gaps

### Enum order is the Rust declaration order

Iteration 2 stored and compared enums by variant name. `Tier { Clearance, Standard, Vip }` is
alphabetical, so nothing noticed. With `Priority { Low, Medium, High, Critical }` the name order is
Critical, High, Low, Medium.

- `Scalar::Sym` is now `SymVal { ord, variants }` and compares by `ord`; both reference evaluators
  follow the enum's derived `Ord` with no special case.
- Providers still store the variant **name**. Wherever order matters (sort keys, `<` `<=` `>` `>=`)
  the compiler asks the template for the expression's variant table (`PhysicalTemplate::sym_variants`)
  and ranks it: `CASE col WHEN 'Low' THEN 0 WHEN 'Medium' THEN 1 .. END` in SQLite, a `Rank` node
  (`$indexOfArray`) in the document pipeline. The table is type information; no value enters the artifact.
- `#[derive(QueryableEnum)]` now also gives `q!` ordered comparison (`p.priority >= Priority::High`).
  The unadorned closure always had it, because its proxy field is the enum itself.
- Conformance kit: `CapabilityTag::EnumDeclarationOrderSort` (two cases, exact sequences) and
  `EnumOrderedComparison`. `EnumLexicalSortDriver` is a mutant that hands the wrapped provider
  alphabetically sorted variant tables; wrapped around SQLite and around the document provider it
  fails exactly those two capabilities and nothing else.
- Check on the property test itself: with the SQLite rank disabled by hand, the nested-entity
  property test failed within its first 150 cases. The change was reverted.

Two iteration 2 expectations in `f6` changed as a result (both were asserting name order).

### Unadorned closures: `bool` and enum fields as sort keys and projection slots

`|p| p.tier`, `|p| (p.tier, SortDir::Desc)`, `|p| (p.id, p.available)` now work. A slot is any
`Leaf`: a `Val` expression, a native `bool`, or a native enum. Ordering and projection closures are
probed over every path like a predicate and each slot goes through the MDD value reducer, with two
reductions so the result is the plain column and not a CASE: a slot whose outcomes are all `bool`
is reduced as a predicate, and an enum node whose every branch yields its own variant collapses to
the column. Both frontends produce the same SQL text for `order_by((meta.severity, id))`.

Computed keys work in both frontends, with one difference that is Rust's, not LinqR's:

```rust
.order_by(q!(|p| if p.featured { 0 } else { p.price }))          // as written
.order_by(|p|    if p.featured { 0.into() } else { p.price })    // real Rust: both branches one type
```

Cost: an ordering closure used to run once; it now runs once per path (12 for `Product`).
See Timing.

### `.select(..)`: one value, tuples to six, named structs

```rust
let prices: Vec<i64>           = db.select(|p| p.price).await?;
let top:    Option<i64>        = db.order_by(..).select(q!(|p| p.price)).await?;
let rows:   Vec<(u64, String, bool, i64, i64, Severity)> = db.select(|i| (..six..)).await?;

#[derive(Projection)]
struct IncidentSummary { id: u64, severity: Severity, net_score: i64 }

let v: Vec<IncidentSummary> = db
    .select(|i| IncidentSummaryProj { id: i.id, severity: i.meta.severity, net_score: i.score - 10 })
    .await?;                                    // the same body works inside q!(..)
```

Every output type is a `FromRow` (entity, column value, tuple, projection struct), so one
materializer per source replaces the entity/pair special cases. `IncidentSummaryProj<..>` is generic
per field: proxy values in a closure, `Ex<T>` handles in `q!`. A field of the wrong type is a trait
error at the `select` call (`tests/ui/projection_wrong_shape.rs`).

### Detached specs without `..Proxy` names

```rust
let hot = q!(Incident => |i| i.open && i.score >= floor);     // reusable: db.query(&hot)
fn at_least(i: &ProxyOf<Incident>, min: Severity) -> Pred { q!(Incident => |i| i.meta.severity >= min)(i) }
```

`q!(Entity => |p| ..)` writes the parameter type as `&<Entity as Queryable>::Proxy`. A helper's own
signature still needs a type for its argument; `ProxyOf<Entity>` is an alias for it.

## Iteration 3: two provider families

### Nested `1:1` value struct

```rust
#[derive(Queryable, ..)] struct Audit { updated_at: i64, severity: Severity, owner: Option<String> }
#[derive(Queryable, ..)] struct Incident { id: u64, .., #[linq(nested)] meta: Audit }
```

A `FieldId` is a leaf index; the schema gives each leaf both a flattened name and a path.
`i.meta.severity` works in both frontends (a nested proxy in the closure, chained accessors in
`q!`). The nested struct's native fields count toward the 64-state cap of the root.

| | SQLite | Document provider |
| --- | --- | --- |
| Storage | column `meta_severity` | `{"id": 2, .., "meta": {"updated_at": 100, "severity": "Critical", "owner": null}}` |
| Reference | `_q0.meta_severity` | `"$meta.severity"` |
| Hydration | positional scalars -> `FromRow` | `serde::Deserialize` of the document |

### `JsonDocDriver`

`JsonDocCompiler::compile(&PhysicalTemplate)` produces a `JsonDocArtifact`: a list of `Match`,
`Sort`, `Skip`, `Limit`, `Project`, `Count`, `Exists` stages over a `DocExpr` tree (dotted paths,
parameter slots, two-valued comparison, null-safe equality, `$in`, `$switch`, rank). It is cached
by template in the same way as SQLite, and `to_json()` renders it Mongo-style:

```json
[ {"$match": {"$expr": {"$and": [ {"$gte": ["$score", {"$param": 0}]},
                                   {"$eq": ["$meta.severity", {"$param": 1}]} ]}}},
  {"$sort": [{"by": "$id", "dir": 1}]},
  {"$skip": 1} ]
```

A separate interpreter runs the pipeline over `Vec<serde_json::Value>`. It shares no code with the
reference evaluator or the SQLite path. The same builder API reaches it:
`docs.query(|i| ..).order_by(..).select(..).to_vec()?`, `.count()?`, `.exists()?`.

Size: 559 lines against a 250 to 350 target (compiler about 100, JSON rendering 75, interpreter
190, store / query source / conformance target 150).

Conformance: the kit is generic over the entity and over the driver a mutant wraps. The document
provider verifies all 13 capabilities; the filter-dropping, sort-reversing, offset-ignoring and
lexical-enum mutants wrapped around it all fail, on the expected capabilities.

### Friction found lowering one template to both families

1. **Expression nodes needed no change.** Every `ExprNode` has a direct document counterpart. The
   flat-table assumption was in `Schema` (a `const` array of column names): it became a runtime
   value with a path per leaf, because a nested struct's leaf count is not available to a `const`
   array expression in the derive.
2. **The template is untyped, and enum order exposed it.** Nothing in the node list says an
   expression is an enum. Both compilers have to re-derive that (`sym_variants`: field, parameter
   kind, `COALESCE`, `CASE`). It works for this operator set; a typed node list would remove the
   inference and is the main IR change this iteration argues for.
3. **Blocks are already a pipeline.** The document compiler appends stages in block order. SQL needs
   one derived table per block. The "full effective ordering on every windowed block" rule (patch 9)
   exists for SQL; for a stable-sort engine it is redundant but harmless.
4. **Sorting by an expression.** This engine sorts by any `DocExpr`. A real MongoDB `$sort` takes
   field paths only and would need a computed field first. The artifact is Mongo-style, not MongoDB;
   nothing here is evidence about a real document database.
5. **Nulls.** Two-valued comparison and null-safe equality are what the document engine does
   natively (a missing field reads as null); SQL needs `IS` / `IS NOT`. No disagreement observed.
6. **Value domains differ.** SQLite rejects `u64 > i64::MAX` and embedded NUL at the boundary; the
   document provider accepts both and returns the right answer (`EmbeddedNulDomainGuard` is verified
   by execution there, by rejection in SQLite). A projected `bool` is `0/1` from SQLite and
   `true/false` from JSON; decoding absorbs it.
7. **Per-provider parameter recipes stay per provider.** `IN` binds one JSON-array string for
   SQLite's `json_each`, a native array for documents; `starts_with` is an escaped `LIKE` or a
   native prefix test. The template only says "parameter n".
8. **Two hydration paths per provider.** "All entity columns" means a column list in SQL and the
   whole document here; projections are positional in both.

## How `q!` works

The macro reads the closure's tokens. Any sub-expression that does not mention the row parameter is
left as ordinary Rust and bound as a parameter; everything else is rewritten into builder calls:

```rust
q!(|p| purchasable(p) && p.price - p.discount.unwrap_or(0) >= min)
// expands (roughly) to
//   |px| { let h0 = purchasable(px);                      // helper: its own q! closure, run first
//          let a  = &mut *arena_of(px);
//          Q(and(a, h0.0, ge(a, sub(a, fields.price(a), fields.discount(a).unwrap_or(a, 0)), Cap(&min)))) }
```

It never sees resolved types. Field existence and operand types are checked by rustc on the
expanded code (`p.prise` is "no method named `prise`", with a suggestion). Unsupported syntax is
rejected by the macro at the offending token.

## Results

### Tests (38 pass; three consecutive full runs; both property tests pass at 20,000 cases in 22 s)

| Suite | Tests | Covers |
| --- | --- | --- |
| F1 to F4 (from the archive) | 15 | concolic capture, container inference, stage algebra, SQLite, TCK |
| F5 | 7 | 14 predicate bodies five ways, helpers, call-site reuse, compile-fail cases |
| F6 | 8 | order law, unified API in every position, CASE lowering, second entity, derive output |
| F7 | 7 | enum order, closure parity, projection shapes, entity-qualified `q!`, nested struct, document provider under the kit, artifact cache |

Property tests (F3). `Product` pipelines: every generated pipeline is built by both frontends and
run on the unfused reference (both plans), the fused template, SQLite (both plans) and the document
provider (both plans), plus count and exists on both providers. `WorkItem` pipelines (nested
struct, non-alphabetical enum, computed sort key): the same executions, and every sort ends in the
unique key so results are compared as exact sequences.

Edits to archive test code: `let n: usize` / `let b: bool` destinations became `.count()` /
`.exists()`, and `exec_artifact_products` became `exec_artifact_rows`. The F3 property test now
also builds each random pipeline through `q!` and checks it against the closure-built plan on the
reference evaluator and on SQLite.

### Coverage differences observed

| Case | Unadorned closure | `q!` |
| --- | --- | --- |
| `!p.adult_only` (a `#[linq(val)]` bool column) | does not compile; needs `.is_false()` | works as written |
| `p.available == p.featured` | not attempted | works |
| Sort by / project an enum or bool column | works (iteration 3), at one closure run per path | works, one run |
| Literal in one branch of a computed value | needs `.into()` (both branches must have one Rust type) | as written |
| Helper predicate functions | take the proxy, re-run per probe | `helper(p, args)`, run once |
| User code executed per capture | 15 to 96 closure runs in the benchmark predicates | once |
| `if` / `match` / `let` | any pure Rust control flow (branches are probed) | the forms in the table under "`q!` beyond predicates" |
| Opaque function of a column, e.g. `discounted(p.price)` | type error from the proxy | rejected with a spanned error |
| String ordering (`p.name >= "M"`) | not offered | rejected: `String: OrdSem` not satisfied |

### Timing

Release build, 100,000 captures / 20,000 end-to-end iterations.

Iteration 1 -> 2 ("before" is commit `ba2fa76` built into `.tmp/`; binaries run alternately three
times, quietest pair shown; that session's machine was about twice as slow as the one below):

| Predicate (capture only) | Concolic before | Concolic after | `q!` before | `q!` after |
| --- | --- | --- | --- | --- |
| 1 comparison | 14.0 us | 13.3 us | 0.40 us | 0.47 us |
| 2 bools + 1 comparison | 13.5 us | 11.7 us | 3.4 us | 1.8 us |
| 2 bools + 3 comparisons | 30.2 us | 19.7 us | 13.3 us | 4.2 us |
| 2 bools + enum + 3 comparisons | 38.1 us | 20.6 us | 23.9 us | 5.5 us |
| or-heavy, 4 comparisons | 88.4 us | 65.7 us | 16.6 us | 4.2 us |

Iteration 2 -> 3 (the iteration 2 binary kept in `.tmp/`, run alternately with the new one three
times; all three pairs agree within a few percent, second pair shown):

| Capture only | Concolic it. 2 | Concolic it. 3 | `q!` it. 2 | `q!` it. 3 | It. 3 ratio |
| --- | --- | --- | --- | --- | --- |
| 1 comparison | 7.84 us | 7.69 us | 251 ns | 252 ns | 31x |
| 2 bools + 1 comparison | 6.28 us | 6.07 us | 977 ns | 959 ns | 6.3x |
| 2 bools + 3 comparisons | 10.41 us | 10.16 us | 2.34 us | 2.23 us | 4.6x |
| 2 bools + enum + 3 comparisons | 11.89 us | 11.24 us | 3.18 us | 3.03 us | 3.7x |
| or-heavy, 4 comparisons | 36.00 us | 33.57 us | 2.30 us | 2.18 us | 15x |
| `order_by`, 3 keys | 0.79 us | **5.79 us** | 249 ns | 233 ns | 25x |
| `order_by`, enum + bool + id | n/a | 7.83 us | n/a | 240 ns | 33x |
| `select`, `match` with guard | 9.72 us | 9.81 us | 1.78 us | 1.70 us | 5.8x |

| End to end, count, 2 bools + 2 comparisons | Concolic it. 2 | Concolic it. 3 | `q!` it. 2 | `q!` it. 3 |
| --- | --- | --- | --- | --- |
| SQLite, 200 rows | 21.67 us | 20.96 us | 13.92 us | 13.91 us |
| Document provider, 200 documents | n/a | 36.94 us | n/a | 30.11 us |

Reading: the nested-schema and enum-rank changes cost nothing measurable on existing paths. The one
regression is deliberate: an unadorned `order_by` closure went from one run to one run per path
(0.79 -> 5.79 us), which is the price of letting it use native `bool` / enum fields. The document
interpreter is unoptimized (it clones values on every path read) and its number says nothing about
document stores. Performance is still not the deciding factor next to a database round trip.

## Findings

1. **Both frontends fit behind one method, at no cost to closure inference, if the polymorphism is
   on the closure's return type.** Putting it on the argument type breaks every untyped closure
   (E0282, recorded). This is a property of how rustc deduces closure signatures, not of this code.
2. **The price of that pattern is that `q!` must itself be a closure**, so a `q!` value bound to a
   name or returned from a helper needs its parameter type written once.
3. **An explicit frontend still needs no change to the IR.** Sort keys, projections and CASE reuse
   the nodes the concolic frontend already produced.
4. **The engine generalizes over a derived entity without new concepts.** The only schema facts it
   needed were column names, the unique key, and which fields the tracer enumerates.
5. **The call-site SQL cache was unsound for both frontends** (patch 7): one call site can produce
   several plan shapes. Keyed on the template, the call site is not needed at all.
6. **The stage algebra's disagreements were found only by property testing** (patches 8 and 9).
   Under the stable-precedence law the reference evaluator has no cross-stage state left to get
   wrong, and 20,000 cases pass for both frontends.
7. **`q!` fails better for what it does not support**: a compile error at the token, where the
   concolic frontend has probe-budget panics and re-run side effects at run time.
8. **Concolic capture keeps one real advantage**: arbitrary pure control flow. `q!` covers `if`,
   `match` on unit enums and literals, and `let`; each further form needs its own rule.
9. **The template lowered to a second provider family without a change to its expression nodes.**
   What had to change was the schema (paths) and enum typing. Six executions of 20,000 random
   pipelines per entity agree, including exact sequences over a nested entity.
10. **Ordering by stored representation was a real, silent bug** that no iteration 2 test could
    see. It is now a named conformance capability with a mutant that fails it on both providers.
11. **The template being untyped is the main friction for providers** (see "Friction", item 2).
12. **Closure parity is achievable but widens the cost gap**: every position an unadorned closure
    gains is a position that is probed once per path. `q!` gains the same positions at one run.
13. **Blanket impls that make closures ergonomic cost diagnostics.** A wrong projection slot in an
    unadorned closure is reported against `QueryableEnum` (the last blanket candidate); a custom
    message was added there, but the `q!` error for the same mistake is more direct.

## Limitations

- SQLite in memory and an in-process document interpreter are the only providers. The document
  provider is Mongo-style, not MongoDB: no claim about a real document store, its sort rules, its
  number types or its index use.
- One table / collection per entity type; no joins, grouping or aggregates other than count/exists.
- Nesting needs `#[linq(nested)]` on the field. One level is tested; `Option<Nested>`, nested
  collections and a nested key are not supported.
- Schema paths come from Rust field names. A `serde(rename)` on an entity would make the document
  shape and the schema disagree; nothing checks this.
- Enums are stored as text in both providers; the SQL rank expression in `ORDER BY` prevents an
  index on that column from being used (not measured).
- Sort keys are still tuples of up to three. Projections are flat: no nested projection structs.
- In an unadorned closure a literal branch needs `.into()` (or `Val::lit(..)`), and a sort
  direction must not depend on the row (asserted at capture).
- `q!` evaluates every captured sub-expression once, eagerly: `q!(|p| flag && p.x == costly())`
  calls `costly()` even when `flag` is false. An unadorned closure short-circuits per probe.
- `q!` `match` patterns are unit variants, literals and `_`; no `if let`, no bindings, no ranges.
  `q!` has no `len()` / `chars().count()` yet (the unadorned closure has them).
- `q!` type errors on a captured value point at the whole macro call, not the operand.
- "Unique key" in sort normalization means the bare key column; a unique combination is not known.
- The derive classifies field types by name (`bool`, `u64`, `i64`, `String`, `Option<_>`; anything
  else must be a `QueryableEnum` or be marked nested), and adds a hidden `__linqr` field to the proxy.
- Arithmetic overflow behaviour was not compared across providers in this iteration (generated
  values stay far from the limits).
- Timings are from one Windows machine, single-threaded, small data.

## Next decision

Whether this graduates to a committed workspace layout, and in what shape. The evidence supports
keeping three separable pieces: the entity contract with its derives, the plan / template with the
reference evaluators and the conformance kit, and providers behind `PlanCompiler`. Before freezing
any of it, the cheapest high-value change is to make the template typed (finding 11), since both
providers already work around its absence. Whether `q!` or the unadorned closure is the primary
frontend is still open; iteration 3 narrows the functional gap to control flow and widens the cost
gap (finding 12). The next external check should be a real second engine (a real document store or
a second SQL dialect), because both providers here were written by the same hand against the same
reference.
