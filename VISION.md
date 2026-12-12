# Vision

## Thesis

Most application code that touches data says the same few things: which rows, in what order, how
many, which fields, and how they group and combine. That intent is small. The code that carries it is not: query builders,
driver calls, hand-written SQL, document filters and row mapping repeat it once per storage engine,
each with its own rules for nulls, ordering and paging.

LinqR makes the intent a value. A query is a typed, inspectable, immutable plan built from
ordinary Rust, with one defined meaning. Engines are interchangeable consumers of that value.

## The role model is `serde`

`serde` separates what a type is from how a format encodes it. A domain crate derives two traits
and never learns which formats exist; a format crate implements one contract and never learns
which types exist.

LinqR draws the same line for set queries:

- A domain crate depends on `linqr`, derives `Queryable`, and states its queries. It compiles as
  pure Rust, with no database driver and no serialization framework behind it. That one derive
  is the whole declaration: a query library should not ask a type for scaffolding.
- An adapter crate (`linqr-sqlite`, `linqr-mongodb`) builds on the storage layer: compile a
  value-free template into an artifact, bind parameters, execute.
- A conformance crate holds the meaning. An adapter is correct when it agrees with the reference
  evaluator on every case, and the kit must be shown able to fail against it.

## Core, storage and adapters

LinqR is the core, and the core speaks only LinqR: the entity declaration, the frontends, the
plan, its meaning, and execution over standard collections. It holds nothing that exists for
the sake of an engine: no physical plan, no storage error, no stored form of a value, no table
name. It is complete on its own. A crate that never touches a database can use all of it.

The storage layer translates that intent. It turns a plan into something an engine can run,
defines what an adapter must provide, and holds the conformance kit that decides whether an
adapter is right. It names no engine. Where engines of one kind share concepts, such as tables
and columns, a crate for that kind holds them.

Adapters are a plus, and each one owns everything about its engine: how values are stored, what
it refuses, and why. They make the core useful against real engines, and they are how the core
is tested against reality: every engine that disagrees with the reference evaluator either
exposes a gap or confirms the meaning. The adapters in this repository use only what a third
party could use, so they are also the proof that someone else can write one. The measure of the
project is the core, not the number of adapters.

A polyglot application then states a query once and runs it where the data lives: over a slice in
a test, a relational table in one service, a document collection in another.

## Attention is the scarce resource

Code is cheap to produce and expensive to read, review and secure. This matters more when agents
write much of it. A query written as a Rust closure over a struct is short, type-checked, and
carries no mechanism. A reviewer, human or model, reads the predicate and nothing else.

The same property makes plans useful to tools. A plan can be compared, cached by shape, checked
against a policy, restricted by a mandatory scope, or refused, before anything executes. An agent
that composes plans cannot inject SQL, and cannot widen a row scope it was handed.

## Principles

1. **Stateless.** A query reads a set and returns values. Nothing is tracked afterwards.
2. **One meaning.** Plain closures and `q!` supply operands and control flow. Core defines the
   observable values, ordering and failures of each operation once. Lowering preserves those
   requirements across stages. Each execution mechanism honors them or refuses the shape.
   [ADR 0032](docs/adr/0032-semantic-authority.md) and [ADR 0033](docs/adr/0033-thin-adapters.md)
3. **Values in, never text.** Captured values are bound parameters. A compiled artifact holds no
   value, so a cached artifact cannot leak or reuse one.
4. **Honest costs.** A filter after a window is a different query, not an optimization target.
   Nothing is silently fetched and filtered on the client.
5. **Evidence over assertion.** A capability exists when the conformance kit verifies it and a
   sabotaged driver fails it.
6. **Reuse mechanisms.** Aim for the fewest moving parts that fully express the intent. Give
   each responsibility one owner. When two features need the same behavior, both use that
   owner's mechanism. Add a mechanism only for a distinct responsibility, in the layer that
   has the knowledge to fulfill it.
7. **Break and rebuild during pre-release.** Backward compatibility carries no weight in
   design decisions. This applies to public APIs, internal interfaces, adapter contracts
   and storage mappings. Replace a misaligned design across the workspace in one change.
   Update its callers, tests and documentation together. Remove obsolete paths and shims.
8. **One intent, one plan.** A shorthand earns its place when it names a common intent
   and expands to an ordinary query. The field predicate defines the meaning. A row predicate
   may name a natural field, and a source or query may offer the same predicate as a method.
   All spellings preserve the stage position, expression and bound values. A shortcut cannot
   introduce its own evaluator, traversal, cache or subscription. Any optimization must benefit
   the full expression too. [ADR 0029](docs/adr/0029-canonical-predicates-and-filesystem-changes.md)

## Non-goals

- An ORM: no identity map, change tracking, lazy loading, relationships as object graphs,
  migrations or DDL.
- A SQL builder: no engine-specific syntax in user code and no raw-text escape hatch in a plan.
- A query optimizer or execution engine. Providers delegate to the engine they wrap.
- Introspection of arbitrary Rust closures. Capture works for pure closures over the entity's
  proxy; `q!` covers a defined expression grammar.
- A wire format or permit scheme today. Both are possible extensions of a value-semantic plan
  and are listed in the [roadmap](docs/ROADMAP.md), not promised.
