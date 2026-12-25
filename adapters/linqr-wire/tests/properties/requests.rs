//! Requests: a typed model with a reference answer, its JSON spelling, one-step mutations of
//! that spelling, and JSON that only resembles a request.

use super::json::{BROKEN, J, NUMBERS, STRINGS, arb_scalar, arb_string};
use super::model::*;
use linqr::guard::ColumnUsage;
use proptest::prelude::*;
use proptest::sample::Index;
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    In,
    Contains,
    StartsWith,
    EndsWith,
    Icontains,
    Ieq,
    IsNull,
    IsNotNull,
}

pub const OPS: [Op; 14] = [
    Op::Eq,
    Op::Ne,
    Op::Lt,
    Op::Le,
    Op::Gt,
    Op::Ge,
    Op::In,
    Op::Contains,
    Op::StartsWith,
    Op::EndsWith,
    Op::Icontains,
    Op::Ieq,
    Op::IsNull,
    Op::IsNotNull,
];

impl Op {
    pub fn name(self) -> &'static str {
        match self {
            Op::Eq => "eq",
            Op::Ne => "ne",
            Op::Lt => "lt",
            Op::Le => "le",
            Op::Gt => "gt",
            Op::Ge => "ge",
            Op::In => "in",
            Op::Contains => "contains",
            Op::StartsWith => "starts_with",
            Op::EndsWith => "ends_with",
            Op::Icontains => "icontains",
            Op::Ieq => "ieq",
            Op::IsNull => "is_null",
            Op::IsNotNull => "is_not_null",
        }
    }

    /// The operators a column of this kind accepts.
    pub fn fits(self, kind: Kind) -> bool {
        match self {
            Op::Lt | Op::Le | Op::Gt | Op::Ge => kind != Kind::Bool,
            Op::Contains | Op::StartsWith | Op::EndsWith | Op::Icontains | Op::Ieq => {
                kind == Kind::Text
            }
            _ => true,
        }
    }
}

/// A value and which of its spellings the request uses.
#[derive(Clone, Debug)]
pub struct Lit {
    pub cell: Cell,
    pub style: u8,
}

#[derive(Clone, Debug)]
pub enum Arg {
    Absent,
    Null,
    One(Lit),
    Many(Vec<Lit>),
    Text(String),
}

#[derive(Clone, Debug)]
pub enum MFilter {
    And(Vec<MFilter>),
    Or(Vec<MFilter>),
    Not(Box<MFilter>),
    Leaf { col: usize, op: Op, arg: Arg },
}

#[derive(Clone, Debug, Default)]
pub struct MRequest {
    pub filter: Option<MFilter>,
    /// `(column, descending, spelling)`.
    pub order: Vec<(usize, bool, u8)>,
    pub select: Option<Vec<usize>>,
    pub skip: Option<usize>,
    pub take: Option<usize>,
}

// ----------------------------------------------------------------------------
// The reference answer
// ----------------------------------------------------------------------------

