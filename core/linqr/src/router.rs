//! Sub-linear standing-query event and CDC router (`Router<T>`).
//!
//! Register thousands of [`Rule<T>`] subscriptions once with [`Router::subscribe`], then match
//! incoming domain events in sub-linear time via [`Router::route`] / [`Router::route_into`], or
//! classify `(before, after)` change-data-capture pairs into per-subscription [`Delta`] transitions
//! via [`Router::route_cdc`]. Use [`Router::route_pair`] for projected answers.
//!
//! Indexing is 100% sound with respect to LinqR's two-valued null and checked-arithmetic semantics:
//! selective equality, `InSet`, nullness, range (`<`, `<=`, `>`, `>=`), and string prefix
//! (`starts_with`) guards narrow candidates before exact [`Rule::matches`] /
//! [`Delta::matching`] verification, while unindexable or fallible predicates fall back cleanly
//! to the candidate baseline.

use crate::Queryable;
use crate::ir::{
    CmpOp, Delta, EvalError, ExprId, ExprNode, FieldId, KnownExpr, LogicalStage, PlanArena, Rule,
    Scalar,
};
use std::collections::BTreeMap;
use std::fmt;

const MAX_DNF_BRANCHES: usize = 16;
const MAX_INSET_KEYS: usize = 32;

/// Opaque, monotonically increasing subscription identifier returned by [`Router::subscribe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SubId(pub u64);

impl fmt::Display for SubId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sub#{}", self.0)
    }
}

#[derive(Clone, Debug)]
enum TriggerAtom {
    Eq(FieldId, Scalar),
    InSet(FieldId, Vec<Scalar>),
    StartsWith(FieldId, String),
    IsNull(FieldId),
    Range(FieldId, CmpOp, Scalar),
    IsNotNull(FieldId),
}

impl TriggerAtom {
    fn priority(&self) -> u8 {
        match self {
            Self::Eq(_, _) => 0,
            Self::InSet(_, _) => 1,
            Self::StartsWith(_, s) if !s.is_empty() => 2,
            Self::IsNull(_) => 3,
            Self::Range(_, _, _) => 4,
            Self::StartsWith(_, _) => 5,
            Self::IsNotNull(_) => 6,
        }
    }
}

// Subscription ids are assigned in ascending order. Distinct DNF branches
// may select the same posting, so both operations must be idempotent.
fn update_ids(ids: &mut Vec<SubId>, id: SubId, add: bool) {
    if add {
        if ids.last() != Some(&id) {
            ids.push(id);
        }
    } else if let Ok(pos) = ids.binary_search(&id) {
        ids.remove(pos);
    }
}

struct SubEntry<T: Queryable> {
    filter: Rule<T>,
    plan: IndexPlan,
}

impl<T: Queryable> Clone for SubEntry<T> {
    fn clone(&self) -> Self {
        Self {
            filter: self.filter.clone(),
            plan: self.plan.clone(),
        }
    }
}

#[derive(Clone, Default, Debug)]
struct BytePrefixNode {
    subs: Vec<SubId>,
    children: BTreeMap<u8, BytePrefixNode>,
}

impl BytePrefixNode {
    fn insert(&mut self, bytes: &[u8], id: SubId) {
        let mut cur = self;
        for &b in bytes {
            cur = cur.children.entry(b).or_default();
        }
        update_ids(&mut cur.subs, id, true);
    }

    fn remove(&mut self, bytes: &[u8], id: SubId) {
        if let Some((&first, rest)) = bytes.split_first() {
            if let Some(child) = self.children.get_mut(&first) {
                child.remove(rest, id);
                if child.subs.is_empty() && child.children.is_empty() {
                    self.children.remove(&first);
                }
            }
        } else {
            update_ids(&mut self.subs, id, false);
        }
    }

    fn is_empty(&self) -> bool {
        self.subs.is_empty() && self.children.is_empty()
    }

    fn collect_prefixes(&self, bytes: &[u8], candidates: &mut Vec<SubId>) {
        let mut cur = self;
        candidates.extend_from_slice(&cur.subs);
        for &b in bytes {
            let Some(next) = cur.children.get(&b) else {
                break;
            };
            cur = next;
            candidates.extend_from_slice(&cur.subs);
        }
    }
}

#[derive(Clone, Default, Debug)]
struct FieldIndex {
    eq: BTreeMap<Scalar, Vec<SubId>>,
    is_null: Vec<SubId>,
    is_not_null: Vec<SubId>,
    prefix_trie: BytePrefixNode,
    lt: Vec<(Scalar, SubId)>,
    le: Vec<(Scalar, SubId)>,
    gt: Vec<(Scalar, SubId)>,
    ge: Vec<(Scalar, SubId)>,
}

impl FieldIndex {
    fn is_active(&self) -> bool {
        !self.eq.is_empty()
            || !self.is_null.is_empty()
            || !self.is_not_null.is_empty()
            || !self.prefix_trie.is_empty()
            || !self.lt.is_empty()
            || !self.le.is_empty()
            || !self.gt.is_empty()
            || !self.ge.is_empty()
    }

