//! Shared key-value access planner and order-preserving byte-key codec for embedded and
//! ordered key-value adapters (`linqr-redb`, RocksDB, fjall, LMDB).
//!
//! [`KvCompiler`] analyzes a value-free [`PhysicalTemplate`] into a cacheable [`KvPlan`] that
//! determines, for each relation slot, whether the entity's declared `#[linqr(key)]` allows:
//!
//! - [`KvAccess::AlwaysEmpty`] — provably zero matching rows (e.g., `ConstBool(false)` or empty `IN`),
//! - [`KvAccess::PointGet`] — exact primary/composite key lookup (`O(log N)`),
//! - [`KvAccess::MultiPointGet`] — batched point lookups (e.g., `id.is_in(..)` and `.seam()` probes),
//! - [`KvAccess::KeyRange`] — lexicographic key prefix or range scan over an ordered KV B-tree/LSM,
//! - [`KvAccess::FullScan`] — fallback when no leading infallible key predicate applies.

pub use crate::cache::{ArtifactCache, ArtifactCacheStats, PlanCompiler};
pub use crate::plan::{PhysicalTemplate, RelationSlot};

use crate::plan::{
    expression_is_fallible, CmpOp, ColType, ExprId, ExprNode, FieldId, ParamId, PhysicalSubquery,
    Scalar, Schema, TypedNode, ValueKind,
};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::ops::Bound;
use std::sync::Arc;

/// The owner of the notes the key-value planner reads from a schema.
pub const OWNER: &str = "kv";

/// Default bucket/table name for an entity: the `bucket` note under `"kv"`, falling back to
/// `"relational"` `table`, or the type name in snake case with a plain English plural.
pub fn bucket_name(schema: &Schema) -> String {
    if let Some(name) = schema
        .note(OWNER, "bucket")
        .or_else(|| schema.note("relational", "table"))
    {
        return name.to_owned();
    }
    crate::default_plural_name(schema.entity)
}

// ============================================================================
// Order-preserving canonical byte-key encoding
// ============================================================================

/// Appends an order-preserving canonical byte representation of `scalar` into `out`.
///
/// Byte-lexicographic order of encoded keys matches LinqR's exact `Scalar` order:
/// - `Null` (`0x00`) sorts before every non-null value (`0x01` + payload).
/// - Signed integers flip their sign bit so negative values sort before non-negative ones.
/// - `f64` normalizes `-0.0` to `0.0` and maps finite IEEE-754 bits into total numeric order.
/// - `Decimal` uses [`Decimal::to_ordered_bytes`](crate::plan::Decimal::to_ordered_bytes).
/// - `Sym` encodes its declaration ordinal (`u16` big-endian).
/// - `Str` and `Bytes` use null-escaped encoding (`0x00` -> `0x00 0xFF`, terminated by `0x00 0x00`),
///   preserving exact byte-lexicographic order including embedded NUL bytes and prefix ordering
///   across composite keys.
///
/// Returns `false` if `scalar` cannot be encoded as an ordered key (e.g., non-finite float,
/// `List`, or `Invalid`).
pub fn encode_scalar_key(scalar: &Scalar, out: &mut Vec<u8>) -> bool {
    match scalar {
        Scalar::Null => {
            out.push(0x00);
            true
        }
        Scalar::Bool(b) => {
            out.push(0x01);
            out.push(u8::from(*b));
            true
        }
        Scalar::I64(v) => {
            out.push(0x01);
            let ordered = (*v as u64) ^ (1u64 << 63);
            out.extend_from_slice(&ordered.to_be_bytes());
            true
        }
        Scalar::U64(v) => {
            out.push(0x01);
            out.extend_from_slice(&v.to_be_bytes());
            true
        }
        Scalar::F64(r) => {
            if !r.is_finite() {
                return false;
            }
            out.push(0x01);
            let v = if r.0 == 0.0 { 0.0f64 } else { r.0 };
            let bits = v.to_bits();
            let ordered = if (bits >> 63) == 0 {
                bits ^ (1u64 << 63)
            } else {
                !bits
            };
            out.extend_from_slice(&ordered.to_be_bytes());
            true
        }
        Scalar::Decimal(d) => {
            out.push(0x01);
            out.extend_from_slice(&d.to_ordered_bytes());
            true
        }
        Scalar::Date(days) => {
            out.push(0x01);
            let ordered = (*days as u32) ^ (1u32 << 31);
            out.extend_from_slice(&ordered.to_be_bytes());
            true
        }
        Scalar::Timestamp(us) => {
            out.push(0x01);
            let ordered = (*us as u64) ^ (1u64 << 63);
            out.extend_from_slice(&ordered.to_be_bytes());
            true
        }
        Scalar::Uuid(u) => {
            out.push(0x01);
            out.extend_from_slice(&u.to_be_bytes());
            true
        }
        Scalar::Sym(s) => {
            out.push(0x01);
            out.extend_from_slice(&s.ord.to_be_bytes());
            true
        }
        Scalar::Str(s) => {
            out.push(0x01);
            encode_escaped_bytes(s.as_bytes(), out);
            true
        }
        Scalar::Bytes(b) => {
            out.push(0x01);
            encode_escaped_bytes(b, out);
            true
        }
        Scalar::Vector(_) | Scalar::List(_) | Scalar::Invalid(_) => false,
    }
}