impl MFilter {
    /// Two-valued: an absent value equals only an absent value, differs from every present
    /// one, and is on neither side of an ordered comparison, a list or a text match.
    pub fn holds(&self, row: &Parcel) -> bool {
        match self {
            MFilter::And(all) => all.iter().all(|f| f.holds(row)),
            MFilter::Or(any) => any.iter().any(|f| f.holds(row)),
            MFilter::Not(inner) => !inner.holds(row),
            MFilter::Leaf { col, op, arg } => {
                let value = cell(row, *col);
                let ordered = |accept: fn(std::cmp::Ordering) -> bool| match arg {
                    Arg::One(lit) => value != Cell::Null && accept(cmp_present(&value, &lit.cell)),
                    other => unreachable!("an ordered comparison with {other:?}"),
                };
                let text = |accept: &dyn Fn(&str, &str) -> bool| match (&value, arg) {
                    (Cell::Text(have), Arg::Text(want)) => accept(have, want),
                    (Cell::Null, Arg::Text(_)) => false,
                    other => unreachable!("a text match of {other:?}"),
                };
                match op {
                    Op::IsNull => value == Cell::Null,
                    Op::IsNotNull => value != Cell::Null,
                    Op::Eq | Op::Ne => {
                        let equal = match arg {
                            Arg::Null => value == Cell::Null,
                            Arg::One(lit) => same(&value, &lit.cell),
                            other => unreachable!("an equality with {other:?}"),
                        };
                        equal == (*op == Op::Eq)
                    }
                    Op::Lt => ordered(|o| o.is_lt()),
                    Op::Le => ordered(|o| o.is_le()),
                    Op::Gt => ordered(|o| o.is_gt()),
                    Op::Ge => ordered(|o| o.is_ge()),
                    Op::In => match arg {
                        Arg::Many(list) => list.iter().any(|lit| same(&value, &lit.cell)),
                        other => unreachable!("a list test with {other:?}"),
                    },
                    Op::Contains => text(&|have, want| have.contains(want)),
                    Op::StartsWith => text(&|have, want| have.starts_with(want)),
                    Op::EndsWith => text(&|have, want| have.ends_with(want)),
                    Op::Icontains => {
                        text(&|have, want| have.to_lowercase().contains(&want.to_lowercase()))
                    }
                    Op::Ieq => text(&|have, want| have.to_lowercase() == want.to_lowercase()),
                }
            }
        }
    }

    pub fn columns(&self, out: &mut Vec<usize>) {
        match self {
            MFilter::And(items) | MFilter::Or(items) => items.iter().for_each(|f| f.columns(out)),
            MFilter::Not(inner) => inner.columns(out),
            MFilter::Leaf { col, .. } => out.push(*col),
        }
    }
}

/// The keys a keyset page orders by: the request's keys up to and including the row key, or
/// all of them followed by the row key ascending.
pub fn page_keys(order: &[(usize, bool, u8)]) -> Vec<(usize, bool)> {
    let mut keys = Vec::new();
    for &(col, desc, _) in order {
        keys.push((col, desc));
        if col == ID {
            return keys;
        }
    }
    keys.push((ID, false));
    keys
}

/// What the policy has to refuse for a request.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Refusals {
    /// Uses of a column the request makes and the policy refuses.
    pub certain: Vec<(usize, ColumnUsage)>,
    pub empty_projection: bool,
}

impl Refusals {
    pub fn none(&self) -> bool {
        self.certain.is_empty() && !self.empty_projection
    }
}

impl MRequest {
    /// The columns of a row object, in the order requested or the schema's.
    pub fn columns(&self, policy: &Policy) -> Vec<usize> {
        match &self.select {
            Some(columns) => columns.clone(),
            None => (0..COLS.len())
                .filter(|&c| policy.allows(c, ColumnUsage::Project))
                .collect(),
        }
    }

    /// The policy is asked about every field the request names, including a comparison that
    /// folding would drop and a sort key after the row key of a page.
    pub fn refusals(&self, policy: &Policy, paged: bool) -> Refusals {
        let mut refused = Refusals::default();
        let check = |list: &mut Vec<(usize, ColumnUsage)>, col: usize, usage: ColumnUsage| {
            if !policy.allows(col, usage) && !list.contains(&(col, usage)) {
                list.push((col, usage));
            }
        };
        let mut filtered = Vec::new();
        if let Some(filter) = &self.filter {
            filter.columns(&mut filtered);
        }
        for col in filtered {
            check(&mut refused.certain, col, ColumnUsage::Filter);
        }
        for &(col, _, _) in &self.order {
            check(&mut refused.certain, col, ColumnUsage::Sort);
        }
        if paged && !self.order.is_empty() {
            for (col, _) in page_keys(&self.order) {
                for usage in [ColumnUsage::Sort, ColumnUsage::Cursor, ColumnUsage::Project] {
                    check(&mut refused.certain, col, usage);
                }
            }
        }
        for &col in self.select.iter().flatten() {
            check(&mut refused.certain, col, ColumnUsage::Project);
        }
        refused.empty_projection = self.columns(policy).is_empty();
        refused
    }

    fn object(&self, policy: &Policy, row: &Parcel) -> Value {
        let mut object = Map::new();
        for col in self.columns(policy) {
            object.insert(COLS[col].name.to_owned(), policy.presented(col, row));
        }
        Value::Object(object)
    }

