# One build API, two teams

The signing team wants to hear about unsigned releases. Storage wants
to know about releases over 100 MB. Both teams care about `desktop.zip`.
How many times should we fetch it?

## Start with the signing team

Run this from the repository root. The demo starts a [local HTTP server](src/demo.rs)
and polls it for five artifacts. You don't need an account or an API key.

```sh
cargo run --locked --manifest-path examples/artifact_watch/Cargo.toml -- --signing-only
```

Watch what happens between two requests.

```text
Polling after ID 1
Received cli.zip
Signing: cli.zip is unsigned
Polling after ID 2
```

The application creates a stream with `poll_artifacts`. The first HTTP
request waits until the query starts reading. That gives us time to set
the rule and choose a handler.

```rust
let incoming = poll_artifacts(client, url, delay);
```

Pass that stream to `watch`. Here's the signing team's query.

```rust
let releases = Feed::new(incoming).query(|a| a.release);
let unsigned = Artifact::filter(|a| !a.signed);

releases.apply(&unsigned).rows().try_for_each(check_signature).await?;
```

The [poller](src/main.rs) sends a GET request and decodes the JSON into
`Artifact` values. Here's what happens inside `stream!` for each page
the API returns.

```rust
for artifact in page {
    if artifact.id <= after {
        continue;
    }
    after = artifact.id;
    yield artifact;
}
```

Each `yield` hands one artifact to the query. A draft goes by without a
call. An unsigned release goes straight to `check_signature`. The handler
finishes before the poller continues.

## Now add storage

Run the same program without `--signing-only`.

```sh
cargo run --locked --manifest-path examples/artifact_watch/Cargo.toml
```

Keep `releases` and `unsigned` from the first example. Replace the final
line with two subscriptions and one loop. The `router` feature on `linqr`
provides `Router`.

```rust
let mut checks = Router::new();
let signing = checks.subscribe(unsigned)?;
let storage = checks.subscribe(Artifact::filter(|a| a.size_mb > 100))?;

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

The shared query lets only releases through. The router returns every
matching subscription ID. The two independent `if` statements let both
handlers act on the same artifact.

| Artifact | Release | Signed | Size | Who hears about it? |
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

Both handlers print to the terminal. Replace their bodies with your
application's actions. They run in sequence, so a slow handler delays
the next item. No event bus or separate worker is needed.

## Point it at your API

Pass your endpoint in place of the example URL. Press Ctrl+C to stop.

```sh
cargo run --locked --manifest-path examples/artifact_watch/Cargo.toml -- https://builds.example.com/artifacts
```

The first request adds `?after=0`. Return a JSON array with positive,
increasing IDs in ascending order. An empty array means nothing new.

```json
[
  {"id": 1, "name": "cli.zip", "release": true, "signed": false, "size_mb": 12},
  {"id": 2, "name": "desktop.zip", "release": true, "signed": false, "size_mb": 180}
]
```

The next request uses `?after=2`. The poller waits five seconds after
processing each response. It reacts as soon as a match reaches the
query, so an artifact published between polls waits for the next request.

A failed request or invalid response logs an error and retries with the
same cursor. The cursor lives in memory. IDs already seen are skipped,
including changes to existing IDs. Restarting begins again at zero.
For a source that edits existing rows, [follow changes by key](../review_queue/src/main.rs).
