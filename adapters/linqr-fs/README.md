# linqr-fs

Query directory entries with [`linqr`](https://crates.io/crates/linqr) and
follow files that enter or leave a selection.

One plan serves a synchronous directory scan and a live subscription backed by
`notify`. A subscription starts empty and reports existing matches as
additions, then follows filesystem changes without polling. Paths are UTF-8,
relative to the root and separated by `/`. Traversal never intentionally
follows a symbolic link.

The walk classifies each path and then opens a directory by name. A process
that can rewrite the tree during a walk can swap a directory for a link between
those two steps, and the walk then lists what the link points to. Entries read
that way keep paths under the root. Query a tree that only trusted processes
can modify when the listing must stay inside it.

`modified_ns` is `None` for a file dated outside the years 1677 to 2262, which
is the range of nanoseconds in an `i64`. Such a file is still listed.

## Example

```rust
use linqr_fs::prelude::*;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // A saved selection. No IO takes place until a query runs.
    let rust = fs.files("src").matching("**/*.rs").plan();

    let files = fs.files("src").apply(&rust).count().run()?;
    let bytes = fs.files("src").apply(&rust).sum(|f| f.size).run()?;
    println!("{files} Rust files, {bytes} bytes");
    Ok(())
}
```

## Documentation

[Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) · [Worked examples](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md)

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
