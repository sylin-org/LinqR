# Review queue

Run from the repository root with a local Rust toolchain. Both examples use in-memory tickets.

```sh
cargo run --locked --manifest-path examples/review_queue/Cargo.toml --example follow
cargo test --locked --manifest-path examples/review_queue/Cargo.toml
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

The [federated report](src/federation.rs) binds a console to the current
permit. It requires a complete answer from each trusted in-process shard,
checks the selection, policy epoch and visible numeric sort key, then takes
the top two globally. A network host must authenticate each source and
associate replies with the request before using this pattern.

The [delivery host and its contract test](src/delivery.rs) serialize publication
and revocation. Capture the selection identity before starting a read. Recheck
it when applying the result, including a result already removed from the queue.
After a restart, require a new complete baseline unless the host can prove
continuity. A refresh with unchanged visible values can advance the revision
without sending a batch.
