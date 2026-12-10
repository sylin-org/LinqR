# Architecture

LinqR has three parts with one-way dependencies between them:

```text
 frontend                      plan                               driver
 --------                      ----                               ------
 #[derive(Queryable)]   ->   Plan<T>                    ->   PlanCompiler::compile(&PhysicalTemplate)
 |p| ..   (probed)           ordered LogicalStages           artifact (SQL text, document pipeline)
 q!(|p| ..) (one run)        lower_to_physical(..)           bind &[Scalar], execute, decode rows
                             PhysicalTemplate + &[Scalar]
```

A frontend knows nothing about engines. A driver knows nothing about closures. The plan and the
template between them are plain values.

## Workspace

| Path | Crate | Contents |
| --- | --- | --- |
| `crates/linqr-macros` | `linqr-macros` | `#[derive(Queryable)]`, `#[derive(QueryableEnum)]`, `#[derive(Projection)]`, `q!` |
| `crates/linqr` | `linqr` | entity contract, both capture frontends, `Plan`, `Query`, lowering, reference evaluators, in-memory execution, driver contract |
| `crates/linqr-conformance` | `linqr-conformance` | capability cases, comparison by order state, mutant drivers, `certify`, fixture entities |
| `crates/linqr-sqlite` | `linqr-sqlite` | `SqliteCompiler`, `SqliteStore`, `AsyncSqliteDb`, `ScopedSqliteDb` |
| `crates/linqr-jsondoc` | `linqr-jsondoc` | `JsonDocCompiler`, pipeline interpreter, `JsonDocStore`, `AsyncJsonDocDb`, `ScopedJsonDocDb` |
| `integration` | `linqr-integration` | cross-provider tests, property tests, benchmarks, the README doctest |

`linqr` depends on `linqr-macros` and nothing else. Providers depend on `linqr` and their engine.
`linqr-conformance` depends on `linqr` (public API only) and `serde`, and is a dev-dependency of
each provider. `linqr` uses the conformance fixtures in its own tests as a dev-dependency.

Modules of `linqr`:

| Module | Contents |
| --- | --- |
| `entity` | `Queryable`, `QueryableEnum`, `ColumnType`, `FromRow`, `Schema`, `ColumnDef`, `ProxyOf` |
| `capture` | the unadorned-closure frontend: `Val<T>`, the probe driver, the decision diagram and its reducer |
| `explicit` | runtime support for `q!`: `Ex<T>`, `Q<_>`, `Pred`, operator functions |
| `ir` | `PlanArena`, `ExprNode`, `Plan`, `LogicalStage`, `lower_to_physical`, `PhysicalTemplate`, `QueryBlock`, evaluators, errors, `PlanCompiler`, `ArtifactCache` |
| `query` | `Query`, `LinqSource`, the `IntoFilter` / `IntoOrder` / `IntoSelect` frontend traits, slice execution, `DriverSource`, `Collect`, `Terminals` |
| `driver` | re-export of everything a provider author needs from `ir` and `query` |

## 1. Entities and schema

`#[derive(Queryable)]` generates, for `struct Ticket`:

- a `Schema`: table name, one `ColumnDef` per leaf column, and the optional unique key;
- `TicketProxy`, the value a query closure receives, and `TicketFields`, typed column accessors
  used by `q!`;
- `FromRow` and the conversions between a row and its `Scalar`s.

A `FieldId` is a leaf index. A `#[linq(nested)]` field inlines the nested struct's leaves, and
every `ColumnDef` carries both a flattened `name` (`meta_priority`) and a `path`
(`["meta", "priority"]`). Relational providers use the name, document providers the path. The
expression tree refers to `FieldId` only, so it is the same tree for both.

`#[derive(QueryableEnum)]` gives a unit enum a variant table in declaration order. A value is a
`Scalar::Sym { ord, variants }` and compares by `ord`.

Supported column types: `bool`, `u64`, `i64`, `String`, unit enums, and `Option` of those.

## 2. Capture