    fn update_eq(&mut self, value: &Scalar, id: SubId, add: bool) {
        if matches!(value, Scalar::Null) {
            update_ids(&mut self.is_null, id, add);
        } else if add {
            update_ids(self.eq.entry(value.clone()).or_default(), id, true);
        } else if let Some(ids) = self.eq.get_mut(value) {
            update_ids(ids, id, false);
            if ids.is_empty() {
                self.eq.remove(value);
            }
        }
    }

    fn update_bound(&mut self, op: CmpOp, bound: &Scalar, id: SubId, add: bool) {
        let postings = match op {
            CmpOp::Lt => &mut self.lt,
            CmpOp::Le => &mut self.le,
            CmpOp::Gt => &mut self.gt,
            CmpOp::Ge => &mut self.ge,
            CmpOp::Eq | CmpOp::Ne => unreachable!("ordered comparison required"),
        };
        match postings.binary_search_by(|(v, s)| (v, s).cmp(&(bound, &id))) {
            Err(i) if add => postings.insert(i, (bound.clone(), id)),
            Ok(i) if !add => {
                postings.remove(i);
            }
            _ => {}
        }
    }

    fn probe(&self, val: &Scalar, candidates: &mut Vec<SubId>) {
        if matches!(val, Scalar::Null) {
            candidates.extend_from_slice(&self.is_null);
            return;
        }

        candidates.extend_from_slice(&self.is_not_null);

        if let Some(ids) = self.eq.get(val) {
            candidates.extend_from_slice(ids);
        }

        if let Scalar::Str(s) = val
            && !self.prefix_trie.is_empty()
        {
            self.prefix_trie.collect_prefixes(s.as_bytes(), candidates);
        }

        if !self.lt.is_empty() {
            let start = self.lt.partition_point(|(b, _)| b <= val);
            candidates.extend(self.lt[start..].iter().map(|&(_, id)| id));
        }
        if !self.le.is_empty() {
            let start = self.le.partition_point(|(b, _)| b < val);
            candidates.extend(self.le[start..].iter().map(|&(_, id)| id));
        }
        if !self.gt.is_empty() {
            let end = self.gt.partition_point(|(b, _)| b < val);
            candidates.extend(self.gt[..end].iter().map(|&(_, id)| id));
        }
        if !self.ge.is_empty() {
            let end = self.ge.partition_point(|(b, _)| b <= val);
            candidates.extend(self.ge[..end].iter().map(|&(_, id)| id));
        }
    }
}

/// Inverted standing-query predicate index over entity `T`.
pub struct Router<T: Queryable> {
    next_id: u64,
    subs: BTreeMap<SubId, SubEntry<T>>,
    fields: Vec<FieldIndex>,
    field_subs: Vec<Vec<SubId>>,
    referenced_fields: Vec<u16>,
    always_candidates: Vec<SubId>,
}

impl<T: Queryable> Clone for Router<T> {
    fn clone(&self) -> Self {
        Self {
            next_id: self.next_id,
            subs: self.subs.clone(),
            fields: self.fields.clone(),
            field_subs: self.field_subs.clone(),
            referenced_fields: self.referenced_fields.clone(),
            always_candidates: self.always_candidates.clone(),
        }
    }
}

impl<T: Queryable> Default for Router<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Queryable> fmt::Debug for Router<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Router")
            .field("entity", &T::NAME)
            .field("subscriptions", &self.subs.len())
            .field(
                "active_fields",
                &self.fields.iter().filter(|field| field.is_active()).count(),
            )
            .field("always_candidates", &self.always_candidates.len())
            .finish()
    }
}

impl<T: Queryable> Router<T> {
    /// Creates an empty standing-query router for entity `T`.
    pub fn new() -> Self {
        let num_cols = T::schema().columns.len();
        Self {
            next_id: 1,
            subs: BTreeMap::new(),
            fields: vec![FieldIndex::default(); num_cols],
            field_subs: vec![Vec::new(); num_cols],
            referenced_fields: Vec::new(),
            always_candidates: Vec::new(),
        }
    }

    /// Number of active subscriptions registered in this router.
    pub fn len(&self) -> usize {
        self.subs.len()
    }

    /// Returns `true` when no subscriptions are registered.
    pub fn is_empty(&self) -> bool {
        self.subs.is_empty()
    }

    /// Returns `true` if `id` is currently registered.
    pub fn contains(&self, id: SubId) -> bool {
        self.subs.contains_key(&id)
    }

    /// Validates and indexes `filter`, returning its assigned [`SubId`].
    pub fn subscribe(&mut self, filter: Rule<T>) -> Result<SubId, EvalError> {
        filter.validate()?;
        let id = SubId(self.next_id);
        self.next_id += 1;

        let entry = SubEntry {
            plan: analyze_subscription(&filter),
            filter,
        };
        self.update_index(id, &entry, true);
        self.subs.insert(id, entry);
        Ok(id)
    }

    /// Validates column permissions on `filter` against `permit`, prepends `permit`'s sealed
    /// mandatory row scope ahead of `filter`, and indexes the combined subscription in this router.
    ///
    /// Out-of-scope rows are rejected by the mandatory scope before `filter` evaluates, so
    /// fallible user expressions never run on rows hidden by `permit`.
    #[cfg(feature = "guard")]
    pub fn subscribe_permitted(
        &mut self,
        permit: &crate::guard::Permit<'_, T>,
        filter: &Rule<T>,
    ) -> Result<SubId, crate::guard::GuardedError<EvalError>> {
        permit.check(filter.exists().plan())?;
        self.subscribe(permit.scoped_filter(filter))
            .map_err(crate::guard::GuardedError::Source)
    }

