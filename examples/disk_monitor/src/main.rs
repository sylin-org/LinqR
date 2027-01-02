//! From a vector to a live, access-controlled disk monitor.
//! The numbers in the output follow the steps in the tour.

use anyhow::{Context, Result};
use futures_util::{TryStreamExt, stream};
use linqr::prelude::*;
use linqr_codec::Console;
use linqr_sqlite::Sqlite;
use linqr_stream::{Feed, Follow, KeyedError, KeyedView, TimedInput};
use linqr_wire::{AllOrError, Questions, WireLimits, WireResponse};
use std::{collections::BTreeMap, time::Duration};

fn numbers() -> Result<()> {
    let readings = vec![900_i64, 1400, 100, 300, 300];
    let values = readings.query(|n| *n < 1024).all()?;
    let total = readings.count()?;
    let count = readings.query(|n| *n < 1024).count()?;
    assert_eq!(values, [&900, &100, &300, &300]);
    assert_eq!((count, total), (4, 5));
    println!("01  Below 1 GiB     {values:?} MiB");
    println!("02  How many?       {count} of {total}");
    Ok(())
}

// In this inventory the ID is globally unique and stable across snapshots.
// The guard attribute is only needed by the last two lessons.
#[guard]
#[derive(Queryable, Clone, Debug)]
struct Volume {
    #[linqr(key)]
    id: i64,
    #[guard(class = "internal")]
    host: i64,
    writable: bool,
    free_mib: i64,
}

