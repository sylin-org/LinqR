# Writing a LinqR database adapter

A database adapter connects LinqR's logical query plans to a storage engine. For a call like `table.query(|t| t.open).count().await?`, `linqr` captures the filter and count from the `Queryable` entity, `linqr-store` lowers the plan into a value-free template, and the adapter sends a native request and decodes the database's response.

`linqr` defines the semantics of every operator, and `linqr-store` provides lowering plus the shared `Db<'a, D>` and `Dataset<'a, D, T>` (`Table` / `Collection`) handles. Each adapter owns its connection, storage names, value conversions, native commands, and driver errors. If an engine cannot preserve an operation's semantics, return a [typed refusal](#choose-the-error-at-the-boundary). Start with the [baseline capabilities and store checks](#mandatory-certification-baseline).

## Choose the owner before writing code

| Concern | Reuse |
| --- | --- |
| Query composition, source slots, checked arithmetic, terminal execution, `Rows`, `Monitor`, `page` | `linqr`. Keep account rules and credentials outside the expression. |
| Universal `Db<D>` / `Dataset<D, T>` handles, shape lowering, parameter positions, relation order, `ArtifactCache`, scalar decoding | `linqr-store`. Implement `DriverBase`. Supply native candidates with `InputDriver` or handle execution through `SyncDriver` or `AsyncDriver`. Convert normalized rows through `decode_row` or `decode_rows`. |
| SQL queries and index DDL advice | `linqr_store::sql` (`default-features = false, features = ["sql"]`). Pass a `RelationalDialect` to `compile_relational`. Use `IndexDialect::Postgres.advise_indexes([&question])` for offline suggestions. For mixed workloads call `advisor.observe(&rule).observe(&question)`. |
| Document queries | `linqr_store::doc` (`features = ["doc"]`). Read `DocPipeline::result`, `columns()` and `empty_defaults()`. Never infer the result from the spelling of the last stage. |
| Columnar, KV, and vector engines | `linqr_store::columnar` (`ProjectionMask` & row-group pruning), `linqr_store::kv` (order-preserving key encoding & B-tree ranges), or `linqr_store::vector` (pre-filtered Top-K search). |
| Driver behavior | The adapter owns connection identity, scheduling, wire encoding, cursor behavior and execution errors. |

Depend on `linqr` with `default-features = false`. Enable only the features
used by the adapter itself. Put features used solely by tests in
`[dev-dependencies]`. Check the normal dependency graph with
`cargo tree -p <adapter> -e normal,features`.

## Acceptance conditions for a capability

| Responsibility | Required evidence |
| --- | --- |
| Native representation | Round-trip fields, parameters, nulls and computed projections. Test the wire type returned by the expression itself. Include a caller-created table. |
| Optional equality & ordering | Compare two optional fields with `==`, `!=`, and `<`/`<=`/`>`/`>=`. Cover both absent, one absent on each side, equal present values and unequal present values. Ordering treats `None < Some(_)` while predicates treat ordered comparisons with `None` as `false`. |
| Binding and schema | Round-trip a column named `group`. Preserve null fixture keys or refuse them. For a finite float such as `1e-250`, singleton membership and equality must select the same rows. |
| Integer, unsigned & float arithmetic | Preserve 64-bit integer width across narrow columns, checked `u64` arithmetic, and checked finite `f64`/`f32` arithmetic. Accumulate integer `.sum()` associatively in `i128` / `u128` range-checked at completion, while preserving step-by-step checks for `Decimal` and `f64` sums. |
| Text & case folding | Compare `trim`, byte length, Unicode scalar count, `starts_with`, `ends_with`, `contains`, and full-Unicode `to_lowercase` / `to_uppercase` (`CaseFold`) with Rust. Refuse `CaseFold` if the native operator only folds ASCII. |
| Required input | Honor `QueryBlock::requires_input`. Follow a checked sort with `take(0)`, a false filter and contradictory filters. Each must report the original error. |
| Membership | Read the `InSet` operand as an expression. Preserve its checks even for an empty list. |
| Composition & joins | Support composite non-null equijoin keys, `left_join` (`NullableRow`), `.with` / `.without` semi-joins, and post-group `HAVING` filters, sorts and windows. |
| Exact totals & cancellation | Count after the final window and pass the selected total straight to `RunFacts::output`. Keep pending work on the cursor across waits. Dropping the traversal or a running query future cancels its work. |

