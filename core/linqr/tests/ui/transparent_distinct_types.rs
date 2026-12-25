use linqr::prelude::*;

#[derive(Queryable, Clone, Copy, PartialEq, Eq)]
#[linqr(transparent)]
struct TenantId(u64);

#[derive(Queryable, Clone, Copy, PartialEq, Eq)]
#[linqr(transparent)]
struct UserId(u64);

#[derive(Queryable)]
struct Record {
    tenant: TenantId,
    user: UserId,
}

fn main() {
    let _ = Record::plan().query(|r| r.tenant == r.user);
}