    /// The rows the scope and the filter keep, in the order of the dataset.
    fn kept<'r>(&self, policy: &Policy, rows: &'r [Parcel]) -> Vec<&'r Parcel> {
        rows.iter()
            .filter(|row| policy.holds(row) && self.filter.as_ref().is_none_or(|f| f.holds(row)))
            .collect()
    }

    /// The answer to a request without a cursor: scope and filter, a stable sort by the keys
    /// in the order written, then the window.
    pub fn window(&self, policy: &Policy, limit: usize, rows: &[Parcel]) -> Vec<Value> {
        let keys: Vec<(usize, bool)> = self
            .order
            .iter()
            .map(|&(col, desc, _)| (col, desc))
            .collect();
        let mut kept = self.kept(policy, rows);
        kept.sort_by(|a, b| cmp_keys(&keys, &key_cells(&keys, a), &key_cells(&keys, b)));
        kept.into_iter()
            .skip(self.skip.unwrap_or(0))
            .take(limit)
            .map(|row| self.object(policy, row))
            .collect()
    }

    /// Every row a keyset page can hold, in page order, with its key values.
    pub fn paged(&self, policy: &Policy, rows: &[Parcel]) -> Vec<(Vec<Cell>, Value)> {
        let keys = page_keys(&self.order);
        let mut kept = self.kept(policy, rows);
        kept.sort_by(|a, b| cmp_keys(&keys, &key_cells(&keys, a), &key_cells(&keys, b)));
        kept.into_iter()
            .map(|row| (key_cells(&keys, row), self.object(policy, row)))
            .collect()
    }
}

// ----------------------------------------------------------------------------
// Spelling a model request as JSON
// ----------------------------------------------------------------------------

pub fn base64(bytes: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().fold(0u32, |n, &b| n << 8 | u32::from(b)) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(alphabet[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else if pad {
                out.push('=');
            }
        }
    }
    out
}

pub const BASE64_STD: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
pub const BASE64_URL: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

const DAY_MICROS: i64 = 86_400_000_000;

/// An instant at an offset from UTC, with `digits` fractional digits (trailing zeros past six).
/// `None` when the digits would drop part of the value.
pub fn instant_text(
    micros: i64,
    offset_minutes: i32,
    digits: usize,
    lower: bool,
) -> Option<String> {
    let local = micros.checked_add(i64::from(offset_minutes) * 60_000_000)?;
    let (day, rest) = (local.div_euclid(DAY_MICROS), local.rem_euclid(DAY_MICROS));
    let (year, month, date) = civil(day);
    let (secs, frac) = (rest / 1_000_000, rest % 1_000_000);
    let fraction = format!("{frac:06}000");
    if fraction[digits..].bytes().any(|b| b != b'0') {
        return None;
    }
    let zone = match offset_minutes {
        0 => {
            if lower {
                "z".to_owned()
            } else {
                "Z".to_owned()
            }
        }
        m => format!(
            "{}{:02}:{:02}",
            if m < 0 { '-' } else { '+' },
            m.abs() / 60,
            m.abs() % 60
        ),
    };
    let dot = if digits == 0 { "" } else { "." };
    Some(format!(
        "{}-{month:02}-{date:02}{}{:02}:{:02}:{:02}{dot}{}{zone}",
        year_text(year),
        if lower { 't' } else { 'T' },
        secs / 3600,
        secs / 60 % 60,
        secs % 60,
        &fraction[..digits],
    ))
}

/// A float as a JSON number that names exactly this value at the column's width.
fn real_text(kind: Kind, value: f64, style: u8) -> String {
    if value.fract() == 0.0 {
        let digits = format!("{value:.0}");
        return match style % 3 {
            0 => digits,
            1 => format!("{digits}.0"),
            _ => format!("{digits}e0"),
        };
    }
    match (kind, style % 2) {
        (Kind::F32, _) => format!("{}", value as f32),
        (_, 0) => format!("{value}"),
        _ => format!("{value:e}"),
    }
}

