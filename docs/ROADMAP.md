# Roadmap

Engineering items for the next phase. Each one comes from a measurement or a workaround in the
current code. Nothing here is implemented.

## 1. Typed IR arena

Replace the untyped node list with `TypedNode { ty: ValueType, op: ExprNode }`.

Today a driver that needs an expression's type re-derives it. Both compilers call
`PhysicalTemplate::sym_variants`, which walks a subtree (field, parameter kind, `Coalesce`,
`CaseWhen`) to decide whether a sort key or comparison operand is an enum and must be ranked.
Nullability is inferred the same way. A type on every node removes the walk, makes the rule
uniform across providers, and lets lowering reject an ill-typed tree once.

Done when: `sym_variants` is gone, both providers read `ty`, and the conformance results are
unchanged.

## 2. One-probe fast path for `Val<T>` sort keys

An unadorned `order_by` closure is run once per static state so that native `bool` and enum
fields can be sort keys. For a key made only of `Val<T>` columns that work is wasted: capture of
a three-key ordering was measured at about 6 µs with enumeration and about 0.8 µs with a
single run, back to back on one machine.

Detect on the first probe that every slot is a non-branching `Val<T>` expression and stop there.
Keep full enumeration for `bool` keys, enum keys and conditional keys.

Done when: the `order_by, 3 keys` benchmark returns to about 0.8 µs and the property tests pass.

## 3. Schema and frontend polish

- `const` static schema slices in place of the schema built on first use.
- `Option<Nested>`: null-propagating paths for an optional nested struct.
- Sort tuples wider than three keys.
- A sealed `#[diagnostic::on_unimplemented]` message for an invalid `.select()` slot in an
  unadorned closure, which is reported today against `QueryableEnum`.
- `len()` and `chars().count()` in `q!`.

## 4. Rich collections and networked providers

- Quantifiers over nested collections: `.any(..)` and `.all(..)`.
- A live Postgres provider (`tokio-postgres`), including `pgvector` operators.
- A live MongoDB provider. Computed and enum-rank sort keys need a synthetic
  `$addFields` + `$sort` + `$unset` sequence, because `$sort` accepts field paths only.

Each provider is certified with `linqr-conformance` and added to the property tests before it
is listed in the README.

## 5. Horizon

- Wire codecs for plans.
- Cryptographic query permits.

Both depend on a stable, typed plan format (item 1) and are not scheduled.

## Known verification gaps

Recorded so they are not mistaken for verified behavior.

- **Arithmetic limits in SQL.** The reference evaluators and the document provider use checked
  `i64` arithmetic. `linqr-sqlite` emits plain SQL operators; overflow and division by zero have
  not been compared with the reference. Generated test values stay far from the limits.
- **Real document stores.** The document pipeline has run only in the in-process interpreter.
- **`serde` renames.** The document provider assumes field names equal schema paths.
- **Index use.** The `CASE` rank used to order enums in SQLite is not measured against an index.
- **Unique combinations.** Sort normalization knows the single-column key only.
