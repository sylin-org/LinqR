#![forbid(unsafe_code)]
use futures_util::stream;
use linqr::{prelude::*, value::Timestamp};
use linqr_stream::{Feed, TimedInput};
use std::{sync::Arc, time::Duration};

#[derive(Queryable, Clone)]
struct Observation {
    id: i64,
    #[linqr(ignore)]
    payload: Arc<[f32]>,
    #[linqr(ignore)]
    bytes: Arc<[u8]>,
    #[linqr(ignore)]
    witness: Option<Arc<Buffers>>,
}

struct Buffers {
    payload: Arc<[f32]>,
    bytes: Arc<[u8]>,
}

impl Buffers {
    fn check(&self, row: &Observation) {
        assert!(Arc::ptr_eq(&row.payload, &self.payload));
        assert!(Arc::ptr_eq(&row.bytes, &self.bytes));
    }
}

// A count window discards each row after evaluating its predicate.
impl Drop for Observation {
    fn drop(&mut self) {
        self.witness.as_ref().unwrap().check(self);
    }
}

#[tokio::test]
async fn filter_take_sustained_and_window_never_copy_or_rebuild_buffers() {
    let original = Arc::new(Buffers {
        payload: Arc::from([1.5, 3.0]),
        bytes: Arc::from([1, 2, 3]),
    });
    let make = |id| Observation {
        id,
        payload: original.payload.clone(),
        bytes: original.bytes.clone(),
        witness: Some(original.clone()),
    };
    let mut selected = Feed::new(stream::iter([make(0), make(1), make(2)]))
        .query(|r| r.id > 0)
        .take(1)
        .all()
        .await
        .unwrap();
    assert_eq!(selected.len(), 1);
    let row = selected.pop().unwrap();
    assert_eq!(row.id, 1);
    original.check(&row);

    let t = Timestamp::from_micros;
    let mut alerts = Feed::replay([TimedInput::arrival(t(0), row), TimedInput::tick(t(1))])
        .sustained(Duration::from_micros(1), 1, |r| r.id)
        .stream(Observation::rule(|r| r.id == 1))
        .await
        .unwrap();
    let row = alerts.pop().unwrap().row;
    original.check(&row);
    let counts = Feed::replay([TimedInput::arrival(t(1), row), TimedInput::tick(t(1))])
        .window(Duration::from_micros(1), 1)
        .query(|r| r.id == 1)
        .count()
        .await
        .unwrap();
    assert_eq!(counts[0].count, 1);
    assert_eq!(Arc::strong_count(&original.payload), 1);
    assert_eq!(Arc::strong_count(&original.bytes), 1);
}
