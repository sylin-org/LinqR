# LinqR `0.3.0` Intent & History Evolution — Work Packages

> Baseline: `E:\repo\github\sylin-org\LinqR` (`dev` @ `63866c2`).

---

## `WP-L1` — Additive Schema Evolution for `linqr-sqlite` Managed History

- **Tier:** Mid
- **Read First:**
  - `adapters/linqr-sqlite/src/history.rs`
  - `adapters/linqr-sqlite/src/lib.rs`
  - `adapters/linqr-sqlite/README.md`

### Design Contract
1. Keep existing `HistoryTable::open` / `HistoryTable::open_readonly` behavior strictly fail-closed by default (exact schema match).
2. Add a clean, explicit opt-in evolution entry point—e.g. `HistoryTable::open_or_evolve(driver, name, retention)` (or `HistorySchemaPolicy::Strict | AdditiveNullable`)—that:
   - Opens/creates the table inside a transaction.
   - Verifies `_linqr_seq` (rowid alias PK), zero unique indexes, and every existing column matches the prefix of `T::schema()` in exact name, SQLite type, and nullability.
   - If `T::schema()` has additional trailing **nullable** columns not yet present in the SQLite table, executes `ALTER TABLE <quoted> ADD COLUMN <col> <ty>` atomically inside the same transaction, then enforces retention trim.
   - Fails closed (`StorageError::unsupported(SqliteRefusal::History(...))`) on ANY non-additive change: missing/reordered/renamed existing column, type mismatch, nullability mismatch, newly added **non-nullable** column, extra unknown column in DB, or unique index.
   - Read-only open (`open_readonly`) NEVER executes `ALTER TABLE`.
3. Add comprehensive tests in `adapters/linqr-sqlite`:
   - Existing rows survive additive nullable column evolution (old rows decode `None` for the new column; new appended rows populate `Some(...)`; retention trim still works).
   - Non-nullable new column fails closed and leaves existing table intact.
   - Column type change, nullability tightening, and reordered columns fail closed.
   - Read-only open on an older schema fails closed without mutating the file.
4. Document additive evolution clearly in `adapters/linqr-sqlite/README.md`.

### Verification Commands
```powershell
cargo test -p linqr-sqlite
cargo clippy -p linqr-sqlite --all-targets -- -D warnings
```

---

## `WP-L2` — 80 / 15 / 5 Front Door & `0.3.0` Release Prep

- **Tier:** Mid
- **Depends On:** `WP-L1`
- **Read First:**
  - `README.md`, `core/linqr/src/lib.rs`, `Cargo.toml`, `CHANGELOG.md` (if present), `docs/tests/`
  - `docs/wiki/From-five-numbers-to-a-live-monitor.md`

### Design Contract
1. **Restructure `README.md` and `core/linqr/src/lib.rs` around the 80 / 15 / 5 progressive disclosure curve:**
   - **Section 1 (80% — Typed Rust Queries):** Lead with the simplest, zero-ceremony value: `#[derive(Queryable)]`, `.query(...)`, reusable `Rule`, `order_by`, `group_by`, `aggregate` over a `Vec` and SQLite. Keep **zero** governance/security/wire nouns (`Permit`, `Guard`, `Veil`, `Questions`, `WireLimits`, `KeyedSnapshot`) in this section!
   - **Section 2 (15% — Live Streams, Files & Bounded History):** Show that the exact same query follows live changes (`linqr-stream`, `linqr-fs`) and retains bounded history (`linqr-sqlite`, including additive evolution).
   - **Section 3 (5% — Untrusted Callers, Proofs & Federation — "When You Need It"):** Present one crisp, non-intimidating gateway section introducing `Permit` / `Guard` / `Veil`, `linqr-wire` (JSON/MCP schemas + `federated::merge_responses`), `linqr-codec` (shell grammar), `verify` proofs, and `linqr-tracing`, linking straight to each adapter README and `Case-study-S2.md`.
   - Keep prose direct, concrete, and human (no AI filler). Keep every checked snippet in `docs/tests` compiling and passing!
2. **Version Bump to `0.3.0`:**
   - Update `[workspace.package].version` and internal `[workspace.dependencies]` pins in root `Cargo.toml` (and any member `Cargo.toml` with explicit versions) from `0.2.0` → `0.3.0`.
   - Update `CHANGELOG.md` (or create a crisp `0.3.0` release section if absent) summarizing the `0.3.0` capabilities cleanly.
   - Verify `cargo tree -p linqr -e normal` is unchanged (`linqr-macros` only).

### Verification Commands
```powershell
cargo tree -p linqr -e normal
cargo test --workspace
cargo test --workspace --doc
cargo clippy --workspace --all-targets -- -D warnings
cargo package -p linqr --allow-dirty --no-verify
```

---

## `Gate-L1` — Coordinator Audit
- **Checks:** Pure `core/linqr` dep tree, `linqr-sqlite` additive evolution tests + fail-closed cases, 80/15/5 README & crate docs readability + all doctests/checked examples green, clean `0.3.0` version bump across workspace, strict Clippy 0 warnings. Ready to commit & tag `v0.3.0`.
