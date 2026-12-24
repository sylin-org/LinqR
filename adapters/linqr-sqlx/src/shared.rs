use sqlx::{Database, Pool};
use std::sync::Arc;
use tokio::sync::Mutex;

pub(super) enum Target<'a, D: Database> {
    PoolRef(&'a Pool<D>),
    PoolOwned(Arc<Pool<D>>),
    Tx(Arc<Mutex<&'a mut D::Connection>>),
}

impl<D: Database> Clone for Target<'_, D> {
    fn clone(&self) -> Self {
        match self {
            Self::PoolRef(p) => Self::PoolRef(p),
            Self::PoolOwned(p) => Self::PoolOwned(p.clone()),
            Self::Tx(tx) => Self::Tx(tx.clone()),
        }
    }
}

impl<D: Database> Target<'_, D> {
    pub(super) fn pool(&self) -> Option<&Pool<D>> {
        match self {
            Self::PoolRef(p) => Some(p),
            Self::PoolOwned(p) => Some(p),
            Self::Tx(_) => None,
        }
    }

    pub(super) fn same_database(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Tx(a), Self::Tx(b)) => Arc::ptr_eq(a, b),
            (a, b) => match (a.pool(), b.pool()) {
                (Some(pa), Some(pb)) => Arc::ptr_eq(&pa.connect_options(), &pb.connect_options()),
                _ => false,
            },
        }
    }
}

// SQLx implements Executor for &Pool and &mut Connection. Build and
// execute the statement inside the same transaction guard as before.
macro_rules! on_target {
    ($target:expr, |$executor:ident| $body:expr) => {
        match &$target {
            Target::PoolRef(pool) => {
                let $executor = *pool;
                $body
            }
            Target::PoolOwned(pool) => {
                let $executor = pool.as_ref();
                $body
            }
            Target::Tx(tx) => {
                let mut guard = tx.lock().await;
                let $executor = &mut **guard;
                $body
            }
        }
    };
}

pub(super) use on_target;
