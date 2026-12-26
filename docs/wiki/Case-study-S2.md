# How S² queries live systems with LinqR

S² reads processes, services and other system records on Windows, Linux and
FreeBSD. The platform adapter supplies typed rows. LinqR v0.2.0 handles the
query over those rows. Follow one question from a shell to a remote monitor.

## Which processes are running?

```text
s2 processes select id,name
```

The shell codec registers the process schema and column aliases.
`CodecErgonomics` enables analytics, repeated `where` clauses, case-insensitive
string operations and hyphenated enum input. `HotCodecCache::scoped` keys
reuse by syntax scope and policy epoch. A cached decode still needs authorization.

S² checks access to the source before collecting rows. It then compiles the
query with a `Permit` for the caller. Its `Guard` restricts which clauses can
use each column. A `Veil` masks sensitive values in returned rows. For a LAN
caller, a projected `exe_path` is redacted. A predicate on that path fails
because even the presence of a matching process could reveal the value.
The same restrictions shape tool discovery and structured requests over MCP.

## What changed?

The first subscriber starts a sampler. A `Router<T>` shares snapshots at the
same cadence, while each subscription keeps its own permit and projection.
A change to the executable path alone produces no update for the caller
watching `id,name`. Losing a batch requires a fresh baseline. The last
disconnect stops sampling.

For `watch events window 10m at_least 3`, S² feeds arrivals and ticks to a
bounded `Feed::window`. Tests can drive time explicitly. A sustained threshold
needs separate per-key state so one process cannot keep another's timer alive.
For file-backed media, `linqr-fs` signals when to reread a frame. It also
supports an opt-in policy watcher that retains the last valid policy on a bad edit.

## Which names occur most often across hosts?

```text
s2 fleet/all global processes groupby name aggregate count orderby count desc take 10
```

Each peer returns counts by name. `federated::merge_responses` combines
matching groups before sorting and taking ten. A peer reaching the 5,000-group
limit might have more groups, so S² refuses that merge. It also refuses a
global `avg` because peer averages alone omit the weights.

## What persists?

The `linqr-tracing` monitor records query timing and outcome without row data
or filter literals. Recording observations takes a separate, explicit action.
The optional `linqr-sqlite` store verifies its schema on open, evicts old
rows within the write transaction and applies the caller's permit on reads.

The `verify` feature stays in test builds. The placement tests prove that
blocked and ready rules are disjoint and use a concrete witness to show
which inputs a proposed change would admit.

See the [quicksheet](../QUICKSHEET.md) for checked examples or return to
[From five numbers to a live monitor](From-five-numbers-to-a-live-monitor.md).