fn encode_escaped_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    // Classic order-preserving null-escape: 0x00 -> [0x00, 0xFF], terminator [0x00, 0x00].
    // Because 0x00 < any byte and [0x00, 0x00] < [0x00, 0xFF], a prefix always sorts before a
    // longer string, embedded NULs sort before 0x01, and composite fields stay unambiguously framed.
    out.reserve(bytes.len() + 2);
    for &b in bytes {
        if b == 0x00 {
            out.push(0x00);
            out.push(0xFF);
        } else {
            out.push(b);
        }
    }
    out.push(0x00);
    out.push(0x00);
}

/// Encodes a composite key (one or more [`Scalar`]s in declaration order) into an order-preserving
/// byte key. Returns `None` if any element is non-encodable.
pub fn encode_composite_key(parts: &[Scalar]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for p in parts {
        if !encode_scalar_key(p, &mut out) {
            return None;
        }
    }
    Some(out)
}

/// Returns the smallest byte vector strictly greater than every key starting with `prefix`,
/// or `None` if `prefix` is empty or consists solely of `0xFF` bytes.
pub fn prefix_successor(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut next = prefix.to_vec();
    while let Some(last) = next.last_mut() {
        if *last < 0xFF {
            *last += 1;
            return Some(next);
        }
        next.pop();
    }
    None
}

// ============================================================================
// Value-free KV access plan & artifact cache
// ============================================================================

/// Value-free KV execution plan for every relation slot in a [`PhysicalTemplate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KvPlan {
    pub relations: Vec<RelationKvPlan>,
}

/// Access plan and enum-ranking metadata for one [`RelationSlot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelationKvPlan {
    pub slot: RelationSlot,
    pub schema: &'static Schema,
    pub access: KvAccess,
    /// Authoritative enum variant tables recorded on `Field` nodes in the template.
    pub enum_variants: Vec<(usize, &'static [&'static str])>,
}

impl RelationKvPlan {
    /// Returns the authoritative variant table for `col_idx`.
    pub fn variants_for(&self, col_idx: usize) -> &'static [&'static str] {
        if let Ok(pos) = self.enum_variants.binary_search_by_key(&col_idx, |&(c, _)| c) {
            return self.enum_variants[pos].1;
        }
        self.schema
            .columns
            .get(col_idx)
            .and_then(|c| c.variants)
            .unwrap_or(&[])
    }
}

/// Value-free key-access strategy for one relation slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KvAccess {
    /// Leading infallible predicate is `ConstBool(false)` or empty `IN` on a key column.
    AlwaysEmpty,
    /// Exact equality on all key fields (`schema.key[0..len]`).
    PointGet { key_params: Vec<ParamId> },
    /// Exact equality on leading key fields `0..prefix_params.len()` plus `IN` on the final key field.
    MultiPointGet {
        prefix_params: Vec<ParamId>,
        in_param: ParamId,
    },
    /// Exact equality on leading key fields `0..prefix_params.len()` plus optional lower/upper
    /// range bounds on `schema.key[prefix_params.len()]`.
    KeyRange {
        prefix_params: Vec<ParamId>,
        lower: Option<(ParamId, bool)>,
        upper: Option<(ParamId, bool)>,
    },
    /// Scan every key in the bucket.
    FullScan,
}

