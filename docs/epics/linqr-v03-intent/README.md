# LinqR `0.3.0` — 80/15/5 Intent Front Door & Additive History Evolution

> **Target Repo:** `E:\repo\github\sylin-org\LinqR` (branch `dev`, baseline `63866c2`)
> **Isolation Rule:** Do **NOT** modify `E:\repo\github\sylin-org\koi` or `E:\repo\github\sylin-org\s2`.

## Objective

Prepare LinqR for a clean `v0.3.0` release with two focused upgrades:
1. **Unattended durability in `linqr-sqlite` history:** Support safe, opt-in additive schema evolution (new nullable columns) so unattended downstream daemons upgrading across versions don't hard-fail on existing history databases.
2. **80 / 15 / 5 progressive front door:** Reorganize `README.md` and `core/linqr/src/lib.rs` so 80% of developers get immediate typed-LINQ value without tripping over 5% multi-tenant governance jargon (`Permit`, `Guard`, `Veil`, `Questions`, `WireLimits`) on page one—then bump workspace versions cleanly to `0.3.0`.

## Non-Negotiable Invariants

1. **Core purity:** `cargo tree -p linqr -e normal` MUST remain unchanged (`linqr-macros` as the sole direct dependency of `core/linqr`). Do NOT add runtime, storage, or wire dependencies to `core/linqr`.
2. **Zero `unsafe`:** Workspace `#![forbid(unsafe_code)]` stays intact everywhere.
3. **Fail-closed safety in `linqr-sqlite`:** Additive evolution MUST ONLY allow appending new **nullable** columns via `ALTER TABLE ... ADD COLUMN ...` inside a transaction. Removed columns, type changes, nullability tightening, non-nullable additions, unique indexes, or `_linqr_seq` changes MUST still fail closed! Read-only opens MUST NEVER mutate the database.
4. **Checked docs stay green:** Every checked code snippet in `README.md`, `core/linqr/src/lib.rs`, and `docs/tests` MUST compile and pass under `cargo test`.
5. **No commits or tags:** Stop at `Gate-L1` for Coordinator audit before committing/tagging `v0.3.0`.

## Sensible Leeway

Handle safe adjacent housekeeping (updating `docs/tests`, `Cargo.lock`, `CHANGELOG.md`, relative doc links, doctest markers) without pausing, and note it in `LEDGER.md`. Pause ONLY for genuine core-purity, safety, or breaking-API questions.
