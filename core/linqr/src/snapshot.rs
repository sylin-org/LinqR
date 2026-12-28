//! Provenance of a complete keyed answer. Pages cannot establish absence.
use std::sync::Arc;

/// Process-local identity of one selection, including its key and presentation.
/// Clone to keep the selection. Allocate a fresh identity if its meaning changes.
#[derive(Clone, Debug, Default)]
pub struct SelectionId(Arc<()>);

impl PartialEq for SelectionId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for SelectionId {}

impl SelectionId {
    /// The host identifies the logical source and the current grant generation.
    pub fn bind(&self, source: u64, policy_epoch: u64) -> SnapshotIdentity {
        SnapshotIdentity {
            selection: self.clone(),
            source,
            policy_epoch,
        }
    }
}

/// The source, selection and policy epoch shared by a snapshot and its change log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotIdentity {
    selection: SelectionId,
    /// Stable logical source ID, assigned by the host.
    pub source: u64,
    /// Change this whenever the effective grant, scope or veil changes.
    pub policy_epoch: u64,
}

impl SnapshotIdentity {
    /// Start a distinct manual subscription. Reuse this identity for its entire lifetime.
    pub fn new(source: u64, policy_epoch: u64) -> Self {
        SelectionId::default().bind(source, policy_epoch)
    }

    /// Assert that these rows are the entire authorized answer at one consistent read.
    /// A page, truncated response or partially failed traversal cannot satisfy this contract.
    /// Supply a revision from the same read to anchor subsequent ordered changes.
    pub fn assert_complete<K, V>(
        &self,
        rows: Vec<(K, V)>,
        revision: Option<u64>,
    ) -> CompleteSnapshot<K, V> {
        CompleteSnapshot {
            identity: self.clone(),
            rows,
            revision,
        }
    }
}

/// A complete keyed answer with immutable provenance. Equal revisions may
/// represent refreshed current state. A revision alone never proves completeness.
///
/// ```compile_fail
/// use linqr::snapshot::CompleteSnapshot;
/// let page = vec![(1, 2)];
/// let _: CompleteSnapshot<i32,i32> = page.into();
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompleteSnapshot<K, V> {
    identity: SnapshotIdentity,
    rows: Vec<(K, V)>,
    revision: Option<u64>,
}

impl<K, V> CompleteSnapshot<K, V> {
    /// Subscription that produced this answer.
    pub fn identity(&self) -> &SnapshotIdentity {
        &self.identity
    }
    /// Optional nondecreasing revision supplied with the read.
    pub fn revision(&self) -> Option<u64> {
        self.revision
    }
    /// Consume the answer. The extracted rows have no proof of completeness.
    pub fn into_rows(self) -> Vec<(K, V)> {
        self.rows
    }
}