pub fn literal(kind: Kind, lit: &Lit) -> J {
    let style = lit.style;
    match &lit.cell {
        Cell::Null => J::Null,
        Cell::Int(n) => J::num(n),
        Cell::Real(f) => J::Num(real_text(kind, *f, style)),
        Cell::Bool(b) => J::Bool(*b),
        Cell::Text(s) => J::str(s),
        Cell::Gem(i) => J::str(GEMS[*i]),
        Cell::Bytes(b) => J::Str(match style % 4 {
            0 => hex_text(b),
            1 => format!("0x{}", hex_text(b)),
            2 => format!("0X{}", hex_text(b).to_uppercase()),
            _ => format!("base64:{}", base64(b, BASE64_STD, true)),
        }),
        Cell::Date(d) => J::Str(date_text(*d)),
        Cell::Time(t) => {
            let spelled = match style % 6 {
                0 => None,
                1 => instant_text(*t, 0, 6, false),
                2 => instant_text(*t, 0, 9, true),
                3 => instant_text(*t, 330, 6, false),
                4 => instant_text(*t, -480, 7, false),
                _ => instant_text(*t, 0, 0, false).or_else(|| instant_text(*t, 0, 3, false)),
            };
            spelled.map_or_else(|| J::num(t), J::Str)
        }
        Cell::Uuid(u) => J::Str(match style % 3 {
            0 => uuid_text(*u),
            1 => uuid_text(*u).to_uppercase(),
            _ => format!("{u:032x}"),
        }),
        Cell::Dec(d) => match style % 5 {
            0 => J::Str(dec_text(*d)),
            1 => J::Num(dec_text(*d)),
            2 => J::Str(format!(
                "{}00",
                if dec_text(*d).contains('.') {
                    dec_text(*d)
                } else {
                    format!("{}.", dec_text(*d))
                }
            )),
            3 => J::Str(format!("{d}e-{DEC_SCALE}")),
            _ => J::Str(format!(
                " {}{} ",
                if *d < 0 { "" } else { "+" },
                dec_text(*d)
            )),
        },
    }
}

pub fn filter_json(filter: &MFilter) -> J {
    match filter {
        MFilter::And(items) => J::obj([("and", J::Arr(items.iter().map(filter_json).collect()))]),
        MFilter::Or(items) => J::obj([("or", J::Arr(items.iter().map(filter_json).collect()))]),
        MFilter::Not(inner) => J::obj([("not", filter_json(inner))]),
        MFilter::Leaf { col, op, arg } => {
            let kind = COLS[*col].kind;
            let mut entries = vec![
                ("field".to_owned(), J::str(COLS[*col].name)),
                ("op".to_owned(), J::str(op.name())),
            ];
            match arg {
                Arg::Absent => {}
                Arg::Null => entries.push(("value".into(), J::Null)),
                Arg::One(lit) => entries.push(("value".into(), literal(kind, lit))),
                Arg::Many(list) => entries.push((
                    "value".into(),
                    J::Arr(list.iter().map(|l| literal(kind, l)).collect()),
                )),
                Arg::Text(text) => entries.push(("value".into(), J::str(text))),
            }
            J::Obj(entries)
        }
    }
}

impl MRequest {
    pub fn json(&self, cursor: Option<&str>) -> J {
        let mut entries = Vec::new();
        if let Some(filter) = &self.filter {
            entries.push(("filter".to_owned(), filter_json(filter)));
        }
        if !self.order.is_empty() {
            let keys = self.order.iter().map(|&(col, desc, style)| {
                let mut key = vec![("field".to_owned(), J::str(COLS[col].name))];
                if desc {
                    key.push(("dir".into(), J::str("desc")));
                } else if style % 2 == 0 {
                    key.push(("dir".into(), J::str("asc")));
                }
                J::Obj(key)
            });
            entries.push(("order_by".into(), J::Arr(keys.collect())));
        }
        if let Some(columns) = &self.select {
            entries.push((
                "select".into(),
                J::Arr(columns.iter().map(|&c| J::str(COLS[c].name)).collect()),
            ));
        }
        if let Some(skip) = self.skip {
            entries.push(("skip".into(), J::num(skip)));
        }
        if let Some(take) = self.take {
            entries.push(("take".into(), J::num(take)));
        }
        if let Some(cursor) = cursor {
            entries.push(("cursor".into(), J::str(cursor)));
        }
        J::Obj(entries)
    }
}