Both frontends go through the same three methods. Each is bounded on the closure's return type:

```text
fn query<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(self, f: F) -> Self
```

`bool` selects the probing frontend, `Q<Ex<bool>>` selects `q!`. `IntoOrder` and `IntoSelect`
follow the same pattern for sort keys and projections. The bound must be an `Fn` bound so that
rustc can infer the type of an untyped `|p|`.

### Unadorned closures: probing

In the proxy, `bool` and enum fields are native Rust values; every other field is a `Val<T>`
handle that records operations into the plan arena.

1. The closure is run once for every combination of the entity's native fields (the static
   states). The derive rejects an entity with more than 64 such combinations at compile time;
   `#[linq(val)]` turns a cold flag into a `Val<bool>` to keep it out of the product.
2. A comparison on `Val`s yields a real `bool`. Each such result is a dynamic decision: the driver
   records it and re-runs the closure with the other outcome until every reachable path is seen.
3. The outcomes form a multi-valued decision diagram: `Binary` nodes for comparisons, `Multi`
   nodes for enum fields. The reducer turns it into one canonical expression. For sort keys and
   projections each slot is reduced separately, and a computed value becomes a `CaseWhen`.

Safeguards: a captured value that differs between two runs of the same path panics
(`Nondeterministic inline closure drift detected`); decisions are capped per probe (64) and in
total (2,048); the arena is capped at 1,024 nodes. The replay check detects impurity it happens
to observe. It is not a proof that a closure is pure.

### `q!`: rewriting

`q!(|p| body)` expands to a closure that returns `Q<_>`. Field access becomes a typed accessor
call, operators become functions over `Ex<T>` handles, and `if` / `match` become `CaseWhen`
nodes. The closure runs once. Type errors are ordinary trait errors on the user's expression
(`OrdSem` for ordered comparison, `ExShape` for projections). `q!(Entity => |p| ..)` writes the
parameter type, so the result can be bound to a `let` and reused.

## 3. `Plan<T>`

A plan is an expression arena, an ordered list of stages and an optional projection.

- `PlanArena` interns `ExprNode`s (hash-consed, `u16` ids). `And` / `Or` operands are flattened,
  deduplicated and sorted by structural comparison of interned nodes, without allocating keys.
  Commuted conjunctions, De Morgan forms and mirrored comparisons intern to the same node.
- Values never appear in nodes. A captured value becomes `ExprNode::Param(ParamId)`; equal values
  share one parameter.
- `LogicalStage` is `Filter`, `Sort`, `Skip` or `Take`, kept in call order.
- `Debug` for a plan redacts parameter values.

`ExprNode` covers boolean connectives, comparisons, checked integer arithmetic, null tests,
two-valued nullable equality, `Coalesce`, `Trim`, `ByteLen`, `CharCount`, `StartsWith`, `InSet`
and `CaseWhen`.

## 4. Lowering: stage fusion

`lower_to_physical(mandatory_scope, plan, demand)` returns `(PhysicalTemplate, Vec<Scalar>)`.

1. The mandatory scope's filters are placed first, ahead of every user stage.
2. User stages follow in call order. `TerminalDemand::First` appends `Take(1)`.
3. Stages are fused into `QueryBlock { filter, ordering, window }` values, innermost first:
   - a `Filter` joins the current block, unless the block already has a window or a fallible
     sort key; then it opens a new block (`take(k).query(f)` is two blocks);
   - a `Sort` after a window opens a new block; otherwise its keys are placed before the block's
     existing keys, which is what makes the latest `order_by` primary;
   - `Skip` and `Take` compose arithmetically inside one block; `skip(0)` is dropped.
4. Sort keys are normalized: a repeated key and anything after the unique key are dropped.
5. Each windowed block, and the last block, receives its full effective ordering: its own keys
   followed by the keys inherited from inner blocks. An engine therefore needs neither a stable
   sort nor an order-preserving subquery to produce the defined result.

