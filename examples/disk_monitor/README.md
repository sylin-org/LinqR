# Disk monitor

[From five numbers to a live monitor](../../docs/wiki/From-five-numbers-to-a-live-monitor.md) follows one question through a vector, SQLite and a stream of reports. Which writable volumes have less than 1 GiB free?

Run the [program](src/main.rs) from the repository root. Check `rust-version` in [Cargo.toml](Cargo.toml) for the minimum Rust version.

```sh
cargo run --locked --manifest-path examples/disk_monitor/Cargo.toml
```

The numbers in the output match the steps in the tour. The program checks each answer as it goes. It uses sample readings and an in-memory database. In step 15 it writes to a temporary log file and waits up to ten seconds for a filesystem notification.

Watch steps 16 and 17. One volume recovers just as another fills up. If you were following only the count, would you notice?
