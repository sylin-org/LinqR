//! Sub-linear standing-query event and CDC router (`Router<T>`).
//!
//! Register thousands of [`Filter<T>`] subscriptions once with [`Router::subscribe`], then match
//! incoming domain events in sub-linear time via [`Router::route`] / [`Router::route_into`], or
//! classify `(before, after)` change-data-capture pairs into per-subscription [`Delta`] transitions
//! via [`Router::route_cdc`].
//!
//! Indexing is 100% sound with respect to LinqR's two-valued null and checked-arithmetic semantics:
//! selective equality, `InSet`, nullness, range (`<`, `<=`, `>`, `>=`), and string prefix
//! (`starts_with`) guards narrow candidates before exact [`Filter::matches`] /
//! [`Filter::transition`] verification, while unindexable or fallible predicates fall back cleanly
//! to the candidate baseline.

use crate::ir::{CmpOp, Delta, EvalError, ExprId, ExprNode, FieldId, Filter, KnownExpr, LogicalStage, PlanArena, Scalar};
use crate::Queryable;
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

#[derive(Clone, Debug)]
enum PostingReceipt {
    Always,
    Eq(u16, Scalar),
    StartsWith(u16, String),
    IsNull(u16),
    IsNotNull(u16),
    Lt(u16, Scalar),
    Le(u16, Scalar),
    Gt(u16, Scalar),
    Ge(u16, Scalar),
}

struct SubEntry<T: Queryable> {
    filter: Filter<T>,
    receipts: Vec<PostingReceipt>,
}

