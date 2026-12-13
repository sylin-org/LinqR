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
}