An optional capability can be refused. A successful result must satisfy the whole contract.
Report unsupported shapes before execution when the limitation is known during compilation.

## What to build

| Piece | First implementation | Reference |
| --- | --- | --- |
| Adapter crate | Depend on your engine driver, `linqr` and `linqr-store`. Disable default features on both LinqR crates and enable the [compiler family](../storage/linqr-store/README.md#features) you need. Add `linqr-conformance` for [certification](#out-of-tree-adapter-certification). | [SQLite](../adapters/linqr-sqlite/Cargo.toml) · [MongoDB](../adapters/linqr-mongodb/Cargo.toml) · [Parquet](../adapters/linqr-parquet/Cargo.toml) · [Redb](../adapters/linqr-redb/Cargo.toml) · [Qdrant](../adapters/linqr-qdrant/Cargo.toml) |
| Driver implementation | Implement `DriverBase` (`default_relation_name`, `same_database`, `explain_request`, `explain_error`) plus [`InputDriver`](#supplying-native-rows) for shared execution, or `SyncDriver` (`query_rows_sync`, `query_count_sync`, `query_exists_sync`, `open_cursor_sync`) or `AsyncDriver`, then wrap it in `linqr_store::Db::new(driver)`. A borrowed `Dataset<D, T>` automatically implements `LinqSource`, `Executor` / `AsyncExecutor`, `JoinSource`, `RowSource`, and `ExplainSource`. | [Store driver shell](../storage/linqr-store/src/driver/mod.rs) |
| Compiler | Implement `PlanCompiler::compile(&PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal>`. | [Store contract](../storage/linqr-store/src/lib.rs) |
| Database boundary | Bind this invocation's values and relation names, execute the native command, and decode its result into canonical `Scalar`s. | [SQLite driver](../adapters/linqr-sqlite/src/lib.rs) · [MongoDB driver](../adapters/linqr-mongodb/src/driver.rs) |
| Tests | Reuse one real relation per schema and input slot across [native and budgeted certification](#verify-before-claiming-support). The async fixture supplies `block_on`, so call the suite outside its runtime. | [SQLite target](../adapters/linqr-sqlite/tests/provider.rs) · [PostgreSQL live target](../adapters/linqr-sqlx/tests/live_pg.rs) · [MongoDB live target](../adapters/linqr-mongodb/tests/live.rs) |

Use `SyncAdapter` when the terminal returns its answer directly and
`AsyncAdapter` when the terminal returns a future. A driver can expose
separate handles for each, as managed SQLite does with `db.blocking()`
and `db`. The same choice governs `next()`, `pull(n)` and callback terminals.
Forward the total request in `open_rows(plan, with_total)` or its synchronous
counterpart. Only pay for a count if asked. A source can always publish an
exact total that it already knows. An unknown total stays `None`.

Return movable future handles (`Future + Unpin`) from `AsyncExecutor` and
`RowSource::open_rows`. A ready result can use `std::future::Ready` inline.
If the computation needs a stable address, return a pinned handle such as
`Pin<Box<F>>`. The driver's existing `BoxFuture` already qualifies.

Implement `AsyncCursor::poll_next_item`. Retain pending work on the cursor
and arrange a wake before returning `Pending`. The provided `next_item()`
wait borrows the cursor without allocating. This lets a movable cursor
travel with its task between threads, including across a local join.
Rows, errors and observers can be `!Unpin`.

Implement `AsyncCursor::check_delivery(&self)` if access can change between
reading a row and releasing it. The default accepts delivery. Keep the check
synchronous and free of I/O. Retain the checks required at open and poll time.
Forward the hook through cursor wrappers, including after native exhaustion
when a final batch can still contain rows.

The traversal checks once per nonempty row or batch before observers run.
The default `next_item()` checks a single row. Consumers that call
`poll_next_item` directly must check before releasing their own batches.
Test by interrupting `pull(2)` after one row, then resuming with `next()`
or `pull(1)` under both valid and refused conditions.

Keep cursor state independent of the worker handling a particular request.
Test a reader paused at a batch boundary while a second query runs on the
same connection. Exercise both sides of that boundary and two readers advancing
independently. `Rows` owns the opening future and retains partially collected
pages. The cursor owns a pending refill or worker result. Drop one
pending `next_item()` wait and verify the next wait returns the
same row or error exactly once. Check that dropping the cursor releases the reader.
A successful open supplies startup facts. If a pending open fails or is cancelled,
the observer receives its initial facts before the corresponding terminal event.

Implement `ScopeExt` only for base sources. For a reusable handle, implement it on
`&Handle`. For an owned stream, consume the handle. The implementation supplies
`type Scoped` and `seal`. Implement `linqr::scoped::NarrowScope`
on that scoped handle. Its `narrow(self, filter)` method must retain every
earlier restriction. Use `Rule::then` for a stored filter. Apply all scopes
ahead of every caller stage and preserve capture errors even for a filter with
no stages. A database driver inherits this contract from `Dataset`.

The written order is not enough for an engine that chooses its own order for
predicates. An expression of the caller that can fail, a division for example,
must never be tested on a row a scope hides, because the error would describe
that row. `certify` asks for this after a grouping and after a join, with a
scope that costs more to test than the caller's expression.

Report input facts for the scoped source. Check that reversing the order of
a column guard and a row permit leaves both results and progress unchanged.

The `guard` feature provides `.under(&permit)` and `.under(&guard.on(&ctx))` on base sources to check columns in single-entity queries. For trusted joins, `.under(&rule)` applies only the row predicate. Scope each input separately (including both sides of a self-join), test a filter followed by a window and a semi-join, and verify that a derived relation cannot accept a fresh base scope after a window.

## Preparing an execution

Let `Dataset` handle terminal bounds, requested totals, cursor opening and explanation
for tables, relationships and joins. The driver receives a `PhysicalRequest` with a
value-free template and this invocation's arguments and relation names. Keep readers,
queue state and cancellation handles local to the run.

### Supplying native rows

The [ticket snapshot](../storage/linqr-store/tests/native_input.rs) is a
complete single-source reader. Run it without any storage compiler enabled.

```sh
cargo test --locked -p linqr-store --no-default-features --test native_input
```

The reader exposes records with a byte buffer for the title. A row in a
different tenant and a closed ticket both have malformed titles. One rule
asks for open tickets whose trimmed titles start with `urgent`. The scoped
existence check reads two records, the count reads all five and the page
returns one owned title. A scope that reaches the first title gets a decoding
error. The reader contains no tenant, ordering or predicate logic.

1. Implement `DriverBase` for naming, database identity and explanation.
   In `explain_request` call `request.prepare_inputs::<Self>()?`. The store
   runs the same checks before opening inputs. It checks relation and parameter
   counts, validates values and aligns enum ranks. Override `invalid_parameter`
   for an engine-specific error. Cache only the template.
2. Implement [`InputDriver::inputs`](../storage/linqr-store/src/plan/eval.rs).
   Resolve native access with `request.template` and the current values and names.
   Supply one `InputRows<T>` per relation in slot order. Use
   `RelationPlan::demanded_columns` to restrict retrieval. For field demand
   alone, `template.map_inputs(|_, _, _| ())` works with no compiler features.
   The iterator owns its resources. Candidates retained for sorting or joins
   must keep their own backing data alive after the iterator drops.
3. Implement `InputRow::read` on each candidate. Lend a slice with
   `FieldValue::Text(text.into())` or `FieldValue::Bytes(bytes.into())`.
   Use `FieldValue::borrowed(&cell)` for existing scalar storage and
   `FieldValue::owned(cell)` for a decoded value. Reads can repeat or arrive
   out of order. Keep them stable and return codec errors at the read.

The blanket `SyncDriver` implementation handles typed decoding, counts,
existence checks and cursor totals. It leaves acquisition and storage-specific
errors to the driver. A source that pushes a window must consume it exactly
once and preserve all prior filters, ordering and observable failures.
See [which decisions stay native](ARCHITECTURE.md#native-access-and-local-work).

### Verifying a mapped table

Implement `VerifySchema` on the concrete driver. Its `Verification` is a
`Result<(), StorageError>` for direct calls or a future of that result for
deferred calls. The dataset supplies its schema and actual relation name.
A transaction stays with its driver. A driver without a catalog needs no
placeholder implementation.

### Implementing a terminal directly

An async executor can decode a result on a worker. Materialized rows and
aggregate outputs crossing that boundary must implement `FromRow + Send`.
For example, `AsyncDriver::query_decoded_async` can read native cells directly
into the final type. Synchronous execution and `Queryable` itself have no
`Send` requirement.

Read `LogicalPlan::reduction()` for the terminal operation. One count implementation
serves `count`, `exists`, `every`, `none`, `at_least` and `exactly(n)`.
The plan supplies `count_limit()`. Return the bounded count and let the terminal
decode it. A sequential source can use `into_count_input()` to turn the bound
into a final `take`. Storage lowers that window before stage fusion and can
select a native existence probe for a one-row bound. Validate source capabilities
and preserve earlier sorts and groups even when the bound is zero.

For every selected row consumed by a count or summary, evaluate
`projection_checks()` in order before the measure operands. Keep these checks
after the final window. They can fail even when the caller only needs a count.
A direct field reader may bypass the general fold when the check list is empty.

For dynamic filters, `Rule::try_build` lends a `PredicateBuilder`.
Expression and parameter handles stay inside its closure. For physical lowering,
read `PlanArena::nodes()` and `params()` or take ownership with `into_parts()`.

Pass the complete aggregate question through dispatch. `Executor::exec_aggregate`
borrows a `Question<T, Measures<Out>>`. `AsyncExecutor::aggregate_async` takes
ownership. An expression ID is an index into its question's arena. Looking up that
index in a new plan can silently read a different column of the same type.

- A storage driver receives its measures through the lowered request. Let
  `linqr-store` translate the stages and their expressions together.
- `StreamingStages::new` and `StreamingSelection::from_logical` report the first
  `StreamBarrier`. A finite source can buffer for a sort, group or distinct.
  A live source can return a specific unsupported operation before polling.
  Collect with the same cursor as `.stream()` so an output decode failure surfaces
  before a later input error or a pending read.
- A streaming adapter can feed selected source rows to `MeasureFold::push_row`.
  Use `snapshot()` for a running answer and `finish()` for a final answer.
  `MeasureFold::new(&question)` borrows its plan. Use `MeasureFold::owned(question)`
  when the fold outlives the binding. A scope changes which rows reach the fold.
- For a complete in-memory inventory, delegate to the slice executor. Use the
  collection's scoped handle when a mandatory predicate applies to an aggregate.
  Grouped outputs require evaluation against the group's slots.

For direct lowering, pass the finished `question.plan()` and a row fetch mode
to `lower_to_physical`. Use `Fetch::First` for a single row and `Fetch::All`
otherwise. The logical plan determines any reduction. Lowering maps each
expression into the physical arena and produces the driver's `TerminalDemand`.

A keyset page arrives as an ordinary bounded projection. Return the projected cells
in order, including the trailing cursor keys and up to one lookahead row. The core
decodes the page. Cursor tokens encode the actual ordering values. Check key
columns for both `Project` and `Cursor` use, including the implicit tie-breaker.
A masked field cannot serve as a cursor key. Use the
prepared plan for these checks even when the cursor is malformed or the
limit is zero. Report a denial before the page error. A cursor window keeps
its effective keys when saved, composed or rebound. A later count requires those
keys. Only the final projection determines which other fields the caller reads.

### Binding a SQL query

Cache the `CompiledRelational` template and bind parameters and table names per execution. `render_sql` uses schema names, while `render_sql_with_tables` takes an ordered slice covering every referenced relation slot (returning `StorageError::Value` if any slot is missing). Query builders can consume the same output through `ChunkList::visit`, which checks the mapping before emitting the first fragment. Pass raw identifiers; the compiler quotes them, including reserved words like `index`.

Choose the dialect for the connection that runs the statement. Managed SQLite
registers checked arithmetic and Unicode functions. A plain SQLx SQLite connection
uses `SqliteHeadless` and refuses expressions that depend on those functions.
Run the [mode's own certification suite](#mandatory-certification-baseline) against
the connection an application will use.

### Binding a wire query

Import `linqr_wire::Questions`. Create `let answers = permit.answers(limits);` and bind `let console = linqr_codec::Console::new("tickets", &answers)?;`. Use `console.parse(text)?` or `answers.json(input)?` (JSON text or a decoded value) to obtain the question. For a host dialect, register `.questions("tickets", &[], &answers)`, resolve the decoded entity, handle extensions and call `answers.compile(&command.query)?`. Run `source.ask(&question)?` on a ready source or `source.ask(&question).await?` on a deferred one. Call `.nested()` on the question for nested row objects. `WireResponse::Page` preserves continuation metadata.

The compiling permit checks field uses before parsing operands. Supply the caller's actual authority at compilation. A source can narrow it further at execution, including uses simplified out of the plan. An omitted projection shrinks under those grants. An explicit projection must be honored in full. The guard checks effective seek keys before reporting malformed cursor errors.

Implement `GuardContributor::veil` to return a formatter from scalar and context to `String` (returning `None` preserves the JSON type, and conflicting replacements across grants redact the value). Filtering or sorting on a veiled column needs an explicit grant, and `Explain` governs diagnostics separately. `Guard::new()` uses an allowlist; choose `Guard::allow_unclassified()` only when unclassified columns are public by default. `Permit::from(rule)` adds row filtering with no column rules.

Build dynamic predicates with `Rule::try_from_expr`. Use the builder's
`compare_literal`, `ieq` and `icontains` methods for their shared comparison rules.
The expression arena checks operand types as well as references. Convert a capture
refusal into a request error before executing the plan.

A trusted predicate uses `request.compile::<Ticket>()?`. For a caller, `permit.compile(&request)?.matches(&row)?` keeps the mandatory scope attached. Both reject any operation beyond a filter. A keyed inventory uses `permit.answers(AllOrError { max_rows }).compile(&request)?` and requires every unmasked identity field. Ask for a complete snapshot or subscribe to a router. An overflow returns an error before the caller receives any rows.

### Adapter choices for live queries

| Need | API and boundary |
| --- | --- |
| Bare collections | `WireFormat::write_rows` or `WireFraming::BareRows` preserves row framing while pages stay tagged. |
| Lifecycle telemetry | Observe a prepared answer with `TracingMonitor::with_error_kinds_only(true)`. Use `WireExecError::kind_label` for static classifications. |
| Permitted joins | `AuthorizedRule::matching_keys` reads just the approved keys. `matching_rows` checks every column. |
| Presentation order | Pair `allow_ordering()` with `KeyedView::preserving_baseline_order`. Overflow still rejects the entire snapshot. |
| External identity | `with_key_columns` supplies visible key columns independently of the display. `AuthorizedRule::subscribe` registers routing interest. |
| Continuous conditions | `Feed::sustained` and `SustainedTracker` use caller ticks and bounded per-key state. |
| Literal files | `fs.file_signals(path)` survives replacement by watching the parent and coalescing invalidations. |
| Repeated observations | `open_history` assigns independent sequences and trims on append. `open_history_readonly` only verifies. |

[ADR 0060](adr/0060-sustained-streams-and-managed-history.md) explains time and retention boundaries.

## Lowering and caching

Use the effective sort order when advising indexes. For instance, two successive
sorts on `a` then `b` make `b` the primary key and `a` the tie-breaker. Keep a checked
arithmetic expression in its original branch and bind its result once. Repeating
a child in each range check multiplies SQL size at every level of nesting.

This helper works with any adapter compiler. The returned parameters belong to this invocation.

<!-- example: compiler -->
```rust
use linqr::Queryable;
use linqr_store::{
    lower_to_physical, LogicalPlan, Plan, PlanCompiler,
    Scalar, StorageError, Fetch,
};

fn prepare<T: Queryable, C: PlanCompiler>(
    scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    fetch: Fetch,
) -> Result<(C::Artifact, Vec<Scalar>), StorageError> {
    let (template, params) = lower_to_physical(scope.map(|s| &**s), plan, fetch)?;
    let artifact = C::compile(&template).map_err(StorageError::unsupported)?;
    Ok((artifact, params))
}
```

For shared compilation, `ArtifactCache::get_or_compile::<C>(&template)` returns an `Arc` and a cache-hit flag. The template holds the schema, typed expressions, parameter kinds, blocks, and demand, while parameter values and relation names travel alongside it.

### A query to trace in the debugger

Seed tenant 7 with three rows in ID order (closed, open, open), plus an open row from another tenant with a smaller ID:

<!-- example: visible -->
```rust
let tenant = db.scoped(|t| t.tenant_id == 7);
let visible = (&tenant)
    .order_by(|t| t.id).take(2)
    .query(|t| t.open).count().await?;
```

The expected count is 1: the first block applies the tenant filter, sort, and two-row window, and the second filters for `open`. Getting 2 usually means the filter was pushed ahead of the window or the window was dropped; getting 0 usually means the tenant scope ran after the window.

## Pull cursors and monitoring

If you supply your own execution, implement `open_cursor_sync` on `SyncDriver` (`SyncCursor`) or `open_cursor_async` on `AsyncDriver`
(`AsyncCursor`). `linqr-store` wires `Dataset<D, T>` into `linqr::rows::RowSource`, so `.stream()`
and `.chunks(n)` work automatically with `Monitor` hooks (`on_start`, `on_item`, `on_progress`,
`on_percent`, `on_finish`, `on_error`, `on_cancel`) and resumable `pull` waits. Dropping the `try_for_each` future cancels its traversal.

## Mandatory certification baseline

| Capability | A test that distinguishes the right result |
| --- | --- |
| `BasicFilter` | Mix matching and nonmatching rows. Only matching rows survive. |
| `NullableTwoValuedEq` | Include a missing value. `None != Some(x)` is true, including in a filter. |
| `TotalOrderSort` | Sort tied rows by multiple keys ending in a unique key. Check the exact sequence. |
| `WindowTakeOffset` | Skip two ordered rows and take one. Return the third, and make `take(0)` empty. |
| `WindowedCount` | Count after a window over a larger input. Three surviving rows yield three. |
| `WindowedExists` | Skip beyond the last match. The underlying collection has rows and the result is false. |

Certification requires every baseline tag to verify and every executed case to avoid failure across
all capabilities. Store fixtures run typed queries through `all()`, then check
the order and contents of `stream()` and `with_total().stream()` after cancelling an
earlier read. A counted cursor must report the window length. The suite checks
each scoped `explain()` step and injects deliberate leaks to verify the check.
Set `SIGNED_STORAGE = true` when the engine must return `StorageError::Value`
for unsigned integers above `i64::MAX`. Other stores must filter and return
those values exactly. The kit also runs deliberately altered drivers to check
that it detects incorrect results. `WindowTakeOffset` checks pagination.
`CheckedProjection` also requires the provider to evaluate fallible output only for
selected rows. Certify each execution mode on its own connection. The
[SQLx SQLite target](../adapters/linqr-sqlx/tests/headless.rs) uses a reader without
the managed SQLite functions. See the [capability definitions](../storage/linqr-conformance/src/lib.rs) for the cases behind each result.

## Choose the error at the boundary

| Situation | Return | Example |
| --- | --- | --- |
| Database cannot implement the requested shape | `StorageError::Unsupported` | A binary sort would use length before byte value, or case folding is ASCII-only. |
| This value cannot be represented exactly | `StorageError::Value` | A microsecond timestamp on a millisecond-only engine. |
| Evaluating a supported expression fails | `StorageError::Eval` | A checked integer product overflows or divides by zero. |
| Driver, command or database operation fails | `StorageError::Engine` | A database connection closes mid-query. |

Attach the adapter's concrete error as the reason; callers recover it with `error.reason::<YourError>()`.

## Out-of-tree adapter certification

Use the same release of [`linqr-conformance`](https://crates.io/crates/linqr-conformance)
as `linqr` and `linqr-store`. For a new adapter using the latest crates, run

```sh
cargo add --dev linqr-conformance
```

The kit re-exports its test data as `linqr_conformance::fixture`. If you
use Git or local paths, take all LinqR crates from the same revision and
source so Cargo resolves one copy of each type.

## Verify before claiming support

Seed one dataset per schema and input slot. Keep the same binding for
subsequent cases and replace the rows. Choose the fixture for your driver.

| Driver | Implement | Native run | Budgeted run |
| --- | --- | --- | --- |
| [Synchronous](../adapters/linqr-parquet/tests/provider.rs) | `StoreFixture::seed` | `certify(&fixture)` | — |
| [Synchronous with `SplitDriver`](../adapters/linqr-jsondoc/tests/conformance.rs) | `SplitStoreFixture::seed_split` | `certify(&fixture)` | `certify_local(&fixture, limit)` |
| [Asynchronous](../adapters/linqr-sqlx/tests/live_pg.rs) | `AsyncStoreFixture::seed` and `block_on` | `certify_async(&fixture)` | `certify_local_async(&fixture, limit)` with `SplitDriver` |

The kit supplies `StoreFixture` for any `SplitStoreFixture`. Call the async
suite outside the fixture's runtime. Compare `verified_capabilities` with
your native promises only when `local_budget` is `None`.

A budgeted run first exercises [fixed boundary cases](../storage/linqr-conformance/src/local.rs)
with their own allowances. It then runs the same capability and mutation
suite with your chosen limit. `local_budget` records that limit. Individual
operations can still run entirely at the store.

Run the adapter conformance suites from the repository root:

```sh
cargo test --locked -p linqr-sqlite --test provider
cargo test --locked -p linqr-jsondoc
cargo test --locked -p linqr-parquet
cargo test --locked -p linqr-redb
cargo test --locked -p linqr-sqlx --tests -- --include-ignored
cargo test --locked -p linqr-mongodb --test live -- --include-ignored
cargo test --locked -p linqr-qdrant -- --include-ignored
```

[Generated comparisons](../integration/tests/algebra.rs) · [Capability matrix](PROVIDERS.md#conformance-matrix) · [Verification gaps](ROADMAP.md#known-verification-gaps) · [Workspace verification commands](../AGENTS.md#before-you-finish)
