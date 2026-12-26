# Changelog

## 0.3.0

- SQLite history can now add trailing nullable columns on a writable reopen.
  Use [`open_history_with_policy` with `HistorySchemaPolicy::AdditiveNullable`](adapters/linqr-sqlite/README.md#add-optional-fields-to-an-existing-log).
  Older rows decode new fields as `None`. Schema changes and retention roll
  back together if the open fails. Existing open methods still require an exact match.
- The [README](README.md) and crate guide start with typed Rust queries on a
  vector and SQLite, then cover live updates, files and bounded history.
  A separate section covers untrusted input, proofs and federation.
