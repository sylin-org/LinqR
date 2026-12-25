//! Shared key-value access planner and order-preserving byte-key codec for embedded and
//! ordered key-value adapters (`linqr-redb`, RocksDB, fjall, LMDB).
//!
//! [`KvCompiler`] analyzes a value-free [`PhysicalTemplate`] into a cacheable [`KvPlan`] that
//! determines, for each relation slot, whether the entity's declared `#[linqr(key)]` allows:
//!
//! - [`KvAccess::AlwaysEmpty`] — provably zero matching rows (e.g., `ConstBool(false)` or empty `IN`),
//! - [`KvAccess::PointGet`] — exact primary/composite key lookup (`O(log N)`),
//! - [`KvAccess::MultiPointGet`] — batched point lookups (e.g., `id.is_in(..)` and `locally` probes),
//! - [`KvAccess::KeyRange`] — lexicographic key prefix or range scan over an ordered KV B-tree/LSM,
//! - [`KvAccess::FullScan`] — fallback when no leading infallible key predicate applies.

pub use crate::cache::{ArtifactCache, ArtifactCacheStats, PlanCompiler};
pub use crate::plan::{PhysicalTemplate, RelationSlot};

use crate::plan::{
    CmpOp, ColType, ExprId, ExprNode, ParamId, Scalar, Schema, TypedNode, visit_infallible_prefix,
};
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
        Scalar::Timestamp(us) | Scalar::Duration(us) => {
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
        Scalar::Vector(_) | Scalar::Array(_) | Scalar::List(_) | Scalar::Invalid(_) => false,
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
    /// Per-relation column demand and B-tree access plan in relation slot order.
    pub relations: Vec<RelationKvPlan>,
}

/// Per-input columns and B-tree access strategy.
pub type RelationKvPlan = crate::RelationPlan<KvAccess>;

/// Value-free key-access strategy for one relation slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KvAccess {
    /// Leading infallible predicate is `ConstBool(false)` or empty `IN` on a key column.
    AlwaysEmpty,
    /// Exact equality on all key fields (`schema.key[0..len]`).
    PointGet {
        /// Parameter slots matching every primary key column in declaration order.
        key_params: Vec<ParamId>,
    },
    /// Exact equality on leading key fields `0..prefix_params.len()` plus `IN` on the final key field.
    MultiPointGet {
        /// Parameter slots matching the leading equality-constrained key prefix.
        prefix_params: Vec<ParamId>,
        /// Parameter slot holding the `Scalar::List` of candidate values for the final key column.
        in_param: ParamId,
    },
    /// Exact equality on leading key fields `0..prefix_params.len()` plus optional lower/upper
    /// range bounds on `schema.key[prefix_params.len()]`.
    KeyRange {
        /// Parameter slots matching the leading equality-constrained key prefix.
        prefix_params: Vec<ParamId>,
        /// Optional lower bound `(param_id, inclusive)` on the next key column.
        lower: Option<(ParamId, bool)>,
        /// Optional upper bound `(param_id, inclusive)` on the next key column.
        upper: Option<(ParamId, bool)>,
    },
    /// Scan every key in the bucket.
    FullScan,
}

/// Concrete byte-key lookup or range resolved against runtime query parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedKvAccess {
    /// Query is statically or dynamically unsatisfiable; read zero keys.
    Empty,
    /// Exact encoded keys to fetch via point lookups.
    Points(Vec<Vec<u8>>),
    /// Contiguous encoded key range to scan.
    Range {
        /// Lower byte-key bound of the scan.
        start: Bound<Vec<u8>>,
        /// Upper byte-key bound of the scan.
        end: Bound<Vec<u8>>,
    },
    /// Scan all keys in the table or bucket.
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
    let relations = tpl.map_inputs(|schema, nodes, filter| {
        filter.map_or(KvAccess::FullScan, |id| {
            extract_kv_access(schema, nodes, id)
        })
    });
    KvPlan { relations }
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
    let mut per_key: Vec<KeyFieldConstraints> = schema
        .key
        .iter()
        .map(|_| KeyFieldConstraints::default())
        .collect();

    let mut empty = false;
    visit_infallible_prefix(nodes, root, &mut |id| {
        let node = &nodes[id.0 as usize].op;
        if let Some(cmp) = node.field_comparison(nodes) {
            let Some(pos) = schema.key.iter().position(|&k| k == cmp.field) else {
                return;
            };
            let key = &mut per_key[pos];
            match cmp.op {
                CmpOp::Eq => {
                    key.eq.get_or_insert(cmp.param);
                }
                CmpOp::Gt | CmpOp::Ge => {
                    key.lower.get_or_insert((cmp.param, cmp.op == CmpOp::Ge));
                }
                CmpOp::Lt | CmpOp::Le => {
                    key.upper.get_or_insert((cmp.param, cmp.op == CmpOp::Le));
                }
                CmpOp::Ne => {}
            }
        } else if let ExprNode::InSet(a, p) = node
            && let ExprNode::Field(f) = nodes[a.0 as usize].op
            && let Some(pos) = schema.key.iter().position(|&k| k == f)
        {
            per_key[pos].in_set.get_or_insert(*p);
        } else if matches!(node, ExprNode::ConstBool(false)) {
            empty = true;
        }
    });
    if empty {
        return KvAccess::AlwaysEmpty;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{Fetch, Real, lower_to_physical};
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
