//! Host policy for one report on two trusted, in-process ticket shards.
use super::Ticket;
use linqr::guard::Permit;
use linqr::ir::Scalar;
use linqr::prelude::*;
use linqr_codec::Console;
use linqr_stream::CompleteSnapshot;
use linqr_wire::{AllOrError, KeyedSelection, PreparedAnswer, Questions, WireLimits, WireResponse};
use serde_json::Value;
use std::collections::BTreeMap;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Part = CompleteSnapshot<Vec<Scalar>, Value>;
const SHARDS: [u64; 2] = [1, 2];
const REPORT: &str = "tickets where open = true order_by points desc select id, points";

/// The host replaces this binding on every grant, scope or membership change.
/// Queued work carries the epoch under which it was requested.
pub(super) struct Queue {
    epoch: u64,
    selection: KeyedSelection<Ticket>,
    global: PreparedAnswer<Ticket>,
}

impl Queue {
    pub(super) fn bind(permit: Permit<'static, Ticket>, epoch: u64) -> Result<Self> {
        // This report requires unmasked numeric sort values. Include points in
        // the key so a veil on that column refuses the selection at compile time.
        let local = permit
            .answers(AllOrError { max_rows: 16 })
            .allow_ordering()
            .with_key_columns(&["id", "points"]);
        let global = permit.answers(WireLimits {
            default_take: 2,
            max_take: 2,
        });
        Ok(Self {
            epoch,
            selection: Console::new("tickets", &local)?.parse(REPORT)?,
            global: Console::new("tickets", &global)?.parse(REPORT)?,
        })
    }

    // The host supplies the source ID from its own routing table. A remote
    // transport would also have to authenticate the peer and bind the reply.
    pub(super) fn read(&self, epoch: u64, source: u64, rows: &[Ticket]) -> Result<Part> {
        if epoch != self.epoch || !SHARDS.contains(&source) {
            return Err("stale or unknown route".into());
        }
        Ok(rows.ask(&self.selection)?.snapshot(source, epoch, None))
    }

    pub(super) fn merge(&self, parts: Vec<Part>) -> Result<WireResponse> {
        let mut by_source = BTreeMap::new();
        for part in parts {
            let source = part.identity().source;
            if !SHARDS.contains(&source)
                || part.identity() != &self.selection.identity(source, self.epoch)
                || by_source.insert(source, part).is_some()
            {
                return Err("unexpected, stale or duplicate response".into());
            }
        }
        // Preserve configured shard order for ties, independent of arrival.
        let mut responses = Vec::new();
        for source in SHARDS {
            let part = by_source.remove(&source).ok_or("missing shard")?;
            let mut rows = Vec::new();
            for (key, row) in part.into_rows() {
                let id = row["id"].as_u64().ok_or("invalid ticket ID")?;
                let points = row["points"]
                    .as_i64()
                    .ok_or("missing or non-numeric points")?;
                if key != [Scalar::U64(id), Scalar::I64(points)] {
                    return Err("presented sort value differs from the authorized key".into());
                }
                rows.push(row);
            }
            responses.push(WireResponse::Rows(rows));
        }
        Ok(self.global.merge(responses)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Guard, SupportGuard, ticket};

    #[test]
    fn only_complete_current_responses_reach_merge() -> Result<()> {
        let permit = Permit::new(
            Ticket::rule(|t| t.tenant_id == 1),
            Guard::allow_unclassified().with(SupportGuard),
            (),
        );
        let revoked = Permit::new(
            Ticket::rule(|t| t.tenant_id == 1),
            Guard::allow_unclassified().with(crate::RevokePoints),
            (),
        );
        assert!(Queue::bind(revoked, 2).is_err());
        let queue = Queue::bind(permit.clone(), 1)?;
        let row = ticket(1, 1, true, 8, 0, "", "");
        let left = queue.read(1, 1, std::slice::from_ref(&row))?;
        let right = queue.read(1, 2, &[])?;
        assert!(queue.merge(vec![left.clone()]).is_err());
        assert!(queue.merge(vec![left.clone(), left.clone()]).is_err());
        assert!(queue.read(1, 3, &[]).is_err());
        let foreign = queue.selection.identity(3, 1).assert_complete(vec![], None);
        assert!(queue.merge(vec![left.clone(), foreign]).is_err());
        let other = Queue::bind(permit.clone(), 1)?;
        assert!(other.merge(vec![left.clone(), right.clone()]).is_err());
        let current = Queue::bind(permit, 2)?;
        assert!(current.read(1, 1, &[]).is_err());
        assert!(current.merge(vec![left.clone(), right.clone()]).is_err());
        for bad in [
            serde_json::json!({"id":1}),
            serde_json::json!({"id":1,"points":"8"}),
            serde_json::json!({"id":1,"points":9}),
        ] {
            let malformed = queue
                .selection
                .identity(1, 1)
                .assert_complete(vec![(vec![Scalar::U64(1), Scalar::I64(8)], bad)], None);
            assert!(queue.merge(vec![malformed, right.clone()]).is_err());
        }
        assert!(queue.merge(vec![right, left]).is_ok());
        let overflow: Vec<_> = (0..17)
            .map(|id| ticket(id, 1, true, 8, 0, "", ""))
            .collect();
        assert!(queue.read(1, 1, &overflow).is_err());
        Ok(())
    }
}