/// Concrete byte-key lookup or range resolved against runtime query parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedKvAccess {
    Empty,
    Points(Vec<Vec<u8>>),
    Range {
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
    },
    FullScan,
}

impl RelationKvPlan {
    /// Resolves this relation's value-free [`KvAccess`] against runtime `params`.
    pub fn resolve(&self, params: &[Scalar]) -> ResolvedKvAccess {
        let schema = self.schema;
        if schema.key.is_empty() {
            return match self.access {
                KvAccess::AlwaysEmpty => ResolvedKvAccess::Empty,
                _ => ResolvedKvAccess::FullScan,
            };
        }
        // If any key column's node-level enum table differs from the stored schema table,
        // fall back to FullScan so stored key ordering cannot diverge from template ranking.
        for &kf in schema.key {
            let idx = kf.0 as usize;
            if schema.columns[idx].ty == ColType::Sym {
                let stored = schema.columns[idx].variants.unwrap_or(&[]);
                let node_v = self.variants_for(idx);
                if !std::ptr::eq(stored, node_v) && stored != node_v {
                    return ResolvedKvAccess::FullScan;
                }
            }
        }

        match &self.access {
            KvAccess::AlwaysEmpty => ResolvedKvAccess::Empty,
            KvAccess::FullScan => ResolvedKvAccess::FullScan,
            KvAccess::PointGet { key_params } => {
                let mut key = Vec::new();
                for (&kf, &pid) in schema.key.iter().zip(key_params) {
                    let v = &params[pid.0 as usize];
                    if *v == Scalar::Null && !schema.columns[kf.0 as usize].nullable {
                        return ResolvedKvAccess::Empty;
                    }
                    if !encode_scalar_key(v, &mut key) {
                        return ResolvedKvAccess::FullScan;
                    }
                }
                ResolvedKvAccess::Points(vec![key])
            }
            KvAccess::MultiPointGet {
                prefix_params,
                in_param,
            } => {
                let mut prefix = Vec::new();
                for (&kf, &pid) in schema.key.iter().zip(prefix_params) {
                    let v = &params[pid.0 as usize];
                    if *v == Scalar::Null && !schema.columns[kf.0 as usize].nullable {
                        return ResolvedKvAccess::Empty;
                    }
                    if !encode_scalar_key(v, &mut prefix) {
                        return ResolvedKvAccess::FullScan;
                    }
                }
                let Scalar::List(items) = &params[in_param.0 as usize] else {
                    return ResolvedKvAccess::FullScan;
                };
                if items.is_empty() {
                    return ResolvedKvAccess::Empty;
                }
                let mut points = Vec::with_capacity(items.len());
                for item in items {
                    let mut full = prefix.clone();
                    if !encode_scalar_key(item, &mut full) {
                        return ResolvedKvAccess::FullScan;
                    }
                    points.push(full);
                }
                points.sort();
                points.dedup();
                ResolvedKvAccess::Points(points)
            }
            KvAccess::KeyRange {
                prefix_params,
                lower,
                upper,
            } => {
                let mut prefix = Vec::new();
                for (&kf, &pid) in schema.key.iter().zip(prefix_params) {
                    let v = &params[pid.0 as usize];
                    if *v == Scalar::Null && !schema.columns[kf.0 as usize].nullable {
                        return ResolvedKvAccess::Empty;
                    }
                    if !encode_scalar_key(v, &mut prefix) {
                        return ResolvedKvAccess::FullScan;
                    }
                }
                let bound_col_pos = prefix_params.len();
                let is_last_key_col = bound_col_pos + 1 == schema.key.len();

                let start = match *lower {
                    Some((pid, inclusive)) => {
                        let v = &params[pid.0 as usize];
                        if *v == Scalar::Null {
                            // Ordered comparison with NULL is always false in LinqR.
                            return ResolvedKvAccess::Empty;
                        }
                        let mut k = prefix.clone();
                        if !encode_scalar_key(v, &mut k) {
                            return ResolvedKvAccess::FullScan;
                        }
                        if inclusive {
                            Bound::Included(k)
                        } else if is_last_key_col {
                            Bound::Excluded(k)
                        } else {
                            match prefix_successor(&k) {
                                Some(succ) => Bound::Included(succ),
                                None => return ResolvedKvAccess::Empty,
                            }
                        }
                    }
                    None => {
                        // If there is an upper bound on a nullable column, skip leading NULLs (0x00).
                        if upper.is_some()
                            && bound_col_pos < schema.key.len()
                            && schema.columns[schema.key[bound_col_pos].0 as usize].nullable
                        {
                            let mut k = prefix.clone();
                            k.push(0x01);
                            Bound::Included(k)
                        } else if prefix.is_empty() {
                            Bound::Unbounded
                        } else {
                            Bound::Included(prefix.clone())
                        }
                    }
                };

                let end = match *upper {
                    Some((pid, inclusive)) => {
                        let v = &params[pid.0 as usize];
                        if *v == Scalar::Null {
                            return ResolvedKvAccess::Empty;
                        }
                        let mut k = prefix.clone();
                        if !encode_scalar_key(v, &mut k) {
                            return ResolvedKvAccess::FullScan;
                        }
                        if !inclusive {
                            Bound::Excluded(k)
                        } else if is_last_key_col {
                            Bound::Included(k)
                        } else {
                            match prefix_successor(&k) {
                                Some(succ) => Bound::Excluded(succ),
                                None => Bound::Unbounded,
                            }
                        }
                    }
                    None => {
                        if prefix.is_empty() {
                            Bound::Unbounded
                        } else {
                            match prefix_successor(&prefix) {
                                Some(succ) => Bound::Excluded(succ),
                                None => Bound::Unbounded,
                            }
                        }
                    }
                };

                ResolvedKvAccess::Range { start, end }
            }
        }
    }
}