// ----------------------------------------------------------------------------
// Generating model requests
// ----------------------------------------------------------------------------

fn arb_lit(kind: Kind) -> BoxedStrategy<Lit> {
    (arb_cell(kind), any::<u8>())
        .prop_map(|(cell, style)| Lit { cell, style })
        .boxed()
}

/// A well-formed comparison on one column, with an operator and an operand of its kind.
pub fn arb_leaf_on(col: usize) -> BoxedStrategy<MFilter> {
    let Col { kind, nullable, .. } = COLS[col];
    let ops: Vec<Op> = OPS.into_iter().filter(|op| op.fits(kind)).collect();
    prop::sample::select(ops)
        .prop_flat_map(move |op| {
            let arg = match op {
                Op::IsNull | Op::IsNotNull => {
                    prop_oneof![Just(Arg::Absent), Just(Arg::Null)].boxed()
                }
                Op::Eq | Op::Ne if nullable => {
                    prop_oneof![3 => arb_lit(kind).prop_map(Arg::One), 1 => Just(Arg::Null)].boxed()
                }
                Op::In => prop::collection::vec(arb_lit(kind), 0..=4)
                    .prop_map(Arg::Many)
                    .boxed(),
                Op::Contains | Op::StartsWith | Op::EndsWith | Op::Icontains | Op::Ieq => {
                    arb_text().prop_map(Arg::Text).boxed()
                }
                _ => arb_lit(kind).prop_map(Arg::One).boxed(),
            };
            arg.prop_map(move |arg| MFilter::Leaf { col, op, arg })
        })
        .boxed()
}

pub fn arb_filter() -> BoxedStrategy<MFilter> {
    let leaf = (0..COLS.len()).prop_flat_map(arb_leaf_on);
    leaf.prop_recursive(4, 20, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..=3).prop_map(MFilter::And),
            prop::collection::vec(inner.clone(), 0..=3).prop_map(MFilter::Or),
            inner.prop_map(|f| MFilter::Not(Box::new(f))),
        ]
    })
    .boxed()
}

fn all_columns() -> Vec<usize> {
    (0..COLS.len()).collect()
}

pub fn arb_order(
    len: impl Into<prop::collection::SizeRange>,
) -> BoxedStrategy<Vec<(usize, bool, u8)>> {
    prop::sample::subsequence(all_columns(), len)
        .prop_shuffle()
        .prop_flat_map(|columns| {
            let len = columns.len();
            (
                Just(columns),
                prop::collection::vec((any::<bool>(), any::<u8>()), len),
            )
        })
        .prop_map(|(columns, spelled)| {
            columns
                .into_iter()
                .zip(spelled)
                .map(|(c, (desc, style))| (c, desc, style))
                .collect()
        })
        .boxed()
}

pub fn arb_select() -> BoxedStrategy<Option<Vec<usize>>> {
    prop::option::weighted(
        0.6,
        prop::sample::subsequence(all_columns(), 1..=6).prop_shuffle(),
    )
    .boxed()
}

/// A request every part of which is well formed. `max_take` is the limit it will run under.
pub fn arb_request(max_take: usize) -> BoxedStrategy<MRequest> {
    let skip = prop_oneof![12 => Just(None), 10 => (0usize..4).prop_map(Some), 1 => Just(Some(usize::MAX))];
    let take = prop_oneof![
        3 => Just(None),
        6 => (0..=max_take).prop_map(Some),
        1 => (max_take.saturating_add(1)..=max_take.saturating_add(3)).prop_map(Some),
    ];
    (
        prop::option::weighted(0.8, arb_filter()),
        arb_order(0..=3),
        arb_select(),
        skip,
        take,
    )
        .prop_map(|(filter, order, select, skip, take)| MRequest {
            filter,
            order,
            select,
            skip,
            take,
        })
        .boxed()
}