    /// Removes the subscription `id` and all of its inverted index postings.
    pub fn unsubscribe(&mut self, id: SubId) -> bool {
        let Some(entry) = self.subs.remove(&id) else {
            return false;
        };
        self.update_index(id, &entry, false);
        true
    }

    /// Routes `event` against all active subscriptions, returning matching [`SubId`]s in
    /// subscription order.
    pub fn route(&self, event: &T) -> Result<Vec<SubId>, EvalError> {
        let mut out = Vec::new();
        self.route_into(event, &mut out)?;
        Ok(out)
    }

    /// Routes `event` into a caller-owned buffer `out` (cleared before populating), returning
    /// matching [`SubId`]s in subscription order.
    pub fn route_into(&self, event: &T, out: &mut Vec<SubId>) -> Result<(), EvalError> {
        self.candidates([event], out);
        // Compact in place. On error only the verified prefix may be visible.
        let mut hits = 0;
        for i in 0..out.len() {
            let id = out[i];
            match self.subs[&id].filter.matches(event) {
                Ok(true) => {
                    out[hits] = id;
                    hits += 1;
                }
                Ok(false) => {}
                Err(err) => {
                    out.truncate(hits);
                    return Err(err);
                }
            }
        }
        out.truncate(hits);
        Ok(())
    }

    /// Return only the sides that match each subscription, in subscription order.
    /// A pair of matching rows need not differ. Let the listener compare its
    /// own presentation without reading unrelated fields for equality.
    #[allow(clippy::type_complexity)]
    pub fn route_pair<'a>(
        &self,
        before: Option<&'a T>,
        after: Option<&'a T>,
    ) -> Result<Vec<(SubId, Option<&'a T>, Option<&'a T>)>, EvalError> {
        let mut out = Vec::new();
        for (id, rule) in self.pair_candidates(before, after) {
            let (was, now) = rule.members(before, after)?;
            if was.is_some() || now.is_some() {
                out.push((id, was, now));
            }
        }
        Ok(out)
    }

    /// Compare whole entities for each matching subscription, in subscription order.
    /// For listeners with their own projection use [`Self::route_pair`].
    pub fn route_cdc<'a>(
        &self,
        before: Option<&'a T>,
        after: Option<&'a T>,
    ) -> Result<Vec<(SubId, Delta<&'a T>)>, EvalError> {
        let mut out = Vec::new();
        for (id, rule) in self.pair_candidates(before, after) {
            if let Some(delta) = Delta::matching(rule, before, after)? {
                out.push((id, delta));
            }
        }
        Ok(out)
    }

    fn pair_candidates(
        &self,
        before: Option<&T>,
        after: Option<&T>,
    ) -> impl Iterator<Item = (SubId, &Rule<T>)> {
        let mut ids = Vec::new();
        self.candidates(before.into_iter().chain(after), &mut ids);
        ids.into_iter().map(|id| (id, &self.subs[&id].filter))
    }

    fn candidates<'a>(&self, events: impl IntoIterator<Item = &'a T>, out: &mut Vec<SubId>)
    where
        T: 'a,
    {
        out.clear();
        let mut events = events.into_iter().peekable();
        if self.subs.is_empty() || events.peek().is_none() {
            return;
        }
        out.extend_from_slice(&self.always_candidates);
        for event in events {
            for &f in &self.referenced_fields {
                let field = &self.fields[f as usize];
                match event.field_scalar(FieldId(f)).checked() {
                    Err(_) => out.extend_from_slice(&self.field_subs[f as usize]),
                    Ok(val) if field.is_active() => field.probe(&val, out),
                    Ok(_) => {}
                }
            }
        }
        out.sort_unstable();
        out.dedup();
    }

    // Registration and removal use the same selected triggers. Neither
    // re-analyzing a filter nor translating it into a second plan is needed.
    fn update_index(&mut self, id: SubId, entry: &SubEntry<T>, add: bool) {
        match &entry.plan {
            IndexPlan::Impossible => {}
            IndexPlan::Always => update_ids(&mut self.always_candidates, id, add),
            IndexPlan::Triggers(atoms) => {
                for atom in atoms {
                    match atom {
                        TriggerAtom::Eq(f, v) => self.fields[f.0 as usize].update_eq(v, id, add),
                        TriggerAtom::InSet(f, values) => {
                            for v in values {
                                self.fields[f.0 as usize].update_eq(v, id, add);
                            }
                        }
                        TriggerAtom::StartsWith(f, prefix) => {
                            let trie = &mut self.fields[f.0 as usize].prefix_trie;
                            if add {
                                trie.insert(prefix.as_bytes(), id);
                            } else {
                                trie.remove(prefix.as_bytes(), id);
                            }
                        }
                        TriggerAtom::IsNull(f) => {
                            update_ids(&mut self.fields[f.0 as usize].is_null, id, add)
                        }
                        TriggerAtom::IsNotNull(f) => {
                            update_ids(&mut self.fields[f.0 as usize].is_not_null, id, add)
                        }
                        TriggerAtom::Range(f, op, bound) => {
                            self.fields[f.0 as usize].update_bound(*op, bound, id, add);
                        }
                    }
                }
            }
        }
        for field in entry.filter.needed_fields(false) {
            update_ids(&mut self.field_subs[usize::from(field.0)], id, add);
        }
        self.referenced_fields.clear();
        for (idx, field) in self.fields.iter().enumerate() {
            if field.is_active() || !self.field_subs[idx].is_empty() {
                self.referenced_fields.push(idx as u16);
            }
        }
    }
}

