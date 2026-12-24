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
    // `fs` is imported by `linqr_fs::prelude::*`. Inventory reads start at the terminal.
    let rust = fs.files("src").matching("**/*.rs").plan();

    let files = rust.on(&fs.files("src")).count()?;
    let bytes = rust.on(&fs.files("src")).sum(|f| f.size)?;
    println!("{files} Rust files, {bytes} bytes");
    Ok(())
}
```

The prelude includes `FileChanges`. Call `fs.files(root).changes()` to
receive existing matches as additions and then follow filesystem events.
You can import `linqr_stream::Changes` alongside it.

## Documentation

[API docs](https://docs.rs/linqr-fs) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) · [Worked examples](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md#16-which-rust-files-change)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
