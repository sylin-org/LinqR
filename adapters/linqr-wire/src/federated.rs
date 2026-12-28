//! Merge authorized partial answers without binding to a data source.
//! The caller supplies complete inputs and any keys needed for ordering.
//! See [`merge_responses`] for the supported wire representations.

use crate::{
    WireAggOp, WireAggregate, WireError, WireQuery, WireResponse, WireSort, WireSortDir,
    WireTerminal,
};
use crate::{compile::lookup_column, parse::parse_non_null_scalar, present::scalar_to_json};
use linqr::ir::{AggregateAcc, ColType, ColumnDef, Scalar, ScalarDomain, Schema};
use linqr::value::Decimal;
use serde_json::{Map, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};

type Object = Map<String, Value>;
type Measures = BTreeMap<String, WireAggregate>;

fn invalid(field: &str, detail: &str) -> WireError {
    WireError::TypeMismatch {
        field: field.into(),
        expected: "compatible partial answers".into(),
        detail: detail.into(),
    }
}

fn overflow(field: &str) -> WireError {
    WireError::ValueOutOfRange {
        field: field.into(),
        detail: "combined value exceeds its wire range".into(),
    }
}

/// Merge partial results in input order. Apply global ordering, skip and take once.
///
/// Ask each source under its own permit, without a local skip or truncation.
/// Row ties retain response order and original position. Nulls sort first in
/// ascending order. Strings use lexical order. Only use this API when the
/// presented values preserve the required ordering (for example, a displayed
/// variant name cannot recover its declaration position).
///
/// Shards must supply the same response shape as the query. Group keys must
/// be scalar. Supply complete groups and additive partials, never local top
/// groups. Averages, cursors, distinct and per-group windows are not composable
/// from these answers. This schema-free function cannot infer an empty sum
/// (it returns null), signed overflow bounds, decimal or enum ordering, or
/// wire limits. Use [`crate::PreparedAnswer::merge`] for those guarantees.
pub fn merge_responses(
    query: &WireQuery,
    responses: Vec<WireResponse>,
) -> Result<WireResponse, WireError> {
    merge(query, responses, &Domains::new())
}

type Domains = BTreeMap<String, ColumnDef>;

pub(crate) fn merge_typed(
    query: &WireQuery,
    schema: &'static Schema,
    responses: Vec<WireResponse>,
) -> Result<WireResponse, WireError> {
    let mut domains = Domains::new();
    for name in query
        .group_by
        .iter()
        .flatten()
        .chain(query.order_by.iter().map(|s| &s.field))
    {
        if !query
            .aggregate
            .as_ref()
            .is_some_and(|m| m.contains_key(name))
        {
            domains.insert(name.clone(), lookup_column(schema, name)?.1.clone());
        }
    }
    for (name, measure) in query.aggregate.iter().flatten() {
        let Some(field) = &measure.field else {
            continue;
        };
        let mut col = lookup_column(schema, field)?.1.clone();
        // Sums over narrower inputs use the full accumulator output domain.
        if measure.op == WireAggOp::Sum {
            col.domain = match col.ty {
                ColType::I64 => ScalarDomain::Signed {
                    min: i64::MIN,
                    max: i64::MAX,
                },
                ColType::U64 => ScalarDomain::Unsigned {
                    min: 0,
                    max: u64::MAX,
                },
                ColType::F64 => ScalarDomain::F64,
                ColType::Duration => ScalarDomain::Duration {
                    min: i64::MIN,
                    max: i64::MAX,
                },
                _ => col.domain,
            };
        }
        domains.insert(name.clone(), col);
    }
    merge(query, responses, &domains)
}

