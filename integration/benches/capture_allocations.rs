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

fn borrowed_expressions() {
    use linqr::ir::FieldValue;
    use linqr::ir::{CmpOp, ExprNode, FieldId, PlanArena, Scalar, eval_expr, eval_fields};

    let text = "Δ".repeat(2048);
    let padded = format!("  {text}  ");
    let cell = Scalar::Str(padded.clone());
    let mut a = PlanArena::for_schema(String::schema());
    let field = a.intern(ExprNode::Field(FieldId(0)));
    let needle = a.bind_param(Scalar::Str(text));
    let trimmed = a.intern(ExprNode::Trim(field));
    let equal = a.intern(ExprNode::Cmp(CmpOp::Eq, trimmed, needle));
    let len = a.intern(ExprNode::ByteLen(needle));
    let native = count(|_| {
        assert_eq!(
            eval_expr(a.nodes(), a.params(), equal, black_box(&padded)),
            Ok(Scalar::Bool(true))
        );
    });
    let borrowed = count(|_| {
        let read = |_| FieldValue::borrowed(black_box(&cell));
        assert_eq!(
            eval_fields(a.nodes(), a.params(), equal, &read),
            Ok(Scalar::Bool(true))
        );
        assert_eq!(
            eval_fields(a.nodes(), a.params(), len, &read),
            Ok(Scalar::U64(4096))
        );
    });
    let text_slice = count(|_| {
        let read = |_| FieldValue::Text(black_box(padded.as_str()).into());
        assert_eq!(
            eval_fields(a.nodes(), a.params(), equal, &read),
            Ok(Scalar::Bool(true))
        );
    });
    let bytes = padded.as_bytes();
    let mut b = PlanArena::for_schema(Vec::<u8>::schema());
    let column = b.intern(ExprNode::Field(FieldId(0)));
    let param = b.bind_param(Scalar::Bytes(bytes.to_vec()));
    let same = b.intern(ExprNode::Cmp(CmpOp::Eq, column, param));
    let buffer = bytes.to_vec();
    let binary_entity = count(|_| {
        assert_eq!(
            eval_expr(b.nodes(), b.params(), same, black_box(&buffer)),
            Ok(Scalar::Bool(true))
        );
    });
    let binary_slice = count(|_| {
        let read = |_| FieldValue::Bytes(black_box(bytes).into());
        assert_eq!(
            eval_fields(b.nodes(), b.params(), same, &read),
            Ok(Scalar::Bool(true))
        );
    });
    println!("Allocations per 1,000 native comparisons: text {text_slice}, binary {binary_slice}, byte vector {binary_entity}");
    assert_eq!([text_slice, binary_slice, binary_entity], [0, 0, 0]);
    let owned = count(|_| eval_expr(a.nodes(), a.params(), trimmed, black_box(&padded)).unwrap());
    println!(
        "Allocations per 1,000 text evaluations: native {native}, borrowed {borrowed}, owned output {owned}"
    );
    assert_eq!([native, borrowed, owned], [0, 0, 1000]);

    // Prepare each captured plan once. Reusing a warmed plan would miss
    // a second copy of the membership list during binding.
    let prepare = |width| {
        let input = ["000".to_owned()];
        let values = (0..width).map(|i| format!("{i:03}")).collect::<Vec<_>>();
        let plans = (0..=1000)
            .map(|_| String::plan().query(|p| p.is_in(values.clone())))
            .collect::<Vec<_>>();
        count(|i| {
            let mut masks = plans[i as usize].selection_masks(&input).unwrap();
            assert_eq!(masks.next(), Some((0, Ok(1))));
        })
    };
    let one = prepare(1);
    let many = prepare(32);
    println!("Allocations per 1,000 membership preparations: one value {one}, 32 values {many}");
    assert_eq!(one, many);
    assert!(many <= 2_000);
}

fn main() {
    borrowed_expressions();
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

    // The completed ScalarRow owns its buffer. Width alone must not cause
    // repeated growth or a second collection during decoding.
    let dynamic = |width| {
        let plan = Ticket::plan()
            .select_fields(&vec![Ticket::F_ID; width])
            .unwrap();
        count(|_| {
            let rows = black_box(&tickets).apply(&plan).all().run().unwrap();
            assert_eq!(rows[0].len(), width);
            assert_eq!(rows[0][width - 1], linqr::ir::Scalar::U64(42));
        })
    };
    let narrow = dynamic(1);
    let wide = dynamic(64);
    println!("Dynamic projections per 1,000 calls use {narrow} allocations at width 1 and {wide} at width 64");
    assert_eq!(narrow, wide);
    assert!(wide <= 2_000, "one result vector and one scalar buffer per call");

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
