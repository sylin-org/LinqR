use linqr::prelude::*;

#[derive(Queryable, Clone)]
struct Flags {
    id: u64,
    a: bool,
    b: bool,
    c: bool,
    d: bool,
    e: bool,
    f: bool,
    g: bool,
}

fn main() {
    // Explicit `q!` works on wide entities without `#[linqr(val)]`.
    let _ok = Flags::plan().query(q!(|f| f.a && !f.g));
    // Unadorned concolic capture exceeds the 64-state budget at compile time.
    let _too_wide = Flags::plan().query(|f| f.a);
}
