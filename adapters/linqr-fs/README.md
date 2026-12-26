# linqr-fs

Query directory entries with [`linqr`](https://crates.io/crates/linqr) and follow files that enter or leave a selection.

```sh
cargo add linqr linqr-fs
```

Minimum supported Rust version: `1.91` (required by `notify`; depends on `tokio` for live change streams).

One plan drives both synchronous directory scans and live subscriptions backed by `notify`. A live subscription starts empty, reports existing matches as additions, and then tracks filesystem changes without polling. Paths are UTF-8, relative to the root, and separated by `/`. Traversal never intentionally follows symbolic links.

The walk classifies each path before opening a directory by name. If another process swaps a directory for a symlink between those two steps, the walk lists the link target (keeping paths reported under the root), so query trees writable only by trusted processes when containment is required.

`modified_ns` is `None` for timestamps outside 1677 to 2262 (the `i64` nanosecond range); those files are still listed.

## Example

```rust
use linqr_fs::prelude::*;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (files, bytes) = fs.files("src").query(|f| f.matches("**/*.rs"))
        .aggregate(|f| (f.count(), f.size.sum()))?;
    println!("{files} Rust files, {bytes} bytes");
    Ok(())
}
```

The prelude includes `FileChanges`. Call `fs.files(root).changes()` to
receive existing matches as additions and then follow filesystem events.
You can import `linqr_stream::Changes` alongside it.

## Follow one file

Subscribe before reading the initial contents. `PathSignals` watches the
existing parent directory non-recursively, so the file may be absent or
replaced by rename. Re-read on each signal. Bursts coalesce into one pending
signal and watcher errors request a rescan. Drop the stream to unsubscribe.

```rust
use linqr_fs::prelude::*;

let dir = tempfile::tempdir()?;
let changes: PathSignals = fs.file_signals(dir.path().join("settings.json"))?;
drop(changes);
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Documentation

[API docs](https://docs.rs/linqr-fs) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) · [Worked examples](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md#16-which-rust-files-change)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
