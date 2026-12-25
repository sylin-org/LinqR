# linqr-conformance

Adapter certification suite (TCK) for [LinqR](https://github.com/sylin-org/LinqR)
database drivers.

`linqr-conformance` runs every semantic capability case (two-valued null logic,
stable multi-key ordering, checked arithmetic, decimals, dates/timestamps/UUIDs,
inner/left joins, correlated semi-joins, grouping, per-group windows, keyset
pagination, sealed scopes, and cursors) against your driver and verifies that
deliberately sabotaged mutant drivers are detected.

## Certifying an out-of-tree adapter

Implement `StoreFixture` (sync) or `AsyncStoreFixture` (async) and call
`linqr_conformance::certify` / `certify_async` inside an integration test:

```rust,ignore
use linqr_conformance::{StoreFixture, certify};

#[test]
fn certifies_my_adapter() {
    let report = certify::<MyFixture>();
    assert!(report.all_passed(), "{report}");
}
```