fn inventory() -> Vec<Volume> {
    [
        (1, 1, true, 900),
        (2, 1, true, 1400),
        (3, 2, false, 100),
        (4, 2, true, 300),
        (5, 1, true, 300),
    ]
    .map(|(id, host, writable, free_mib)| Volume {
        id,
        host,
        writable,
        free_mib,
    })
    .into()
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    numbers()?;
    let volumes = inventory();

    // 03. The 100 MiB reading is on a read-only volume. Leave it out.
    let low = Volume::rule(|v| v.writable && v.free_mib < 1024);
    let ids = low.on(&volumes).select(|v| v.id).all()?;
    assert_eq!(ids, [1, 4, 5]);
    println!("03  Writable + low  {ids:?}");

    // 04. The same rule answers questions about one row or all rows.
    let one = low.matches(&volumes[0])?;
    let any = low.on(&volumes).exists()?;
    let every = volumes.every(low.test())?;
    let none = volumes.none(low.test())?;
    assert_eq!((one, any, every, none), (true, true, false, false));
    println!("04  One / any / all / none   {one} / {any} / {every} / {none}");

    // 05. Keep the two most urgent volumes. Smaller ID breaks a tie.
    let first_two = low
        .on(&volumes)
        .order_by(|v| (v.free_mib, v.id))
        .take(2)
        .select(|v| (v.id, v.free_mib))
        .all()?;
    assert_eq!(first_two, [(4, 300), (5, 300)]);
    assert_eq!(volumes.take(2).query(low.test()).count()?, 1);
    assert_eq!(low.on(&volumes).take(2).count()?, 2);
    println!("05  Most urgent     {first_two:?}");

    // 06. Compute the shortfall only on writable drives below the target.
    let free = low.on(&volumes).sum(|v| v.free_mib)?;
    assert_eq!(free, 1500);
    let (count, deficit) = volumes.query(|v| v.writable).aggregate(|v| {
        let missing = if v.free_mib < 1024 {
            1024 - v.free_mib
        } else {
            0.into()
        };
        (v.count(), missing.sum())
    })?;
    assert_eq!((count, deficit), (4, 1572));
    println!("06  Space           {free} MiB free on low volumes, {deficit} MiB short");

    // 07. Count low volumes per host, including how much space is still free.
    let per_host = low
        .on(&volumes)
        .group_by(|v| v.host)
        .select(|g| (g.key(), g.count(), g.free_mib.sum()))
        .order_by(|row| row.0)
        .all()?;
    assert_eq!(per_host, [(1, 2, 1200), (2, 1, 300)]);
    println!("07  Host / low / free MiB    {per_host:?}");

    // 08. Join the inventory to another collection.
    #[derive(Queryable)]
    struct Host {
        id: i64,
        name: String,
    }
    let hosts = vec![
        Host {
            id: 1,
            name: "west".into(),
        },
        Host {
            id: 2,
            name: "east".into(),
        },
    ];
    let owners = low
        .on(&volumes)
        .join(hosts.on(|v, h| v.host == h.id))
        .select(|v, h| (v.id, h.name))
        .order_by(|row| row.0)
        .all()?;
    assert_eq!(
        owners,
        [
            (1, "west".to_owned()),
            (4, "east".into()),
            (5, "west".into())
        ]
    );
    println!("08  Route by host   {owners:?}");

    // 09. Save a question without reading any source.
    let how_many = low.count();
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Volume>()?;
    db.insert(&volumes)?;
    let local = volumes.ask(&how_many)?;
    let stored = table.ask(&how_many).await?;
    assert_eq!((local, stored), (3, 3));
    println!("09  Same question   Vec {local}, SQLite {stored}");

    // 10. Pull one page at a time. The database query has a stable order.
    let mut cursor = low.on(&table).order_by(|v| v.id).select(|v| v.id).stream();
    let first = cursor.pull(2).await?.context("missing first page")?;
    let last = cursor.pull(2).await?.context("missing final page")?;
    assert_eq!(first, [1, 4]);
    assert_eq!(last, [5]);
    assert!(cursor.pull(2).await?.is_none());
    println!("10  Cursor pages    {first:?} then {last:?}");

    // 11. Validate inputs. A low reading can be valid. A negative reading cannot.
    let valid = Policy::<Volume>::new()
        .must("free", "Free space cannot be negative", |v| v.free_mib >= 0)?;
    let bad = Volume {
        free_mib: -1,
        ..volumes[0].clone()
    };
    assert!(valid.validate(&bad).is_err());
    assert!(volumes.audit(&valid)?.is_empty());
    println!("11  Validation      Negative sample rejected, inventory clean");

    // 12. Compare two rules on current data and ask what is possible without data.
    let earlier = Volume::rule(|v| v.writable && v.free_mib < 1536);
    let added = earlier.except(&low);
    let newly_low = added.on(&volumes).select(|v| v.id).all()?;
    assert_eq!(newly_low, [2]);
    assert_eq!(low.implies(&earlier), Proof::Proven);
    let witness = added
        .is_satisfiable()
        .materialize()?
        .context("expected a separating example")?;
    assert!(earlier.matches(&witness)? && !low.matches(&witness)?);
    println!(
        "12  Raise the limit +{newly_low:?}, possible example at {} MiB",
        witness.free_mib
    );

    // 13. Feed::new can take an open-ended stream. This finite stream repeats ID 1.
    let samples = vec![volumes[0].clone(), volumes[1].clone(), volumes[0].clone()];
    let mut delivered = Vec::new();
    low.on(Feed::new(stream::iter(samples.clone())))
        .select(|v| v.id)
        .for_each(async |id| delivered.push(id))
        .await?;
    assert_eq!(delivered, [1, 1]);

    let incoming = stream::iter(samples.clone());
    let mut totals = Feed::new(incoming).running().ask(&how_many);
    let mut live = Vec::new();
    while let Some(n) = totals.try_next().await? {
        live.push(n);
    }
    let replay = Feed::replay(samples).running().ask(&how_many).await?;
    assert_eq!(live, [1, 2]);
    assert_eq!(live, replay);
    println!("13  Low arrivals    {live:?} from two reports of ID 1");

    // 14. The application supplies ticks. At 60 s, the sample at 0 s expires.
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
    let counts: Vec<_> = ticks.iter().map(|tick| tick.count).collect();
    assert_eq!(counts, [2, 1]);
    println!("14  Last minute     {counts:?} at 59 s and 60 s");

    // 15. This is a real filesystem subscription. Only a temporary test directory is used.
    tokio::time::timeout(Duration::from_secs(10), filesystem()).await??;

    // 16. A platform collector supplies before and after readings in MiB.
    let mut swapped = volumes.clone();
    swapped[0].free_mib = 1800;
    swapped[1].free_mib = 700;
    let before = Some(&volumes[1]);
    let after = Some(&swapped[1]);
    let change = Delta::matching(&low, before, after)?;
    assert!(matches!(change, Some(Delta::Entered(_))));
    assert!(matches!(
        Delta::matching(&low, Some(&volumes[0]), Some(&swapped[0]))?,
        Some(Delta::Exited(_))
    ));
    assert_eq!(swapped.ask(&how_many)?, 3);
    println!("16  Alert changes   1 left, 2 entered. Still 3 low.");

    // 17. One notification per new inventory. A constant count stays quiet.
    let mut recovered = swapped.clone();
    recovered[3].free_mib = 1900;
    let signals = futures_util::StreamExt::map(stream::iter([&swapped, &recovered]), |snapshot| {
        db.driver()
            .replace_rows(snapshot)
            .expect("replace demo inventory");
    });
    let mut updates = table.follow(signals).ask(&how_many);
    let mut current = Vec::new();
    while let Some(n) = updates.try_next().await? {
        current.push(n);
    }
    drop(updates);
    assert_eq!(current, [3, 2]);
    println!("17  Current count   {current:?} from snapshots with 3, 3, 2 matches");

    // 18. One edit may be relevant to multiple listeners.
    let west = Volume::rule(|v| v.host == 1);
    let mut router = Router::new();
    let all_low = router.subscribe(low.clone())?;
    let west_low = router.subscribe(&low & &west)?;
    let hits = router.route_cdc(before, after)?;
    assert!(
        matches!(hits.as_slice(), [(a, Delta::Entered(_)), (b, Delta::Entered(_))] if *a == all_low && *b == west_low)
    );
    println!(
        "18  Routing         {} listeners see volume 2 enter",
        hits.len()
    );

    // 19. A client can change the filter. It cannot remove the host restriction.
    assert_eq!(volumes.under(&west).ask(&how_many)?, 2);
    let permit = Permit::new(west, Guard::allow_unclassified(), ());
    let answers = permit.answers(WireLimits {
        default_take: 10,
        max_take: 50,
    });
    let console = Console::new("volumes", &answers)?;
    let question = console.parse("volumes where writable = true and free_mib < 1024 count")?;
    let result = volumes.ask(&question)?;
    assert_eq!(result, WireResponse::Count(2));
    let tool = answers.describe_tool("volumes");
    let fields = tool["inputSchema"]["properties"]["select"]["items"]["enum"]
        .as_array()
        .context("missing selectable fields")?;
    assert!(fields.iter().any(|field| field == "id"));
    assert!(!fields.iter().any(|field| field == "host"));
    assert!(console.parse("volumes select id, host").is_err());
    let unfiltered = answers.json(r#"{"terminal":"count"}"#)?;
    assert_eq!(volumes.ask(&unfiltered)?, WireResponse::Count(3));
    println!("19  Scoped console  {result:?}, host field private, unfiltered count 3");

    // 20. Keep only the IDs the west subscriber is allowed to see.
    let watch = permit.answers(AllOrError { max_rows: 8 });
    let reader = Console::new("volumes", &watch)?;
    let selection = reader.parse("volumes where writable = true and free_mib < 1024 select id")?;
    let mut state = KeyedView::new(selection.max_rows());
    let mut visible = BTreeMap::new();
    state
        .reset(volumes.ask(&selection)?.snapshot(1, 1, Some(10)))?
        .apply(&mut visible);
    assert_eq!(
        visible
            .values()
            .map(|r| r["id"].as_i64())
            .collect::<Vec<_>>(),
        [Some(1), Some(5)]
    );
    let mut edits = Vec::new();
    for i in [0, 1] {
        edits.extend(selection.change(Some(&volumes[i]), Some(&swapped[i]))?);
    }
    assert_eq!(edits.len(), 2);
    state
        .advance(&selection.identity(1, 1), 11, edits)?
        .context("expected a swap")?
        .apply(&mut visible);
    let ids: Vec<_> = visible
        .values()
        .map(|row| row["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, [2, 5]);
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
    assert!(matches!(
        state.unchanged(&selection.identity(1, 1), 14),
        Err(KeyedError::HistoryLost {
            expected: 13,
            observed: 14
        })
    ));
    // Volume 5 recovered during the missing revision.
    let mut latest = swapped.clone();
    latest[1] = lower.clone();
    latest[4].free_mib = 1600;
    state
        .reset(latest.ask(&selection)?.snapshot(1, 1, Some(14)))?
        .apply(&mut visible);
    assert_eq!(visible.len(), 1);
    assert_eq!(visible.values().next().unwrap()["id"], 2);
    println!("20  Live ID view    [1, 5] -> {ids:?}. After the gap, [2].");

    // Ask about the same drop from 700 to 600 MiB, this time showing free space.
    let details =
        reader.parse("volumes where writable = true and free_mib < 1024 select id, free_mib")?;
    let edit = details.change(Some(&swapped[1]), Some(&lower))?;
    assert!(matches!(edit, Some(Delta::Modified { .. })));
    println!("    700 -> 600 MiB  IDs alone stay quiet. With free_mib, volume 2 changed.");
    Ok(())
}

async fn filesystem() -> Result<()> {
    use linqr_fs::prelude::*;
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let log = root.join("worker.log");
    std::fs::write(root.join("ignore.txt"), "noise")?;
    std::fs::write(&log, "first")?;
    let logs = FileEntry::rule(|f| f.matches("**/*.log") && f.size > 0);
    let files = logs.on(fs.files(root));
    let mut changes = files.changes().chunks(1)?;
    let initial = changes.next().await?.context("missing initial log")?;

    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(&log)?
        .write_all(b" again")?;
    let update = changes.next().await?.context("missing log update")?;

    let events = [initial, update].map(|page| {
        assert_eq!(page[0].file.path, "worker.log");
        (page[0].kind, page[0].file.size)
    });
    assert_eq!(events, [(ChangeKind::Added, 5), (ChangeKind::Updated, 11)]);
    println!("15  Filesystem      worker.log {events:?}, ignore.txt skipped");
    Ok(())
}
