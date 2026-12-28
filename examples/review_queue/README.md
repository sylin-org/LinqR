# Review queue

Run from the repository root with a local Rust toolchain. Both examples use in-memory tickets.

```sh
cargo run --locked --manifest-path examples/review_queue/Cargo.toml --example follow
cargo run --locked --manifest-path examples/review_queue/Cargo.toml
```

Start with [follow](examples/follow.rs). A tenant permit supplies the visible
fields for text discovery and governs the subscription. One selection
answers `rows.ask(&selection)?` and supplies edits directly to
`state.advance(&selection.identity(source, epoch), revision, selection.change(before, after)?)?`.
The example checks entries, edits, hidden changes and exits. A missed revision requires a fresh,
complete answer before incremental delivery can resume.

The [full walkthrough](src/main.rs) compares closures, macros, text and JSON,
then exercises running totals, snapshot reconciliation and policy failures.