`PhysicalTemplate` holds the schema, the nodes, the parameter kinds, the blocks and the demand
(`Rows`, `First`, `Count`, `Exists`). It is `Eq + Hash` and contains no parameter value.

`Plan::order_state` classifies a result as `UnorderedBag`, `PartialOrder` or `TotalOrder` (a sort
that includes the unique key). The classification decides how results are compared in tests.

## 5. Reference evaluators

`linqr` contains two independent in-memory evaluators:

- `eval_unfused_rows` applies the logical stages one at a time. It defines the meaning and is
  what slice sources execute.
- `eval_fused_rows` interprets a `PhysicalTemplate`. Agreement between the two checks the fuser.

## 6. Drivers

A provider implements two things.

**`PlanCompiler`** turns a template into an artifact:

```text
trait PlanCompiler { type Artifact; fn compile(&PhysicalTemplate) -> Result<Artifact, Unsupported>; }
```

`ArtifactCache<A>` stores artifacts keyed on the template. Because the template is value-free, a
hit is correct for any parameter values.

**`DriverSource`** makes a handle queryable:

```text
trait DriverSource: LinqSource {
    fn fetch<Out: FromRow>(&self, plan: &Plan<Entity>, demand: TerminalDemand) -> Result<Vec<Out>, DriverError>;
    fn count(&self, plan: &Plan<Entity>) -> Result<usize, DriverError>;
    fn exists(&self, plan: &Plan<Entity>) -> Result<bool, DriverError>;
}
```

The handle lowers the plan itself. A scoped handle passes its private scope to
`lower_to_physical`; the scope is never handed to `linqr` or to the caller. `linqr` supplies the
rest for any `DriverSource`: awaiting a query into `Vec`, `Option` or `HashMap` (`Collect`), and
the blocking `.to_vec()` / `.first()`.

### `linqr-sqlite`

`SqliteCompiler` renders one `SELECT` per block, nested as derived tables, with `?N`
placeholders and a list of bind recipes (direct, escaped `LIKE` prefix, JSON array for `IN`).
Nullable equality uses `IS` / `IS NOT`. Enum-typed expressions in sort keys and ordered
comparisons are wrapped in a `CASE .. WHEN 'Low' THEN 0 ..` rank. Values outside SQLite's
domain (`u64` above `i64::MAX`, strings with an embedded NUL) are rejected as
`DataDomainError` before execution.

### `linqr-jsondoc`

`JsonDocCompiler` renders a list of `Match`, `Sort`, `Skip`, `Limit`, `Project`, `Count` and
`Exists` stages over a `DocExpr` tree with dotted paths; `JsonDocArtifact::to_json` prints it in
MongoDB style. Blocks map to stages one to one. A separate interpreter runs the pipeline over
`serde_json::Value` documents; it shares no evaluation code with `linqr`. Entity rows are
hydrated with `serde::Deserialize`, projected rows are decoded value by value.

### What the template does not carry

The node list is untyped. A driver that needs to know whether an expression is an enum (to rank
it) or nullable asks `PhysicalTemplate::sym_variants`, which walks the subtree. A typed node list
is the first item of the [roadmap](ROADMAP.md).

## 7. Conformance

`linqr-conformance` drives a `ConformanceTarget` (three methods: rows, count, exists, each given
a seed, a template and parameters) through one case per capability and compares against
`eval_unfused_rows`.

- Outcomes are `Verified`, `Unsupported` or `Failed`. A driver may refuse an optional capability;
  it may not refuse a mandatory one.
- A `TotalOrder` result is compared as a sequence, anything else as a multiset.
- Mutant drivers wrap a real driver and hand it a sabotaged template: filters dropped, sort
  directions reversed, offsets ignored, enum variant tables sorted by name. `certify` requires the
  real driver to pass and every mutant to fail on the capabilities it sabotages.

The property tests in `integration/tests/algebra.rs` generate random pipelines over two entities
and require agreement of six executions per pipeline. See
[ADR 0006](adr/0006-non-vacuous-tck-and-multi-oracle-verification.md).