impl<T: Queryable> Clone for SubEntry<T> {
    fn clone(&self) -> Self {
        Self {
            filter: self.filter.clone(),
            receipts: self.receipts.clone(),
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
        if cur.subs.last() != Some(&id) {
            cur.subs.push(id);
        }
    }

    fn remove(&mut self, bytes: &[u8], id: SubId) {
        if let Some((&first, rest)) = bytes.split_first() {
            if let Some(child) = self.children.get_mut(&first) {
                child.remove(rest, id);
                if child.subs.is_empty() && child.children.is_empty() {
                    self.children.remove(&first);
                }
            }
        } else if let Ok(pos) = self.subs.binary_search(&id) {
            self.subs.remove(pos);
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

    fn insert_bound(vec: &mut Vec<(Scalar, SubId)>, bound: Scalar, id: SubId) {
        let item = (bound, id);
        if let Err(pos) = vec.binary_search(&item) {
            vec.insert(pos, item);
        }
    }

    fn remove_bound(vec: &mut Vec<(Scalar, SubId)>, bound: &Scalar, id: SubId) {
        let start = vec.partition_point(|(b, _)| b < bound);
        if let Some(rel) = vec[start..].iter().take_while(|(b, _)| b == bound).position(|(_, s)| *s == id) {
            vec.remove(start + rel);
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

        if let Scalar::Str(s) = val {
            if !self.prefix_trie.is_empty() {
                self.prefix_trie.collect_prefixes(s.as_bytes(), candidates);
            }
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
    active_fields: Vec<u16>,
    referenced_fields: Vec<u16>,
    always_candidates: Vec<SubId>,
    impossible_count: usize,
}

impl<T: Queryable> Clone for Router<T> {
    fn clone(&self) -> Self {
        Self {
            next_id: self.next_id,
            subs: self.subs.clone(),
            fields: self.fields.clone(),
            field_subs: self.field_subs.clone(),
            active_fields: self.active_fields.clone(),
            referenced_fields: self.referenced_fields.clone(),
            always_candidates: self.always_candidates.clone(),
            impossible_count: self.impossible_count,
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
            .field("active_fields", &self.active_fields.len())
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
            active_fields: Vec::new(),
            referenced_fields: Vec::new(),
            always_candidates: Vec::new(),
            impossible_count: 0,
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
    pub fn subscribe(&mut self, filter: Filter<T>) -> Result<SubId, EvalError> {
        filter.validate()?;
        let id = SubId(self.next_id);
        self.next_id += 1;

        let plan_result = analyze_subscription(&filter);
        let mut receipts = Vec::new();
        match plan_result {
            IndexPlan::Impossible => {
                // Static `ConstBool(false)`: never triggers on any event.
                self.impossible_count += 1;
            }
            IndexPlan::Always => {
                self.always_candidates.push(id);
                receipts.push(PostingReceipt::Always);
            }
            IndexPlan::Triggers(atoms) => {
                for atom in atoms {
                    self.install_trigger(id, atom, &mut receipts);
                }
            }
        }

        for field in filter.needed_fields(false) {
            self.field_subs[usize::from(field.0)].push(id);
        }
        self.refresh_active_fields();
        self.subs.insert(id, SubEntry { filter, receipts });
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
        permit: &crate::guard::Permit<T>,
        filter: Filter<T>,
    ) -> Result<SubId, crate::guard::GuardedError<EvalError>> {
        permit.check(filter.clone().exists().plan())?;
        let effective = permit.scoped_filter(&filter);
        self.subscribe(effective)
            .map_err(crate::guard::GuardedError::Source)
    }

    /// Removes the subscription `id` and all of its inverted index postings.
    pub fn unsubscribe(&mut self, id: SubId) -> bool {
        let Some(entry) = self.subs.remove(&id) else {
            return false;
        };
        for field in entry.filter.needed_fields(false) {
            self.field_subs[usize::from(field.0)].retain(|&s| s != id);
        }
        if entry.receipts.is_empty() {
            self.impossible_count = self.impossible_count.saturating_sub(1);
        }
        for receipt in entry.receipts {
            match receipt {
                PostingReceipt::Always => {
                    if let Ok(pos) = self.always_candidates.binary_search(&id) {
                        self.always_candidates.remove(pos);
                    }
                }
                PostingReceipt::Eq(f, val) => {
                    let fi = &mut self.fields[f as usize];
                    if let Some(list) = fi.eq.get_mut(&val) {
                        if let Ok(pos) = list.binary_search(&id) {
                            list.remove(pos);
                        }
                        if list.is_empty() {
                            fi.eq.remove(&val);
                        }
                    }
                }
                PostingReceipt::StartsWith(f, prefix) => {
                    self.fields[f as usize]
                        .prefix_trie
                        .remove(prefix.as_bytes(), id);
                }
                PostingReceipt::IsNull(f) => {
                    let list = &mut self.fields[f as usize].is_null;
                    if let Ok(pos) = list.binary_search(&id) {
                        list.remove(pos);
                    }
                }
                PostingReceipt::IsNotNull(f) => {
                    let list = &mut self.fields[f as usize].is_not_null;
                    if let Ok(pos) = list.binary_search(&id) {
                        list.remove(pos);
                    }
                }
                PostingReceipt::Lt(f, b) => {
                    FieldIndex::remove_bound(&mut self.fields[f as usize].lt, &b, id);
                }
                PostingReceipt::Le(f, b) => {
                    FieldIndex::remove_bound(&mut self.fields[f as usize].le, &b, id);
                }
                PostingReceipt::Gt(f, b) => {
                    FieldIndex::remove_bound(&mut self.fields[f as usize].gt, &b, id);
                }
                PostingReceipt::Ge(f, b) => {
                    FieldIndex::remove_bound(&mut self.fields[f as usize].ge, &b, id);
                }
            }
        }
        self.refresh_active_fields();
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
        out.clear();
        if self.subs.is_empty() {
            return Ok(());
        }
        let mut candidates = Vec::new();
        self.collect_candidates(event, &mut candidates);
        candidates.sort_unstable();
        candidates.dedup();

        for id in candidates {
            if let Some(sub) = self.subs.get(&id) {
                if sub.filter.matches(event)? {
                    out.push(id);
                }
            }
        }
        Ok(())
    }

    /// Routes a `(before, after)` CDC pair across all active subscriptions, returning
    /// `(SubId, Delta<&'a T>)` transitions (`Entered`, `Modified`, `Exited`) in subscription order.
    pub fn route_cdc<'a>(
        &self,
        before: Option<&'a T>,
        after: Option<&'a T>,
    ) -> Result<Vec<(SubId, Delta<&'a T>)>, EvalError> {
        if self.subs.is_empty() || (before.is_none() && after.is_none()) {
            return Ok(Vec::new());
        }

        let mut candidates = Vec::new();
        if let Some(b) = before {
            self.collect_candidates(b, &mut candidates);
        }
        if let Some(a) = after {
            self.collect_candidates(a, &mut candidates);
        }
        candidates.sort_unstable();
        candidates.dedup();

        let mut out = Vec::new();
        for id in candidates {
            if let Some(sub) = self.subs.get(&id) {
                if let Some(delta) = sub.filter.transition(before, after)? {
                    out.push((id, delta));
                }
            }
        }
        Ok(out)
    }

    fn collect_candidates(&self, event: &T, candidates: &mut Vec<SubId>) {
        candidates.extend_from_slice(&self.always_candidates);
        for &f in &self.referenced_fields {
            match event.field_scalar(FieldId(f)).checked() {
                Err(_) => {
                    candidates.extend_from_slice(&self.field_subs[f as usize]);
                }
                Ok(val) if self.fields[f as usize].is_active() => {
                    self.fields[f as usize].probe(&val, candidates);
                }
                Ok(_) => {}
            }
        }
    }

    fn refresh_active_fields(&mut self) {
        self.active_fields.clear();
        self.referenced_fields.clear();
        for (idx, fi) in self.fields.iter().enumerate() {
            let active = fi.is_active();
            if active {
                self.active_fields.push(idx as u16);
            }
            if active || !self.field_subs[idx].is_empty() {
                self.referenced_fields.push(idx as u16);
            }
        }
    }

    fn install_trigger(
        &mut self,
        id: SubId,
        atom: TriggerAtom,
        receipts: &mut Vec<PostingReceipt>,
    ) {
        match atom {
            TriggerAtom::Eq(fid, val) => {
                if matches!(val, Scalar::Null) {
                    let list = &mut self.fields[fid.0 as usize].is_null;
                    if list.last() != Some(&id) {
                        list.push(id);
                        receipts.push(PostingReceipt::IsNull(fid.0));
                    }
                } else {
                    let list = self.fields[fid.0 as usize].eq.entry(val.clone()).or_default();
                    if list.last() != Some(&id) {
                        list.push(id);
                        receipts.push(PostingReceipt::Eq(fid.0, val));
                    }
                }
            }
            TriggerAtom::InSet(fid, vals) => {
                for val in vals {
                    if matches!(val, Scalar::Null) {
                        continue;
                    }
                    let list = self.fields[fid.0 as usize].eq.entry(val.clone()).or_default();
                    if list.last() != Some(&id) {
                        list.push(id);
                        receipts.push(PostingReceipt::Eq(fid.0, val));
                    }
                }
            }
            TriggerAtom::StartsWith(fid, prefix) => {
                self.fields[fid.0 as usize]
                    .prefix_trie
                    .insert(prefix.as_bytes(), id);
                receipts.push(PostingReceipt::StartsWith(fid.0, prefix));
            }
            TriggerAtom::IsNull(fid) => {
                let list = &mut self.fields[fid.0 as usize].is_null;
                if list.last() != Some(&id) {
                    list.push(id);
                    receipts.push(PostingReceipt::IsNull(fid.0));
                }
            }
            TriggerAtom::IsNotNull(fid) => {
                let list = &mut self.fields[fid.0 as usize].is_not_null;
                if list.last() != Some(&id) {
                    list.push(id);
                    receipts.push(PostingReceipt::IsNotNull(fid.0));
                }
            }
            TriggerAtom::Range(fid, op, bound) => {
                let fi = &mut self.fields[fid.0 as usize];
                match op {
                    CmpOp::Lt => {
                        FieldIndex::insert_bound(&mut fi.lt, bound.clone(), id);
                        receipts.push(PostingReceipt::Lt(fid.0, bound));
                    }
                    CmpOp::Le => {
                        FieldIndex::insert_bound(&mut fi.le, bound.clone(), id);
                        receipts.push(PostingReceipt::Le(fid.0, bound));
                    }
                    CmpOp::Gt => {
                        FieldIndex::insert_bound(&mut fi.gt, bound.clone(), id);
                        receipts.push(PostingReceipt::Gt(fid.0, bound));
                    }
                    CmpOp::Ge => {
                        FieldIndex::insert_bound(&mut fi.ge, bound.clone(), id);
                        receipts.push(PostingReceipt::Ge(fid.0, bound));
                    }
                    CmpOp::Eq | CmpOp::Ne => unreachable!("Range uses ordered CmpOp only"),
                }
            }
        }
    }
}

// ============================================================================
// Subscription DNF & Trigger Atom Extraction
// ============================================================================

enum IndexPlan {
    Impossible,
    Always,
    Triggers(Vec<TriggerAtom>),
}

fn flip_cmp(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Eq => CmpOp::Eq,
        CmpOp::Ne => CmpOp::Ne,
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
    }
}

fn analyze_subscription<T: Queryable>(filter: &Filter<T>) -> IndexPlan {
    if let Some(known) = filter.known_filter() {
        return match known {
            KnownExpr::Field(fid) => IndexPlan::Triggers(vec![TriggerAtom::Eq(fid, Scalar::Bool(true))]),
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
        // already trapped by `collect_candidates` via `field_subs[f]`.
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
        ExprNode::Field(fid) => BranchSet::Branches(vec![vec![TriggerAtom::Eq(*fid, Scalar::Bool(true))]]),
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
        ExprNode::EqNullable(x, y) => match (arena.node(*x), arena.node(*y)) {
            (ExprNode::Field(fid), ExprNode::Param(pid))
            | (ExprNode::Param(pid), ExprNode::Field(fid)) => {
                let val = arena.params[pid.0 as usize].clone();
                if matches!(val, Scalar::Invalid(_)) {
                    BranchSet::Unindexed
                } else {
                    BranchSet::Branches(vec![vec![TriggerAtom::Eq(*fid, val)]])
                }
            }
            _ => BranchSet::Unindexed,
        },
        ExprNode::Cmp(op, x, y) => {
            let (fid, norm_op, pid) = match (arena.node(*x), arena.node(*y)) {
                (ExprNode::Field(fid), ExprNode::Param(pid)) => (*fid, *op, *pid),
                (ExprNode::Param(pid), ExprNode::Field(fid)) => (*fid, flip_cmp(*op), *pid),
                _ => return BranchSet::Unindexed,
            };
            let val = arena.params[pid.0 as usize].clone();
            if matches!(val, Scalar::Null | Scalar::Invalid(_)) {
                // Any two-valued comparison with `Null` evaluates to `false`!
                return if matches!(val, Scalar::Null) {
                    BranchSet::Impossible
                } else {
                    BranchSet::Unindexed
                };
            }
            match norm_op {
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
    fn sublinear_routing_matches_10k_subscriptions_and_supports_unsubscribe() {
        let mut router = Router::<TradeEvent>::new();
        let mut tenant_subs = Vec::with_capacity(10_000);
        for tid in 0..10_000u64 {
            let sub = router
                .subscribe(TradeEvent::filter(move |e| {
                    e.tenant_id == tid && e.symbol.starts_with("BTC-") && e.price >= 50_000
                }))
                .unwrap();
            tenant_subs.push(sub);
        }

        let prefix_sub = router
            .subscribe(TradeEvent::filter(|e| {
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
            .subscribe(TradeEvent::filter(|e| e.tenant_id == 7 && e.price >= 1_000))
            .unwrap();
        let small_sub = router
            .subscribe(TradeEvent::filter(|e| e.tenant_id == 7 && e.price < 1_000))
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
            Telemetry::filter(|t| t.tenant == 1 && t.active_metric > 10.0),
            // Does not mention `active_metric` or `unrelated_metric` at all!
            Telemetry::filter(|t| t.tenant == 2),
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
        //    reaching `active_metric = NAN` on `tenant = 2` still fails identically to `Filter::matches`!
        let left_nan_filter = Telemetry::filter(|t| t.active_metric > 10.0 && t.tenant == 1);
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
        let signal = |id, tag: Option<&str>| Signal { id, tag: tag.map(str::to_owned) };

        let filters = [
            Signal::filter(|s| s.tag.is_in([None, Some("vip".to_owned())])),
            Signal::filter(|s| s.tag.is_in([None::<String>])),
            Signal::filter(|s| s.tag.is_in([Some("vip".to_owned()), Some("staff".to_owned())])),
            Signal::filter(|s| s.id > 0 && s.tag.is_in([None, Some("staff".to_owned())])),
        ];
        let mut router = Router::<Signal>::new();
        let ids: Vec<SubId> = filters.iter().map(|f| router.subscribe(f.clone()).unwrap()).collect();

        // Every delivery is exactly what each filter decides on its own.
        for event in [signal(1, None), signal(2, Some("vip")), signal(3, Some("staff")), signal(4, Some("guest")), signal(0, None)] {
            let expected: Vec<SubId> = filters
                .iter()
                .zip(&ids)
                .filter(|(f, _)| f.matches(&event).unwrap())
                .map(|(_, id)| *id)
                .collect();
            assert_eq!(router.route(&event).unwrap(), expected, "{event:?}");
        }
        assert_eq!(router.route(&signal(1, None)).unwrap(), [ids[0], ids[1], ids[3]]);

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
                .subscribe(Sensor::filter(|s| s.temp >= threshold && s.temp < threshold + 1.0))
                .unwrap();
        }
        assert!(
            router.always_candidates.is_empty(),
            "float range subscriptions should be indexed, not in always_candidates"
        );
        let hits = router.route(&Sensor { id: 1, temp: 42.5 }).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(
            router.route(&Sensor { id: 2, temp: f64::NAN }),
            Err(EvalError::NonFiniteFloat)
        );
    }

    #[cfg(feature = "guard")]
    #[test]
    fn subscribe_permitted_enforces_column_grants_and_sealed_scope_before_fallible_predicates() {
        use crate::entity::ColumnDef;
        use crate::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError, Permit};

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
        let permit_a = Permit::new(Item::filter(|i| i.tenant == 1), guard, ());
        let permit_b = Permit::from_filter(Item::filter(|i| i.divisor >= 0));
        let narrowed = permit_a.and_permit(&permit_b);

        let mut router = Router::<Item>::new();
        // Denied column is refused before registering anything.
        let denied = router.subscribe_permitted(&narrowed, Item::filter(|i| i.secret > 0));
        assert!(matches!(denied, Err(GuardedError::Denied(_))));
        assert!(router.is_empty());

        // Fallible user predicate must never run on out-of-scope rows.
        let sub = router
            .subscribe_permitted(&narrowed, Item::filter(|i| 100 / i.divisor > 10))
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
