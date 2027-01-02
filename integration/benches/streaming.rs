//! Compare the first delivery and the full read on the same generated input.
//! --full produces at least 2 GiB of payload per complete scan.
#[path = "../upgrade/adapter.rs"]
mod adapter;
#[path = "support/heap.rs"]
mod heap;

use adapter::{Sample, Samples};
use heap::{Counted, LIVE, PEAK};
use linqr::prelude::*;
use linqr_store::Db;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

#[global_allocator]
static HEAP: Counted<true> = Counted;

fn run(count: usize, width: usize, sites: usize, early: bool) {
    let input = Samples::new(count, sites, width);
    let table = Db::new(input.clone()).dataset::<Sample>();
    let samples = || (&table).query(|s| s.payload.starts_with("x"));

    // The same public cursor protocol covers scalar and grouped projections.
    macro_rules! measure {
        ($name:literal, $query:expr, $outputs:expr, $expected:expr) => {{
            let before = input.reads();
            let base = LIVE.load(Relaxed);
            PEAK.store(base, Relaxed);
            let start = Instant::now();
            let mut rows = $query.stream();
            let first = rows.next().unwrap().unwrap();
            let first_us = start.elapsed().as_micros();
            let first_reads = input.reads() - before;
            let expected = $expected;
            assert_eq!(first, expected(0));
            if $name == "total" {
                assert_eq!(rows.total(), Some(count as u64));
            }
            let mut delivered = 1;
            if !early {
                while let Some(row) = rows.next().unwrap() {
                    assert_eq!(row, expected(delivered));
                    delivered += 1;
                }
                assert_eq!(delivered, $outputs);
                assert_eq!(rows.report().unwrap().progress.yielded, delivered as u64);
            }
            let at_drop = input.reads();
            drop(rows);
            let elapsed_us = start.elapsed().as_micros();
            let reads = input.reads() - before;
            let on_drop = input.reads() - at_drop;
            let peak = PEAK.load(Relaxed).saturating_sub(base);
            // Once the last synchronous reader is gone no producer can keep reading.
            assert_eq!(input.open_readers(), 0);
            assert_eq!(on_drop, 0);
            if $name == "stream" {
                assert_eq!(first_reads, 1);
                assert_eq!(reads, delivered);
            } else {
                assert!(first_reads >= count);
            }
            let bytes = reads as u64 * (width as u64 + 16);
            println!("{},{count},{width},{sites},{early},{first_us},{elapsed_us},{peak},{first_reads},{bytes},{delivered},{on_drop}", $name);
        }};
    }

    if sites == 8 {
        measure!(
            "stream",
            samples().select(|s| s.id),
            count,
            |i: usize| (i + 1) as u64
        );
        measure!(
            "total",
            samples().select(|s| s.id).with_total(),
            count,
            |i: usize| (i + 1) as u64
        );
        measure!(
            "sort",
            samples().order_by(|s| s.id.desc()).select(|s| s.id),
            count,
            |i: usize| (count - i) as u64
        );
    }
    measure!(
        "group",
        samples()
            .group_by(|s| s.site)
            .select(|g| (g.key(), g.count()))
            .order_by(|g| g.0),
        sites,
        |i: usize| (
            i as u64,
            (count / sites + usize::from(i < count % sites)) as u64
        )
    );
}

fn main() {
    let full = std::env::args().any(|s| s == "--full");
    println!(
        "shape,rows,payload_bytes,sites,drop_early,first_us,elapsed_us,peak_heap_bytes,reads_at_first,input_bytes,delivered,reads_on_drop"
    );
    for width in [1024, 16384] {
        let count = if full { (1_usize << 31) / width } else { 4096 };
        for sites in [8, 65_536.min(count / 2)] {
            for early in [true, false] {
                run(count, width, sites, early);
            }
        }
    }
}
