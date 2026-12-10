# ADR 0012: Storage concerns are declared by whoever handles them

## Status

Accepted. Implemented.

## Context

The entity contract carried a table name: `Queryable::TABLE`, `Schema::table`, a
`#[linqr(table = "..")]` attribute, and a rule in the derive that turned `UserAccount` into
`user_accounts`. Each column also carried a flattened name (`meta_priority`).

Both are relational decisions. A table name means nothing to an in-memory query, and the
document adapters never read it. The core is about the shape of a query, and an entity declares
a type ([ADR 0009](0009-core-and-adapters.md)).

Removing them from the core is not enough: an application still needs to say that `Person` is
stored in `people`. The question is who owns that statement.

## Decision

1. **A schema describes the type.** It holds the type's name (`Schema::entity`,
   `Queryable::NAME`), and for each leaf its path, value kind and nullability, plus the unique
   key. It holds no table, collection or column name.

2. **A concern is declared in the namespace of whoever handles it.** A table is a relational
   concept, so it is written `#[relational(table = "people")]`, and a column
   `#[relational(column = "full_name")]`. The attribute comes from `linqr-relational`. Reading
   an entity, the attribute's name says who acts on it; `#[linqr(..)]` is for the core alone.

3. **`linqr-relational` holds what relational adapters share.** It sits in `storage/` and
   depends on `linqr` only. It defines the default naming rule and the attribute, and exposes
   `table_name` and `column_name`. `linqr-sqlite` names everything through it.

4. **The core carries notes it does not read.** A schema and each column have a list of
   `Note { owner, key, value }`. An adapter family's attribute macro validates its arguments and
   rewrites itself into `#[linqr(note("relational", "table", "people"))]`; the derive copies
   that into the schema. This is the only channel: the core gains no knowledge of tables, and an
   adapter needs no second derive and no trait on the entity.

5. **Every adapter still runs a bare entity.** The attribute is optional. Without it the
   default rule applies.

6. **The key stays in the core.** Which field identifies a row is a fact about the type: the
   core uses it to decide whether a sort is total. That SQLite also makes it the primary key is
   that adapter's choice.

## Alternatives rejected

- **A second derive** (`#[derive(Queryable, Relational)]`). A generic adapter cannot ask whether
  a type implements an optional trait, so every entity would need the derive to be stored at all.
- **The core's derive registering the attribute names.** It would have to list every adapter
  family, which is the dependency the tiers forbid.
- **A name given only when a store is opened.** It keeps the entity bare and is still wanted
  for one type stored under two names (roadmap), but it puts a fact about the model in
  wiring code and repeats it wherever a store is opened.

## Consequences

- The attribute is a macro, so it must stand above `#[derive(Queryable)]`; below it, it is a
  compile error that says so. Names are checked at compile time to be plain identifiers,
  because they are spliced into SQL.
- A field option applies to one column. On a nested struct it is a compile error.
- `linqr-relational` holds naming only. SQL rendering stays in `linqr-sqlite` until a second
  relational adapter shows which parts are dialect. The document adapters have the same shared
  ground (paths to nested objects) and no common crate yet.
- Other places where a mechanism shows through the entity, left as they are:
  - `#[linqr(val)]` exists only because of how unadorned closures are captured. It is a frontend
    concern written on the entity; removing it depends on cheaper capture (roadmap, core item 5).
  - `Queryable` carries the capture machinery (`make_proxy_at`, `STATIC_STATES`). It is
    generated and never written by hand, but it makes the trait wider than "a type with fields".
  - The words "column" and "row" are used throughout the core for a field and an entity value.
    They are vocabulary, not behavior.
