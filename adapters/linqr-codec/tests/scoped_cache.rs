#![forbid(unsafe_code)]
use linqr::prelude::*;
use linqr_codec::{Clause, Codec, HotCodecCache};
use std::sync::{Arc, Barrier};

#[derive(Queryable)]
struct Item {
    n: u64,
}

fn cache(cap: usize) -> HotCodecCache {
    let grammar = Codec::builder()
        .schema("items", &["i"], Item::schema())
        .schema("other", &[], Item::schema())
        .clause(Clause::flag("extra"))
        .build()
        .unwrap();
    HotCodecCache::new(grammar, cap)
}

#[test]
fn scopes_entities_inputs_and_unscoped_requests_are_isolated() {
    let c = cache(10);
    let a = c.scoped("a", 7);
    let first = a.decode_for("i", "take 2").unwrap();
    assert!(Arc::ptr_eq(
        &first,
        &a.parse_for("items", "take 2").unwrap()
    ));
    for different in [
        c.scoped("b", 7).decode_for("i", "take 2").unwrap(),
        a.decode_for("other", "take 2").unwrap(),
        a.decode_for("items", "take  2").unwrap(),
        a.decode("items take 2").unwrap(),
    ] {
        assert!(!Arc::ptr_eq(&first, &different));
    }
    assert!(!Arc::ptr_eq(
        &c.scoped("", 7).decode("items").unwrap(),
        &c.decode_command_hot("items", 7).unwrap()
    ));
    a.decode("items extra").unwrap();
    assert!(a.parse("items extra").is_err());
    assert_eq!(c.stats().hits, 1);
}

#[test]
fn concurrent_misses_publish_one_shared_entry() {
    let c = cache(3);
    let start = Barrier::new(8);
    let entries = std::thread::scope(|s| {
        let threads: Vec<_> = (0..8)
            .map(|_| {
                s.spawn(|| {
                    start.wait();
                    c.scoped("a", 9).decode("items where n=1").unwrap()
                })
            })
            .collect();
        threads
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert!(entries.iter().all(|v| Arc::ptr_eq(v, &entries[0])));
    let stats = c.stats();
    assert_eq!(stats.entries, 1);
    assert_eq!(stats.hits + stats.misses, 8);
    assert!(stats.misses >= 1);
    assert_eq!(stats.evictions, 0);
}

#[test]
fn fifo_capacity_bounds_all_scopes_together() {
    let c = cache(2);
    for scope in ["a", "b", "c", "a"] {
        c.scoped(scope, 0).decode("items").unwrap();
        assert!(c.stats().entries <= 2);
    }
    assert_eq!((c.stats().misses, c.stats().evictions), (4, 2));
    let disabled = cache(0);
    disabled.scoped("a", 3).decode("items").unwrap();
    assert_eq!(disabled.stats().entries, 0);
}

#[test]
fn epoch_bump_and_clear_invalidate_previous_entries() {
    let c = cache(3);
    let read = |epoch| c.scoped("a", epoch).parse("items take 1").unwrap();
    let old = read(4);
    let next = read(5);
    assert!(!Arc::ptr_eq(&old, &next));
    assert!(Arc::ptr_eq(&next, &read(5)));
    c.clear();
    assert_eq!(c.stats().entries, 0);
    assert!(!Arc::ptr_eq(&next, &read(5)));
    assert_eq!((c.stats().hits, c.stats().misses), (1, 3));
}