/// Value-free planner turning a [`PhysicalTemplate`] into a [`KvPlan`].
pub struct KvCompiler;

impl PlanCompiler for KvCompiler {
    type Artifact = KvPlan;
    type Refusal = Infallible;

    fn compile(tpl: &PhysicalTemplate) -> Result<KvPlan, Infallible> {
        Ok(plan_kv(tpl))
    }
}

static KV_CACHE: ArtifactCache<KvPlan> = ArtifactCache::new();

/// Compiles or fetches a cached [`KvPlan`] for `tpl`, returning `(plan, cache_hit)`.
pub fn compile_cached_kv(tpl: &PhysicalTemplate) -> (Arc<KvPlan>, bool) {
    KV_CACHE
        .get_or_compile::<KvCompiler>(tpl)
        .expect("KvCompiler is infallible")
}

/// Statistics for the shared [`KvCompiler`] artifact cache.
pub fn kv_cache_stats() -> ArtifactCacheStats {
    KV_CACHE.stats()
}

/// Compiles a [`PhysicalTemplate`] into a [`KvPlan`] without caching.
pub fn plan_kv(tpl: &PhysicalTemplate) -> KvPlan {
    let mut builder = KvPlanBuilder::default();

    if let Some(join) = &tpl.join {
        let mut ranges: Vec<(u16, u16, RelationSlot)> = Vec::with_capacity(1 + join.steps.len());
        let base_width = join.base.schema.columns.len() as u16;
        builder.register_subquery(RelationSlot(0), &join.base);
        ranges.push((0, base_width, RelationSlot(0)));
        for step in &join.steps {
            builder.register_subquery(step.relation_slot, &step.right);
            ranges.push((
                step.left_width,
                step.left_width + step.right_width,
                step.relation_slot,
            ));
        }
        builder.record_enum_variants_joined(&tpl.nodes, &ranges);
        for seg in &tpl.groups {
            for block in &seg.blocks {
                for sj in &block.semi_joins {
                    builder.register_subquery(sj.relation_slot, &sj.right);
                }
            }
        }
        for block in &tpl.blocks {
            for sj in &block.semi_joins {
                builder.register_subquery(sj.relation_slot, &sj.right);
            }
        }
    } else {
        let first_block = tpl
            .groups
            .first()
            .and_then(|g| g.blocks.first())
            .or_else(|| tpl.blocks.first());
        let access = first_block
            .and_then(|b| b.filter)
            .map_or(KvAccess::FullScan, |fid| {
                extract_kv_access(tpl.schema, &tpl.nodes, fid)
            });
        builder.set_slot(RelationSlot(0), tpl.schema, access);
        builder.record_enum_variants_single(RelationSlot(0), &tpl.nodes);
        for seg in &tpl.groups {
            for block in &seg.blocks {
                for sj in &block.semi_joins {
                    builder.register_subquery(sj.relation_slot, &sj.right);
                }
            }
        }
        for block in &tpl.blocks {
            for sj in &block.semi_joins {
                builder.register_subquery(sj.relation_slot, &sj.right);
            }
        }
    }

    builder.finish()
}