/// A request a keyset page can answer: ordered, without `skip`.
pub fn arb_page_request(max_take: usize) -> BoxedStrategy<MRequest> {
    let take = prop_oneof![1 => Just(None), 5 => (1..=max_take.max(1)).prop_map(Some)];
    (
        prop::option::weighted(0.6, arb_filter()),
        arb_order(1..=3),
        arb_select(),
        take,
    )
        .prop_map(|(filter, order, select, take)| MRequest {
            filter,
            order,
            select,
            skip: None,
            take,
        })
        .boxed()
}

// ----------------------------------------------------------------------------
// One-step mutations
// ----------------------------------------------------------------------------

const KEYS: [&str; 24] = [
    "filter",
    "order_by",
    "select",
    "skip",
    "take",
    "cursor",
    "and",
    "or",
    "not",
    "field",
    "op",
    "value",
    "dir",
    "",
    "Filter",
    "filters",
    "limit",
    "offset",
    "where",
    "__proto__",
    "field ",
    "\0",
    "\u{1f600}",
    "nested",
];
const OP_NAMES: [&str; 20] = [
    "eq",
    "ne",
    "lt",
    "le",
    "gt",
    "ge",
    "in",
    "contains",
    "starts_with",
    "ends_with",
    "icontains",
    "ieq",
    "is_null",
    "is_not_null",
    "EQ",
    "like",
    "",
    "=",
    "is_null ",
    "between",
];

fn arb_key() -> BoxedStrategy<String> {
    prop_oneof![
        8 => prop::sample::select(KEYS.to_vec()).prop_map(str::to_owned),
        1 => any::<String>(),
    ]
    .boxed()
}

fn arb_field_name() -> BoxedStrategy<J> {
    prop_oneof![
        8 => (0..COLS.len()).prop_map(|c| J::str(COLS[c].name)),
        2 => arb_scalar(),
    ]
    .boxed()
}

fn arb_operand() -> BoxedStrategy<J> {
    prop_oneof![
        6 => arb_scalar(),
        2 => prop::collection::vec(arb_scalar(), 0..5).prop_map(J::Arr),
        1 => prop::collection::vec(arb_scalar(), 0..3).prop_map(|items| J::Arr(vec![J::Arr(items)])),
        1 => Just(J::Obj(Vec::new())),
    ]
    .boxed()
}

fn arb_leaf_shape() -> BoxedStrategy<J> {
    let op = prop_oneof![9 => prop::sample::select(OP_NAMES.to_vec()).prop_map(J::str), 1 => arb_scalar()];
    (
        arb_field_name(),
        op,
        prop::option::weighted(0.8, arb_operand()),
        any::<u8>(),
    )
        .prop_map(|(field, op, value, drop)| {
            let mut entries = vec![("field".to_owned(), field), ("op".to_owned(), op)];
            entries.extend(value.map(|v| ("value".to_owned(), v)));
            if drop < 12 {
                entries.remove(usize::from(drop) % entries.len());
            }
            J::Obj(entries)
        })
        .boxed()
}

/// JSON with the keys of a filter and anything as their values.
pub fn arb_filter_shape() -> BoxedStrategy<J> {
    arb_leaf_shape()
        .prop_recursive(5, 24, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4)
                    .prop_map(|items| J::obj([("and", J::Arr(items))])),
                prop::collection::vec(inner.clone(), 0..4)
                    .prop_map(|items| J::obj([("or", J::Arr(items))])),
                inner.clone().prop_map(|f| J::obj([("not", f)])),
                (inner.clone(), inner)
                    .prop_map(|(a, b)| J::obj([("not", a), ("and", J::Arr(vec![b]))])),
            ]
        })
        .boxed()
}