// ============================================================================
// Subscription DNF & Trigger Atom Extraction
// ============================================================================

#[derive(Clone)]
enum IndexPlan {
    Impossible,
    Always,
    Triggers(Vec<TriggerAtom>),
}

fn analyze_subscription<T: Queryable>(filter: &Rule<T>) -> IndexPlan {
    if let Some(known) = filter.known_filter() {
        return match known {
            KnownExpr::Field(fid) => {
                IndexPlan::Triggers(vec![TriggerAtom::Eq(fid, Scalar::Bool(true))])
            }
            KnownExpr::Signed(fid, CmpOp::Eq, n) => {
                IndexPlan::Triggers(vec![TriggerAtom::Eq(fid, Scalar::I64(n))])
            }
            KnownExpr::Unsigned(fid, CmpOp::Eq, n) => {
                IndexPlan::Triggers(vec![TriggerAtom::Eq(fid, Scalar::U64(n))])
            }
            KnownExpr::Signed(_, CmpOp::Ne, _) | KnownExpr::Unsigned(_, CmpOp::Ne, _) => {
                IndexPlan::Always
            }
            KnownExpr::Signed(fid, op, n) => {
                IndexPlan::Triggers(vec![TriggerAtom::Range(fid, op, Scalar::I64(n))])
            }
            KnownExpr::Unsigned(fid, op, n) => {
                IndexPlan::Triggers(vec![TriggerAtom::Range(fid, op, Scalar::U64(n))])
            }
        };
    }

    if filter.is_empty_plan() {
        return IndexPlan::Always;
    }

    let arena = filter.arena();
    let mut stage_exprs = Vec::new();
    for stage in filter.stages() {
        let LogicalStage::Filter(e) = stage else {
            return IndexPlan::Always;
        };
        // Checked arithmetic or invalid bound parameters require full evaluation,
        // whereas column validation (e.g. non-finite f64 or out-of-range DateTime) is
        // already trapped by `candidates` via `field_subs[f]`.
        if arena.is_fallible(*e) || arena.params().iter().any(|p| p.validate().is_err()) {
            return IndexPlan::Always;
        }
        stage_exprs.push(*e);
    }
    if stage_exprs.is_empty() {
        return IndexPlan::Always;
    }

    let mut branches: Vec<Vec<TriggerAtom>> = vec![Vec::new()];
    for e in stage_exprs {
        match extract_dnf_triggers(arena, e) {
            BranchSet::Impossible => return IndexPlan::Impossible,
            BranchSet::Unindexed => {}
            BranchSet::Branches(next) => {
                if branches.len().saturating_mul(next.len()) > MAX_DNF_BRANCHES {
                    // Keep existing conjunctive guards rather than blowing up DNF.
                    continue;
                }
                let mut combined = Vec::with_capacity(branches.len() * next.len());
                for b1 in &branches {
                    for b2 in &next {
                        let mut merged = Vec::with_capacity(b1.len() + b2.len());
                        merged.extend(b1.iter().cloned());
                        merged.extend(b2.iter().cloned());
                        combined.push(merged);
                    }
                }
                branches = combined;
            }
        }
    }

    let mut chosen = Vec::with_capacity(branches.len());
    for branch in branches {
        let Some(best) = branch.into_iter().min_by_key(TriggerAtom::priority) else {
            return IndexPlan::Always;
        };
        chosen.push(best);
    }
    if chosen.is_empty() {
        IndexPlan::Impossible
    } else {
        IndexPlan::Triggers(chosen)
    }
}

enum BranchSet {
    Impossible,
    Unindexed,
    Branches(Vec<Vec<TriggerAtom>>),
}

