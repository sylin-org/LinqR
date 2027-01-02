# From five numbers to a live monitor

<!-- source: ../../examples/disk_monitor/src/main.rs -->

How much room is left on each disk? We have five readings in MiB.

```rust
let readings = vec![900_i64, 1400, 100, 300, 300];
```

Two disks have exactly 300 MiB left. For now, that's all we know about them.

The headings match the numbered steps in [the Rust program](../../examples/disk_monitor/src/main.rs). Run it from the repository root. The [example manifest](../../examples/disk_monitor/Cargo.toml) lists the minimum Rust version.

```sh
cargo run --locked --manifest-path examples/disk_monitor/Cargo.toml
```

The readings are made up. SQLite runs in memory. When we get to filesystem events, the program writes to a temporary directory of its own.

[The first query](#which-disks-are-low) · [Saved questions](#what-can-we-keep) · [Streams and files](#what-changes-with-time) · [Live changes](#three-volumes-are-low-which-three) · [Permissions and subscriptions](#what-can-a-reader-see)

## Which disks are low?

### 1. Find the readings below 1 GiB

A GiB is 1024 MiB. With `use linqr::prelude::*;` in scope, we can ask the vector directly.

```rust
let values = readings.query(|n| *n < 1024).all()?;
```

We get `[900, 100, 300, 300]`. Both copies of `300` are still there.

### 2. How many?

```rust
let total = readings.count()?;
let count = readings.query(|n| *n < 1024).count()?;
```

Four out of five. If we only need the count, we can skip the call to `all()`.

### 3. The smallest reading can wait

The inventory tells us a little more. Each row describes one volume, and its ID stays the same from one reading to the next.

| ID | Host | Writable | Free MiB |
| ---: | ---: | :---: | ---: |
| 1 | 1 | Yes | 900 |
| 2 | 1 | Yes | 1400 |
| 3 | 2 | No | 100 |
| 4 | 2 | Yes | 300 |
| 5 | 1 | Yes | 300 |

Volume 3 is read-only. We're looking for places where a write might run out of room, so we can leave it alone.

In the program, `volumes` is a `Vec<Volume>`. Deriving `Queryable` on `Volume` lets us give the rule a name and use it again.

```rust
let low = Volume::rule(|v| v.writable && v.free_mib < 1024);
let ids = low.on(&volumes).select(|v| v.id).all()?;
```

`low` picks out volumes `[1, 4, 5]`. We can tell the two 300 MiB readings apart now.

### 4. Does this one qualify?

We can try `low` on a single volume before asking about the whole inventory.

```rust
let one = low.matches(&volumes[0])?;
let any = low.on(&volumes).exists()?;
let every = volumes.every(low.test())?;
let none = volumes.none(low.test())?;
```

The first volume qualifies, so at least one does. Volume 2 has plenty of room. In order, the answers are `true, true, false, false`.

### 5. Which two should we visit first?

```rust
let first_two = low
    .on(&volumes)
    .order_by(|v| (v.free_mib, v.id))
    .take(2)
    .select(|v| (v.id, v.free_mib))
    .all()?;
```

We get `[(4, 300), (5, 300)]`. The ID settles the tie.

Try moving `take(2)` ahead of `query(low.test())`. The first two volumes in the inventory are 1 and 2. Only one of them qualifies.

```rust
assert_eq!(volumes.take(2).query(low.test()).count()?, 1);
assert_eq!(low.on(&volumes).take(2).count()?, 2);
```

### 6. How much space do we need to clear?

```rust
let free = low.on(&volumes).sum(|v| v.free_mib)?;
```

Those three volumes have 1500 MiB free between them. What we need is the distance from each one to 1024 MiB. A spare 376 MiB on volume 2 won't help volume 4.

```rust
let (count, deficit) = volumes.query(|v| v.writable).aggregate(|v| {
    let missing = if v.free_mib < 1024 {
        1024 - v.free_mib
    } else {
        0.into()
    };
    (v.count(), missing.sum())
})?;
```

We looked at four writable volumes. Their shortfalls add up to `124 + 0 + 724 + 724 = 1572` MiB.

### 7. Where is the work?

```rust
let per_host = low
    .on(&volumes)
    .group_by(|v| v.host)
    .select(|g| (g.key(), g.count(), g.free_mib.sum()))
    .order_by(|row| row.0)
    .all()?;
```

Host 1 has two low volumes with 1200 MiB free between them. Host 2 has one with 300 MiB free. The `sum()` inside `select` belongs to each group.

### 8. Give the hosts names

A second list, `hosts`, pairs 1 with `west` and 2 with `east`.

```rust
let owners = low
    .on(&volumes)
    .join(hosts.on(|v, h| v.host == h.id))
    .select(|v, h| (v.id, h.name))
    .order_by(|row| row.0)
    .all()?;
```

Volume 1 is on west, 4 on east, 5 on west. Those two identical readings came from different machines.

## What can we keep?

### 9. Ask the same question twice

`count()` on our rule gives us a question we can keep.

```rust
let how_many = low.count();
```

That line doesn't read the inventory. We can even create the database afterwards.

```rust
let db = Sqlite::in_memory()?;
let table = db.create_table::<Volume>()?;
db.insert(&volumes)?;
let local = volumes.ask(&how_many)?;
let stored = table.ask(&how_many).await?;
```

Both answers are `3`. Only the table needs `.await`.

### 10. Read a little at a time

Suppose we have room to show two IDs at a time.

```rust
let mut cursor = low.on(&table).order_by(|v| v.id).select(|v| v.id).stream();
let first = cursor.pull(2).await?.context("missing first page")?;
let last = cursor.pull(2).await?.context("missing final page")?;
```

The first page holds `[1, 4]`, the second `[5]`. A third pull returns `None`.

### 11. Can we trust a reading?

A disk can be down to its last MiB. A reading of -1 MiB would make us wonder about the collector.

```rust
let valid = Policy::<Volume>::new()
    .must("free", "Free space cannot be negative", |v| v.free_mib >= 0)?;
let bad = Volume {
    free_mib: -1,
    ..volumes[0].clone()
};
assert!(valid.validate(&bad).is_err());
assert!(volumes.audit(&valid)?.is_empty());
```

The policy rejects the negative reading. All five original rows pass the audit, including the three that need attention.

### 12. What would an earlier warning catch?

Suppose we raise the threshold to 1536 MiB. Which volumes would we hear about for the first time?

```rust
let earlier = Volume::rule(|v| v.writable && v.free_mib < 1536);
let added = earlier.except(&low);
let newly_low = added.on(&volumes).select(|v| v.id).all()?;
```

Just volume 2, at 1400 MiB. That's what changes in today's inventory.

We can also ask whether the new rule could ever miss a volume the old one caught. This question needs no inventory at all.

```rust
assert_eq!(low.implies(&earlier), Proof::Proven);
```

And if we want to see a reading that separates the rules, LinqR can make one.

```rust
let witness = added
    .is_satisfiable()
    .materialize()?
    .context("expected a separating example")?;
assert!(earlier.matches(&witness)? && !low.matches(&witness)?);
```

One answer is exactly 1024 MiB on a writable volume. There wasn't a single reading of 1024 in our vector.

## What changes with time?

### 13. One volume reports twice

Reports arrive from volume 1, then 2, then 1 again. A feed can stay open. We'll give it just those three reports so we can replay them later.

```rust
let samples = vec![volumes[0].clone(), volumes[1].clone(), volumes[0].clone()];
let mut delivered = Vec::new();
low.on(Feed::new(stream::iter(samples.clone())))
    .select(|v| v.id)
    .for_each(async |id| delivered.push(id))
    .await?;
```

The IDs arrive as `[1, 1]`. What will our saved count do?

```rust
let incoming = stream::iter(samples.clone());
let mut totals = Feed::new(incoming).running().ask(&how_many);
let mut live = Vec::new();
while let Some(n) = totals.try_next().await? {
    live.push(n);
}
let replay = Feed::replay(samples).running().ask(&how_many).await?;
```

It says `1`, then `2`. Replay gives the same answer. We heard two reports of low space, both from the same volume. If we sent someone out to investigate, they'd only need to make one trip.

### 14. A minute goes by

This time, two low readings arrive thirty seconds apart. We ask for the last minute's count at second 59 and again at second 60.

```rust
let at = |s: i64| Timestamp::from_micros(s * 1_000_000);
let events = vec![
    TimedInput::arrival(at(0), volumes[0].clone()),
    TimedInput::arrival(at(30), volumes[3].clone()),
    TimedInput::tick(at(59)),
    TimedInput::tick(at(60)),
];
let ticks = Feed::replay(events)
    .window(Duration::from_secs(60), 64)
    .ask(&how_many)
    .await?;
```

The program supplies the clock ticks, so there's no need to wait a minute. We've allowed room for 64 matching reports in the window.

At 59 seconds both readings are still in the window. At 60 seconds the first one falls out. The count drops from `2` to `1` without a new report arriving.

### 15. Listen to the filesystem

Let's try an event we can cause ourselves. The program creates `worker.log` and `ignore.txt` in a temporary directory. Only nonempty log files interest us.

```rust
let logs = FileEntry::rule(|f| f.matches("**/*.log") && f.size > 0);
let files = logs.on(fs.files(root));
let mut changes = files.changes().chunks(1)?;
let initial = changes.next().await?.context("missing initial log")?;
```

The first event is `Added` for `worker.log`. The file was already there when we started listening. It contains five bytes, `first`.

```rust
use std::io::Write;
std::fs::OpenOptions::new()
    .append(true)
    .open(&log)?
    .write_all(b" again")?;
let update = changes.next().await?.context("missing log update")?;
```

The operating system tells the watcher about the write. The next event is `Updated` for the same file, now eleven bytes long. We never hear about `ignore.txt`.

## Three volumes are low. Which three?

### 16. One recovers as another fills up

Back in the original inventory, volume 1 recovers to 1800 MiB. Volume 2 drops to 700 MiB.

```rust
let mut swapped = volumes.clone();
swapped[0].free_mib = 1800;
swapped[1].free_mib = 700;
```

The count was three. It still is. Let's look at volume 2 on either side of the change.

```rust
let before = Some(&volumes[1]);
let after = Some(&swapped[1]);
let change = Delta::matching(&low, before, after)?;
assert!(matches!(change, Some(Delta::Entered(_))));
```

Volume 2 entered the set. Doing the same check on volume 1 tells us it exited. The list went from `[1, 4, 5]` to `[2, 4, 5]`.

### 17. Follow the count

Suppose the database just tells us that something changed. The example writes each new inventory to SQLite and sends a signal. First comes the swap, then volume 4 recovers as well.

```rust
let mut updates = table.follow(signals).ask(&how_many);
let mut current = Vec::new();
while let Some(n) = updates.try_next().await? {
    current.push(n);
}
```

| Inventory | Low IDs | Count | What the listener hears |
| --- | --- | ---: | --- |
| Original | 1, 4, 5 | 3 | `3` |
| After the swap | 2, 4, 5 | 3 | Nothing |
| After volume 4 recovers | 2, 5 | 2 | `2` |

The running count in step 13 could only grow. This one can fall. How many are low *now*?

### 18. Who needs to know?

One team watches every low volume. A second team watches only west. Give the router the same before and after readings for volume 2.

```rust
let west = Volume::rule(|v| v.host == 1);
let mut router = Router::new();
let all_low = router.subscribe(low.clone())?;
let west_low = router.subscribe(&low & &west)?;
let hits = router.route_cdc(before, after)?;
```

Both teams see volume 2 enter. We only described the change once.

## What can a reader see?

### 19. Let west ask its own questions

West would like to choose a warning threshold from a console. We can leave that decision to the team and still limit the search to their own volumes.

```rust
assert_eq!(volumes.under(&west).ask(&how_many)?, 2);
let permit = Permit::new(west, Guard::allow_unclassified(), ());
let answers = permit.answers(WireLimits {
    default_take: 10,
    max_take: 50,
});
let console = Console::new("volumes", &answers)?;
let question = console.parse("volumes where writable = true and free_mib < 1024 count")?;
let result = volumes.ask(&question)?;
```

With the original inventory the console returns `Count(2)`. West has two low volumes, 1 and 5.

The [`Volume` type](../../examples/disk_monitor/src/main.rs) marks `host` as internal. Our permit allows unclassified fields. An agent asking what it can select gets a list that includes `id` and leaves out `host`.

```rust
let tool = answers.describe_tool("volumes");
let fields = tool["inputSchema"]["properties"]["select"]["items"]["enum"]
    .as_array()
    .context("missing selectable fields")?;
assert!(fields.iter().any(|field| field == "id"));
assert!(!fields.iter().any(|field| field == "host"));
assert!(console.parse("volumes select id, host").is_err());
```

What if a client leaves out the entire filter?

```rust
let unfiltered = answers.json(r#"{"terminal":"count"}"#)?;
assert_eq!(volumes.ask(&unfiltered)?, WireResponse::Count(3));
```

Three. That's every volume on west, including the roomy one. The host restriction belongs to the permit, so it still applies.

### 20. Keep a list open

A list has a little more to tell us than a count. Start with the IDs of every low volume on west.

```rust
let watch = permit.answers(AllOrError { max_rows: 8 });
let reader = Console::new("volumes", &watch)?;
let selection = reader.parse("volumes where writable = true and free_mib < 1024 select id")?;
```

If we got half a list, we might mistake a missing volume for one that had recovered. `AllOrError` gives us the complete answer or fails if more than eight rows match.

The application numbers each inventory. At revision 10 we have `[1, 5]`. We keep one entry per volume, keyed by its stable ID.

```rust
let mut state = KeyedView::new(selection.max_rows());
let mut visible = BTreeMap::new();
state
    .reset(volumes.ask(&selection)?.snapshot(1, 1, Some(10)))?
    .apply(&mut visible);
```

Now apply the swap at revision 11. The same selection that gave us the initial list tells us which edits belong in it.

```rust
let mut edits = Vec::new();
for i in [0, 1] {
    edits.extend(selection.change(Some(&volumes[i]), Some(&swapped[i]))?);
}
assert_eq!(edits.len(), 2);
state
    .advance(&selection.identity(1, 1), 11, edits)?
    .context("expected a swap")?
    .apply(&mut visible);
```

West now sees `[2, 5]`. At revision 12, volume 2 drops from 700 to 600 MiB.

```rust
let lower = Volume {
    free_mib: 600,
    ..swapped[1].clone()
};
let quiet = selection.change(Some(&swapped[1]), Some(&lower))?;
assert!(quiet.is_none());
assert!(
    state
        .advance(&selection.identity(1, 1), 12, quiet)?
        .is_none()
);
```

No update. Volume 2 still belongs on the list, and the only thing we asked to see was its ID.

Then we miss revision 13. When 14 arrives, LinqR reports `HistoryLost`. Even if nothing happened at 14, we can't tell what happened at 13. We ask for a fresh list.

```rust
state
    .reset(latest.ask(&selection)?.snapshot(1, 1, Some(14)))?
    .apply(&mut visible);
```

Only volume 2 remains. Volume 5 recovered while we were away.

What if west also needs to see the 100 MiB drop at revision 12? Compare the same two readings with `free_mib` in the projection.

```rust
let details =
    reader.parse("volumes where writable = true and free_mib < 1024 select id, free_mib")?;
let edit = details.change(Some(&swapped[1]), Some(&lower))?;
assert!(matches!(edit, Some(Delta::Modified { .. })));
```

This time we hear about it. The ID is still `2`. Beside it, `700` has become `600`.

[How S² queries live systems](Case-study-S2.md) follows a shared monitor
whose subscribers have different permissions. What should a subscriber
hear when the only change is in a hidden field?
