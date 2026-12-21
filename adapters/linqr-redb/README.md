# linqr-redb

Pure-Rust embedded key-value adapter for [LinqR](https://github.com/sylin-org/LinqR) backed by [`redb`](https://docs.rs/redb):

- **Single-file persistence & in-memory mode:** Open a single `.redb` file on disk (`Redb::open(path)`) or run purely in memory (`Redb::in_memory()`) with zero C/C++ build dependencies and `#![forbid(unsafe_code)]`.
- **Order-preserving key pushdown:** Uses [`linqr_store::kv`] to push leading infallible primary and composite `#[linqr(key)]` predicates directly into B-tree `PointGet`, `MultiPointGet`, and lexicographic `KeyRange` scans without decoding out-of-range keys.
- **Full conformance:** Certified against `linqr-conformance` (all 43 capabilities) and composable across engines via `.seam()`.

```rust
use linqr::prelude::*;
use linqr_redb::Redb;

#[derive(Queryable, Debug, PartialEq)]
struct Session {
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
        .select(|s| s.user)
        .run()?;
    assert_eq!(active_users, vec!["ada", "linus"]);
    Ok(())
}
```
