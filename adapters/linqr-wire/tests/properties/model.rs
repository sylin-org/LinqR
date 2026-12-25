//! The entity under test, its datasets and access policies, and the reference answer.
//!
//! Nothing here calls `linqr-wire`. A row is read into plain [`Cell`]s, and filtering, ordering,
//! windowing, access decisions and the JSON form of a value are written out in ordinary Rust, so
//! a wire result is compared with an answer that does not pass through the code that produced it.

use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, Permit, Veil};
use linqr::ir::{ColumnDef, Scalar};
use linqr::prelude::*;
use proptest::prelude::*;
use serde_json::Value;
use std::cmp::Ordering;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Queryable)]
pub enum Gem {
    Quartz,
    Onyx,
    Jasper,
    Opal,
}

/// Variant names in declaration order. No other text in a schema or an error holds these words.
pub const GEMS: [&str; 4] = ["Quartz", "Onyx", "Jasper", "Opal"];
const GEM_VALUES: [Gem; 4] = [Gem::Quartz, Gem::Onyx, Gem::Jasper, Gem::Opal];

#[derive(Clone, Debug, PartialEq, Queryable)]
pub struct Depot {
    pub region: String,
    pub bay: Option<i32>,
}

/// One column of every type a request can name, with narrow, nullable and nested ones.
#[derive(Clone, Debug, PartialEq, Queryable)]
pub struct Parcel {
    pub id: u64,
    pub tenant: u8,
    pub label: String,
    pub grade: char,
    pub weight: i64,
    pub slot: i16,
    pub ratio: f64,
    pub gain: f32,
    pub live: bool,
    pub gem: Gem,
    pub mood: Option<Gem>,
    pub memo: Option<String>,
    pub bonus: Option<i64>,
    pub blob: Vec<u8>,
    pub day: Date,
    pub seen: Option<Timestamp>,
    pub uid: Uuid,
    pub price: Decimal,
    pub depot: Depot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    U64,
    U8,
    I64,
    I16,
    I32,
    F64,
    F32,
    Bool,
    Text,
    Char,
    Gem,
    Bytes,
    Date,
    Time,
    Uuid,
    Dec,
}

#[derive(Clone, Copy, Debug)]
pub struct Col {
    pub name: &'static str,
    pub kind: Kind,
    pub nullable: bool,
}

const fn col(name: &'static str, kind: Kind, nullable: bool) -> Col {
    Col {
        name,
        kind,
        nullable,
    }
}

/// The columns of [`Parcel`] in schema order. `the_model_names_the_schema` holds this to the derive.
pub const COLS: [Col; 20] = [
    col("id", Kind::U64, false),
    col("tenant", Kind::U8, false),
    col("label", Kind::Text, false),
    col("grade", Kind::Char, false),
    col("weight", Kind::I64, false),
    col("slot", Kind::I16, false),
    col("ratio", Kind::F64, false),
    col("gain", Kind::F32, false),
    col("live", Kind::Bool, false),
    col("gem", Kind::Gem, false),
    col("mood", Kind::Gem, true),
    col("memo", Kind::Text, true),
    col("bonus", Kind::I64, true),
    col("blob", Kind::Bytes, false),
    col("day", Kind::Date, false),
    col("seen", Kind::Time, true),
    col("uid", Kind::Uuid, false),
    col("price", Kind::Dec, false),
    col("depot.region", Kind::Text, false),
    col("depot.bay", Kind::I32, true),
];
pub const ID: usize = 0;
pub const TENANT: usize = 1;
pub const WEIGHT: usize = 4;

pub fn col_named(name: &str) -> Option<usize> {
    COLS.iter().position(|c| c.name == name)
}

/// A column value in plain Rust. Integers of every width share one variant, a decimal is held
/// as ten-thousandths, and a float column of either width is held as the `f64` it widens to.
#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Null,
    Int(i128),
    Real(f64),
    Bool(bool),
    Text(String),
    Gem(usize),
    Bytes(Vec<u8>),
    Date(i32),
    Time(i64),
    Uuid(u128),
    Dec(i128),
}