#[derive(Default)]
struct KvPlanBuilder {
    slots: Vec<Option<KvSlotAcc>>,
}

struct KvSlotAcc {
    schema: &'static Schema,
    access: KvAccess,
    enum_variants: BTreeMap<usize, &'static [&'static str]>,
}

impl KvPlanBuilder {
    fn set_slot(&mut self, slot: RelationSlot, schema: &'static Schema, access: KvAccess) {
        let idx = slot.0 as usize;
        if self.slots.len() <= idx {
            self.slots.resize_with(idx + 1, || None);
        }
        self.slots[idx] = Some(KvSlotAcc {
            schema,
            access,
            enum_variants: BTreeMap::new(),
        });
    }

    fn record_enum_variants_single(&mut self, slot: RelationSlot, nodes: &[TypedNode]) {
        let acc = self.slots[slot.0 as usize].as_mut().expect("slot exists");
        for node in nodes {
            if let ExprNode::Field(fid) = node.op
                && let ValueKind::Enum(meta) = node.ty.kind
            {
                acc.enum_variants.insert(fid.0 as usize, meta.variants);
            }
        }
    }

    fn record_enum_variants_joined(
        &mut self,
        nodes: &[TypedNode],
        ranges: &[(u16, u16, RelationSlot)],
    ) {
        for node in nodes {
            if let ExprNode::Field(fid) = node.op
                && let ValueKind::Enum(meta) = node.ty.kind
            {
                for &(start, end, slot) in ranges {
                    if fid.0 >= start && fid.0 < end {
                        if let Some(acc) = self.slots[slot.0 as usize].as_mut() {
                            acc.enum_variants
                                .insert(usize::from(fid.0 - start), meta.variants);
                        }
                        break;
                    }
                }
            }
        }
    }

    fn register_subquery(&mut self, slot: RelationSlot, sub: &PhysicalSubquery) {
        let first_block = sub
            .groups
            .first()
            .and_then(|g| g.blocks.first())
            .or_else(|| sub.blocks.first());
        let access = first_block
            .and_then(|b| b.filter)
            .map_or(KvAccess::FullScan, |fid| {
                extract_kv_access(sub.schema, &sub.nodes, fid)
            });
        self.set_slot(slot, sub.schema, access);
        self.record_enum_variants_single(slot, &sub.nodes);
        for seg in &sub.groups {
            for block in &seg.blocks {
                for sj in &block.semi_joins {
                    self.register_subquery(sj.relation_slot, &sj.right);
                }
            }
        }
        for block in &sub.blocks {
            for sj in &block.semi_joins {
                self.register_subquery(sj.relation_slot, &sj.right);
            }
        }
    }

    fn finish(self) -> KvPlan {
        let relations = self
            .slots
            .into_iter()
            .enumerate()
            .map(|(idx, acc)| {
                let acc = acc.expect("dense relation slots");
                RelationKvPlan {
                    slot: RelationSlot(idx as u16),
                    schema: acc.schema,
                    access: acc.access,
                    enum_variants: acc.enum_variants.into_iter().collect(),
                }
            })
            .collect();
        KvPlan { relations }
    }
}

#[derive(Default)]
struct KeyFieldConstraints {
    eq: Option<ParamId>,
    in_set: Option<ParamId>,
    lower: Option<(ParamId, bool)>,
    upper: Option<(ParamId, bool)>,
}

