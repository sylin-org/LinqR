# Roadmap

Engineering items for the next phase. Each one comes from a measurement or a workaround in the
current code. Nothing here is implemented.

## 1. An asynchronous driver contract

`DriverSource` is synchronous and the futures a provider handle returns are already complete.
`linqr-mongodb` therefore uses the driver's blocking API on a helper thread, and awaiting a query
blocks the calling thread for the round trip. Give the contract an asynchronous `fetch` so a
networked provider can use its native async client.

Done when: `linqr-mongodb` awaits the server without blocking a runtime thread, and the SQLite
and document providers are unchanged for callers.

## 2. Cheaper capture for unadorned predicates

A filter closure costs 6 to 30 µs to capture, against 0.3 to 2 µs for `q!`, because every static
state builds a decision diagram. Sort keys and projections that do not branch already skip the
diagram. A predicate cannot use the same test (its result is a `bool` on every run), but states
that record identical comparison sequences could share one sub-diagram.

Done when: the `filter` rows of the benchmark improve and the property tests pass.

## 3. Schema and frontend polish

- `const` static schema slices in place of the schema built on first use.
- `Option<Nested>`: null-propagating paths for an optional nested struct.
- Sort tuples wider than three keys.
- Ordered comparison on `Option` columns in the frontends. The template and all providers already
  define it (a null operand makes it false); only hand-built templates reach it today.
- A sealed `#[diagnostic::on_unimplemented]` message for an invalid `.select()` slot in an
  unadorned closure, which is reported today against `QueryableEnum`.
- Enum proxy fields usable by value in an unadorned closure without `Copy` on the enum, and
  `==` without `PartialEq`. Both work in `q!` today.
- A field-level rename for stored column and document names.
- `len()` and `chars().count()` in `q!`.

## 4. Collections and networked providers

- Quantifiers over nested collections: `.any(..)` and `.all(..)`.
- Owned sources for sets and maps, and `retain_query` for `BTreeSet` and the map types.
- Lazy filtering for in-memory queries without a sort: stages run when the iterator is created.
- A live Postgres provider (`tokio-postgres`), including `pgvector` operators.

Each provider is certified with `linqr-conformance` and added to the property tests before it
is listed in the README.

## 5. Horizon

- Wire codecs for plans.
- Cryptographic query permits.

Both depend on a stable plan format and are not scheduled.

## Known verification gaps

Recorded so they are not mistaken for verified behavior.

- **Arithmetic limits in SQL.** The reference evaluators and the document provider use checked
  `i64` arithmetic. `linqr-sqlite` emits plain SQL operators; overflow and division by zero have
  not been compared with the reference. Generated test values stay far from the limits.
- **Arithmetic overflow in MongoDB.** The server continues in floating point when a 64-bit
  integer overflows. A projected overflow is refused when the row is decoded; one inside a
  predicate is not detected, where the reference reports an error. Division by zero is an error
  on the server. A quotient above 2^53 loses precision, because `$divide` yields a double.
- **MongoDB deployments.** The live suite has run against one standalone `mongod` 9.0.2. Replica
  sets, sharded clusters (where `$sort` and `$match` order guarantees differ), collations other
  than the default, and earlier server versions are untested.
- **MongoDB index use.** Predicates lowered to `$expr`, and enum sort keys ranked through
  `$addFields`, are not measured against an index.
- **MongoDB source order.** A window with no `order_by` sorts by `_id`. That is insertion order
  for `insert_ordered` and only approximately so for driver-generated `ObjectId`s.
- **Table name inference.** The plural rule is `s`, `es` after `s`/`x`/`ch`/`sh`, and `ies` for
  a consonant followed by `y`. Irregular nouns need `#[linqr(table = "..")]`.
- **Index use in SQLite.** The `CASE` rank used to order enums is not measured against an index.
- **Unique combinations.** Sort normalization knows the single-column key only.