pub const DEC_SCALE: u8 = 4;

fn dec_cell(value: Decimal) -> Cell {
    Cell::Dec(value.mantissa() * 10i128.pow(u32::from(DEC_SCALE - value.scale())))
}

pub fn cell(row: &Parcel, col: usize) -> Cell {
    let opt = |cell: Option<Cell>| cell.unwrap_or(Cell::Null);
    match col {
        0 => Cell::Int(row.id.into()),
        1 => Cell::Int(row.tenant.into()),
        2 => Cell::Text(row.label.clone()),
        3 => Cell::Text(row.grade.to_string()),
        4 => Cell::Int(row.weight.into()),
        5 => Cell::Int(row.slot.into()),
        6 => Cell::Real(row.ratio),
        7 => Cell::Real(row.gain.into()),
        8 => Cell::Bool(row.live),
        9 => Cell::Gem(row.gem as usize),
        10 => opt(row.mood.map(|g| Cell::Gem(g as usize))),
        11 => opt(row.memo.clone().map(Cell::Text)),
        12 => opt(row.bonus.map(|n| Cell::Int(n.into()))),
        13 => Cell::Bytes(row.blob.clone()),
        14 => Cell::Date(row.day.days()),
        15 => opt(row.seen.map(|t| Cell::Time(t.micros()))),
        16 => Cell::Uuid(row.uid.as_u128()),
        17 => dec_cell(row.price),
        18 => Cell::Text(row.depot.region.clone()),
        19 => opt(row.depot.bay.map(|n| Cell::Int(n.into()))),
        _ => unreachable!("no column {col}"),
    }
}

/// Copy one column of `from` into `row`.
pub fn copy_column(row: &mut Parcel, col: usize, from: &Parcel) {
    match col {
        0 => row.id = from.id,
        1 => row.tenant = from.tenant,
        2 => row.label = from.label.clone(),
        3 => row.grade = from.grade,
        4 => row.weight = from.weight,
        5 => row.slot = from.slot,
        6 => row.ratio = from.ratio,
        7 => row.gain = from.gain,
        8 => row.live = from.live,
        9 => row.gem = from.gem,
        10 => row.mood = from.mood,
        11 => row.memo = from.memo.clone(),
        12 => row.bonus = from.bonus,
        13 => row.blob = from.blob.clone(),
        14 => row.day = from.day,
        15 => row.seen = from.seen,
        16 => row.uid = from.uid,
        17 => row.price = from.price,
        18 => row.depot.region = from.depot.region.clone(),
        19 => row.depot.bay = from.depot.bay,
        _ => unreachable!("no column {col}"),
    }
}

// ----------------------------------------------------------------------------
// Ordering and comparison
// ----------------------------------------------------------------------------

