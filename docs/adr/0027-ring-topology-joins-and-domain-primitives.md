# ADR 0027: Ring-shaped storage topologies, core stream joins, and business-rule primitives

> [Current API](../QUICKSHEET.md) · Use `query.all()?` for a list, `query.exactly(1)?` to check the count, and `query.rows()` for a cursor. Async sources take `.await?` on the answer.
>
> The decision below retains its original terminology.

## Status

Accepted.

## Context

Following Epic 06 ([ADR 0026](0026-unified-aggregates-and-group-pushdown.md)), single-source
queries enjoy a complete, capability-aligned algebra (`query`, `order_by`, `skip`, `take`,
`select`, `group_by`, unified `AggregateSource`, `watch`, `paging`, and `linqr-guard`) certified
against 29 conformance capabilities and 7 sabotage mutants.

Evaluating the workspace as a whole exposed five connected pre-1.0 structural seams:

1. **Joins live outside the plan and storage pipeline.** `linqr::join` (`JoinTree`, `JoinBackend`)
   terminates only in `.sum(..)` (plus left-preserving `.with(..)` / `.without(..)` filters) and
   runs only on `Vec` and `MongoDB`. A caller cannot join two `Vec`s (or database tables) and
   project the joined rows into `.group_by(..)`, `.aggregate(..)`, `.order_by(..)`, `.paging()`, or
   `linqr-guard`. Worse, `linqr-mongodb/src/join.rs` consumes `JoinTree` directly from `core/`,
   bypassing `linqr-storage`, `PhysicalTemplate`, and `ArtifactCache` memoization, while relational
   engines (`linqr-relational`, `linqr-sqlite`, `linqr-sqlx`) have no join or `EXISTS` lowering at
   all.
2. **Asymmetric paradigm layering (`linqr-relational` exists, `linqr-document` does not).**
   Relational adapters (`linqr-sqlite` at 1.8k LOC and `linqr-sqlx` at 476 LOC) stay lean because
   `storage/linqr-relational` owns SQL flattening, dialect chunks, parameter recipes, and `GROUP BY`
   lowering. By contrast, `linqr-mongodb` (4.2k LOC) and `linqr-jsondoc` (1.1k LOC) independently
   lower dotted paths, two-valued null guards, declaration-order enum ranks, `$group`, and parameter
   holes. Future paradigms (vector engines such as Weaviate or Qdrant; columnar engines such as
   Arrow or DuckDB) need an explicit topology ring between `linqr-storage` and concrete drivers.
3. **PostgreSQL stops short of live TCK certification and checked sums.** `linqr-relational` and
   `linqr-sqlx` compile and bind PostgreSQL queries, yet refuse `AggregateOp::Sum` outside
   `SqliteChecked` and lack a live `linqr_conformance::certify` suite against a real PostgreSQL
   server.
4. **Minor sync/async terminal asymmetry and `Guarded` aggregate gap.** Synchronous
   `MongoCollection` exposes sync `.to_vec()?` and `.aggregate(..)?` alongside async-shaped
   `.count().await?` / `.exists().await?`, and `Guarded<S, Ctx>` requires a separate
   `Guard::check_aggregate` call for whole-query `.sum(..)` / `.aggregate(..)`.
5. **Missing domain primitives for business rules.** Financial and operational rules require exact
   base-10 fixed-point `Decimal` arithmetic (where `f64` rounding is unacceptable and raw `i64`
   cents lose scale safety), substring `.contains(..)`, and projected `.distinct()`.

## Decision

### 1. Four-ring topology architecture

Organize query representation, lowering, paradigm shaping, and driver execution into four strict
concentric rings with one-way dependencies:

- **Ring 0 — Core (`core/linqr`, `core/linqr-macros`):** Pure logical intent (`Plan`, `Filter`,
  projected `Join`, semi-join `with`/`without`, `Group`, `Distinct`, `Decimal`, `Contains`),
  dual-frontend capture, and in-memory bitmask/hash execution. Zero storage, wire, table, or
  document concepts; zero runtime dependencies beyond `linqr-macros`.