/// JSON with the keys of a request, in any number and with values of any kind.
pub fn arb_request_shape() -> BoxedStrategy<J> {
    let count = || prop_oneof![5 => (0usize..40).prop_map(J::num), 2 => arb_scalar()];
    let sort = (
        arb_field_name(),
        prop::option::of(
            prop_oneof![4 => Just(J::str("asc")), 4 => Just(J::str("desc")), 1 => arb_scalar()],
        ),
    )
        .prop_map(|(field, dir)| {
            let mut key = vec![("field".to_owned(), field)];
            key.extend(dir.map(|d| ("dir".to_owned(), d)));
            J::Obj(key)
        });
    let parts = (
        prop::option::weighted(0.7, arb_filter_shape()),
        prop::option::weighted(0.5, prop::collection::vec(sort, 0..4).prop_map(J::Arr)),
        prop::option::weighted(
            0.5,
            prop::collection::vec(arb_field_name(), 0..5).prop_map(J::Arr),
        ),
        prop::option::weighted(0.3, count()),
        prop::option::weighted(0.5, count()),
        prop::option::weighted(0.2, arb_string()),
        prop::option::weighted(0.05, (arb_key(), arb_scalar())),
    );
    parts
        .prop_map(|(filter, order, select, skip, take, cursor, extra)| {
            let named = [
                ("filter", filter),
                ("order_by", order),
                ("select", select),
                ("skip", skip),
                ("take", take),
                ("cursor", cursor),
            ];
            let mut entries: Vec<(String, J)> = named
                .into_iter()
                .filter_map(|(k, v)| Some((k.to_owned(), v?)))
                .collect();
            entries.extend(extra);
            J::Obj(entries)
        })
        .boxed()
}

/// JSON of any shape, with the vocabulary of a request among its keys and strings.
pub fn arb_json() -> BoxedStrategy<J> {
    let leaf = prop_oneof![
        20 => arb_scalar(),
        4 => (0..COLS.len()).prop_map(|c| J::str(COLS[c].name)),
        4 => prop::sample::select(OP_NAMES.to_vec()).prop_map(J::str),
        1 => prop::sample::select(BROKEN.to_vec()).prop_map(|t| J::Raw(t.to_owned())),
    ];
    leaf.prop_recursive(6, 40, 5, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..5).prop_map(J::Arr),
            prop::collection::vec((arb_key(), inner), 0..5).prop_map(J::Obj),
        ]
    })
    .boxed()
}

/// One change to a JSON document.
#[derive(Clone, Debug)]
pub enum Mutation {
    /// Put another value in a node's place.
    Replace(Index, J),
    /// Nest a node one array or one object deeper.
    Nest(Index, Option<String>),
    /// Take one entry or item out of a container.
    Remove(Index, Index),
    /// Write an object entry a second time, with the same value or another.
    Repeat(Index, Index, Option<J>),
    Insert(Index, String, J),
    Rename(Index, Index, String),
    /// Wrap a node in `levels` filters, lists or arrays.
    Deepen(Index, usize, u8),
    /// Repeat the items of an array until it holds `len`.
    Lengthen(Index, usize),
}

pub fn arb_mutation() -> BoxedStrategy<Mutation> {
    let index = || any::<Index>();
    let value = || {
        prop_oneof![
            8 => arb_scalar(),
            2 => arb_operand(),
            2 => arb_leaf_shape(),
            1 => prop::sample::select(NUMBERS.to_vec()).prop_map(|n| J::Arr(vec![J::num(n)])),
            1 => prop::sample::select(STRINGS.to_vec()).prop_map(|s| J::Arr(vec![J::str(s)])),
            1 => prop::sample::select(BROKEN.to_vec()).prop_map(|t| J::Raw(t.to_owned())),
        ]
    };
    let levels = prop_oneof![
        2 => 1usize..4,
        3 => 60usize..68,
        2 => 123usize..131,
        1 => Just(400usize),
    ];
    let len = prop_oneof![
        Just(1_023usize),
        Just(1_024),
        Just(1_025),
        Just(2_049),
        2usize..20
    ];
    prop_oneof![
        6 => (index(), value()).prop_map(|(at, v)| Mutation::Replace(at, v)),
        2 => (index(), prop::option::of(arb_key())).prop_map(|(at, key)| Mutation::Nest(at, key)),
        2 => (index(), index()).prop_map(|(at, child)| Mutation::Remove(at, child)),
        2 => (index(), index(), prop::option::of(value())).prop_map(|(at, child, v)| Mutation::Repeat(at, child, v)),
        2 => (index(), arb_key(), value()).prop_map(|(at, key, v)| Mutation::Insert(at, key, v)),
        2 => (index(), index(), arb_key()).prop_map(|(at, child, key)| Mutation::Rename(at, child, key)),
        3 => (index(), levels, 0u8..6).prop_map(|(at, levels, kind)| Mutation::Deepen(at, levels, kind)),
        1 => (index(), len).prop_map(|(at, len)| Mutation::Lengthen(at, len)),
    ]
    .boxed()
}