fn merge(
    query: &WireQuery,
    responses: Vec<WireResponse>,
    domains: &Domains,
) -> Result<WireResponse, WireError> {
    if query.page || query.cursor.is_some() || query.distinct || query.per_group.is_some() {
        return Err(invalid(
            "query",
            "cannot merge pages, distinct values or per-group windows",
        ));
    }
    let mismatch = || {
        invalid(
            "response",
            "response variant does not match the requested terminal",
        )
    };
    if let Some(terminal) = query.terminal {
        if query.aggregate.is_some() || query.group_by.is_some() {
            return Err(mismatch());
        }
        return match terminal {
            WireTerminal::Count => {
                let mut total = 0u64;
                for response in responses {
                    let WireResponse::Count(n) = response else {
                        return Err(mismatch());
                    };
                    total = total.checked_add(n).ok_or_else(|| overflow("count"))?;
                }
                Ok(WireResponse::Count(total))
            }
            WireTerminal::Exists => {
                let mut any = false;
                for response in responses {
                    let WireResponse::Exists(found) = response else {
                        return Err(mismatch());
                    };
                    any |= found;
                }
                Ok(WireResponse::Exists(any))
            }
        };
    }
    if query.aggregate.is_some() || query.group_by.is_some() {
        return reduce(query, responses, domains);
    }
    let mut shards = Vec::with_capacity(responses.len());
    for response in responses {
        let WireResponse::Rows(rows) = response else {
            return Err(mismatch());
        };
        shards.push(order(rows, &query.order_by, domains)?.into_iter());
    }
    let mut heap = BinaryHeap::new();
    for (index, shard) in shards.iter_mut().enumerate() {
        if let Some(row) = shard.next() {
            heap.push(Head {
                row,
                index,
                sorts: &query.order_by,
            });
        }
    }
    let mut skip = query.skip.unwrap_or_default();
    let mut rows = Vec::new();
    while rows.len() < query.take.unwrap_or(usize::MAX) {
        let Some(mut head) = heap.pop() else { break };
        if skip == 0 {
            rows.push(head.row.value)
        } else {
            skip -= 1;
        }
        if let Some(row) = shards[head.index].next() {
            head.row = row;
            heap.push(head);
        }
    }
    Ok(WireResponse::Rows(rows))
}

struct Head<'a> {
    row: OrderedRow,
    index: usize,
    sorts: &'a [WireSort],
}

impl Ord for Head<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        // BinaryHeap pops the greatest entry first.
        compare_rows(&other.row, &self.row, self.sorts).then_with(|| other.index.cmp(&self.index))
    }
}

impl PartialOrd for Head<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Head<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Head<'_> {}

fn get<'a>(row: &'a Value, path: &str) -> Option<&'a Value> {
    row.get(path)
        .or_else(|| path.split('.').try_fold(row, |node, part| node.get(part)))
}

/// Remove only the specified injected columns from a flat or nested row.
/// Flat dotted keys take precedence over nested paths.
pub fn strip_fields(row: &mut Value, fields: &[&str]) {
    for field in fields {
        let Some(root) = row.as_object_mut() else {
            return;
        };
        if root.remove(*field).is_some() {
            continue;
        }
        let mut parts = field.split('.');
        let Some(leaf) = parts.next_back() else {
            continue;
        };
        if let Some(parent) = parts.try_fold(root, |map, part| map.get_mut(part)?.as_object_mut()) {
            parent.remove(leaf);
        }
    }
}

struct OrderedRow {
    value: Value,
    keys: Vec<Key>,
}

fn key(row: &Value, name: &str, domains: &Domains) -> Result<Key, WireError> {
    let value = get(row, name).ok_or_else(|| WireError::UnknownField(name.to_owned()))?;
    if let Some(col) = domains.get(name) {
        return Ok(Key::Typed(if value.is_null() {
            Scalar::Null
        } else {
            parse_non_null_scalar(name, col, value)?
        }));
    }
    scalar(name, value)?;
    Ok(Key::Json(value.clone()))
}

fn order(
    rows: Vec<Value>,
    sorts: &[WireSort],
    domains: &Domains,
) -> Result<Vec<OrderedRow>, WireError> {
    let mut rows = rows
        .into_iter()
        .map(|value| {
            let keys = sorts
                .iter()
                .map(|sort| key(&value, &sort.field, domains))
                .collect::<Result<_, _>>()?;
            Ok(OrderedRow { value, keys })
        })
        .collect::<Result<Vec<_>, WireError>>()?;
    rows.sort_by(|a, b| compare_rows(a, b, sorts));
    Ok(rows)
}

fn compare_rows(a: &OrderedRow, b: &OrderedRow, sorts: &[WireSort]) -> Ordering {
    for ((left, right), sort) in a.keys.iter().zip(&b.keys).zip(sorts) {
        let ord = left.cmp(right);
        if !ord.is_eq() {
            return if sort.dir == WireSortDir::Asc {
                ord
            } else {
                ord.reverse()
            };
        }
    }
    Ordering::Equal
}

