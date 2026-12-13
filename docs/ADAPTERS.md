# Writing a LinqR database adapter

A database adapter connects the LinqR query engine to a database. Start with
`db.query(|t| t.open).count().await?`. The caller derives `Queryable` on the row.
LinqR captures the filter and the count. The adapter sends a native request
and returns the count from the database.

The core defines the meaning of each operation. Reuse the shared storage code
to translate it. The adapter owns the connection, storage names, value
conversions, native commands and driver errors. When the database cannot
preserve an operation, report a [typed refusal](#choose-the-error-at-the-boundary).
A small implementation can certify with [six capabilities](#mandatory-certification-baseline).

## Choose the owner before writing code

| Concern | Reuse |
| --- | --- |
| Query composition, source slots, checked arithmetic, progress, paging | `linqr`. Keep account rules and credentials outside the expression. |
| Shape lowering, parameter positions, relation order, scalar decoding | `linqr-storage`. Use `lower_bound_join` with borrowed leaves. Convert normalized rows through `decode_row` or `decode_rows`. |
| SQL queries | `linqr-relational`. Implement `RelationalDatabase` for handle identity and cross-database refusal. `RelationalQuery::table`, `related` and `joined` prepare the same fields. `bound_count` respects a smaller existing window. |
| Document queries | `linqr-document`. Read `DocPipeline::result`, `columns()` and `empty_defaults()`. Never infer the result from the spelling of the last stage. |
| Driver behavior | The adapter owns connection identity, scope, scheduling, wire encoding, cursor behavior and execution errors. |

A joined sum should call `Self::into_source(tree).run_expr_sum(plan, expr)` after checking the
captured measure. For asynchronous drivers, await that operation inside the native future.
Test on a single-threaded runtime. A refused feed must consume zero upstream rows.
An adapter can refuse exact Decimal division if the database cannot distinguish overflow,
zero divisors and a quotient requiring rounding. Test all three cases and a negative exact
quotient. Do not round a value to make it fit.

### Acceptance conditions for a capability

| Responsibility | Required evidence |
| --- | --- |
| Native representation | Round-trip fields, parameters, nulls and computed projections. Test the wire type returned by the expression itself. A length can be narrower than a count. Include a caller-created table. |
| Optional equality | Compare two optional fields with `==` and `!=`. Cover both absent, one absent on each side, equal present values and unequal present values. Check plain and `q!` plans against ordinary Rust. |
| Binding and schema | Round-trip a column named `group`. Preserve null fixture keys or refuse them. For a finite float such as `1e-250`, singleton membership and equality must select the same rows. |
| Integer width | Where physical columns can be narrower, multiply two 32-bit fields of 50,000 in an `i64` projection and sum. Expect 2,500,000,000. Repeat with a bound operand and verify true `i64` overflow separately. |
| Numeric behavior | Exercise both a direct selector and an equivalent computed one. For ordered `[2^54, 1, -2^54]`, `avg(x)` and `avg(x + 0)` both give one third. Accumulate integers before converting to floating point. Test finite real means whose intermediate sum overflows. |
| Text | Compare `trim`, byte length and scalar count with Rust on tabs, nonbreaking spaces and multibyte strings. Use `TRIM_WHITESPACE` if the native operator accepts an alphabet. |
| Required input | Honor `QueryBlock::requires_input`. Follow a checked sort with `take(0)`, a false filter and contradictory filters. Each must report the original error. Put the false filter first and expect an empty result. |
| Membership | Read the `InSet` operand as an expression. Preserve its checks even for an empty list. Use a native field predicate when the operand is a field. |
| Composition | Move a filter across a checked fold in separate queries. Check a failing distinct key followed by a window. Verify rows, count, existence and bounded cardinality against each query's own expected result. |
| Scoped demand | A scope that fails on the second row must agree with the identical initial predicate. Compare existence with and without a sort and with a limit before the sort. A refused capture must survive zero demand. |
| Column encoding | Custom Rust columns default to `ColumnType::VALIDATES = true`. Set it to `false` only for total encoders. Test invalid values at the first and second positions under count, existence and sorting. |
| Group inputs | Use `GroupSpec::aggregates()` for member computations. Check that a failing measure remains observable when the consumer counts groups or selects only keys. |
| Checked sorts | Order by `x / y`, then a unique indexed ID. A zero divisor must fail fetch, count and existence. Replace the ID sort with an overflowing addition and reverse the two stages. The first error must follow the written stage order. |
| Checked output | Order `[i64::MAX, -1]` ascending with a unique tie-breaker, take one, then project `n + 1`. Expect `[0]` from fetch, watch and paging, count one and existence true. Select both rows and require overflow on full fetch and count. Existence still succeeds. Repeat with the failing row in a skipped prefix. |
| Exact totals | Order by ID, filter on a checked division, and take one. Use a matching first row and a zero divisor on the second. Both watch and paging must return the first row with totals enabled or disabled. The exact total is one. Count after the final window and pass the selected total straight to `RunFacts::output`. |
| Compound predicates | Evaluate `(a or b) == c` and `c == (a and b)` on all eight Boolean triples, using both capture forms. Compare the selected IDs with Rust. |
| Group measures | Sort unsigned group totals 2 and 10, then filter on equality and range. Keep numeric semantics wherever the next operator consumes a measure. |
| Cancellation | Hold the only connection, start a watch or page, then drop the pending future. Release the connection and verify zero delayed executions. Repeat with and without exact totals. Own any background worker before the first await. |
| Native optimization | Run those queries on the deployed database with actual binding and decoding. Confirm a scalar terminal returns a scalar and earlier failures stay observable when the optimizer can discard output columns. |
| Integration | Resolve a separate consumer that already declares the driver. Exercise the caller's connection or transaction where supported. Keep tested versions in lockfiles and only constrain the manifest where required. |

An optional capability can be refused. A successful result must satisfy the whole contract.
Report unsupported shapes before execution when the limitation is known during compilation.

### Naming a common query

Follow [one intent, one plan](adr/0029-canonical-predicates-and-filesystem-changes.md).
Implement a shorthand by calling the existing expression at its current stage. Compare
the resulting nodes and parameters and execute both forms against the same fixture.
`linqr-fs` supplies `/` to the ordinary `matches_pattern` text operator. A provider claiming
`TextPattern` must preserve case, Unicode scalar matching and optional component boundaries.
Refuse the expression if a native pattern operator changes any of those rules.

A fixed-schema source with live events can supply `linqr_stream::RowStream` to `Feed`.
Delay `poll_open` until the source is ready, propagate read errors through `poll_row`,
and release resources on drop. An ordinary `Stream` already implements this contract.
Test a change triggered inside `on_start` to catch a gap at subscription time.

## Reusing driver resources

Open a database handle once for the lifetime of the workload. Derive typed collection or
table handles from it. `AsyncMongoDatabase::new` accepts the driver's database, and
`PgDatabase::new` accepts an existing SQLx pool. The corresponding `connect` constructors
create new clients or pools. Calling them in a query loop defeats reuse. Let the driver
manage connection limits. An embedded store can use a single connection and a dedicated
reader for a cursor. Keep live connections, sessions and cursors out of saved plans.

## What to build

| Piece | First implementation | Reference |
| --- | --- | --- |
| Adapter crate | Add `adapters/linqr-<engine>` to the workspace. Depend on `linqr`, `linqr-storage`, your topology ring crate (`linqr-relational` for SQL engines, `linqr-document` for document engines), and the driver. Add `linqr-conformance` as a dev dependency. | [SQLite manifest](../adapters/linqr-sqlite/Cargo.toml) · [MongoDB manifest](../adapters/linqr-mongodb/Cargo.toml) |
| Read handle | Implement `LinqSource<Entity = T>`, `Executor<Error = StorageError>`, and `Terminals` for a borrowed typed handle. A caller can reuse the handle after a query. | [SQLite handle and terminals](../adapters/linqr-sqlite/src/lib.rs) |
| Compiler | Implement `PlanCompiler`. Its input is a `&PhysicalTemplate`. Its output is a native artifact or an adapter-defined refusal. | [Storage contract](../storage/linqr-storage/src/lib.rs) |
| Database boundary | Bind this invocation’s values, execute the native command, and decode its result. Keep the names, driver types and stored representations in the adapter. | [MongoDB compiler and codec](../adapters/linqr-mongodb/src/lib.rs) |
| Tests | Give the kit a `ConformanceTarget` backed by the actual database. Exercise the public handle separately. | [SQLite target](../adapters/linqr-sqlite/tests/provider.rs) · [MongoDB live target](../adapters/linqr-mongodb/tests/live.rs) |

## Wire one query end to end

1. **Handle the terminal.** `Executor::fetch<Out: FromRow>` receives `Fetch::All` or `Fetch::First`. Convert it with `fetch.into()`. Pass `TerminalDemand::Count` or `Exists` from the respective scalar methods. Asynchronous handles implement `AsyncExecutor` (`fetch_async`) alongside `Terminals` so `.await`, `.all().await`, and `.one().await` suspend cleanly without blocking runtime threads.
2. **Lower once.** Call `lower_to_physical(scope, plan, demand)`. An unscoped handle passes `None`. A scoped handle owns a private filter plan and passes `Some(&self.mandatory_scope)` for **every** terminal. Lowering places it before the first user stage. Keep that predicate on the database.
3. **Compile the structure.** Walk `template.blocks` from inner to outer. Within a block translate its filter, ordering and window. Honor `Unbounded`, `Empty`, `Take`, and `Offset`. A block boundary after a window may need a subquery or a new pipeline stage. Translate the terminal demand after the blocks. Reject any shape the database cannot implement faithfully.
4. **Bind and execute.** An artifact contains parameter slots. Bind the returned `Vec<Scalar>` through the driver on each execution. A cached artifact may be reused across different thresholds or tenants. Keep any connection-specific prepared statements or name mappings within their valid binding. Execute the filter, window and terminal on the database.
5. **Decode the requested output.** For rows and first, use `template.output_types()` in projection order. Validate each stored value and convert it to the canonical `Scalar` before calling `Out::from_row`. Scalar terminals return the requested scalar. An empty result gives zero for count, false for existence, and no row for first.

### Preserve errors when the database returns a scalar

A terminal can skip an unused output only if evaluating it cannot fail. Lowering identifies
these obligations in `PhysicalTemplate::projection_checks`. Evaluate them after the final
window on all rows counted, the first selected row for existence, or the bounded prefix for
a threshold decision. Use the same expressions, bindings and error mapping as a row query.
A block's `order_checks` lists the sort expressions that must run on its stage
input in the given order. The effective ordering also includes inherited tie
breakers. Preserve block boundaries when a later expression can fail.
A sort consumes its stage input. Adjacent filters test one member in source order
before advancing to the next. A successful existence probe ends on the first match,
even when a later member would fail. Reverse the input order and verify that the same
error before the match reaches the caller. Guard checked Boolean operands when the
database can reorder native connectives.

Honor `GroupSegment::must_evaluate` before applying any post-group predicate, window
or terminal, even with an empty `projection_checks` list. A reference to a group slot
only reads a result. The checked computation belongs to the producing stage. SQL can
consume every computed column in a full-frame window. A document pipeline can wrap
the computed row in the same counted envelope used by watched execution. Reuse the
topology compiler for both regular queries and nested sources.

Run [the Rust comparison cases](../integration/tests/algebra/observable.rs) against the target
database. Include a later failing row, a decisive first row, an empty window on each side of a
checked stage, and a null key after grouping. Verify exact errors as well as returned rows.

The following helper is usable with any adapter compiler. The returned parameters belong to this invocation.

<!-- example: compiler -->
```rust
use linqr::Queryable;
use linqr_storage::{
    lower_to_physical, LogicalPlan, Plan, PlanCompiler,
    Scalar, StorageError, TerminalDemand,
};

fn prepare<T: Queryable, C: PlanCompiler>(
    scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    demand: TerminalDemand,
) -> Result<(C::Artifact, Vec<Scalar>), StorageError> {
    let (template, params) = lower_to_physical(scope, plan, demand)?;
    let artifact = C::compile(&template).map_err(StorageError::unsupported)?;
    Ok((artifact, params))
}
```

For shared compilation, `ArtifactCache::get_or_compile::<C>(&template)` returns an `Arc` and a cache-hit flag. The template includes schema, typed expressions, parameter kinds, blocks and demand. Parameter **values** travel beside it. [Compiler and cache signatures](../storage/linqr-storage/src/lib.rs)

Propagate lowering failures with `?` before consulting the cache or opening a cursor.
Validate scopes and the caller's plan even when `at_least(0)` can skip execution.
Apply `bound_template_window(template, params, bound)?` to a prepared count when
the database can represent the bound. The limit may require a fresh parameter slot.
Positive `Take` and `Offset` amounts are parameter IDs. Bind them from the current
invocation. When computing a selected total, use `window.resolve(&params)`. Never bake
a page size or offset into an artifact. `ArtifactCache::with_capacity(n)` sets a shape
limit per cache, including zero to disable retention. `stats()` observes cache activity.
See the [cache implementation](../storage/linqr-storage/src/cache.rs).

**Optional inspection.** Implement `linqr::inspect::ExplainSource` on sources with a
native planning facility. Reuse the row terminal's scope, joins, compiler and bindings.
Return a redacted `ExecutionPlan` with only chosen operations. Never include echoed
commands or conditions. Test a sensitive bound value, a scoped query, a join and a
second execution of the same query. Set `ExplainSource::Demand` to `linqr_storage::Inspection`
and pass the requested terminal and optional final count bound through the same preparation as execution. Verify
that `source.explain(&question)` plans a saved sum as an aggregate. For execution timing use the shared watcher and
its `finish()` on success. Avoid timing each row or issuing a second count.

For SQL, resolve table and column identifiers from the adapter’s mapping and quote them for its dialect. Bind captured values as parameters. For a document engine, map field paths from the schema and encode captured values as literals. Test a string beginning with `$` if the engine gives that prefix special meaning.

### A query to trace in the debugger

Seed tenant 7 with three rows in ID order (closed, open, open). Add an open row from another tenant with a smaller ID.

<!-- example: visible -->
```rust
let visible = db.scoped(|t| t.tenant_id == 7)
    .order_by(|t| t.id).take(2)
    .query(|t| t.open).count().await?;
```

The answer is **1**. Inspect the first block for the tenant filter, sort and two-row window. The second filters by open status. Count its output. An answer of **2** can expose a moved filter or a lost window. An answer of **0** can expose a tenant scope applied too late.

## Watching rows from a cursor

Implement `linqr::watch::WatchSource<Out, Mode>` on the query source, alongside the execution
contracts it supports. `run_watch` receives a typed plan and the callbacks for one execution.
Its associated run type can be a synchronous result or a future. The source owns I/O, buffering,
and cursor lifetime. The core owns callback dispatch and the arithmetic for percentages.

1. Open the cursor for the pushed-down plan. Call `watcher.begin(facts)` once its startup
   metadata is available, before delivering the first item. Use `RunFacts::unknown()` when the
   cursor exposes no cardinality. Supply `RunFacts::output(n)` only for an exact result total
   valid for this execution. A configured fetch size goes in `.with_batch_size(n)`.
   If the cursor learns the selected total while reading, expose it through
   `AsyncRows::output_total`. Paging and watched delivery share this accessor. A
   source driving its own observer can call `report_output_total(n)`. It returns
   false for a conflicting total or a total below the current position.
2. Decode the requested row shape and call `observer.emit(item)` once per delivered row in
   result order. A source that actually observes its input can use `advance_input(n)` with the
   **increment** in rows examined. Cursor deliveries alone reveal only the output count.
3. On success return `observer.finish()`. Propagate a read or evaluation error directly.
   Items dispatched before an error remain observable. Release the cursor on cancellation.

The MongoDB handle opens a native async cursor. Its optional exact-count aggregation returns
the result count alongside the rows and restores the query order. Test a filtered, projected
query over several batches with both count modes, including an empty result and a fresh run
after the data changes. [MongoDB watch implementation](../adapters/linqr-mongodb/src/watch.rs)

SQLite opens a dedicated reader on a Tokio blocking worker and sends rows through a bounded
channel. The watcher invokes callbacks on the awaiting task. In exact-total mode, a SQL window
count on the same cursor supplies the run total after adjusting for its final limit and offset.
Closing the receiver stops delivery and signals SQLite to
interrupt any statement still running. [SQLite watch implementation](../adapters/linqr-sqlite/src/watch.rs)

### Delivering changes

Use `Watcher::deliver_async` for an asynchronous row cursor. Feed custom streams
through `linqr_stream::RowStream`. A scalar answer uses `source.observe(&question)`
through the terminal already implemented by the adapter. Implement each terminal
once. Keep callbacks, previous values and timers out of cached templates.

For invalidation-driven reads, expose a cloneable source handle and an ordered
signal stream. `Observe::changes_on` runs the same question, scope and parameter
bindings on every read. For a source carrying complete answers, use `Changes::new`
on a stream of results. A keyed inventory uses `linqr_stream::transition` per key.
Register first, reconcile from an empty inventory, then process invalidations.
Document any coalescing or missed updates. Leave rendering, retry and resumption to
the application. Test empty input, a zero answer, repeated answers, failure,
cancellation, resubscription and a change during startup.

### Pulling from one execution

An adapter with an asynchronous cursor can implement `PagingSource`. Construct an
`AsyncPager` with an opening future returning the source's `RunFacts` and an `AsyncRows`
reader. Reuse the opening and decoding paths for watched execution. Keep driver batches
inside the cursor. The pager counts a page when it delivers it and drops the cursor
when a pull fails or is interrupted. A total belongs to the entire selected result
and is available only when opening establishes it. [SQLite reader](../adapters/linqr-sqlite/src/watch.rs) · [MongoDB reader](../adapters/linqr-mongodb/src/watch.rs)

## Mandatory certification baseline

| Capability | A test that distinguishes the right result |
| --- | --- |
| `BasicFilter` | Mix matching and nonmatching rows. Only matching rows survive. |
| `NullableTwoValuedEq` | Include a missing value. `None != Some(x)` is true, including in a filter. |
| `TotalOrderSort` | Sort tied rows by multiple keys ending in a unique key. Check the exact sequence. |
| `WindowTakeOffset` | Skip two ordered rows and take one. Return the third, and make `take(0)` empty. |
| `WindowedCount` | Count after a window over a larger input. Three surviving rows yield three. |
| `WindowedExists` | Skip beyond the last match. The underlying collection has rows and the result is false. |

Certification requires every baseline tag to verify and every executed case to avoid failure. An optional feature may return a documented refusal. Returning a wrong answer for an optional feature fails certification. The kit compares total order as a sequence and partial or unordered results as multisets, retaining duplicates. [Capability definitions and certification](../storage/linqr-conformance/src/lib.rs)

## Optional capabilities and execution contracts

| Area | What to implement or refuse |
| --- | --- |
| Stages | `MultiBlockStageBarrier` covers a filter or sort on the far side of a window. `DistinctStage` covers `.distinct()` over single, nullable, enum, and projected composite rows followed by sorts and windows. |
| Text and enums | `Utf8ByteLen`, `UnicodeCharCount`, `StringContains`, `TextPattern`, `NulInText`, `EnumDeclarationOrderSort`, `EnumOrderedComparison`, `CharColumn`. Specify collation. Use the variant table for enum rank. |
| Stored values | `NestedValuePath`, `IntegerWidths`, `DecimalColumnAndArith`, `ExactDecimalDivision`, `BytesEquality`, `BytesOrder`, `FloatOrder`, `NonFiniteFloatGuard`, `TimestampOrder`, `SubMillisecondTimestamps`, `DateOrder`, `UuidColumn`. Test writes, bound values and reads at representation boundaries. |
| Whole-query aggregates | Implement `AggregateSource`, translate `TerminalDemand::Aggregate(Vec<AggregateOp>)`, and override the kit’s `execute_aggregate` to claim `CheckedSum`, `CountAndCheckedSum`, and `WholeQueryExtremesAndAvg`. Check `Sum` selectors and running totals in query order (`[i64::MAX, 1, -1]` must fail on the second addition). Empty and all-null inputs yield `0` for `Sum` and `Null` (`None`) for `Min`, `Max`, and `Avg`. Order enum extremes by declaration rank. |
| Joins and semi-joins | Implement `JoinSource`, `RelationshipBackend`, and `JoinBackend` (`type Source<Shape: Queryable>` and `type Sum<V: SumTotal>`) over `StorageRelation<Meta>`, `lower_relation_to_physical` and `lower_bound_join`, and override `execute_multi_projected` on `ConformanceTarget` to claim `SemiJoinWithWithout` and `InnerJoinProjectAndGroup`. Lower each input's sealed scope and windows before matching, preserve multiplicity, and refuse cross-database handle combinations. |
| Server-side `group_by` | Translate `PhysicalTemplate::groups` (`GroupSegment` with its blocks, group and evaluation requirement) and `ExprNode::GroupSlot { generation, slot, ty }`, then override `execute_projected` on `ConformanceTarget` to claim `GroupByAggregate`. Preserve null group buckets, composite keys, declaration-order enum extremes, and post-group `HAVING` filters, sorts, and windows. [Public execution contracts](ARCHITECTURE.md) |

## Choose the error at the boundary

| Situation | Return | Example |
| --- | --- | --- |
| Database cannot implement the requested shape | `StorageError::Unsupported` | A binary sort would use length before byte value. |
| This value cannot be represented exactly | `StorageError::Value` | A microsecond timestamp on a millisecond-only engine. |
| Evaluating a supported expression fails | `StorageError::Eval` | A checked integer product overflows. |
| Driver, command or database operation fails | `StorageError::Engine` | A database connection closes mid-query. |

Attach the adapter’s concrete error as the reason. A caller that knows the adapter can recover it with `error.reason::<YourError>()`. A database outage must remain visible as an engine failure. [Error definitions](../storage/linqr-storage/src/lib.rs)

## Verify before claiming support

- **Certify against the database.** Implement `execute_rows`, `execute_count` and `execute_exists` on the test target. Seed isolated data for each case. Use the same compiler, binder, decoder and driver as the public handle. Call `linqr_conformance::certify(&target)` and assert the advertised capability set. Certification runs deliberately broken variants against the target to check that the tests detect their faults.
- **Reuse fixtures in every database adapter.** Create one storage object per schema and independent input for the suite. Replace rows between sequential cases, including shrinking and conformance mutants. Give parallel writers and self-joins independent inputs. Clean up once at teardown. Verify stable object identity or count create commands on the live engine. Only tests of schema changes or lifecycle need per-case DDL. See [PostgreSQL](../adapters/linqr-sqlx/tests/live_pg.rs), [MongoDB](../adapters/linqr-mongodb/tests/live.rs) and the [generated comparisons](../integration/tests/algebra.rs).
- **Test the handle too.** Run a whole-entity fetch, a scalar and tuple projection, first on empty input, and both closure frontends. Reuse one query shape with two bound values. For scoped handles, mix tenants and exercise `take`, `or`, count and existence. For joins, reuse the same key in both tenants and duplicate a matching row.
- **Compare with the reference.** Add the database to the generated query comparisons in `integration/tests/algebra.rs`. Exercise nulls, stable ties, windows, guarded arithmetic and error cases. Verify the deployed engine/version explicitly. A skipped live test supplies no evidence for that configuration.
- **Record the result.** Add verified capabilities and refusals to the [provider matrix](PROVIDERS.md#conformance-matrix) and known verification gaps to the roadmap. When a new semantic capability is introduced, give the kit a case that a deliberately broken implementation fails.

Run these adapter suites from the repository root.

```sh
cargo test --locked -p linqr-sqlite --test provider
cargo test --locked -p linqr-sqlx --test live_pg -- --include-ignored
cargo test --locked -p linqr-mongodb --test live -- --include-ignored
```

The second and third commands include reachability checks (`LINQR_TEST_POSTGRES_URI` / `127.0.0.1:5432` for PostgreSQL, `LINQR_TEST_MONGODB_URI` / `127.0.0.1:27017` for MongoDB).

[Generated comparisons](../integration/tests/algebra.rs) · [Capability matrix](PROVIDERS.md#conformance-matrix) · [Verification gaps](ROADMAP.md#known-verification-gaps) · [Workspace verification commands](../AGENTS.md#before-you-finish)