/// Extracts a sound [`KvAccess`] from the leading infallible prefix of `root`.
/// Stops at the first fallible conjunct so skipping keys never hides an observable error.
fn extract_kv_access(schema: &Schema, nodes: &[TypedNode], root: ExprId) -> KvAccess {
    let mut conjuncts = Vec::new();
    collect_leading_infallible_conjuncts(nodes, root, &mut conjuncts);
    if conjuncts.is_empty() {
        return KvAccess::FullScan;
    }

    let mut per_key: Vec<KeyFieldConstraints> = schema
        .key
        .iter()
        .map(|_| KeyFieldConstraints::default())
        .collect();

    for id in conjuncts {
        match &nodes[id.0 as usize].op {
            ExprNode::ConstBool(false) => return KvAccess::AlwaysEmpty,
            ExprNode::EqNullable(a, b) => {
                if let Some((f, p, _)) = field_param_pair(nodes, *a, *b)
                    && let Some(pos) = schema.key.iter().position(|&k| k == f)
                    && per_key[pos].eq.is_none()
                {
                    per_key[pos].eq = Some(p);
                }
            }
            ExprNode::Cmp(op, a, b) => {
                if let Some((f, p, flipped)) = field_param_pair(nodes, *a, *b)
                    && let Some(pos) = schema.key.iter().position(|&k| k == f)
                {
                    let op = if flipped { flip_cmp(*op) } else { *op };
                    match op {
                        CmpOp::Eq => {
                            if per_key[pos].eq.is_none() {
                                per_key[pos].eq = Some(p);
                            }
                        }
                        CmpOp::Gt => {
                            if per_key[pos].lower.is_none() {
                                per_key[pos].lower = Some((p, false));
                            }
                        }
                        CmpOp::Ge => {
                            if per_key[pos].lower.is_none() {
                                per_key[pos].lower = Some((p, true));
                            }
                        }
                        CmpOp::Lt => {
                            if per_key[pos].upper.is_none() {
                                per_key[pos].upper = Some((p, false));
                            }
                        }
                        CmpOp::Le => {
                            if per_key[pos].upper.is_none() {
                                per_key[pos].upper = Some((p, true));
                            }
                        }
                        CmpOp::Ne => {}
                    }
                }
            }
            ExprNode::InSet(a, p) => {
                if let ExprNode::Field(f) = nodes[a.0 as usize].op
                    && let Some(pos) = schema.key.iter().position(|&k| k == f)
                    && per_key[pos].in_set.is_none()
                {
                    per_key[pos].in_set = Some(*p);
                }
            }
            _ => {}
        }
    }

    if schema.key.is_empty() {
        return KvAccess::FullScan;
    }

    // Match the longest prefix of exact key-column equalities.
    let mut prefix_params = Vec::new();
    for c in &per_key {
        if let Some(p) = c.eq {
            prefix_params.push(p);
        } else {
            break;
        }
    }

    if prefix_params.len() == schema.key.len() {
        return KvAccess::PointGet {
            key_params: prefix_params,
        };
    }

    let next_pos = prefix_params.len();
    let next = &per_key[next_pos];

    // If `next_pos` is the final key column and has an `InSet`, do batched multi-point gets!
    if next_pos + 1 == schema.key.len()
        && let Some(in_param) = next.in_set
    {
        return KvAccess::MultiPointGet {
            prefix_params,
            in_param,
        };
    }

    // Otherwise, if we have either a non-empty equality prefix or range bounds on `next_pos`,
    // perform a lexicographic B-tree range scan!
    if !prefix_params.is_empty() || next.lower.is_some() || next.upper.is_some() {
        return KvAccess::KeyRange {
            prefix_params,
            lower: next.lower,
            upper: next.upper,
        };
    }

    KvAccess::FullScan
}

fn collect_leading_infallible_conjuncts(
    nodes: &[TypedNode],
    id: ExprId,
    out: &mut Vec<ExprId>,
) -> bool {
    if let ExprNode::And(xs) = &nodes[id.0 as usize].op {
        for &child in xs {
            if !collect_leading_infallible_conjuncts(nodes, child, out) {
                return false;
            }
        }
        return true;
    }
    if expression_is_fallible(nodes, id) {
        return false;
    }
    out.push(id);
    true
}

