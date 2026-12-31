//! The capture benchmark counts calls. Streaming measures live requested bytes.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

pub struct Counted<const BYTES: bool>;
pub static CALLS: AtomicUsize = AtomicUsize::new(0);
pub static LIVE: AtomicUsize = AtomicUsize::new(0);
pub static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: GlobalAlloc requires matching allocation and deallocation, no
// unwinding and no access to client storage. Both methods delegate unchanged
// to System. The default zeroed and realloc paths use this same pair. All
// bookkeeping uses independent statics, nonallocating atomics and wrapping
// arithmetic. No pointer is retained or dereferenced by the counters.
unsafe impl<const BYTES: bool> GlobalAlloc for Counted<BYTES> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: GlobalAlloc::alloc's caller supplies a valid nonzero layout.
        // System receives that exact layout. We return its pointer or null as is.
        let ptr = unsafe { System.alloc(layout) };
        if BYTES {
            if !ptr.is_null() {
                let previous = LIVE.fetch_add(layout.size(), Relaxed);
                PEAK.fetch_max(previous.wrapping_add(layout.size()), Relaxed);
            }
        } else {
            CALLS.fetch_add(1, Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if BYTES {
            LIVE.fetch_sub(layout.size(), Relaxed);
        }
        // SAFETY: GlobalAlloc::dealloc's caller supplies a live block from
        // this allocator and its original layout. Only System allocates our
        // blocks, and the counter cannot free or change the block. Pass both
        // arguments unchanged to System and never use the block again.
        unsafe { System.dealloc(ptr, layout) }
    }
}
