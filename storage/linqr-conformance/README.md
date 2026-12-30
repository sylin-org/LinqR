# linqr-conformance

Check a [LinqR](https://github.com/sylin-org/LinqR) database adapter against
the same [capabilities](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#conformance-matrix)
as the built-in adapters. The suite checks answers, cursor behavior and
mandatory row restrictions. It also introduces deliberate faults to make
sure the tests catch them.

## Certifying an out-of-tree adapter

Add `linqr-conformance` as a dev dependency from the same release or
checkout as your adapter's `linqr` and `linqr-store`.

For a synchronous driver, implement `StoreFixture` and call `certify(&fixture)`.
The [JSON document test](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-jsondoc/tests/conformance.rs)
shows how to seed the store and check the report's `verified_capabilities`.

For an async driver, implement `AsyncStoreFixture` and call
`certify_async(&fixture)` outside the runtime, as in the
[PostgreSQL test](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-sqlx/tests/live_pg.rs).
