//! Capture the identity before the read and serialize revocation and publication
//! under the same exclusive host access. A restart creates a fresh selection.
use linqr::ir::Scalar;
use linqr::snapshot::SnapshotIdentity;
use linqr_stream::KeyedChange;
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};

#[derive(Clone, Debug, PartialEq, Eq)]
enum DeliveryState {
    AwaitingBaseline(SnapshotIdentity),
    Live(SnapshotIdentity),
    Revoked,
}

/// The host checks authorization again at delivery, even for in-flight changes.
pub(super) struct DeliveryHost {
    state: DeliveryState,
    max_generation: u64,
    pub(super) outbound: VecDeque<(SnapshotIdentity, KeyedChange<Vec<Scalar>, Value>)>,
    pub(super) consumer_view: BTreeMap<Vec<Scalar>, Value>,
}

impl DeliveryHost {
    pub(super) fn new(identity: SnapshotIdentity) -> Self {
        let generation = identity.policy_epoch;
        assert!(generation > 0);
        Self {
            state: DeliveryState::AwaitingBaseline(identity),
            max_generation: generation,
            outbound: VecDeque::new(),
            consumer_view: BTreeMap::new(),
        }
    }

    pub(super) fn revoke(&mut self) {
        self.state = DeliveryState::Revoked;
        self.outbound.clear();
        self.consumer_view.clear();
    }

    pub(super) fn reauthorize(&mut self, identity: SnapshotIdentity) -> bool {
        let generation = identity.policy_epoch;
        if generation <= self.max_generation {
            return false;
        }
        self.revoke();
        self.max_generation = generation;
        self.state = DeliveryState::AwaitingBaseline(identity);
        true
    }

    pub(super) fn deliver(
        &mut self,
        identity: &SnapshotIdentity,
        change: KeyedChange<Vec<Scalar>, Value>,
    ) -> bool {
        match &self.state {
            DeliveryState::AwaitingBaseline(current)
                if identity == current && change.is_baseline() =>
            {
                self.state = DeliveryState::Live(current.clone());
            }
            DeliveryState::Live(current) if identity == current => {}
            _ => return false,
        }
        change.apply(&mut self.consumer_view);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use linqr_stream::KeyedView;
    use serde_json::json;
    use std::sync::{Barrier, Mutex};

    fn baseline(
        id: &SnapshotIdentity,
        revision: u64,
    ) -> linqr_stream::CompleteSnapshot<Vec<Scalar>, Value> {
        id.assert_complete(
            vec![(vec![Scalar::U64(1)], json!({"points": 8}))],
            Some(revision),
        )
    }

    #[test]
    fn publication_contract_across_revocation_and_restart() {
        let first = SnapshotIdentity::new(1, 1);
        let mut view = KeyedView::new(1);
        let mut host = DeliveryHost::new(first.clone());
        assert!(host.deliver(&first, view.reset(baseline(&first, 1)).unwrap()));
        assert!(view.refresh(baseline(&first, 2)).unwrap().is_none());
        assert_eq!(view.last_revision(), Some(2));

        // Hold a real, already reconciled result outside the queue while the
        // authority changes. A cancellation check at dequeue is insufficient.
        let late = view
            .refresh(first.assert_complete(vec![], Some(3)))
            .unwrap()
            .unwrap();
        let host = Mutex::new(host);
        let gate = Barrier::new(2);
        let next = SnapshotIdentity::new(1, 2);
        std::thread::scope(|scope| {
            let pending = scope.spawn(|| {
                gate.wait();
                host.lock().unwrap().deliver(&first, late)
            });
            {
                let mut host = host.lock().unwrap();
                host.revoke();
                assert!(host.reauthorize(next.clone()));
                let fresh = KeyedView::new(1).reset(baseline(&next, 1)).unwrap();
                assert!(host.deliver(&next, fresh));
            }
            gate.wait();
            assert!(!pending.join().unwrap());
        });
        assert_eq!(host.into_inner().unwrap().consumer_view.len(), 1);

        // An equal numeric epoch cannot prove continuity after restart.
        let restarted = SnapshotIdentity::new(1, 2);
        let mut host = DeliveryHost::new(restarted.clone());
        assert!(!host.deliver(&next, KeyedChange::Baseline(vec![])));
        assert!(!host.deliver(&restarted, KeyedChange::Batch(vec![])));
        let fresh = KeyedView::new(1).reset(baseline(&restarted, 1)).unwrap();
        assert!(host.deliver(&restarted, fresh));
        assert_eq!(host.consumer_view.len(), 1);
    }
}