fn extract_dnf_triggers(arena: &PlanArena, id: ExprId) -> BranchSet {
    match arena.node(id) {
        ExprNode::ConstBool(false) => BranchSet::Impossible,
        ExprNode::ConstBool(true) => BranchSet::Unindexed,
        ExprNode::Field(fid) => {
            BranchSet::Branches(vec![vec![TriggerAtom::Eq(*fid, Scalar::Bool(true))]])
        }
        ExprNode::Not(inner) => {
            if let ExprNode::Field(fid) = arena.node(*inner) {
                BranchSet::Branches(vec![vec![TriggerAtom::Eq(*fid, Scalar::Bool(false))]])
            } else {
                BranchSet::Unindexed
            }
        }
        ExprNode::IsNull(inner) => match arena.node(*inner) {
            ExprNode::Field(fid) => BranchSet::Branches(vec![vec![TriggerAtom::IsNull(*fid)]]),
            _ => BranchSet::Unindexed,
        },
        ExprNode::IsNotNull(inner) => match arena.node(*inner) {
            ExprNode::Field(fid) => BranchSet::Branches(vec![vec![TriggerAtom::IsNotNull(*fid)]]),
            _ => BranchSet::Unindexed,
        },
        node @ (ExprNode::EqNullable(..) | ExprNode::Cmp(..)) => {
            let Some(cmp) = node.field_comparison(arena.nodes()) else {
                return BranchSet::Unindexed;
            };
            let val = arena.param(cmp.param);
            if matches!(val, Scalar::Invalid(_)) {
                return BranchSet::Unindexed;
            }
            if !cmp.null_safe && matches!(val, Scalar::Null) {
                return BranchSet::Impossible;
            }
            let fid = cmp.field;
            let val = val.clone();
            match cmp.op {
                CmpOp::Eq => BranchSet::Branches(vec![vec![TriggerAtom::Eq(fid, val)]]),
                CmpOp::Ne => BranchSet::Unindexed,
                ordered => BranchSet::Branches(vec![vec![TriggerAtom::Range(fid, ordered, val)]]),
            }
        }
        ExprNode::InSet(x, pid) => {
            let ExprNode::Field(fid) = arena.node(*x) else {
                return BranchSet::Unindexed;
            };
            let Scalar::List(list) = &arena.params[pid.0 as usize] else {
                return BranchSet::Unindexed;
            };
            if list.is_empty() {
                return BranchSet::Impossible;
            }
            let mut vals = Vec::new();
            let mut holds_null = false;
            for elem in list {
                match elem {
                    Scalar::Invalid(_) => return BranchSet::Unindexed,
                    Scalar::Null => holds_null = true,
                    value => vals.push(value.clone()),
                }
            }
            if vals.len() > MAX_INSET_KEYS {
                return BranchSet::Unindexed;
            }
            let mut branches = Vec::new();
            if !vals.is_empty() {
                branches.push(vec![TriggerAtom::InSet(*fid, vals)]);
            }
            // A list that holds null accepts a row whose field is null, as the filter does.
            if holds_null {
                branches.push(vec![TriggerAtom::IsNull(*fid)]);
            }
            BranchSet::Branches(branches)
        }
        ExprNode::StartsWith(x, pid) => match arena.node(*x) {
            ExprNode::Field(fid) => match &arena.params[pid.0 as usize] {
                Scalar::Str(s) => {
                    BranchSet::Branches(vec![vec![TriggerAtom::StartsWith(*fid, s.clone())]])
                }
                Scalar::Null => BranchSet::Impossible,
                _ => BranchSet::Unindexed,
            },
            _ => BranchSet::Unindexed,
        },
        ExprNode::And(arms) => {
            let mut acc: Vec<Vec<TriggerAtom>> = vec![Vec::new()];
            for arm in arms {
                match extract_dnf_triggers(arena, *arm) {
                    BranchSet::Impossible => return BranchSet::Impossible,
                    BranchSet::Unindexed => {}
                    BranchSet::Branches(next) => {
                        if acc.len().saturating_mul(next.len()) > MAX_DNF_BRANCHES {
                            continue;
                        }
                        let mut combined = Vec::with_capacity(acc.len() * next.len());
                        for b1 in &acc {
                            for b2 in &next {
                                let mut m = Vec::with_capacity(b1.len() + b2.len());
                                m.extend(b1.iter().cloned());
                                m.extend(b2.iter().cloned());
                                combined.push(m);
                            }
                        }
                        acc = combined;
                    }
                }
            }
            if acc.iter().all(Vec::is_empty) {
                BranchSet::Unindexed
            } else {
                BranchSet::Branches(acc)
            }
        }
        ExprNode::Or(arms) => {
            let mut union = Vec::new();
            for arm in arms {
                match extract_dnf_triggers(arena, *arm) {
                    BranchSet::Impossible => {}
                    BranchSet::Unindexed => return BranchSet::Unindexed,
                    BranchSet::Branches(b) => {
                        if union.len() + b.len() > MAX_DNF_BRANCHES {
                            return BranchSet::Unindexed;
                        }
                        union.extend(b);
                    }
                }
            }
            if union.is_empty() {
                BranchSet::Impossible
            } else {
                BranchSet::Branches(union)
            }
        }
        _ => BranchSet::Unindexed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, Queryable)]
    struct TradeEvent {
        id: u64,
        tenant_id: u64,
        symbol: String,
        price: i64,
        urgent: bool,
        tag: Option<String>,
    }

    #[test]
    fn raw_comparisons_agree_at_both_sides_and_on_the_boundary() {
        use CmpOp::*;
        #[derive(Clone, Debug, PartialEq, Queryable)]
        struct Row {
            value: i64,
        }

        let rows = vec![Row { value: 4 }, Row { value: 5 }, Row { value: 6 }];
        // Build raw nodes so capture cannot turn a reversed comparison into
        // a field-first inline predicate before the binders see it.
        for (op, reverse, expected) in [
            (Eq, Eq, [false, true, false]),
            (Ne, Ne, [true, false, true]),
            (Lt, Gt, [true, false, false]),
            (Le, Ge, [true, true, false]),
            (Gt, Lt, [false, false, true]),
            (Ge, Le, [false, true, true]),
        ] {
            assert_eq!(op.reversed(), reverse);
            for swapped in [false, true] {
                let filter = Rule::<Row>::try_from_expr(|b| {
                    let f = b.intern(ExprNode::Field(FieldId(0)));
                    let p = b.bind_param(Scalar::I64(5));
                    b.intern(if swapped {
                        ExprNode::Cmp(reverse, p, f)
                    } else {
                        ExprNode::Cmp(op, f, p)
                    })
                })
                .unwrap();
                let mut router = Router::new();
                let sub = router.subscribe(filter.clone()).unwrap();
                let selected = rows.query(filter.test()).all().unwrap();
                for (row, hit) in rows.iter().zip(expected) {
                    assert_eq!(filter.matches(row), Ok(hit));
                    assert_eq!(selected.contains(&row), hit);
                    assert_eq!(router.route(row).unwrap().contains(&sub), hit);
                }
            }
        }
    }

    #[test]
    fn removing_overlapping_plans_clears_every_posting_and_leaves_clones_intact() {
        let filters = [
            TradeEvent::rule(|e| e.urgent),
            TradeEvent::rule(|e| e.price > 9),
            TradeEvent::rule(|e| e.price >= 10),
            TradeEvent::rule(|e| e.price < 11),
            TradeEvent::rule(|e| e.price <= 10),
            TradeEvent::rule(|e| e.symbol.starts_with("ETH")),
            TradeEvent::rule(|e| e.tag.is_some()),
            TradeEvent::rule(|e| e.tag.is_none()),
            TradeEvent::rule(|e| e.id.is_in([1, 1, 2]) || e.id == 1),
            TradeEvent::rule(|e| e.price != 42),
        ];
        let mut router = Router::new();
        let ids: Vec<_> = filters
            .iter()
            .chain(&filters)
            .map(|f| router.subscribe(f.clone()).unwrap())
            .collect();
        let copy = router.clone();
        let mut event = TradeEvent {
            id: 1,
            tenant_id: 1,
            symbol: "ETH-USD".into(),
            price: 10,
            urgent: true,
            tag: None,
        };
        let mut buffer = vec![SubId(999)];
        for (i, &id) in ids.iter().enumerate() {
            assert!(router.unsubscribe(id));
            assert!(!router.unsubscribe(id));
            event.tag = (i % 2 == 0).then(|| "vip".to_owned());
            let expected = |skip| {
                ids.iter()
                    .enumerate()
                    .skip(skip)
                    .filter(|(n, _)| filters[n % filters.len()].matches(&event).unwrap())
                    .map(|(_, id)| *id)
                    .collect::<Vec<_>>()
            };
            router.route_into(&event, &mut buffer).unwrap();
            assert_eq!(buffer, expected(i + 1));
            assert_eq!(copy.route(&event).unwrap(), expected(0));
        }
        assert!(router.fields.iter().all(|f| !f.is_active()));
        assert!(router.always_candidates.is_empty());
        assert!(router.referenced_fields.is_empty());
        assert!(copy.route_cdc(None, None).unwrap().is_empty());
    }

    #[test]
    fn reusable_output_never_returns_unchecked_candidates_on_error() {
        #[derive(Queryable)]
        struct Sample {
            id: u64,
            detail: f64,
        }
        let mut router = Router::new();
        let first = router.subscribe(Sample::rule(|s| s.id == 1)).unwrap();
        router.subscribe(Sample::rule(|s| s.detail > 0.0)).unwrap();
        router.subscribe(Sample::rule(|s| s.id == 1)).unwrap();
        let bad = Sample {
            id: 1,
            detail: f64::NAN,
        };
        let mut out = vec![SubId(999)];
        assert_eq!(
            router.route_into(&bad, &mut out),
            Err(EvalError::NonFiniteFloat)
        );
        assert_eq!(out, [first]);
        router
            .route_into(&Sample { id: 2, detail: 0.0 }, &mut out)
            .unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn sublinear_routing_matches_10k_subscriptions_and_supports_unsubscribe() {
        let mut router = Router::<TradeEvent>::new();
        let mut tenant_subs = Vec::with_capacity(10_000);
        for tid in 0..10_000u64 {
            let sub = router
                .subscribe(TradeEvent::rule(move |e| {
                    e.tenant_id == tid && e.symbol.starts_with("BTC-") && e.price >= 50_000
                }))
                .unwrap();
            tenant_subs.push(sub);
        }

        let prefix_sub = router
            .subscribe(TradeEvent::rule(|e| {
                e.symbol.starts_with("BTC-USD") && (e.tag.is_none() || e.urgent)
            }))
            .unwrap();

        let ev = TradeEvent {
            id: 1,
            tenant_id: 4_242,
            symbol: "BTC-USD-PERP".into(),
            price: 62_500,
            urgent: false,
            tag: None,
        };

        let matched = router.route(&ev).unwrap();
        assert_eq!(matched, vec![tenant_subs[4_242], prefix_sub]);

        assert!(router.unsubscribe(tenant_subs[4_242]));
        assert_eq!(router.route(&ev).unwrap(), vec![prefix_sub]);
    }

    #[test]
    fn route_cdc_emits_entered_modified_and_exited_deltas_across_subscriptions() {
        let mut router = Router::<TradeEvent>::new();
        let whale_sub = router
            .subscribe(TradeEvent::rule(|e| e.tenant_id == 7 && e.price >= 1_000))
            .unwrap();
        let small_sub = router
            .subscribe(TradeEvent::rule(|e| e.tenant_id == 7 && e.price < 1_000))
            .unwrap();

        let before = TradeEvent {
            id: 9,
            tenant_id: 7,
            symbol: "ETH-USD".into(),
            price: 800,
            urgent: false,
            tag: None,
        };
        let after = TradeEvent {
            id: 9,
            tenant_id: 7,
            symbol: "ETH-USD".into(),
            price: 1_500,
            urgent: true,
            tag: None,
        };

        // `before` (800) -> `after` (1500): enters `whale_sub`, exits `small_sub`!
        assert_eq!(
            router.route_pair(Some(&before), Some(&after)).unwrap(),
            [
                (whale_sub, None, Some(&after)),
                (small_sub, Some(&before), None)
            ]
        );
        assert_eq!(
            router.route_pair(Some(&after), Some(&after)).unwrap(),
            [(whale_sub, Some(&after), Some(&after))]
        );
        assert!(
            router
                .route_cdc(Some(&after), Some(&after))
                .unwrap()
                .is_empty()
        );
        let deltas = router.route_cdc(Some(&before), Some(&after)).unwrap();
        assert_eq!(
            deltas,
            vec![
                (whale_sub, Delta::Entered(&after)),
                (small_sub, Delta::Exited(&before)),
            ]
        );

        // `after` (1500) -> `after2` (1800): modified inside `whale_sub`!
        let mut after2 = after.clone();
        after2.price = 1_800;
        let deltas_mod = router.route_cdc(Some(&after), Some(&after2)).unwrap();
        assert_eq!(
            deltas_mod,
            vec![(
                whale_sub,
                Delta::Modified {
                    before: &after,
                    after: &after2
                }
            )]
        );
    }

    #[test]
    fn router_evaluates_only_referenced_fields_and_preserves_short_circuit_error_semantics() {
        #[derive(Clone, Debug, PartialEq, Queryable)]
        struct Telemetry {
            id: u64,
            tenant: u64,
            active_metric: f64,
            unrelated_metric: f64,
        }

        let mut router = Router::<Telemetry>::new();
        let filters = vec![
            // Short-circuits BEFORE `active_metric` when `tenant != 1`!
            Telemetry::rule(|t| t.tenant == 1 && t.active_metric > 10.0),
            // Does not mention `active_metric` or `unrelated_metric` at all!
            Telemetry::rule(|t| t.tenant == 2),
        ];
        let ids: Vec<SubId> = filters
            .iter()
            .cloned()
            .map(|f| router.subscribe(f).unwrap())
            .collect();

        let oracle = |ev: &Telemetry| -> Result<Vec<SubId>, EvalError> {
            let mut expected = Vec::new();
            for (id, f) in ids.iter().copied().zip(&filters) {
                if f.matches(ev)? {
                    expected.push(id);
                }
            }
            Ok(expected)
        };

        // 1. Unreferenced `unrelated_metric = NAN` MUST NOT fail routing!
        let ev_unrelated_nan = Telemetry {
            id: 1,
            tenant: 1,
            active_metric: 25.0,
            unrelated_metric: f64::NAN,
        };
        assert_eq!(router.route(&ev_unrelated_nan), oracle(&ev_unrelated_nan));
        assert_eq!(router.route(&ev_unrelated_nan).unwrap(), vec![ids[0]]);

        // 2. Referenced `active_metric = NAN`, but short-circuited by `tenant == 2` (`tenant == 1` is false)!
        let ev_short_circuited_nan = Telemetry {
            id: 2,
            tenant: 2,
            active_metric: f64::NAN,
            unrelated_metric: f64::INFINITY,
        };
        assert_eq!(
            router.route(&ev_short_circuited_nan),
            oracle(&ev_short_circuited_nan)
        );
        assert_eq!(router.route(&ev_short_circuited_nan).unwrap(), vec![ids[1]]);

        // 3. Referenced `active_metric = NAN` when `tenant == 1` DOES reach `active_metric > 10.0` -> `Err`!
        let ev_reached_nan = Telemetry {
            id: 3,
            tenant: 1,
            active_metric: f64::NAN,
            unrelated_metric: 0.0,
        };
        assert_eq!(router.route(&ev_reached_nan), oracle(&ev_reached_nan));
        assert!(matches!(
            router.route(&ev_reached_nan),
            Err(EvalError::NonFiniteFloat)
        ));

        // 4. Even when `active_metric` is on the LEFT of `&&` (not chosen as primary Eq trigger),
        //    reaching `active_metric = NAN` on `tenant = 2` still fails identically to `Rule::matches`!
        let left_nan_filter = Telemetry::rule(|t| t.active_metric > 10.0 && t.tenant == 1);
        let left_id = router.subscribe(left_nan_filter.clone()).unwrap();
        assert_eq!(
            router.route(&ev_short_circuited_nan),
            left_nan_filter
                .matches(&ev_short_circuited_nan)
                .map(|_| vec![left_id])
        );
        assert!(matches!(
            router.route(&ev_short_circuited_nan),
            Err(EvalError::NonFiniteFloat)
        ));
    }

    #[test]
    fn a_list_that_holds_null_routes_rows_whose_field_is_null() {
        #[derive(Clone, Debug, Queryable)]
        struct Signal {
            id: i64,
            tag: Option<String>,
        }
        let signal = |id, tag: Option<&str>| Signal {
            id,
            tag: tag.map(str::to_owned),
        };

        let filters = [
            Signal::rule(|s| s.tag.is_in([None, Some("vip".to_owned())])),
            Signal::rule(|s| s.tag.is_in([None::<String>])),
            Signal::rule(|s| {
                s.tag
                    .is_in([Some("vip".to_owned()), Some("staff".to_owned())])
            }),
            Signal::rule(|s| s.id > 0 && s.tag.is_in([None, Some("staff".to_owned())])),
        ];
        let mut router = Router::<Signal>::new();
        let ids: Vec<SubId> = filters
            .iter()
            .map(|f| router.subscribe(f.clone()).unwrap())
            .collect();

        // Every delivery is exactly what each filter decides on its own.
        for event in [
            signal(1, None),
            signal(2, Some("vip")),
            signal(3, Some("staff")),
            signal(4, Some("guest")),
            signal(0, None),
        ] {
            let expected: Vec<SubId> = filters
                .iter()
                .zip(&ids)
                .filter(|(f, _)| f.matches(&event).unwrap())
                .map(|(_, id)| *id)
                .collect();
            assert_eq!(router.route(&event).unwrap(), expected, "{event:?}");
        }
        assert_eq!(
            router.route(&signal(1, None)).unwrap(),
            [ids[0], ids[1], ids[3]]
        );

        // Leaving removes the null posting with the others.
        router.unsubscribe(ids[1]);
        assert_eq!(router.route(&signal(1, None)).unwrap(), [ids[0], ids[3]]);
    }

    #[test]
    fn float_range_subscriptions_are_indexed_and_still_trap_nan() {
        #[derive(Clone, Debug, Queryable)]
        struct Sensor {
            id: i64,
            temp: f64,
        }

        let mut router = Router::<Sensor>::new();
        for i in 0..1_000 {
            let threshold = f64::from(i);
            router
                .subscribe(Sensor::rule(|s| {
                    s.temp >= threshold && s.temp < threshold + 1.0
                }))
                .unwrap();
        }
        assert!(
            router.always_candidates.is_empty(),
            "float range subscriptions should be indexed, not in always_candidates"
        );
        let hits = router.route(&Sensor { id: 1, temp: 42.5 }).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(
            router.route(&Sensor {
                id: 2,
                temp: f64::NAN
            }),
            Err(EvalError::NonFiniteFloat)
        );
    }

    #[cfg(feature = "guard")]
    #[test]
    fn permitted_route_outlives_the_borrowed_review_context() {
        use crate::guard::Guard;
        #[derive(Queryable)]
        struct Item {
            id: u64,
        }
        let mut router = Router::<Item>::new();
        let sub = {
            let context = String::from("reviewer");
            let grant = Guard::allow_unclassified().on(&context);
            router
                .subscribe_permitted(&grant, &Item::rule(|i| i.id == 7))
                .unwrap()
        };
        assert_eq!(router.route(&Item { id: 7 }).unwrap(), vec![sub]);
    }

    #[cfg(feature = "guard")]
    #[test]
    fn subscribe_permitted_enforces_column_grants_and_sealed_scope_before_fallible_predicates() {
        use crate::entity::ColumnDef;
        use crate::guard::{
            AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError, Permit,
        };

        #[derive(Clone, Debug, Queryable)]
        struct Item {
            tenant: i64,
            divisor: i64,
            secret: i64,
        }

        struct DenySecret;
        impl GuardContributor<()> for DenySecret {
            fn check_column(&self, col: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
                if col.path == ["secret"] {
                    AccessDecision::Deny("secret forbidden".into())
                } else {
                    AccessDecision::Abstain
                }
            }
        }

        let guard = Guard::allow_unclassified().with(DenySecret);
        let permit_a = Permit::new(Item::rule(|i| i.tenant == 1), guard, ());
        let permit_b = Permit::from(Item::rule(|i| i.divisor >= 0));
        let narrowed = permit_a.and(&permit_b);

        let mut router = Router::<Item>::new();
        // Denied column is refused before registering anything.
        let denied = router.subscribe_permitted(&narrowed, &Item::rule(|i| i.secret > 0));
        assert!(matches!(denied, Err(GuardedError::Denied(_))));
        assert!(router.is_empty());

        // Fallible user predicate must never run on out-of-scope rows.
        let sub = router
            .subscribe_permitted(&narrowed, &Item::rule(|i| 100 / i.divisor > 10))
            .unwrap();
        assert_eq!(
            router
                .route(&Item {
                    tenant: 2,
                    divisor: 0,
                    secret: 99,
                })
                .unwrap(),
            Vec::<SubId>::new(),
            "out-of-scope row with divisor == 0 must not trigger DivisionByZero"
        );
        assert_eq!(
            router.route(&Item {
                tenant: 1,
                divisor: 0,
                secret: 99,
            }),
            Err(EvalError::DivisionByZero),
            "in-scope row with divisor == 0 must propagate DivisionByZero"
        );
        assert_eq!(
            router
                .route(&Item {
                    tenant: 1,
                    divisor: 5,
                    secret: 99,
                })
                .unwrap(),
            vec![sub]
        );
    }
}