- **Ring 1 — Storage (`storage/linqr-storage`, `storage/linqr-conformance`):** Topology-agnostic
  physical lowering (`PhysicalTemplate` extended with multi-relation join inputs, semi-join
  predicates, `GroupSegment`s, and `Distinct` barriers), value-free `ArtifactCache` memoization,
  `StorageError`, and `certify`. No Ring 3 adapter translates a `core` join or plan without passing
  through Ring 1.
- **Ring 2 — Topology Shapers (`storage/linqr-{topology}`):** Engine-agnostic paradigm crates that
  translate `PhysicalTemplate` into topology-native intermediate structures and collaborate with
  `ArtifactCache`:
  - `storage/linqr-relational`: flattened column paths, `#[relational(..)]` notes, `SqlChunk` and
    `BindRecipe`, SQL `INNER JOIN`, `EXISTS` / `NOT EXISTS`, `SELECT DISTINCT`, `GROUP BY`,
    `COUNT(*) OVER ()`, and pure-SQL checked PostgreSQL `NUMERIC` window sums.
  - `storage/linqr-document` (**new crate**): dotted nested paths, `#[document(..)]` notes when
    needed, two-valued null-guarded expression trees, declaration-order enum ranking, correlated
    `$lookup` joins and `with`/`without` semi-joins, `$group`, distinct `$group`, and value-free
    document pipeline templates with parameter slots. Consumed by both `linqr-jsondoc` and
    `linqr-mongodb` (while `linqr-jsondoc` retains its independent JSON interpreter as a reference
    oracle).
  - Future paradigms (`linqr-vector` for similarity/hybrid engines; `linqr-columnar` for
    Arrow/DuckDB) slot into Ring 2 without touching Ring 0 or Ring 1.
- **Ring 3 — Engine Adapters (`adapters/linqr-{engine}`):** Thin engine bindings owning wire value
  conversion, driver I/O, concrete `Refusal` types, and `linqr_conformance::certify` verification.

### 2. Core joins and relationship filters as stream producers

Model joins with the same capability-based split established for `group_by` in
[ADR 0026](0026-unified-aggregates-and-group-pushdown.md):

- **Projected equijoins (`.join(rhs.on(|a, b| ..)).select(|a, b| ..)`):** Joining up to four
  relations on non-null compatible equality keys (with optional multi-binding `.query(..)` filters)
  and projecting into a `Queryable` output `Out` (scalar, tuple up to arity 6, or
  `#[derive(Projection)]` struct) produces a typed stream over `Out` that composes directly into
  `.query(..)`, `.group_by(..)`, `.aggregate(..)` / `AggregateSource`, `.order_by(..)`,
  `.skip(..).take(..)`, `.distinct()`, `.count()`, `.exists()`, `.watch()`, `.paging()`, and
  `linqr-guard` checks across every joined input schema.
- **Zero-copy in-memory joined pairs (`MemSource`):** Local collections can both project joined rows
  into downstream grouping/summaries and materialize borrowed reference tuples (`(&A, &B)`) without
  copying entities; reference-retaining join outputs stay compile-time restricted to `MemSource`.
- **Relationship filters (`.with(..)` / `.without(..)`):** Lower as `PhysicalSemiJoin` stages inside
  `Plan` / `Query` and execute across `MemSource` (indexed hash probe), `linqr-relational` (`EXISTS`
  / `NOT EXISTS` on SQLite and PostgreSQL), and `linqr-document` (`$lookup` + `$match` on JsonDoc
  and MongoDB).
- **Streaming refusal (`linqr-stream::Feed`):** Refuses unbounded joins and semi-joins upfront with
  `FeedError::UnsupportedJoin` before polling upstream.
- **Scope and window isolation:** Each joined or semi-joined input seals and lowers its own
  mandatory row scope (`Scoped*`) and pre-join filters/windows independently before matching.

### 3. Business-rule domain primitives: `Decimal`, `.contains(..)`, and `.distinct()`

