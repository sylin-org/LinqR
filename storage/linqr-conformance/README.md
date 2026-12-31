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
The [Parquet test](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-parquet/tests/provider.rs)
shows how to seed the store and check the report's `verified_capabilities`.

For an async driver, implement `AsyncStoreFixture` and call
`certify_async(&fixture)` outside the runtime, as in the
[PostgreSQL test](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-sqlx/tests/live_pg.rs).

## Certifying bounded local completion

If your synchronous driver implements `SplitDriver`, implement
`SplitStoreFixture::seed_split` as in the [JSON document test](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-jsondoc/tests/conformance.rs).
That one method supplies both fixtures. Call `certify(&fixture)` for native
support and `certify_local(&fixture, limit)` for an explicit allowance.
Async drivers use the same `AsyncStoreFixture` for `certify_async` and
`certify_local_async(&fixture, limit)`.

The kit checks the candidate limit, early exit, cancellation, row scopes,
opaque fields and first errors on the same seeded rows. The capability
suite then runs with the requested limit. Keep the reports separate.
`TckReport::local_budget` is `None` for native certification and
`Some(limit)` for budgeted certification.