fn field_param_pair(nodes: &[TypedNode], a: ExprId, b: ExprId) -> Option<(FieldId, ParamId, bool)> {
    match (&nodes[a.0 as usize].op, &nodes[b.0 as usize].op) {
        (ExprNode::Field(f), ExprNode::Param(p)) => Some((*f, *p, false)),
        (ExprNode::Param(p), ExprNode::Field(f)) => Some((*f, *p, true)),
        _ => None,
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{lower_to_physical, Fetch, Real};
    use linqr::prelude::*;
    use linqr_fixture::Product;

    #[test]
    fn order_preserving_key_encoding_matches_scalar_order_across_types() {
        let ints = [i64::MIN, -1000, -1, 0, 1, 1000, i64::MAX];
        let enc_ints: Vec<Vec<u8>> = ints
            .iter()
            .map(|&v| encode_composite_key(&[Scalar::I64(v)]).unwrap())
            .collect();
        for w in enc_ints.windows(2) {
            assert!(w[0] < w[1]);
        }

        let floats = [f64::MIN, -100.5, -1.0, -0.0, 0.0, 1.0, 100.5, f64::MAX];
        let enc_floats: Vec<Vec<u8>> = floats
            .iter()
            .map(|&v| encode_composite_key(&[Scalar::F64(Real(v))]).unwrap())
            .collect();
        // -0.0 and 0.0 encode identically!
        assert_eq!(enc_floats[3], enc_floats[4]);
        assert!(enc_floats[2] < enc_floats[3]);
        assert!(enc_floats[4] < enc_floats[5]);

        // Strings with NUL bytes and prefix ordering across composite keys.
        let s_short = encode_composite_key(&[Scalar::Str("a".into()), Scalar::I64(99)]).unwrap();
        let s_nul = encode_composite_key(&[Scalar::Str("a\0".into()), Scalar::I64(0)]).unwrap();
        let s_long = encode_composite_key(&[Scalar::Str("ab".into()), Scalar::I64(0)]).unwrap();
        assert!(s_short < s_nul);
        assert!(s_nul < s_long);

        // Null sorts before non-null.
        let k_null = encode_composite_key(&[Scalar::Null]).unwrap();
        let k_min = encode_composite_key(&[Scalar::I64(i64::MIN)]).unwrap();
        assert!(k_null < k_min);
    }

    #[test]
    fn kv_planner_extracts_point_get_multi_point_range_and_respects_fallible_prefix() {
        // 1. PointGet on primary key `id == 42`.
        let p = Product::plan().query(|r| r.id == 42);
        let (tpl, params) = lower_to_physical(None, &p, Fetch::All).unwrap();
        let kv = plan_kv(&tpl);
        assert!(matches!(kv.relations[0].access, KvAccess::PointGet { .. }));
        assert_eq!(
            kv.relations[0].resolve(&params),
            ResolvedKvAccess::Points(vec![encode_composite_key(&[Scalar::U64(42)]).unwrap()])
        );

        // 2. MultiPointGet on `id.is_in([3, 1, 3])`.
        let ids = [3u64, 1, 3];
        let p = Product::plan().query(q!(|r| r.id.is_in(ids.as_slice())));
        let (tpl, params) = lower_to_physical(None, &p, Fetch::All).unwrap();
        let kv = plan_kv(&tpl);
        assert!(matches!(
            kv.relations[0].access,
            KvAccess::MultiPointGet { .. }
        ));
        assert_eq!(
            kv.relations[0].resolve(&params),
            ResolvedKvAccess::Points(vec![
                encode_composite_key(&[Scalar::U64(1)]).unwrap(),
                encode_composite_key(&[Scalar::U64(3)]).unwrap(),
            ])
        );

        // 3. KeyRange on `id >= 10 && id < 50`.
        let p = Product::plan().query(|r| r.id >= 10 && r.id < 50);
        let (tpl, params) = lower_to_physical(None, &p, Fetch::All).unwrap();
        let kv = plan_kv(&tpl);
        assert!(matches!(kv.relations[0].access, KvAccess::KeyRange { .. }));
        assert_eq!(
            kv.relations[0].resolve(&params),
            ResolvedKvAccess::Range {
                start: Bound::Included(encode_composite_key(&[Scalar::U64(10)]).unwrap()),
                end: Bound::Excluded(encode_composite_key(&[Scalar::U64(50)]).unwrap()),
            }
        );

        // 4. Fallible conjunct before key predicate MUST fall back to FullScan!
        let p = Product::plan().query(|r| (r.price / 2) > 5 && r.id == 42);
        let (tpl, _) = lower_to_physical(None, &p, Fetch::All).unwrap();
        let kv = plan_kv(&tpl);
        assert_eq!(kv.relations[0].access, KvAccess::FullScan);

        // 5. Key predicate before fallible conjunct safely uses PointGet!
        let p = Product::plan().query(|r| r.id == 42 && (r.price / 2) > 5);
        let (tpl, _) = lower_to_physical(None, &p, Fetch::All).unwrap();
        let kv = plan_kv(&tpl);
        assert!(matches!(kv.relations[0].access, KvAccess::PointGet { .. }));
    }
}