impl Mutation {
    pub fn apply(&self, doc: &mut J) {
        let paths = doc.paths();
        let pick = |at: &Index, keep: &dyn Fn(&J) -> bool| -> Option<Vec<usize>> {
            let fitting: Vec<&Vec<usize>> = paths.iter().filter(|p| keep(doc.at(p))).collect();
            (!fitting.is_empty()).then(|| fitting[at.index(fitting.len())].clone())
        };
        let any = |_: &J| true;
        let object = |node: &J| matches!(node, J::Obj(entries) if !entries.is_empty());
        let container = |node: &J| {
            matches!(node, J::Obj(e) if !e.is_empty()) || matches!(node, J::Arr(a) if !a.is_empty())
        };
        match self {
            Mutation::Replace(at, value) => {
                let path = pick(at, &any).expect("a document has a root");
                *doc.at_mut(&path) = value.clone();
            }
            Mutation::Nest(at, key) => {
                let path = pick(at, &any).expect("a document has a root");
                let node = doc.at_mut(&path);
                let inner = std::mem::replace(node, J::Null);
                *node = match key {
                    Some(key) => J::Obj(vec![(key.clone(), inner)]),
                    None => J::Arr(vec![inner]),
                };
            }
            Mutation::Remove(at, child) => {
                let Some(path) = pick(at, &container) else {
                    return;
                };
                match doc.at_mut(&path) {
                    J::Obj(entries) => drop(entries.remove(child.index(entries.len()))),
                    J::Arr(items) => drop(items.remove(child.index(items.len()))),
                    _ => unreachable!(),
                }
            }
            Mutation::Repeat(at, child, value) => {
                let Some(path) = pick(at, &object) else {
                    return;
                };
                let J::Obj(entries) = doc.at_mut(&path) else {
                    unreachable!()
                };
                let (key, old) = entries[child.index(entries.len())].clone();
                entries.push((key, value.clone().unwrap_or(old)));
            }
            Mutation::Insert(at, key, value) => {
                let Some(path) = pick(at, &|node| matches!(node, J::Obj(_))) else {
                    return;
                };
                let J::Obj(entries) = doc.at_mut(&path) else {
                    unreachable!()
                };
                entries.push((key.clone(), value.clone()));
            }
            Mutation::Rename(at, child, key) => {
                let Some(path) = pick(at, &object) else {
                    return;
                };
                let J::Obj(entries) = doc.at_mut(&path) else {
                    unreachable!()
                };
                let slot = child.index(entries.len());
                entries[slot].0 = key.clone();
            }
            Mutation::Deepen(at, levels, kind) => {
                let path = pick(at, &any).expect("a document has a root");
                let node = doc.at_mut(&path);
                let mut inner = std::mem::replace(node, J::Null);
                for level in 0..*levels {
                    inner = match (kind, level % 2) {
                        (0, _) => J::obj([("not", inner)]),
                        (1, _) => J::obj([("and", J::Arr(vec![inner]))]),
                        (2, _) => J::obj([("or", J::Arr(vec![inner]))]),
                        (3, 0) => J::obj([("and", J::Arr(vec![inner]))]),
                        (3, _) => J::obj([("not", inner)]),
                        (4, _) => J::Arr(vec![inner]),
                        _ => J::obj([("value", inner)]),
                    };
                }
                *node = inner;
            }
            Mutation::Lengthen(at, len) => {
                let Some(path) = pick(at, &|node| matches!(node, J::Arr(a) if !a.is_empty()))
                else {
                    return;
                };
                let J::Arr(items) = doc.at_mut(&path) else {
                    unreachable!()
                };
                let pattern = items.clone();
                while items.len() < *len {
                    items.push(pattern[items.len() % pattern.len()].clone());
                }
            }
        }
    }
}
