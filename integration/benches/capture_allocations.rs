//! Allocation counts live in their own single-threaded executable so the
//! timed `frontends` benchmark never pays for the counter.
use linqr::prelude::*;
use linqr_conformance::fixture::Product;
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

#[global_allocator]
static HEAP: Counted = Counted;
struct Counted;
static CALLS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forward every request unchanged to System. The counter never allocates.
// The default realloc and alloc_zeroed methods also go through alloc.
unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        CALLS.fetch_add(1, Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn count<R>(make: impl Fn(i64) -> R) -> usize {
    drop(black_box(make(0))); // Initialize the schema and thread-local capture state.
    let before = CALLS.load(Relaxed);
    for n in 1..=1000 {
        drop(black_box(make(black_box(n))));
    }
    CALLS.load(Relaxed) - before
}

fn main() {
    println!("Heap allocations per 1,000 plans (plain / q!)");
    macro_rules! report {
        ($name:literal, $plain:expr, $explicit:expr) => {{
            let plain = count($plain);
            let explicit = count($explicit);
            println!("{:<23} {plain} / {explicit}", $name);
        }};
    }
    report!("flag",
        |_| Product::plan().query(|p| p.available),
        |_| Product::plan().query(q!(|p| p.available)));
    report!("integer comparison",
        |min| Product::plan().query(|p| p.price >= min),
        |min| Product::plan().query(q!(|p| p.price >= min)));
    report!("compound predicate",
        |min| Product::plan().query(|p| p.available && p.price >= min),
        |min| Product::plan().query(q!(|p| p.available && p.price >= min)));
    report!("sum",
        |_| Product::plan().sum(|p| p.price),
        |_| Product::plan().sum(q!(|p| p.price)));
    report!("flag then sum",
        |_| Product::plan().query(|p| p.available).sum(|p| p.price),
        |_| Product::plan().query(q!(|p| p.available)).sum(q!(|p| p.price)));

    #[derive(Queryable)]
    struct Ticket {
        id: u64,
        open: bool,
        points: i64,
    }
    let tickets = vec![Ticket {
        id: 42,
        open: true,
        points: 9,
    }];
    let filter = Ticket::plan().query(|t| t.open);
    let search = filter.clone().exists();
    let first_q = filter.clone().one();
    let total = filter.clone().sum(|t| t.points);
    let bind = count(|_| black_box(&tickets).ask(&total));
    let saved = count(|_| black_box(&tickets).apply(&filter).exists().run().unwrap());
    let hit = count(|_| black_box(&tickets).ask(&search).run().unwrap());
    let one = count(|_| black_box(&tickets).ask(&first_q).run().unwrap());
    let found = count(|_| black_box(&tickets).find(42).run().unwrap());
    let sum = count(|_| black_box(&tickets).ask(&total).run().unwrap());
    let ready = count(|_| {
        use std::future::{Future, IntoFuture};
        use std::task::{Context, Poll, Waker};
        let mut fut = std::pin::pin!(black_box(&tickets).ask(&total).into_future());
        assert_eq!(
            fut.as_mut().poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Ok(9))
        );
    });
    println!("Allocations per 1,000 warm Vec calls: bind {bind}, apply + exists {saved}, saved exists {hit}, saved one {one}, find(42) {found}, saved sum {sum}, first poll {ready}");
    assert_eq!([bind, saved, hit, one, found, sum, ready], [0; 7]);

    use futures_util::{stream, FutureExt};
    use std::future::IntoFuture;
    let subscriptions = |signals| {
        count(|_| {
            let answers = linqr_stream::watch_on(&tickets, &search, stream::iter(0..signals))
                .into_future()
                .now_or_never()
                .unwrap()
                .unwrap();
            assert_eq!(answers, [true]);
        })
    };
    let initial = subscriptions(0);
    let refreshed = subscriptions(32);
    println!("Allocations per 1,000 watches: initial {initial}, with 32 signals {refreshed}");
    assert_eq!(
        initial, refreshed,
        "refreshes must not allocate for a saved Vec search"
    );

    let sqlite = linqr_sqlite::Sqlite::in_memory().unwrap();
    let sql_tickets = sqlite.create_table::<Ticket>().unwrap();
    sqlite.insert(&tickets).unwrap();
    let sql_one = count(|_| {
        let got: Option<Ticket> = black_box(&sql_tickets).ask(&first_q).run().unwrap();
        assert_eq!(got.unwrap().id, 42);
    });
    let sql_sum = count(|_| {
        let got = black_box(&sql_tickets).ask(&total).run().unwrap();
        assert_eq!(got, 9);
    });
    let jsondoc = linqr_jsondoc::JsonDoc::new();
    let doc_tickets = jsondoc.collection::<Ticket>();
    jsondoc.insert(&tickets).unwrap();
    let doc_one = count(|_| {
        let got: Option<Ticket> = black_box(&doc_tickets).ask(&first_q).run().unwrap();
        assert_eq!(got.unwrap().id, 42);
    });
    println!("Allocations per 1,000 warm adapter calls: Sqlite saved one {sql_one}, Sqlite saved sum {sql_sum}, JsonDoc saved one {doc_one}");
}
