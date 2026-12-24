# Artifact watch example

This example polls a build API once and fans matching release artifacts out to two teams: signing (unsigned releases) and storage (releases over 100 MB). An artifact such as `desktop.zip` that matches both rules triggers both handlers from a single fetch.

## Running with a single subscription

Run from the repository root to start the bundled [local HTTP server](src/demo.rs) and poll five artifacts (no API key required):

```sh
cargo run --locked --manifest-path examples/artifact_watch/Cargo.toml -- --signing-only
```

Sample output between polls:

```text
Polling after ID 1
Received cli.zip
Signing: cli.zip is unsigned
Polling after ID 2
```

`poll_artifacts` returns a lazy stream so the first HTTP request does not fire until the query starts reading:

```rust
let incoming = poll_artifacts(client, url, delay);
```

In `--signing-only` mode, the query filters for unsigned releases and hands each match to `check_signature`:

```rust
let releases = Feed::new(incoming).query(|a| a.release);
let unsigned = Artifact::rule(|a| !a.signed);

releases.query(unsigned.test()).rows().try_for_each(check_signature).await?;
```

Inside the [poller](src/main.rs), `stream!` decodes each JSON page into `Artifact` values and yields unseen IDs one at a time:

```rust
for artifact in page {
    if artifact.id <= after {
        continue;
    }
    after = artifact.id;
    yield artifact;
}
```

Drafts are skipped by the filter, unsigned releases go to `check_signature`, and the poller waits for each handler to finish before yielding the next item.

## Routing to both teams

Run without `--signing-only` to enable both subscriptions:

```sh
cargo run --locked --manifest-path examples/artifact_watch/Cargo.toml
```

Using `Router` from `linqr`'s `router` feature, both rules subscribe to the same `releases` stream:

```rust
let mut checks = Router::new();
let signing = checks.subscribe(unsigned)?;
let storage = checks.subscribe(Artifact::rule(|a| a.size_mb > 100))?;

let mut rows = releases.rows();
while let Some(artifact) = rows.next().await? {
    let matches = checks.route(&artifact)?;
    if matches.contains(&storage) {
        check_size(&artifact);
    }
    if matches.contains(&signing) {
        check_signature(artifact).await?;
    }
}
```

The `releases` query filters out drafts, `checks.route(&artifact)` returns every matching subscription ID, and the two `if` blocks let both handlers run on the same artifact:

| Artifact | Release | Signed | Size | Notified |
| --- | --- | --- | ---: | --- |
| `draft.zip` | No | No | 150 MB | Neither team |
| `cli.zip` | Yes | No | 12 MB | Signing |
| `assets.zip` | Yes | Yes | 140 MB | Storage |
| `desktop.zip` | Yes | No | 180 MB | Both teams |
| `docs.zip` | Yes | Yes | 100 MB | Neither team |

```text
Polling after ID 3
Received desktop.zip
Storage: desktop.zip is 180 MB
Signing: desktop.zip is unsigned
Polling after ID 4
```

Both handlers run sequentially in the loop (a slow handler applies backpressure to the poller).

## Polling an external endpoint

Pass an endpoint URL instead of using the demo server (Ctrl+C to stop):

```sh
cargo run --locked --manifest-path examples/artifact_watch/Cargo.toml -- https://builds.example.com/artifacts
```

The first request appends `?after=0` and expects a JSON array with positive, ascending IDs (an empty array means no new artifacts):

```json
[
  {"id": 1, "name": "cli.zip", "release": true, "signed": false, "size_mb": 12},
  {"id": 2, "name": "desktop.zip", "release": true, "signed": false, "size_mb": 180}
]
```

The next request uses `?after=2`, pausing five seconds after processing each response. Failed requests or invalid responses log an error and retry from the same in-memory cursor. Already-seen IDs are skipped (restarting resets the cursor to 0); for sources that edit existing rows, see [keyed snapshot reconciliation](../review_queue/src/main.rs).
