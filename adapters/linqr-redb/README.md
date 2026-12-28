# linqr-redb

Pure-Rust embedded key-value adapter for [`linqr`](https://crates.io/crates/linqr) backed by [`redb`](https://docs.rs/redb) (`#![forbid(unsafe_code)]`, zero C/C++ build dependencies).

```sh
cargo add linqr linqr-redb
```

Minimum supported Rust version: `1.89` (synchronous terminals return a `Result`).

Open a single `.redb` file with `Redb::open(path)` or run in memory with `Redb::in_memory()`. Built on `linqr_store::kv`, it pushes leading infallible primary and composite `#[linqr(key)]` (or default `id`) predicates directly into B-tree `PointGet`, `MultiPointGet`, and lexicographic `KeyRange` scans without decoding out-of-range keys. It passes all 43 capabilities in `linqr-conformance` and composes across engines via explicit cross-source [`locally`](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#joining-different-sources) joins.

Single-table queries pull entries from one read snapshot. A filter followed by `exists()` stops at the first match. Use `.rows()` to stop a flat scan when you drop the cursor. A sort before a limit still consumes the sort input.

An unfiltered count advances entries without opening their values. Scans and joins convert each field when the evaluator requests it. A join holds read guards on its surviving inputs. Forward reads continue from the previous frame and earlier fields rewind to the header. It can skip a large string or vector without constructing it. A malformed length before a requested field still fails the read. `scan_stats().entries_read` counts visited entries, including those whose values stay unopened.

## Example

```rust
use linqr::prelude::*;
use linqr_redb::Redb;

#[derive(Queryable, Debug, PartialEq)]
struct Session {
    #[linqr(key)]
    id: u64,
    user: String,
    active: bool,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = Redb::in_memory()?;
    let sessions = db.table::<Session>();
    db.insert(&[
        Session { id: 1, user: "ada".into(), active: true },
        Session { id: 2, user: "grace".into(), active: false },
        Session { id: 3, user: "linus".into(), active: true },
    ])?;

    let active_users: Vec<String> = sessions
        .query(|s| s.id >= 1 && s.id <= 3 && s.active)
        .order_by(|s| s.id)
        .select(|s| s.user).all()?;
    assert_eq!(active_users, vec!["ada", "linus"]);
    Ok(())
}
```

## Logical schema checks

The reserved `_linqr_schemas` table stores the versioned row layout, value
domains and key order in the same transaction as the bucket. A mismatched or
missing binding fails before a key lookup, count, append or replacement.
`explain()` checks existing buckets and allows missing buckets.
For an untagged native or legacy bucket, independently verify its contents
and key encoding before calling `db.assert_schema::<T>(name)?` once.
An existing descriptor cannot be overwritten by this assertion.
`clear_named` removes the bucket and its binding together.

## Documentation

[API docs](https://docs.rs/linqr-redb) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) · [Conformance matrix](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#conformance-matrix)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