fn integer(n: &serde_json::Number) -> Option<i128> {
    n.as_i64()
        .map(i128::from)
        .or_else(|| n.as_u64().map(i128::from))
}

fn scalar(name: &str, value: &Value) -> Result<(), WireError> {
    match value {
        Value::Number(n) if integer(n).is_none() => {
            if n.is_f64() && n.as_f64().is_some_and(f64::is_finite) {
                Ok(())
            } else {
                Err(overflow(name))
            }
        }
        Value::Object(_) | Value::Array(_) => Err(invalid(name, "expected a scalar wire value")),
        _ => Ok(()),
    }
}

// Keep large integers exact even when compared to a fractional number.
fn compare_integer_float(a: i128, b: f64) -> Ordering {
    a.cmp(&(b as i128)).then_with(|| {
        if b.fract() == 0.0 {
            Ordering::Equal
        } else if b.is_sign_positive() {
            Ordering::Less
        } else {
            Ordering::Greater
        }
    })
}

fn compare(a: &Value, b: &Value) -> Ordering {
    use Value::*;
    match (a, b) {
        (Null, Null) => Ordering::Equal,
        (Bool(x), Bool(y)) => x.cmp(y),
        (Number(x), Number(y)) => match (integer(x), integer(y)) {
            (Some(a), Some(b)) => a.cmp(&b),
            (Some(a), None) => compare_integer_float(a, y.as_f64().unwrap()),
            (None, Some(b)) => compare_integer_float(b, x.as_f64().unwrap()).reverse(),
            (None, None) => x
                .as_f64()
                .unwrap()
                .partial_cmp(&y.as_f64().unwrap())
                .unwrap(),
        },
        (String(x), String(y)) => x.cmp(y),
        (Null, _) | (Bool(_), Number(_) | String(_)) | (Number(_), String(_)) => Ordering::Less,
        _ => Ordering::Greater,
    }
}

enum Key {
    Json(Value),
    Typed(Scalar),
}

impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Typed(a), Self::Typed(b)) => a.cmp(b),
            (Self::Json(a), Self::Json(b)) => compare(a, b),
            (Self::Json(_), Self::Typed(_)) => Ordering::Less,
            (Self::Typed(_), Self::Json(_)) => Ordering::Greater,
        }
    }
}
impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Key {}

// Widen integral partials until final presentation so cancellation cannot
// overflow a narrow intermediate. Never coerce an integral partial to f64.
enum Total {
    Integer(i128),
    Float(f64),
    Decimal(Decimal),
}

impl Total {
    fn parse(name: &str, value: &Value) -> Result<Self, WireError> {
        match value {
            Value::Number(n) => {
                scalar(name, value)?;
                Ok(match integer(n) {
                    Some(x) => Self::Integer(x),
                    None => Self::Float(n.as_f64().unwrap()),
                })
            }
            Value::String(s) => s
                .parse()
                .map(Self::Decimal)
                .map_err(|_| invalid(name, "invalid decimal partial")),
            _ => Err(invalid(name, "expected a numeric partial")),
        }
    }

    fn add(self, other: Self, name: &str) -> Result<Self, WireError> {
        match (self, other) {
            (Self::Integer(a), Self::Integer(b)) => a.checked_add(b).map(Self::Integer),
            (Self::Decimal(a), Self::Decimal(b)) => a.checked_add(b).map(Self::Decimal),
            (Self::Float(a), Self::Float(b)) => (a + b).is_finite().then_some(Self::Float(a + b)),
            _ => return Err(invalid(name, "partial sum types differ")),
        }
        .ok_or_else(|| overflow(name))
    }

    fn finish(self, name: &str) -> Result<Value, WireError> {
        match self {
            Self::Integer(n) if n < 0 => i64::try_from(n)
                .map(Value::from)
                .map_err(|_| overflow(name)),
            Self::Integer(n) => u64::try_from(n)
                .map(Value::from)
                .map_err(|_| overflow(name)),
            Self::Float(n) => Ok(Value::from(n)),
            Self::Decimal(n) => Ok(Value::String(n.to_string())),
        }
    }
}