- **`linqr::Decimal` (`ColType::Decimal`, `Scalar::Decimal`):**
  - Implemented natively in `linqr::value` with zero external crates: exact base-10 fixed-point
    `(i128, u8)` (scale `0..=28`) normalized on construction so trailing fractional zeros and `-0`
    collapse (`12.50 == 12.5`, `-0.00 == 0`), giving `Scalar::Decimal` total numerical ordering and
    hash consistency.
  - Optional off-by-default `rust_decimal` Cargo feature on `linqr` implements `Field` and
    `ColumnType` for `rust_decimal::Decimal` (matching `uuid`, `chrono`, and `time`).
  - Supports equality, ordered comparisons, `is_in`, `between`, checked `+`, `-`, `*`, `/`
    (`EvalError::ArithmeticOverflow` / `DivisionByZero`), and `sum`, `min`, `max`, `avg`, and
    `group_by` across unadorned closures, `q!`, `#[rules]`, SQLite (canonical encoding +
    deterministic checked decimal UDFs on `SqliteStore`), PostgreSQL (`NUMERIC`), JsonDoc, and
    MongoDB (BSON `Decimal128`).
- **String `.contains(needle)`:**
  - Lowered to `ExprNode::Contains` across both frontends and `#[rules]`; translated via `INSTR` in
    SQLite (with embedded-NUL value check), `STRPOS` in PostgreSQL, `$indexOfBytes` in
    `linqr-document` / MongoDB, and UTF-8 substring search in `linqr` / `JsonDoc`.
- **`.distinct()` stage:**
  - `LogicalStage::Distinct` deduplicates output rows using two-valued `Scalar` equality (`None ==
    None`, `-0.0 == 0.0`, declaration-ranked enums); translated to `SELECT DISTINCT` in
    `linqr-relational` and all-slot `$group` in `linqr-document`, and refused upfront with
    `FeedError::UnsupportedDistinct` on `Feed`.

### 4. Golden terminal symmetry, in-flow `Guarded` aggregates, and live Postgres certification

- **Pure sync vs. pure async handles:** Synchronous handles (`Vec`, slices, `Scoped<S>`,
  `JsonDocStore`, `MongoCollection`) expose synchronous terminals everywhere (`.count()?`,
  `.exists()?`, `.at_least(n)?`, `.is_unique()?`, `.to_vec()?`, `.aggregate(..)?`); asynchronous
  handles (`AsyncSqliteDb`, `AsyncMongoCollection`, `AsyncJsonDocDb`, `Feed`, and `AsyncPgDb` /
  `Sqlx`) expose `.await?` terminals everywhere.
- **In-flow `Guarded` `AggregateSource`:** `Guarded<'g, S, Ctx>` implements `AggregateSource` so
  `.guarded(&guard, &ctx).sum(..)` / `.aggregate(..)` checks `Guard` permissions and fires
  `on_access` audit hooks directly inside the pipeline.
- **Full live adapter conformance:** Implement pure-SQL checked `NUMERIC` window sums in
  `linqr-relational` (`RelationalDialect::Postgres`) and certify a live PostgreSQL target in
  `linqr-sqlx` (`LINQR_TEST_POSTGRES_URI` / `127.0.0.1:5432`, provisioned locally via Docker) alongside
  `linqr-sqlite`, `linqr-jsondoc`, and live `linqr-mongodb` across all conformance capabilities and
  sabotage mutants.

## Consequences

- `adapters/linqr-mongodb/src/join.rs` and duplicated expression/pipeline lowering across
  `linqr-mongodb` and `linqr-jsondoc` are ablated in favor of Ring 1 join lowering and Ring 2
  `storage/linqr-document`, substantially reducing `linqr-mongodb`'s footprint while caching joined
  and semi-joined artifacts in `ArtifactCache`.
- Callers can join collections or database tables and continue seamlessly into `group_by`,
  `aggregate`, `order_by`, `distinct`, `watch`, `paging`, and `Guard` using one golden API surface.
- `linqr-conformance` expands with capabilities and sabotage mutants for projected joins,
  `with`/`without` semi-joins, `Decimal` column & checked arithmetic, `StringContains`, and
  `Distinct`, certified across SQLite, PostgreSQL, JsonDoc, and MongoDB.