/// The order of two present values of one column. Text and bytes order byte-wise, an enum by
/// declaration position, a float by numeric value with `-0.0` equal to `0.0`.
pub fn cmp_present(a: &Cell, b: &Cell) -> Ordering {
    match (a, b) {
        (Cell::Int(x), Cell::Int(y)) | (Cell::Dec(x), Cell::Dec(y)) => x.cmp(y),
        (Cell::Real(x), Cell::Real(y)) => {
            x.partial_cmp(y).expect("no NaN in a dataset or a literal")
        }
        (Cell::Bool(x), Cell::Bool(y)) => x.cmp(y),
        (Cell::Text(x), Cell::Text(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Cell::Gem(x), Cell::Gem(y)) => x.cmp(y),
        (Cell::Bytes(x), Cell::Bytes(y)) => x.cmp(y),
        (Cell::Date(x), Cell::Date(y)) => x.cmp(y),
        (Cell::Time(x), Cell::Time(y)) => x.cmp(y),
        (Cell::Uuid(x), Cell::Uuid(y)) => x.cmp(y),
        other => unreachable!("compared cells of two kinds: {other:?}"),
    }
}

pub fn same(a: &Cell, b: &Cell) -> bool {
    match (a, b) {
        (Cell::Null, Cell::Null) => true,
        (Cell::Null, _) | (_, Cell::Null) => false,
        _ => cmp_present(a, b) == Ordering::Equal,
    }
}

/// A sort places an absent value before every present one.
pub fn cmp_for_sort(a: &Cell, b: &Cell) -> Ordering {
    match (a, b) {
        (Cell::Null, Cell::Null) => Ordering::Equal,
        (Cell::Null, _) => Ordering::Less,
        (_, Cell::Null) => Ordering::Greater,
        _ => cmp_present(a, b),
    }
}

/// `(column, descending)` keys compared in order.
pub fn cmp_keys(keys: &[(usize, bool)], a: &[Cell], b: &[Cell]) -> Ordering {
    for (i, &(_, desc)) in keys.iter().enumerate() {
        let order = cmp_for_sort(&a[i], &b[i]);
        if order != Ordering::Equal {
            return if desc { order.reverse() } else { order };
        }
    }
    Ordering::Equal
}

pub fn key_cells(keys: &[(usize, bool)], row: &Parcel) -> Vec<Cell> {
    keys.iter().map(|&(col, _)| cell(row, col)).collect()
}

// ----------------------------------------------------------------------------
// The JSON form of a value, written without the crate under test
// ----------------------------------------------------------------------------

fn leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// Year, month and day of a day number, by walking the calendar from 1970.
pub fn civil(mut days: i64) -> (i64, u32, u32) {
    let mut year = 1970;
    loop {
        if days < 0 {
            year -= 1;
            days += if leap(year) { 366 } else { 365 };
        } else if days >= if leap(year) { 366 } else { 365 } {
            days -= if leap(year) { 366 } else { 365 };
            year += 1;
        } else {
            break;
        }
    }
    let lengths = [
        31,
        if leap(year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut month = 0;
    while days >= lengths[month] {
        days -= lengths[month];
        month += 1;
    }
    (year, month as u32 + 1, days as u32 + 1)
}

/// A year outside 0000 to 9999 is written with its sign.
pub fn year_text(year: i64) -> String {
    format!(
        "{}{:04}",
        if year < 0 {
            "-"
        } else if year > 9999 {
            "+"
        } else {
            ""
        },
        year.abs()
    )
}

fn day_text(days: i64) -> String {
    let (y, m, d) = civil(days);
    format!("{}-{m:02}-{d:02}", year_text(y))
}

pub fn date_text(days: i32) -> String {
    day_text(days.into())
}

const DAY_MICROS: i64 = 86_400_000_000;

pub fn time_text(micros: i64) -> String {
    let (day, rest) = (micros.div_euclid(DAY_MICROS), micros.rem_euclid(DAY_MICROS));
    let (secs, frac) = (rest / 1_000_000, rest % 1_000_000);
    format!(
        "{}T{:02}:{:02}:{:02}.{frac:06}Z",
        day_text(day),
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

pub fn hex_text(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn uuid_text(value: u128) -> String {
    let h = format!("{value:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

/// A decimal held as ten-thousandths, without trailing fractional zeros.
pub fn dec_text(value: i128) -> String {
    let unit = 10i128.pow(DEC_SCALE.into());
    let (whole, frac) = (
        value.unsigned_abs() / unit as u128,
        value.unsigned_abs() % unit as u128,
    );
    let sign = if value < 0 { "-" } else { "" };
    if frac == 0 {
        return format!("{sign}{whole}");
    }
    let digits = format!("{frac:04}");
    format!("{sign}{whole}.{}", digits.trim_end_matches('0'))
}

/// What a client receives for a column value that is not veiled.
pub fn shown(cell: &Cell) -> Value {
    match cell {
        Cell::Null => Value::Null,
        Cell::Int(n) if *n < 0 => Value::from(*n as i64),
        Cell::Int(n) => Value::from(*n as u64),
        Cell::Real(f) => Value::from(*f),
        Cell::Bool(b) => Value::Bool(*b),
        Cell::Text(s) => Value::String(s.clone()),
        Cell::Gem(i) => Value::String(GEMS[*i].into()),
        Cell::Bytes(b) => Value::String(hex_text(b)),
        Cell::Date(d) => Value::String(date_text(*d)),
        Cell::Time(t) => Value::String(time_text(*t)),
        Cell::Uuid(u) => Value::String(uuid_text(*u)),
        Cell::Dec(d) => Value::String(dec_text(*d)),
    }
}

// ----------------------------------------------------------------------------
// Access policy
// ----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Abstain,
    Permit,
    Deny,
}

/// What one contributor says about one column.
#[derive(Clone, Copy, Debug)]
pub struct Rule {
    pub filter: Decision,
    pub sort: Decision,
    pub project: Decision,
    pub cursor: Decision,
    pub explain: Decision,
    pub veil: bool,
}

impl Rule {
    pub const OPEN: Rule = Rule {
        filter: Decision::Abstain,
        sort: Decision::Abstain,
        project: Decision::Abstain,
        cursor: Decision::Abstain,
        explain: Decision::Abstain,
        veil: false,
    };

    fn decision(&self, usage: ColumnUsage) -> Decision {
        match usage {
            ColumnUsage::Filter => self.filter,
            ColumnUsage::Sort => self.sort,
            ColumnUsage::Project => self.project,
            ColumnUsage::Cursor => self.cursor,
            ColumnUsage::Explain => self.explain,
        }
    }
}

/// The mandatory row scope of a policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    All,
    Tenant(u8),
    Heavier(i64),
}

impl Scope {
    pub fn holds(self, row: &Parcel) -> bool {
        match self {
            Scope::All => true,
            Scope::Tenant(t) => row.tenant == t,
            Scope::Heavier(w) => row.weight > w,
        }
    }

    /// The column the scope reads, which a dataset change must leave alone.
    pub fn column(self) -> Option<usize> {
        match self {
            Scope::All => None,
            Scope::Tenant(_) => Some(TENANT),
            Scope::Heavier(_) => Some(WEIGHT),
        }
    }

    fn filter(self) -> linqr::Rule<Parcel> {
        match self {
            Scope::All => linqr::Rule::empty(),
            Scope::Tenant(t) => Parcel::rule(move |p| p.tenant == t),
            Scope::Heavier(w) => Parcel::rule(move |p| p.weight > w),
        }
    }
}

/// A row scope and, when `rules` is present, a guard with one contributor.
#[derive(Clone, Debug)]
pub struct Policy {
    pub scope: Scope,
    /// `None` is a permit with no column rules.
    pub rules: Option<Vec<Rule>>,
    /// A strict guard refuses every use no contributor permits.
    pub strict: bool,
    /// A second grant that also has to allow whatever is done, as when a request brings one
    /// permit and its source carries another.
    pub beside: Option<Box<Policy>>,
}

pub const VEILED: &str = "\u{2592}\u{2592}\u{2592}";

fn veiled(_: &Scalar, _: &()) -> String {
    VEILED.into()
}

struct Table(Vec<Rule>);

impl Table {
    fn rule(&self, column: &ColumnDef) -> &Rule {
        &self.0[col_named(&column.path.join(".")).expect("a column of the model")]
    }
}

impl GuardContributor<()> for Table {
    fn check_column(&self, column: &ColumnDef, usage: ColumnUsage, _: &()) -> AccessDecision {
        match self.rule(column).decision(usage) {
            Decision::Abstain => AccessDecision::Abstain,
            Decision::Permit => AccessDecision::Permit,
            Decision::Deny => AccessDecision::Deny(format!("no {usage:?} here")),
        }
    }

    fn veil(&self, column: &ColumnDef, _: &()) -> Option<Veil<()>> {
        self.rule(column).veil.then_some(veiled as Veil<()>)
    }
}

impl Policy {
    pub fn open() -> Self {
        Policy {
            scope: Scope::All,
            rules: None,
            strict: false,
            beside: None,
        }
    }

    /// This grant and `other` together.
    pub fn beside(mut self, other: Policy) -> Self {
        self.beside = Some(Box::new(other));
        self
    }

    /// This grant without the one beside it.
    pub fn alone(&self) -> Self {
        Policy {
            beside: None,
            ..self.clone()
        }
    }

    /// The permit of this grant alone.
    pub fn permit(&self) -> Permit<'static, Parcel> {
        match &self.rules {
            None => Permit::from(self.scope.filter()),
            Some(rules) => {
                let guard = if self.strict {
                    Guard::new()
                } else {
                    Guard::allow_unclassified()
                };
                Permit::new(self.scope.filter(), guard.with(Table(rules.clone())), ())
            }
        }
    }

    /// Whether a row is inside every row scope.
    pub fn holds(&self, row: &Parcel) -> bool {
        self.scope.holds(row) && self.beside.as_ref().is_none_or(|other| other.holds(row))
    }

    /// The documented decision for one use of a column: a refusal wins, a veiled column is no
    /// cursor key and is filtered or sorted only with an explicit grant, and a strict guard
    /// needs a grant for every use. Two grants allow what each allows.
    pub fn allows(&self, col: usize, usage: ColumnUsage) -> bool {
        self.alone_allows(col, usage)
            && self
                .beside
                .as_ref()
                .is_none_or(|other| other.allows(col, usage))
    }

    fn alone_allows(&self, col: usize, usage: ColumnUsage) -> bool {
        let Some(rules) = &self.rules else {
            return true;
        };
        let rule = &rules[col];
        let decision = rule.decision(usage);
        if decision == Decision::Deny {
            return false;
        }
        if rule.veil {
            if usage == ColumnUsage::Cursor {
                return false;
            }
            if matches!(usage, ColumnUsage::Filter | ColumnUsage::Sort)
                && decision != Decision::Permit
            {
                return false;
            }
        }
        decision == Decision::Permit || !self.strict
    }

    pub fn veils(&self, col: usize) -> bool {
        self.rules.as_ref().is_some_and(|rules| rules[col].veil)
            || self.beside.as_ref().is_some_and(|other| other.veils(col))
    }

    /// What a client receives for one column of a row it may project.
    pub fn presented(&self, col: usize, row: &Parcel) -> Value {
        if self.veils(col) {
            Value::String(VEILED.into())
        } else {
            shown(&cell(row, col))
        }
    }

    fn reads_for_its_scope(&self, col: usize) -> bool {
        self.scope.column() == Some(col)
            || self
                .beside
                .as_ref()
                .is_some_and(|other| other.reads_for_its_scope(col))
    }

    /// Columns whose stored values no request can observe: refused for every use, or veiled
    /// and neither filtered nor sorted. A column a row scope reads is left out.
    pub fn unobservable(&self) -> Vec<usize> {
        (0..COLS.len())
            .filter(|&c| !self.reads_for_its_scope(c))
            .filter(|&c| !self.allows(c, ColumnUsage::Filter) && !self.allows(c, ColumnUsage::Sort))
            .filter(|&c| !self.allows(c, ColumnUsage::Project) || self.veils(c))
            .collect()
    }
}

// ----------------------------------------------------------------------------
// Generators
// ----------------------------------------------------------------------------

fn pick<T: Clone + std::fmt::Debug + 'static>(values: &[T]) -> BoxedStrategy<T> {
    prop::sample::select(values.to_vec()).boxed()
}

/// Text that row values and request literals share, so comparisons hit, miss and tie.
pub fn arb_text() -> BoxedStrategy<String> {
    let fixed = [
        "",
        "a",
        "A",
        "ab",
        "aB",
        "AB",
        "abc",
        "b",
        "B",
        "\u{e9}",
        "\u{c9}",
        "stra\u{df}e",
        "STRASSE",
        "\u{391}\u{3a3}",
        "\u{3b1}\u{3c3}\u{3b1}",
        "\0",
        "a\0b",
        "\u{1f600}",
        "a\u{1f600}b",
        "\u{10ffff}",
        "tab\there",
        "line\nbreak",
        "quote\"s",
        "back\\slash",
        " a",
        "0",
        "null",
        "id",
        "%",
        "_",
    ];
    prop_oneof![
        4 => pick(&fixed).prop_map(str::to_owned),
        1 => "[abAB\u{e9}\u{1f600}]{0,4}",
    ]
    .boxed()
}

const CHARS: [char; 8] = [
    'a',
    'A',
    'b',
    '\u{e9}',
    '\u{1f600}',
    '\0',
    ' ',
    '\u{10ffff}',
];
/// Days on both sides of the years 0000 and 9999, where the written year gains a sign.
const DAYS: [(i32, u32, u32); 12] = [
    (1970, 1, 1),
    (1969, 12, 31),
    (2000, 2, 29),
    (1, 1, 1),
    (9999, 12, 31),
    (2024, 3, 15),
    (1900, 3, 1),
    (1600, 2, 29),
    (0, 2, 29),
    (-1, 12, 31),
    (10_000, 1, 1),
    (-4713, 11, 24),
];
const MOMENTS: [i64; 11] = [
    0,
    1,
    -1,
    DAY_MICROS,
    1_700_000_000_123_456,
    -62_135_596_800_000_000,
    253_402_300_799_999_999,
    951_782_400_000_000,
    -DAY_MICROS + 500_000,
    253_402_300_800_000_000,
    -62_198_755_200_000_000,
];
const UUIDS: [u128; 5] = [
    0,
    1,
    u128::MAX,
    0x0123_4567_89ab_cdef_0123_4567_89ab_cdef,
    1 << 127,
];
const DECIMALS: [(i64, u8); 9] = [
    (0, 0),
    (5, 1),
    (-5, 1),
    (125, 2),
    (1, 0),
    (-1, 0),
    (10_001, 4),
    (99_999, 0),
    (-12, 3),
];
const RATIOS: [f64; 12] = [
    0.0,
    -0.0,
    0.5,
    -0.5,
    1.0,
    1.5,
    0.1,
    -2.0,
    0.001,
    123_456.75,
    9_007_199_254_740_992.0,
    1e300,
];
const GAINS: [f32; 9] = [0.0, -0.0, 0.5, 0.1, 1.0, -1.5, 16_777_216.0, 3.25, 1e-30];
const BLOBS: [&[u8]; 8] = [
    &[],
    &[0],
    &[0, 255],
    &[171, 205],
    &[1, 2, 3],
    &[255],
    &[0, 0],
    &[105, 183, 29],
];

/// A present value of a column's kind, from the pool its rows also draw on.
pub fn arb_cell(kind: Kind) -> BoxedStrategy<Cell> {
    let ints = |values: &[i128]| pick(values).prop_map(Cell::Int).boxed();
    match kind {
        Kind::U64 => ints(&IDS.map(i128::from)),
        Kind::U8 => ints(&[0, 1, 2, 3, 255]),
        Kind::I64 => ints(&[
            -3,
            -2,
            -1,
            0,
            1,
            2,
            3,
            i64::MIN.into(),
            i64::MAX.into(),
            (1 << 53) + 1,
        ]),
        Kind::I16 => ints(&[-2, -1, 0, 1, 2, i16::MIN.into(), i16::MAX.into()]),
        Kind::I32 => ints(&[-1, 0, 1, i32::MIN.into(), i32::MAX.into()]),
        Kind::F64 => pick(&RATIOS).prop_map(Cell::Real).boxed(),
        Kind::F32 => pick(&GAINS).prop_map(|f| Cell::Real(f.into())).boxed(),
        Kind::Bool => any::<bool>().prop_map(Cell::Bool).boxed(),
        Kind::Text => arb_text().prop_map(Cell::Text).boxed(),
        Kind::Char => pick(&CHARS).prop_map(|c| Cell::Text(c.to_string())).boxed(),
        Kind::Gem => (0..GEMS.len()).prop_map(Cell::Gem).boxed(),
        Kind::Bytes => pick(&BLOBS).prop_map(|b| Cell::Bytes(b.to_vec())).boxed(),
        Kind::Date => pick(&DAYS)
            .prop_map(|(y, m, d)| Cell::Date(Date::from_ymd(y, m, d).unwrap().days()))
            .boxed(),
        Kind::Time => pick(&MOMENTS).prop_map(Cell::Time).boxed(),
        Kind::Uuid => pick(&UUIDS).prop_map(Cell::Uuid).boxed(),
        Kind::Dec => pick(&DECIMALS)
            .prop_map(|(m, s)| dec_cell(Decimal::new(m, s)))
            .boxed(),
    }
}

/// Row keys, with the ends of the integer ranges a JSON number meets on the way in.
const IDS: [u64; 30] = [
    0,
    1,
    2,
    3,
    4,
    5,
    6,
    7,
    8,
    9,
    10,
    11,
    12,
    13,
    14,
    15,
    16,
    17,
    18,
    19,
    20,
    21,
    255,
    256,
    1 << 53,
    (1 << 53) + 1,
    i64::MAX as u64,
    i64::MAX as u64 + 1,
    u64::MAX - 1,
    u64::MAX,
];
pub const MAX_ROWS: usize = 24;

fn int_of(cell: Cell) -> i128 {
    match cell {
        Cell::Int(n) => n,
        other => unreachable!("{other:?} is not an integer"),
    }
}

fn arb_parcel() -> BoxedStrategy<Parcel> {
    let nullable = |kind| prop::option::weighted(0.7, arb_cell(kind));
    let numbers = (
        arb_cell(Kind::U8),
        arb_cell(Kind::I64),
        arb_cell(Kind::I16),
        pick(&RATIOS),
        pick(&GAINS),
        nullable(Kind::I64),
        nullable(Kind::I32),
    );
    let texts = (
        arb_text(),
        pick(&CHARS),
        prop::option::weighted(0.7, arb_text()),
        arb_text(),
    );
    let enums = (
        any::<bool>(),
        0..GEMS.len(),
        prop::option::weighted(0.7, 0..GEMS.len()),
    );
    let values = (
        pick(&BLOBS),
        pick(&DAYS),
        prop::option::weighted(0.7, pick(&MOMENTS)),
        pick(&UUIDS),
        pick(&DECIMALS),
    );
    (numbers, texts, enums, values)
        .prop_map(
            |(
                (tenant, weight, slot, ratio, gain, bonus, bay),
                (label, grade, memo, region),
                (live, gem, mood),
                (blob, day, seen, uid, price),
            )| Parcel {
                id: 0,
                tenant: int_of(tenant) as u8,
                label,
                grade,
                weight: int_of(weight) as i64,
                slot: int_of(slot) as i16,
                ratio,
                gain,
                live,
                gem: GEM_VALUES[gem],
                mood: mood.map(|g| GEM_VALUES[g]),
                memo,
                bonus: bonus.map(|n| int_of(n) as i64),
                blob: blob.to_vec(),
                day: Date::from_ymd(day.0, day.1, day.2).unwrap(),
                seen: seen.map(Timestamp::from_micros),
                uid: Uuid::from_u128(uid),
                price: Decimal::new(price.0, price.1),
                depot: Depot {
                    region,
                    bay: bay.map(|n| int_of(n) as i32),
                },
            },
        )
        .boxed()
}

fn keyed(len: impl Into<prop::collection::SizeRange>) -> BoxedStrategy<Vec<Parcel>> {
    (
        prop::collection::vec(arb_parcel(), len),
        Just(IDS.to_vec()).prop_shuffle(),
    )
        .prop_map(|(mut rows, ids)| {
            for (row, id) in rows.iter_mut().zip(ids) {
                row.id = id;
            }
            rows
        })
        .boxed()
}

/// Up to [`MAX_ROWS`] rows with distinct keys in no particular order.
pub fn arb_rows() -> BoxedStrategy<Vec<Parcel>> {
    keyed(0..=MAX_ROWS).boxed()
}

/// A dataset and a second one of the same length to take replacement values from.
pub fn arb_twin_rows() -> BoxedStrategy<(Vec<Parcel>, Vec<Parcel>)> {
    arb_rows()
        .prop_flat_map(|rows| {
            let len = rows.len();
            (Just(rows), keyed(len))
        })
        .boxed()
}

/// `rows` with every column in `columns` taken from `other`.
pub fn with_columns_from(rows: &[Parcel], other: &[Parcel], columns: &[usize]) -> Vec<Parcel> {
    let mut changed = rows.to_vec();
    for (row, from) in changed.iter_mut().zip(other) {
        for &col in columns {
            copy_column(row, col, from);
        }
    }
    changed
}

fn arb_decision(permit: u32, deny: u32) -> BoxedStrategy<Decision> {
    prop_oneof![
        10 => Just(Decision::Abstain),
        permit => Just(Decision::Permit),
        deny => Just(Decision::Deny),
    ]
    .boxed()
}

fn arb_rule(permit: u32, deny: u32, veil: f64) -> BoxedStrategy<Rule> {
    let d = move || arb_decision(permit, deny);
    (d(), d(), d(), d(), d(), prop::bool::weighted(veil))
        .prop_map(|(filter, sort, project, cursor, explain, veil)| Rule {
            filter,
            sort,
            project,
            cursor,
            explain,
            veil,
        })
        .boxed()
}

fn arb_scope() -> BoxedStrategy<Scope> {
    prop_oneof![
        2 => Just(Scope::All),
        3 => (0u8..=3).prop_map(Scope::Tenant),
        1 => pick(&[-1i64, 0, 1, i64::MIN]).prop_map(Scope::Heavier),
    ]
    .boxed()
}

/// Every shape of grant: none, rows only, a lenient guard and a strict one.
pub fn arb_policy() -> BoxedStrategy<Policy> {
    let lenient = prop::collection::vec(arb_rule(2, 2, 0.12), COLS.len());
    let strict = prop::collection::vec(arb_rule(40, 2, 0.08), COLS.len());
    prop_oneof![
        2 => arb_scope().prop_map(|scope| Policy { scope, rules: None, strict: false, beside: None }),
        5 => (arb_scope(), lenient).prop_map(|(scope, rules)| Policy { scope, rules: Some(rules), strict: false, beside: None }),
        2 => (arb_scope(), strict).prop_map(|(scope, rules)| Policy { scope, rules: Some(rules), strict: true, beside: None }),
    ]
    .boxed()
}

/// Two grants at once.
pub fn arb_two_policies() -> BoxedStrategy<Policy> {
    (
        prop_oneof![arb_policy(), arb_mild_policy()],
        prop_oneof![arb_policy(), arb_mild_policy()],
    )
        .prop_map(|(one, other)| one.beside(other))
        .boxed()
}

/// A policy that refuses little, for properties that need requests to run.
pub fn arb_mild_policy() -> BoxedStrategy<Policy> {
    let mild = prop::collection::vec(
        prop_oneof![9 => Just(Rule::OPEN), 1 => arb_rule(2, 2, 0.3)],
        COLS.len(),
    );
    prop_oneof![
        1 => arb_scope().prop_map(|scope| Policy { scope, rules: None, strict: false, beside: None }),
        3 => (arb_scope(), mild).prop_map(|(scope, rules)| Policy { scope, rules: Some(rules), strict: false, beside: None }),
    ]
    .boxed()
}