enum Accumulator<'a> {
    Typed(AggregateAcc, &'a ColumnDef),
    Count(u64),
    Sum(Option<Total>),
    Extreme(Value),
}

impl Accumulator<'_> {
    fn update(&mut self, name: &str, op: WireAggOp, part: &Value) -> Result<(), WireError> {
        match self {
            Self::Count(total) => {
                let value = part
                    .as_u64()
                    .ok_or_else(|| invalid(name, "expected unsigned count"))?;
                *total = total.checked_add(value).ok_or_else(|| overflow(name))?;
            }
            _ if part.is_null() => {}
            Self::Typed(acc, col) => {
                let value = parse_non_null_scalar(name, col, part)?;
                acc.step_scalar(value).map_err(|_| overflow(name))?;
            }
            Self::Sum(total) => {
                let next = Total::parse(name, part)?;
                *total = Some(match total.take() {
                    Some(old) => old.add(next, name)?,
                    None => next,
                });
            }
            Self::Extreme(best) => {
                scalar(name, part)?;
                if !best.is_null() && std::mem::discriminant(best) != std::mem::discriminant(part) {
                    return Err(invalid(name, "partial extremum types differ"));
                }
                let wins = if op == WireAggOp::Min {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
                if best.is_null() || compare(part, best) == wins {
                    best.clone_from(part);
                }
            }
        }
        Ok(())
    }

    fn finish(self, name: &str) -> Result<Value, WireError> {
        match self {
            Self::Typed(acc, _) => {
                let duration_sum = matches!(acc, AggregateAcc::SumDuration(_));
                let value = acc.finish().map_err(|_| overflow(name))?;
                if let (true, Scalar::Duration(us)) = (duration_sum, &value) {
                    return Ok(Value::from(*us));
                }
                Ok(scalar_to_json(&value))
            }
            Self::Count(n) => Ok(n.into()),
            Self::Sum(Some(total)) => total.finish(name),
            Self::Sum(None) => Ok(Value::Null),
            Self::Extreme(v) => Ok(v),
        }
    }
}

fn empty<'a>(measures: &Measures, domains: &'a Domains) -> Vec<Accumulator<'a>> {
    measures
        .iter()
        .map(|(name, m)| {
            if let Some(col) = domains.get(name) {
                let acc = match m.op {
                    WireAggOp::Sum => match col.ty {
                        ColType::I64 => AggregateAcc::SumI64(0),
                        ColType::U64 => AggregateAcc::SumU64(0),
                        ColType::F64 => AggregateAcc::SumF64(0.0),
                        ColType::Duration => AggregateAcc::SumDuration(0),
                        ColType::Decimal => AggregateAcc::SumDecimal(Decimal::ZERO),
                        _ => unreachable!("validated sum type"),
                    },
                    WireAggOp::Min => AggregateAcc::Min(None),
                    WireAggOp::Max => AggregateAcc::Max(None),
                    _ => unreachable!("validated field aggregate"),
                };
                return Accumulator::Typed(acc, col);
            }
            match m.op {
                WireAggOp::Count => Accumulator::Count(0),
                WireAggOp::Sum => Accumulator::Sum(None),
                WireAggOp::Min | WireAggOp::Max => Accumulator::Extreme(Value::Null),
                WireAggOp::Avg => unreachable!("validated measures"),
            }
        })
        .collect()
}

fn add(row: &Object, totals: &mut [Accumulator], measures: &Measures) -> Result<(), WireError> {
    for (total, (name, measure)) in totals.iter_mut().zip(measures) {
        let value = row
            .get(name)
            .ok_or_else(|| WireError::UnknownField(name.clone()))?;
        total.update(name, measure.op, value)?;
    }
    Ok(())
}

fn finish(
    row: &mut Object,
    totals: Vec<Accumulator>,
    measures: &Measures,
) -> Result<(), WireError> {
    for (name, total) in measures.keys().zip(totals) {
        row.insert(name.clone(), total.finish(name)?);
    }
    Ok(())
}

fn reduce(
    q: &WireQuery,
    responses: Vec<WireResponse>,
    domains: &Domains,
) -> Result<WireResponse, WireError> {
    let none = Measures::new();
    let measures = q.aggregate.as_ref().unwrap_or(&none);
    if q.aggregate.is_some() && measures.is_empty() {
        return Err(WireError::EmptyProjection);
    }
    for (name, m) in measures {
        if m.op == WireAggOp::Avg {
            return Err(invalid(
                name,
                "avg needs sum and count partials, not partial averages",
            ));
        }
        if (m.op == WireAggOp::Count) != m.field.is_none() {
            return Err(invalid(
                name,
                "count takes no field and other measures require one",
            ));
        }
    }
    let Some(keys) = &q.group_by else {
        let mut totals = empty(measures, domains);
        for answer in responses {
            let WireResponse::Summary(row) = answer else {
                return Err(invalid("response", "expected a summary"));
            };
            add(&row, &mut totals, measures)?;
        }
        let mut row = Object::new();
        finish(&mut row, totals, measures)?;
        return Ok(WireResponse::Summary(row));
    };
    if keys.is_empty() {
        return Err(WireError::EmptyProjection);
    }
    for (i, key) in keys.iter().enumerate() {
        if measures.contains_key(key) || keys[..i].contains(key) {
            return Err(WireError::DuplicateProjection(key.clone()));
        }
    }
    let mut group_index = BTreeMap::new();
    let mut groups = Vec::new();
    for answer in responses {
        let WireResponse::Groups(rows) = answer else {
            return Err(invalid("response", "expected groups"));
        };
        for row in rows {
            let obj = row
                .as_object()
                .ok_or_else(|| invalid("group", "expected a group object"))?;
            let group_key = keys
                .iter()
                .map(|name| key(&row, name, domains))
                .collect::<Result<Vec<_>, _>>()?;
            let slot = *group_index.entry(group_key).or_insert_with(|| {
                let slot = groups.len();
                let fields = keys
                    .iter()
                    .map(|name| (name.clone(), get(&row, name).unwrap().clone()))
                    .collect();
                groups.push((fields, empty(measures, domains)));
                slot
            });
            add(obj, &mut groups[slot].1, measures)?;
        }
    }
    let mut rows = Vec::with_capacity(groups.len());
    for (mut row, totals) in groups {
        finish(&mut row, totals, measures)?;
        rows.push(Value::Object(row));
    }
    Ok(WireResponse::Groups(
        order(rows, &q.order_by, domains)?
            .into_iter()
            .map(|row| row.value)
            .skip(q.skip.unwrap_or(0))
            .take(q.take.unwrap_or(usize::MAX))
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Questions, WireLimits};
    use linqr::prelude::*;
    use serde_json::json;

    fn query(v: Value) -> WireQuery {
        WireQuery::try_from(v).unwrap()
    }

    #[derive(Queryable)]
    enum Rank {
        Zebra,
        Ant,
    }
    #[derive(Queryable)]
    struct Sample {
        id: i64,
        quantity: u64,
        price: Decimal,
        weight: f64,
        elapsed: linqr::Duration,
        rank: Rank,
    }

    fn summary(v: Value) -> WireResponse {
        WireResponse::Summary(v.as_object().unwrap().clone())
    }

    #[test]
    fn group_ties_preserve_first_encounter() {
        let q = query(json!({"group_by":["id"], "aggregate":{"n":{"op":"count"}},
            "order_by":[{"field":"n"}],"take":1}));
        let parts = [2, 1].map(|id| WireResponse::Groups(vec![json!({"id":id,"n":1})]));
        let expected = parts[0].clone();
        assert_eq!(merge_responses(&q, parts.to_vec()).unwrap(), expected);
        let plan = Permit::<Sample>::unrestricted()
            .answers(WireLimits::default())
            .compile(&q)
            .unwrap();
        assert_eq!(plan.merge(parts.to_vec()).unwrap(), expected);
    }

    #[test]
    fn typed_sums_use_zero_and_final_range_checks() {
        let answers = Permit::<Sample>::unrestricted().answers(WireLimits::default());
        for (field, zero) in [
            ("id", json!(0)),
            ("quantity", json!(0)),
            ("price", json!("0")),
            ("weight", json!(0.0)),
            ("elapsed", json!(0)),
        ] {
            let q = query(json!({"aggregate":{"n":{"op":"sum","field":field}}}));
            let plan = answers.compile(&q).unwrap();
            assert_eq!(plan.merge(vec![]).unwrap(), summary(json!({"n":zero})));
            if matches!(field, "id" | "quantity" | "elapsed") {
                let max = if field == "quantity" {
                    json!(u64::MAX)
                } else {
                    json!(i64::MAX)
                };
                let mut parts = vec![summary(json!({"n":max})), summary(json!({"n":1}))];
                assert!(matches!(
                    plan.merge(parts.clone()),
                    Err(WireError::ValueOutOfRange { .. })
                ));
                if field != "quantity" {
                    parts.push(summary(json!({"n":-1})));
                    assert_eq!(plan.merge(parts).unwrap(), summary(json!({"n":max})));
                }
            }
        }
    }

    #[test]
    fn typed_extrema_and_order_use_decimal_and_enum_domains() {
        let answers = Permit::<Sample>::unrestricted().answers(WireLimits::default());
        for (field, lo, hi) in [("price", "2", "10"), ("rank", "Zebra", "Ant")] {
            let q = query(
                json!({"aggregate":{"lo":{"op":"min","field":field},"hi":{"op":"max","field":field}}}),
            );
            let parts = [hi, lo].map(|v| summary(json!({"lo":v,"hi":v})));
            assert_eq!(
                answers.compile(&q).unwrap().merge(parts.to_vec()).unwrap(),
                summary(json!({"lo":lo,"hi":hi}))
            );
            let q = query(json!({"select":[field],"order_by":[{"field":field}]}));
            let parts = [hi, lo].map(|v| WireResponse::Rows(vec![json!({(field):v})]));
            assert_eq!(
                answers.compile(&q).unwrap().merge(parts.to_vec()).unwrap(),
                WireResponse::Rows(vec![json!({(field):lo}), json!({(field):hi})])
            );
        }
    }

    #[test]
    fn prepared_merge_applies_default_global_take() {
        let plan = Permit::<Sample>::unrestricted()
            .answers(WireLimits {
                default_take: 1,
                max_take: 1,
            })
            .compile(&query(json!({"select":["id"]})))
            .unwrap();
        let parts = [1, 2].map(|id| WireResponse::Rows(vec![json!({"id":id})]));
        assert_eq!(plan.merge(parts.to_vec()).unwrap(), parts[0]);
    }

    #[test]
    fn merge_rows_respects_order_by_skip_take_and_null_ordering() {
        let mut q = query(
            json!({"order_by":[{"field":"rank"},{"field":"n","dir":"desc"}],"skip":1,"take":3}),
        );
        let inputs = vec![
            WireResponse::Rows(vec![
                json!({"rank":null,"n":0}),
                json!({"rank":1,"n":3,"id":"a"}),
                json!({"rank":1,"n":1}),
            ]),
            WireResponse::Rows(vec![]),
            WireResponse::Rows(vec![
                json!({"rank":1,"n":4}),
                json!({"rank":1,"n":3,"id":"b"}),
            ]),
        ];
        assert_eq!(
            merge_responses(&q, inputs.clone()).unwrap(),
            WireResponse::Rows(vec![
                json!({"rank":1,"n":4}),
                json!({"rank":1,"n":3,"id":"a"}),
                json!({"rank":1,"n":3,"id":"b"})
            ])
        );
        q.order_by[0].dir = WireSortDir::Desc;
        q.skip = Some(4);
        assert_eq!(
            merge_responses(&q, inputs).unwrap(),
            WireResponse::Rows(vec![json!({"rank":null,"n":0})])
        );
    }

    #[test]
    fn merge_count_and_exists() {
        let count = query(json!({"terminal":"count"}));
        let exists = query(json!({"terminal":"exists"}));
        let c = WireResponse::Count;
        let e = WireResponse::Exists;
        assert_eq!(merge_responses(&count, vec![c(2), c(3)]).unwrap(), c(5));
        assert_eq!(
            merge_responses(&exists, vec![e(false), e(true)]).unwrap(),
            e(true)
        );
        assert_eq!(merge_responses(&count, vec![]).unwrap(), c(0));
        assert_eq!(merge_responses(&exists, vec![]).unwrap(), e(false));
        assert!(matches!(
            merge_responses(&count, vec![c(u64::MAX), c(1)]),
            Err(WireError::ValueOutOfRange { .. })
        ));
        assert!(merge_responses(&exists, vec![e(true), c(1)]).is_err());
    }

    #[test]
    fn merge_groups_combines_count_sum_min_max_across_shards() {
        #[derive(Queryable)]
        struct Item {
            team: String,
            points: i64,
        }
        let rows = [
            Item {
                team: "a".into(),
                points: 4,
            },
            Item {
                team: "b".into(),
                points: 6,
            },
            Item {
                team: "a".into(),
                points: 5,
            },
        ];
        let permit = Permit::<Item>::unrestricted();
        let answers = permit.answers(WireLimits::default());
        let mut q = query(
            json!({"group_by":["team"],"order_by":[{"field":"total","dir":"desc"}],
            "aggregate":{"n":{"op":"count"},"total":{"op":"sum","field":"points"},
                "lo":{"op":"min","field":"points"},"hi":{"op":"max","field":"points"}}}),
        );
        for grouped in [true, false] {
            if !grouped {
                q.group_by = None;
                q.order_by.clear();
                q.take = None;
            }
            let plan = answers.compile(&q).unwrap();
            let parts = vec![rows[..2].ask(&plan).unwrap(), rows[2..].ask(&plan).unwrap()];
            if grouped {
                q.take = Some(1);
            }
            let reference = rows.ask(&answers.compile(&q).unwrap()).unwrap();
            assert_eq!(merge_responses(&q, parts).unwrap(), reference);
        }
    }

    #[test]
    fn merge_rejects_mismatched_variants_and_non_associative_avg() {
        assert!(
            merge_responses(
                &WireQuery::default(),
                vec![WireResponse::Rows(vec![]), WireResponse::Exists(false)]
            )
            .is_err()
        );
        let q = query(json!({"aggregate":{"mean":{"op":"avg","field":"n"}}}));
        assert!(
            merge_responses(&q, vec![])
                .unwrap_err()
                .to_string()
                .contains("avg")
        );
        let q = query(json!({"aggregate":{"n":{"op":"count"}}}));
        assert!(merge_responses(&q, vec![WireResponse::Summary(Object::new())]).is_err());
    }

    #[test]
    fn sums_are_checked_and_nulls_do_not_replace_extrema() {
        let q = query(
            json!({"aggregate":{"total":{"op":"sum","field":"v"},"lo":{"op":"min","field":"v"}}}),
        );
        let part = |n: Value| {
            WireResponse::Summary(serde_json::from_value(json!({"total":n,"lo":n})).unwrap())
        };
        let merge = |a, b| merge_responses(&q, vec![part(a), part(b)]);
        assert!(merge(json!(u64::MAX), json!(1)).is_err());
        assert_eq!(merge(Value::Null, json!(3)).unwrap(), part(json!(3)));
        assert_eq!(
            merge(json!(1.5), json!(2.5)).unwrap(),
            WireResponse::Summary(serde_json::from_value(json!({"total":4.0,"lo":1.5})).unwrap())
        );
        assert_eq!(
            merge(json!("1.5"), json!("2.3")).unwrap(),
            WireResponse::Summary(
                serde_json::from_value(json!({"total":"3.8","lo":"1.5"})).unwrap()
            )
        );
    }

    #[test]
    fn dotted_sort_keys_are_exact_and_removal_preserves_siblings() {
        let q = query(json!({"order_by":[{"field":"info.key"}]}));
        let a = json!({"info":{"key":9007199254740993u64,"name":"a"}});
        let b = json!({"info.key":9007199254740992.0,"info":{"name":"b"}});
        let WireResponse::Rows(mut rows) = merge_responses(
            &q,
            vec![WireResponse::Rows(vec![a]), WireResponse::Rows(vec![b])],
        )
        .unwrap() else {
            panic!()
        };
        for row in &mut rows {
            strip_fields(row, &["info.key"]);
        }
        assert_eq!(
            rows,
            vec![json!({"info":{"name":"b"}}), json!({"info":{"name":"a"}})]
        );
        assert!(merge_responses(&q, vec![WireResponse::Rows(rows)]).is_err());
    }
}
