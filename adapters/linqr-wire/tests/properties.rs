//! Randomized tests of what `linqr-wire` promises an untrusted client cannot change: a request
//! stays inside its `WireLimits` and its `Permit` whatever the JSON holds.
//!
//! Requests come from three generators: a typed model with a reference answer written in plain
//! Rust (`properties/model.rs`, `properties/requests.rs`), one-step mutations of a model
//! request's JSON, and JSON that only resembles a request. Cursors are written by hand in the
//! layout `linqr::seek` gives a token and then bent (`properties/cursors.rs`).
//!
//! `PROPTEST_CASES` sets the case count of every property. Without it each property runs a
//! count that keeps the file to a few seconds.

#[path = "properties/cursors.rs"]
mod cursors;
#[path = "properties/json.rs"]
mod json;
#[path = "properties/model.rs"]
mod model;
#[path = "properties/requests.rs"]
mod requests;

use cursors::*;
use json::*;
use linqr::guard::{ColumnUsage, Denied, Permit};
use linqr::ir::Scalar;
use linqr::prelude::*;
use linqr_wire::{
    MAX_FILTER_DEPTH, MAX_IN_VALUES, Questions, WireError, WireExecError, WireFilter, WireLimits,
    WireOp, WireQuery, WireResponse, WireSeekPage,
};
use model::*;
// A workspace build turns on the core feature whose prelude also names a `Policy`.
use model::Policy;
use proptest::prelude::*;
use proptest::sample::Index;
use proptest::test_runner::TestCaseError;
use requests::*;
use serde_json::{Value, json};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

type Checked = Result<(), TestCaseError>;

/// The configuration of every property here. A failure is reported with its shrunk input and
/// kept as a named test below, so no regression file is written.
fn cases(default: u32) -> ProptestConfig {
    let mut config = ProptestConfig::default();
    if std::env::var_os("PROPTEST_CASES").is_none() {
        config.cases = default;
    }
    config.failure_persistence = None;
    config.max_shrink_iters = 3_000;
    config
}

/// The longest any one call may take. A request of the sizes generated here answers in
/// milliseconds, so reaching this is a hang.
const TOO_LONG: Duration = Duration::from_secs(20);

const MESSAGE_IS_NOT_PLAIN: &str = "an error message holds a control character or runs long";

/// Run one call of the crate. A panic or a stall fails the case with the input that caused it.
fn calm<T>(what: &str, call: impl FnOnce() -> T) -> Result<T, TestCaseError> {
    let started = Instant::now();
    let result = catch_unwind(AssertUnwindSafe(call)).map_err(|panic| {
        let message = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
            .unwrap_or_else(|| "a panic without a message".into());
        let panicked = if message.starts_with(MESSAGE_IS_NOT_PLAIN) {
            ""
        } else {
            " panicked"
        };
        TestCaseError::fail(format!("{what}{panicked}: {message}"))
    })?;
    if started.elapsed() > TOO_LONG {
        return Err(TestCaseError::fail(format!(
            "{what} took {:?}",
            started.elapsed()
        )));
    }
    Ok(result)
}

/// Why a request was not answered, whichever layer said so.
#[derive(Clone, Debug, PartialEq)]
enum Refusal {
    Wire(WireError),
    Denied(Denied),
    Source(String),
}

type Answer<T> = Result<T, Refusal>;

/// The most an error message may hold: two quoted pieces of a request, each shortened, and
/// the words around them.
const LONGEST_MESSAGE: usize = 400;

/// A message is shown to whoever sent the request, and to a log on the way.
fn is_plain(message: &str) -> bool {
    !message.chars().any(char::is_control) && message.chars().count() <= LONGEST_MESSAGE
}

fn settle<T, E: std::fmt::Debug + std::fmt::Display>(
    result: Result<T, WireExecError<E>>,
) -> Answer<T> {
    if let Err(error) = &result {
        let message = error.to_string();
        assert!(is_plain(&message), "{MESSAGE_IS_NOT_PLAIN}: {message:?}");
    }
    match result {
        Ok(answer) => Ok(answer),
        Err(WireExecError::Wire(WireError::AccessDenied(denied))) => Err(Refusal::Denied(denied)),
        Err(WireExecError::Wire(error)) => Err(Refusal::Wire(error)),
        Err(WireExecError::Source(error)) => Err(Refusal::Source(format!("{error:?}"))),
    }
}

/// Where the permit is attached: passed with the request, carried by the source, or both. Of
/// two grants, one is passed with the request and the source carries the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Argument,
    Source,
    Both,
    Two,
}

const MODES: [Mode; 3] = [Mode::Argument, Mode::Source, Mode::Both];

struct Stage<'a> {
    rows: &'a Vec<Parcel>,
    policy: &'a Policy,
    permit: Permit<'static, Parcel>,
    beside: Option<Permit<'static, Parcel>>,
    limits: WireLimits,
}

fn items(answer: WireResponse) -> Vec<Value> {
    match answer {
        WireResponse::Rows(rows) => rows,
        WireResponse::Page(page) => page.items,
        other => panic!("expected rows, got {other:?}"),
    }
}

fn page_data(answer: WireResponse) -> WireSeekPage {
    let WireResponse::Page(page) = answer else {
        panic!("expected a page")
    };
    page
}

fn predicate(query: &WireQuery) -> WireQuery {
    WireQuery {
        filter: query.filter.clone(),
        ..Default::default()
    }
}

impl<'a> Stage<'a> {
    fn new(rows: &'a Vec<Parcel>, policy: &'a Policy, limits: WireLimits) -> Self {
        Stage {
            rows,
            policy,
            permit: policy.permit(),
            beside: policy.beside.as_ref().map(|other| other.permit()),
            limits,
        }
    }

    fn over<'b>(&'b self, rows: &'b Vec<Parcel>) -> Stage<'b> {
        Stage {
            rows,
            policy: self.policy,
            permit: self.permit.clone(),
            beside: self.beside.clone(),
            limits: self.limits,
        }
    }

    /// The ways this policy's permits can be attached.
    fn modes(&self) -> &'static [Mode] {
        if self.beside.is_some() {
            &[Mode::Two]
        } else {
            &MODES
        }
    }

    /// What the policy has to refuse for a request. Wherever its permits are attached, each
    /// is asked about every field the request names before that field's operand is read.
    fn refusals(&self, request: &MRequest, paged: bool) -> Refusals {
        request.refusals(self.policy, paged)
    }

    /// Whether every field a request filters by is one its permits allow there.
    fn may_filter(&self, filter: &WireFilter) -> Result<(), String> {
        for field in fields_named(filter) {
            if !col_named(field).is_some_and(|c| self.policy.allows(c, ColumnUsage::Filter)) {
                return Err(format!("filtered by `{field}`"));
            }
        }
        Ok(())
    }

    fn read(&self, query: &WireQuery, mode: Mode, nested: bool) -> Answer<WireResponse> {
        let grant = match mode {
            Mode::Source => Permit::unrestricted(),
            Mode::Argument | Mode::Both | Mode::Two => self.permit.clone(),
        };
        settle(
            grant
                .answers(self.limits)
                .compile(query)
                .map_err(WireExecError::Wire)
                .and_then(|q| {
                    let q = if nested { q.nested() } else { q };
                    match mode {
                        Mode::Argument => self.rows.ask(&q),
                        Mode::Source | Mode::Both => self.rows.under(&self.permit).ask(&q),
                        Mode::Two => self.rows.under(self.beside.as_ref().unwrap()).ask(&q),
                    }
                }),
        )
    }

    fn rows(&self, query: &WireQuery, mode: Mode) -> Answer<Vec<Value>> {
        self.answer(query, mode).map(items)
    }

    fn nested(&self, query: &WireQuery, mode: Mode) -> Answer<Vec<Value>> {
        self.read(query, mode, true).map(items)
    }

    fn page(&self, query: &WireQuery, mode: Mode) -> Answer<WireSeekPage> {
        self.answer(
            &WireQuery {
                page: true,
                ..query.clone()
            },
            mode,
        )
        .map(page_data)
    }

    fn answer(&self, query: &WireQuery, mode: Mode) -> Answer<WireResponse> {
        self.read(query, mode, false)
    }
}

fn arb_limits() -> impl Strategy<Value = WireLimits> {
    prop_oneof![
        6 => (0usize..12, 0usize..12).prop_map(|(default_take, max_take)| WireLimits { default_take, max_take }),
        2 => Just(WireLimits::default()),
        1 => Just(WireLimits { default_take: usize::MAX, max_take: usize::MAX }),
    ]
}

// ----------------------------------------------------------------------------
// What every accepted request must satisfy, whatever it asked for
// ----------------------------------------------------------------------------

fn filter_depth(filter: &WireFilter) -> usize {
    match filter {
        WireFilter::And { and: items } | WireFilter::Or { or: items } => {
            1 + items.iter().map(filter_depth).max().unwrap_or(0)
        }
        WireFilter::Not { not } => 1 + filter_depth(not),
        WireFilter::Predicate { .. } => 1,
    }
}

fn listed_values(filter: &WireFilter) -> usize {
    match filter {
        WireFilter::And { and: items } | WireFilter::Or { or: items } => {
            items.iter().map(listed_values).sum()
        }
        WireFilter::Not { not } => listed_values(not),
        WireFilter::Predicate {
            op: WireOp::In,
            value: Some(Value::Array(list)),
            ..
        } => list.len(),
        WireFilter::Predicate { .. } => 0,
    }
}

/// The fields a filter names, whether or not folding its constants would drop them.
fn fields_named(filter: &WireFilter) -> Vec<&str> {
    match filter {
        WireFilter::And { and: items } | WireFilter::Or { or: items } => {
            items.iter().flat_map(fields_named).collect()
        }
        WireFilter::Not { not } => fields_named(not),
        WireFilter::Predicate { field, .. } => vec![field.as_str()],
    }
}

/// The row limit a request runs under.
fn row_limit(query: &WireQuery, limits: WireLimits) -> usize {
    query
        .take
        .unwrap_or(limits.default_take)
        .min(limits.max_take)
}

/// An answered request stayed inside its limits and its permit: the row limit, the filter
/// depth, the list total and one sort per field hold; every field it filtered, sorted or
/// returned is one the policy allows for that use; and every row is a row of the scope, with
/// exactly the requested columns, veiled where the policy veils.
fn inside_limits_and_permit(
    query: &WireQuery,
    stage: &Stage<'_>,
    out: &[Value],
    keyset: bool,
) -> Checked {
    let (policy, limits) = (stage.policy, stage.limits);
    prop_assert!(
        query.take.is_none_or(|take| take <= limits.max_take),
        "take {:?} passed {limits:?}",
        query.take
    );
    prop_assert!(
        out.len() <= row_limit(query, limits),
        "{} rows under {limits:?} and take {:?}",
        out.len(),
        query.take
    );
    if let Some(filter) = &query.filter {
        prop_assert!(
            filter_depth(filter) <= MAX_FILTER_DEPTH,
            "a filter {} deep ran",
            filter_depth(filter)
        );
        prop_assert!(
            listed_values(filter) <= MAX_IN_VALUES,
            "lists of {} values ran",
            listed_values(filter)
        );
        stage.may_filter(filter).map_err(TestCaseError::fail)?;
    }
    let mut order = Vec::new();
    for (i, key) in query.order_by.iter().enumerate() {
        prop_assert!(
            query.order_by[..i].iter().all(|k| k.field != key.field),
            "`{}` sorted twice",
            key.field
        );
        let Some(col) = col_named(&key.field) else {
            return Err(TestCaseError::fail(format!(
                "sorted by `{}`, which is no field",
                key.field
            )));
        };
        prop_assert!(
            policy.allows(col, ColumnUsage::Sort),
            "sorted by `{}`",
            key.field
        );
        order.push((col, false, 0));
    }
    if keyset {
        prop_assert!(!order.is_empty(), "a page without an order");
        for (col, _) in page_keys(&order) {
            for usage in [ColumnUsage::Sort, ColumnUsage::Cursor, ColumnUsage::Project] {
                prop_assert!(
                    policy.allows(col, usage),
                    "a page keyed by `{}` without {usage:?}",
                    COLS[col].name
                );
            }
        }
    }
    let mut columns: Vec<usize> = match &query.select {
        Some(names) => {
            let found: Vec<_> = names.iter().filter_map(|name| col_named(name)).collect();
            prop_assert_eq!(
                found.len(),
                names.len(),
                "selected an unknown field among {:?}",
                names
            );
            found
        }
        None => (0..COLS.len())
            .filter(|&c| policy.allows(c, ColumnUsage::Project))
            .collect(),
    };
    for &col in &columns {
        prop_assert!(
            policy.allows(col, ColumnUsage::Project),
            "returned `{}`",
            COLS[col].name
        );
    }
    columns.sort_unstable();
    let mut unused: Vec<&Parcel> = stage.rows.iter().filter(|row| policy.holds(row)).collect();
    for row in out {
        let Some(object) = row.as_object() else {
            return Err(TestCaseError::fail(format!("a row is {row}")));
        };
        let mut named: Vec<usize> = object.keys().filter_map(|name| col_named(name)).collect();
        named.sort_unstable();
        prop_assert!(
            named == columns && object.len() == columns.len(),
            "a row holds {:?}",
            object.keys().collect::<Vec<_>>()
        );
        let source = unused.iter().position(|parcel| {
            columns
                .iter()
                .all(|&c| object[COLS[c].name] == policy.presented(c, parcel))
        });
        let Some(source) = source else {
            return Err(TestCaseError::fail(format!(
                "{row} is no row of the permitted set, or is shown unveiled"
            )));
        };
        unused.swap_remove(source);
    }
    Ok(())
}

/// A nested row with every inner field named by its path, as a flat row names it.
fn flat(row: &Value) -> Value {
    fn walk(path: &str, value: &Value, out: &mut serde_json::Map<String, Value>) {
        match value {
            Value::Object(entries) => {
                for (name, inner) in entries {
                    walk(
                        &if path.is_empty() {
                            name.clone()
                        } else {
                            format!("{path}.{name}")
                        },
                        inner,
                        out,
                    );
                }
            }
            leaf => drop(out.insert(path.to_owned(), leaf.clone())),
        }
    }
    let mut out = serde_json::Map::new();
    walk("", row, &mut out);
    Value::Object(out)
}

/// Run a request that was read, on every entry point and with the permit attached each way.
/// Whatever it is, nothing panics, the synchronous and asynchronous answers agree, an answer
/// is inside the limits and the permit, and no answer or refusal depends on a value the policy
/// keeps from the caller: a column it cannot observe, or a row outside its scope, which may
/// as well be absent or hold a value that cannot be read at all.
fn run_everywhere(query: &WireQuery, stage: &Stage<'_>, other: &[Parcel]) -> Checked {
    let changed = with_columns_from(stage.rows, other, &stage.policy.unobservable());
    let elsewhere = stage.over(&changed);
    let visible: Vec<Parcel> = stage
        .rows
        .iter()
        .filter(|row| stage.policy.holds(row))
        .cloned()
        .collect();
    let mut unreadable = stage.rows.clone();
    for row in unreadable.iter_mut().filter(|row| !stage.policy.holds(row)) {
        (row.ratio, row.gain) = (f64::NAN, f32::INFINITY);
    }
    let hidden = visible.len() < stage.rows.len();
    let (without, poisoned) = (stage.over(&visible), stage.over(&unreadable));
    for &mode in stage.modes() {
        let rows = calm("rows", || stage.rows(query, mode))?;
        let keyset = query.cursor.is_some();
        if let Ok(out) = &rows {
            inside_limits_and_permit(query, stage, out, keyset)?;
        }
        prop_assert_eq!(
            &rows,
            &calm("rows", || elsewhere.rows(query, mode))?,
            "rows depend on {:?}, {:?}",
            stage.policy.unobservable(),
            mode
        );
        if hidden {
            prop_assert_eq!(
                &rows,
                &calm("rows", || without.rows(query, mode))?,
                "rows depend on a row outside the scope, {:?}",
                mode
            );
            prop_assert_eq!(
                &rows,
                &calm("rows", || poisoned.rows(query, mode))?,
                "rows read a row outside the scope, {:?}",
                mode
            );
        }

        let nested = calm("nested", || stage.nested(query, mode))?;
        prop_assert_eq!(
            &nested.map(|nested| nested.iter().map(flat).collect::<Vec<_>>()),
            &rows,
            "flat and nested rows, {:?}",
            mode
        );

        let page = calm("page", || stage.page(query, mode))?;
        if let Ok(page) = &page {
            prop_assert!(
                row_limit(query, stage.limits) >= 1 && query.skip.is_none(),
                "a page of {:?}",
                (query.take, query.skip)
            );
            prop_assert_eq!(
                page.has_more,
                page.next_cursor.is_some(),
                "a page {:?}",
                page
            );
            inside_limits_and_permit(query, stage, &page.items, true)?;
        }
        prop_assert_eq!(
            &page,
            &calm("page", || elsewhere.page(query, mode))?,
            "a page depends on {:?}",
            stage.policy.unobservable()
        );
        if hidden {
            prop_assert_eq!(
                &page,
                &calm("page", || without.page(query, mode))?,
                "a page depends on a row outside the scope, {:?}",
                mode
            );
            prop_assert_eq!(
                &page,
                &calm("page", || poisoned.page(query, mode))?,
                "a page reads a row outside the scope, {:?}",
                mode
            );
        }
    }
    Ok(())
}

/// An answer without the prose of its refusal, which quotes the operand as it was spelled.
fn without_detail<T>(answer: Answer<T>) -> Answer<T> {
    answer.map_err(|refusal| match refusal {
        Refusal::Wire(WireError::TypeMismatch {
            field, expected, ..
        }) => Refusal::Wire(WireError::TypeMismatch {
            field,
            expected,
            detail: String::new(),
        }),
        Refusal::Wire(WireError::ValueOutOfRange { field, .. }) => {
            Refusal::Wire(WireError::ValueOutOfRange {
                field,
                detail: String::new(),
            })
        }
        other => other,
    })
}

/// A parsed value holds the integer `-0` as `0`. Text keeps the sign until the column is known.
fn without_signed_zero(query: &WireQuery) -> WireQuery {
    fn value(v: &mut Value) {
        match v {
            Value::Number(n) if n.as_str() == "-0" => *v = json!(0),
            Value::Array(items) => items.iter_mut().for_each(value),
            Value::Object(entries) => entries.values_mut().for_each(value),
            _ => {}
        }
    }
    fn filter(f: &mut WireFilter) {
        match f {
            WireFilter::And { and: items } | WireFilter::Or { or: items } => {
                items.iter_mut().for_each(filter)
            }
            WireFilter::Not { not } => filter(not),
            WireFilter::Predicate { value: operand, .. } => operand.iter_mut().for_each(value),
        }
    }
    let mut query = query.clone();
    query.filter.iter_mut().for_each(filter);
    query
}

/// Read a request from text and from the value that text parses to. The two readings are the
/// same request: equal but for the sign of an integer zero, and answered alike. `text_refuses`
/// says the JSON reader refuses this text and still reads its value.
fn read(
    text: &str,
    text_refuses: bool,
    stage: &Stage<'_>,
) -> Result<[Option<WireQuery>; 2], TestCaseError> {
    let from_text = calm("try_from(&str)", || WireQuery::try_from(text))?;
    let from_value = match serde_json::from_str::<Value>(text) {
        Ok(value) => Some(calm("try_from(Value)", || WireQuery::try_from(value))?),
        Err(_) => None,
    };
    for error in [
        from_text.as_ref().err(),
        from_value.as_ref().and_then(|read| read.as_ref().err()),
    ]
    .into_iter()
    .flatten()
    {
        prop_assert!(
            is_plain(&error.to_string()),
            "{}: {:?}",
            MESSAGE_IS_NOT_PLAIN,
            error.to_string()
        );
    }
    match (&from_text, &from_value) {
        (Ok(a), Some(Ok(b))) => {
            prop_assert_eq!(
                without_signed_zero(a),
                without_signed_zero(b),
                "text and value read {} differently",
                text
            );
            for &mode in stage.modes() {
                let (a, b) = (
                    without_detail(stage.rows(a, mode)),
                    without_detail(stage.rows(b, mode)),
                );
                prop_assert_eq!(
                    a,
                    b,
                    "text and value answer {} differently, {:?}",
                    text,
                    mode
                );
            }
        }
        (Err(WireError::Json(_)), Some(Err(WireError::Json(_))) | None) => {}
        (Err(WireError::Json(_)), Some(Ok(_))) if text_refuses => {}
        _ => {
            return Err(TestCaseError::fail(format!(
                "{text} read as {from_text:?} from text and as {from_value:?} from a value"
            )));
        }
    }
    Ok([from_text.ok(), from_value.and_then(Result::ok)])
}

/// Read a document as text and as a value, then run whatever was read. The JSON reader itself
/// refuses a text that writes a key twice, and a value of that text keeps the last.
fn exercise(doc: &J, stage: &Stage<'_>, other: &[Parcel]) -> Checked {
    for query in read(&doc.text(), doc.repeats_a_key(), stage)?
        .iter()
        .flatten()
    {
        run_everywhere(query, stage, other)?;
    }
    Ok(())
}

/// A refusal is one the model expects: a column use the policy refuses, a `take` past the
/// maximum, or no column left to return.
fn refused_as_expected(
    refusal: &Refusal,
    refused: &Refusals,
    over: Option<(usize, usize)>,
) -> Checked {
    match refusal {
        Refusal::Denied(denied) | Refusal::Wire(WireError::AccessDenied(denied)) => {
            let pair = (col_named(&denied.field).expect("a column"), denied.usage);
            prop_assert!(
                refused.certain.contains(&pair),
                "denied {:?} of `{}`, which the policy allows; it refuses {:?}",
                denied.usage,
                denied.field,
                refused
            );
        }
        Refusal::Wire(WireError::TakeExceedsLimit { requested, max }) => {
            prop_assert_eq!(Some((*requested, *max)), over)
        }
        Refusal::Wire(WireError::EmptyProjection) => {
            prop_assert!(refused.empty_projection, "an empty projection")
        }
        other => {
            return Err(TestCaseError::fail(format!(
                "refused with {other:?}; the model expects {refused:?}"
            )));
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(cases(200))]

    /// The model's reading of a policy is the permit's.
    #[test]
    fn the_model_decides_as_the_permit_does(policy in arb_policy()) {
        let permit = policy.permit();
        for (c, column) in Parcel::schema().columns.iter().enumerate() {
            for usage in [ColumnUsage::Filter, ColumnUsage::Sort, ColumnUsage::Project, ColumnUsage::Cursor] {
                prop_assert_eq!(permit.columns().allows(column, usage), policy.allows(c, usage), "{:?} of `{}`", usage, COLS[c].name);
            }
        }
    }
}

proptest! {
    #![proptest_config(cases(400))]

    /// A well-formed request returns the rows of the reference answer through `ask`, or is refused for a reason the policy or the limits give.
    #[test]
    fn a_well_formed_request_returns_the_reference_rows(
        (rows, other) in arb_twin_rows(),
        policy in prop_oneof![3 => arb_policy(), 3 => arb_mild_policy(), 2 => arb_two_policies()],
        (limits, request) in arb_limits().prop_flat_map(|limits| (Just(limits), arb_request(limits.max_take))),
    ) {
        let stage = Stage::new(&rows, &policy, limits);
        let text = request.json(None).text();
        let Some(query) = read(&text, false, &stage)?[0].clone() else {
            return Err(TestCaseError::fail(format!("{text} was not read")));
        };

        let over = request.take.filter(|&take| take > limits.max_take).map(|take| (take, limits.max_take));
        let limit = request.take.unwrap_or(limits.default_take).min(limits.max_take);
        let expected = request.window(&policy, limit, &rows);
        for &mode in stage.modes() {
            let refused = stage.refusals(&request, false);
            let answer = calm("rows", || stage.rows(&query, mode))?;
            match &answer {
                Ok(out) => {
                    prop_assert!(refused.none() && over.is_none(), "{:?} answered {}, which refuses {:?}", mode, text, refused);
                    prop_assert_eq!(out, &expected, "{:?} answered {}", mode, text);
                }
                Err(refusal) => refused_as_expected(refusal, &refused, over)?,
            }
        }
        // The filter alone, as a predicate on one row inside the row scope.
        match calm("compile", || stage.permit.compile(&predicate(&query)))? {
            Ok(compiled) => {
                let unfiltered = request.refusals(&policy.alone(), false).certain.into_iter().find(|&(_, usage)| usage == ColumnUsage::Filter);
                prop_assert_eq!(unfiltered, None, "{} compiled", text);
                for row in &rows {
                    let holds = policy.alone().holds(row) && request.filter.as_ref().is_none_or(|filter| filter.holds(row));
                    let matched = calm("matches", || compiled.matches(row))?;
                    prop_assert_eq!(matched.map_err(|error| format!("{error:?}")), Ok(holds), "{} on {:?}", text, row);
                }
            }
            Err(error) => refused_as_expected(&Refusal::Wire(error), &request.refusals(&policy.alone(), false), None)?,
        }
        run_everywhere(&query, &stage, &other)?;
    }
}

proptest! {
    #![proptest_config(cases(150))]

    /// A request changed in one place is refused or answered inside its limits and its permit.
    #[test]
    fn a_request_changed_in_one_place_stays_inside_its_limits_and_its_permit(
        (rows, other) in arb_twin_rows(),
        policy in prop_oneof![4 => arb_policy(), 1 => arb_two_policies()],
        limits in arb_limits(),
        request in arb_request(12),
        cursor in prop::option::weighted(0.2, arb_stray_cursor()),
        mutation in arb_mutation(),
    ) {
        let mut doc = request.json(cursor.as_deref());
        mutation.apply(&mut doc);
        exercise(&doc, &Stage::new(&rows, &policy, limits), &other)?;
    }
}

proptest! {
    #![proptest_config(cases(400))]

    /// JSON of any shape is refused or answered inside the limits and the permit.
    #[test]
    fn json_of_any_shape_is_refused_or_answered_inside_the_limits_and_the_permit(
        (rows, other) in arb_twin_rows(),
        policy in prop_oneof![4 => arb_policy(), 1 => arb_two_policies()],
        limits in arb_limits(),
        doc in prop_oneof![3 => arb_request_shape(), 1 => arb_json()],
    ) {
        exercise(&doc, &Stage::new(&rows, &policy, limits), &other)?;
    }
}

// ----------------------------------------------------------------------------
// Cursors
// ----------------------------------------------------------------------------

/// The page that resumes at `start` in the expected order.
fn is_run(page: &WireSeekPage, expected: &[Value], start: usize, limit: usize) -> bool {
    let end = expected.len().min(start.saturating_add(limit));
    page.items[..] == expected[start..end] && page.has_more == (end < expected.len())
}

fn parsed(request: &MRequest, cursor: Option<&str>) -> Result<WireQuery, TestCaseError> {
    let text = request.json(cursor).text();
    WireQuery::try_from(text.as_str())
        .map_err(|error| TestCaseError::fail(format!("{text} was not read: {error}")))
}

/// A cursor a client could send back: key values of the right types that no row need hold, a
/// well-formed token bent in one place, or text that was never a token.
#[derive(Clone, Debug)]
enum Forgery {
    Position(Vec<Cell>),
    Bent(Vec<Cell>, Bend),
    Stray(String),
}

fn arb_paging() -> impl Strategy<Value = (WireLimits, MRequest, Forgery)> {
    let limits = (0usize..6, 0usize..6).prop_map(|(default_take, max_take)| WireLimits {
        default_take,
        max_take,
    });
    limits
        .prop_flat_map(|limits| (Just(limits), arb_page_request(limits.max_take)))
        .prop_flat_map(|(limits, request)| {
            let position = || arb_position(&page_keys(&request.order));
            let forgery = prop_oneof![
                3 => position().prop_map(Forgery::Position),
                4 => (position(), arb_bend()).prop_map(|(cells, bend)| Forgery::Bent(cells, bend)),
                2 => arb_stray_cursor().prop_map(Forgery::Stray),
            ];
            (Just(limits), Just(request), forgery)
        })
}

proptest! {
    #![proptest_config(cases(250))]

    /// Paging with the cursors a source mints walks the permitted, filtered rows once, in
    /// order. A cursor a client makes up is refused or resumes at one place in that order:
    /// well-typed key values resume after exactly those values, and anything else that is
    /// accepted returns a run of the same rows, never a row outside them.
    #[test]
    fn a_cursor_is_refused_or_resumes_at_one_place_in_the_permitted_order(
        (rows, other) in arb_twin_rows(),
        policy in prop_oneof![4 => arb_mild_policy(), 1 => arb_policy(), 1 => arb_two_policies()],
        (limits, request, forgery) in arb_paging(),
    ) {
        let stage = Stage::new(&rows, &policy, limits);
        let limit = request.take.unwrap_or(limits.default_take).min(limits.max_take);
        let over = request.take.filter(|&take| take > limits.max_take).map(|take| (take, limits.max_take));
        let keys = page_keys(&request.order);
        let expected = request.paged(&policy, &rows);
        let objects: Vec<Value> = expected.iter().map(|(_, object)| object.clone()).collect();
        let token = |cells: &[Cell]| -> Vec<Tok> { cells.iter().zip(&keys).map(|(cell, &(col, _))| tok(COLS[col].kind, cell)).collect() };
        let forged = match &forgery {
            Forgery::Position(cells) => minted(&token(cells)),
            Forgery::Bent(cells, bend) => bend.apply(&token(cells)),
            Forgery::Stray(text) => text.clone(),
        };

        for &mode in stage.modes() {
            let refused = stage.refusals(&request, true);

            // Walk every page with the cursors the source mints.
            let (mut at, mut cursor) = (0, None::<String>);
            let served = loop {
                let query = parsed(&request, cursor.as_deref())?;
                match calm("page", || stage.page(&query, mode))? {
                    Ok(page) => {
                        prop_assert!(refused.none() && over.is_none() && limit >= 1, "{:?} paged a request that refuses {:?} with limit {}", mode, refused, limit);
                        prop_assert!(is_run(&page, &objects, at, limit), "page at {} of {:?} is {:?}, {:?}", at, objects, page, mode);
                        prop_assert_eq!(page.next_cursor.is_some(), page.has_more);
                        if cursor.is_some() {
                            let rows = calm("rows", || stage.rows(&query, mode))?;
                            prop_assert_eq!(rows, Ok(page.items.clone()), "rows and a page after one cursor, {:?}", mode);
                        }
                        at += page.items.len();
                        let Some(next) = page.next_cursor else {
                            prop_assert_eq!(at, objects.len(), "paging stopped early, {:?}", mode);
                            break true;
                        };
                        prop_assert_eq!(&next, &minted(&token(&expected[at - 1].0)), "the cursor after {:?}", expected[at - 1].0);
                        cursor = Some(next);
                    }
                    Err(refusal) => {
                        prop_assert_eq!(at, 0, "{:?} refused a later page with {:?}", mode, refusal);
                        match &refusal {
                            Refusal::Wire(WireError::InvalidCursor(reason)) if reason.contains("greater than zero") => prop_assert_eq!(limit, 0),
                            other => refused_as_expected(other, &refused, over)?,
                        }
                        break false;
                    }
                }
            };

            // Send a cursor no source minted.
            let query = parsed(&request, Some(&forged))?;
            let page = calm("page", || stage.page(&query, mode))?;
            match (&page, &forgery) {
                (Ok(page), _) if !served => {
                    return Err(TestCaseError::fail(format!("{mode:?} answered {page:?} to a cursor on a request it refuses without one")));
                }
                (Ok(page), Forgery::Position(cells)) => {
                    let start = expected.iter().take_while(|(row, _)| cmp_keys(&keys, row, cells).is_le()).count();
                    prop_assert!(is_run(page, &objects, start, limit), "after {:?}, at {} of {:?}, came {:?}, {:?}", cells, start, objects, page, mode);
                }
                (Ok(page), _) => {
                    let resumes = (0..=objects.len()).any(|start| is_run(page, &objects, start, limit));
                    prop_assert!(resumes, "`{}` returned {:?}, which is no run of {:?}, {:?}", forged, page, objects, mode);
                }
                (Err(refusal), Forgery::Position(cells)) if served => {
                    return Err(TestCaseError::fail(format!("{mode:?} refused a cursor at {cells:?} with {refusal:?}")));
                }
                (Err(_), _) => {}
            }
            let rows = calm("rows", || stage.rows(&query, mode))?;
            prop_assert_eq!(rows.ok(), page.ok().map(|page| page.items), "rows and a page after `{}`, {:?}", forged, mode);
        }
        run_everywhere(&parsed(&request, Some(&forged))?, &stage, &other)?;
    }
}

// ----------------------------------------------------------------------------
// Refusals and literals
// ----------------------------------------------------------------------------

const OPERATORS: [&str; 14] = [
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
];

/// A number as the digits and power of ten it is exactly: `±digits × 10^exponent`, with no
/// zero at either end of the digits. `None` when the exponent is too long to mean a value.
fn exact(text: &str) -> Option<(bool, String, i64)> {
    let (negative, unsigned) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (
            mantissa,
            exponent.parse::<i64>().ok().filter(|e| e.abs() < 100_000)?,
        ),
        None => (unsigned, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_start_matches('0').trim_end_matches('0');
    if significant.is_empty() {
        return Some((false, String::new(), 0));
    }
    let dropped = digits.len() - digits.trim_end_matches('0').len();
    Some((
        negative,
        significant.to_owned(),
        exponent - fraction.len() as i64 + dropped as i64,
    ))
}

/// Whether a bound parameter is a value the column can hold.
fn is_of(col: usize, scalar: &Scalar) -> bool {
    let Col { kind, nullable, .. } = COLS[col];
    match (kind, scalar) {
        (_, Scalar::Null) => nullable,
        (_, Scalar::List(items)) => items
            .iter()
            .all(|item| !matches!(item, Scalar::List(_) | Scalar::Null) && is_of(col, item)),
        (Kind::U64, Scalar::U64(_)) | (Kind::I64, Scalar::I64(_)) => true,
        (Kind::U8, Scalar::I64(n)) => u8::try_from(*n).is_ok(),
        (Kind::I16, Scalar::I64(n)) => i16::try_from(*n).is_ok(),
        (Kind::I32, Scalar::I64(n)) => i32::try_from(*n).is_ok(),
        (Kind::F64, Scalar::F64(real)) => real.0.is_finite(),
        (Kind::F32, Scalar::F64(real)) => real.0.is_finite() && f64::from(real.0 as f32) == real.0,
        (Kind::Bool, Scalar::Bool(_)) | (Kind::Text, Scalar::Str(_)) => true,
        (Kind::Char, Scalar::Str(text)) => text.chars().count() == 1,
        (Kind::Gem, Scalar::Sym(symbol)) => GEMS.contains(&symbol.name()),
        (Kind::Bytes, Scalar::Bytes(_))
        | (Kind::Date, Scalar::Date(_))
        | (Kind::Time, Scalar::Timestamp(_)) => true,
        (Kind::Uuid, Scalar::Uuid(_)) | (Kind::Dec, Scalar::Decimal(_)) => true,
        _ => false,
    }
}

/// An accepted JSON number is bound as the number written: an integer digit for digit, a
/// decimal exactly, and a float as the nearest value of the column's width, which for a whole
/// number must be that number and for a fraction must not be zero.
fn bound_as_written(col: usize, text: &str, bound: &Scalar) -> Checked {
    let Some(written) = exact(text) else {
        return Err(TestCaseError::fail(format!(
            "`{}` took {text} as {bound:?}",
            COLS[col].name
        )));
    };
    let same = match bound {
        Scalar::I64(n) => exact(&n.to_string()) == Some(written),
        Scalar::U64(n) => exact(&n.to_string()) == Some(written),
        Scalar::Decimal(decimal) => exact(&decimal.to_string()) == Some(written),
        // Integer microseconds.
        Scalar::Timestamp(micros) => exact(&micros.to_string()) == Some(written),
        Scalar::F64(real) => {
            let nearest = match COLS[col].kind {
                Kind::F32 => text.parse::<f32>().map(f64::from),
                _ => text.parse::<f64>(),
            };
            let (_, digits, exponent) = &written;
            let kept = if *exponent >= 0 {
                digits.is_empty() && real.0 == 0.0
                    || format!("{:.0}", real.0.abs())
                        == format!("{digits}{}", "0".repeat(*exponent as usize))
            } else {
                real.0 != 0.0
            };
            nearest == Ok(real.0) && kept
        }
        _ => false,
    };
    prop_assert!(same, "`{}` took {} as {:?}", COLS[col].name, text, bound);
    Ok(())
}

/// The year a day or an instant begins with, and the text from its last four digits on. A
/// sign may lead it, and `-` counts the year back from year zero. `None` when fewer than four
/// digits come before the first `-`, or the year is one no instant reaches.
fn year_spelled(text: &str) -> Option<(i128, &str)> {
    let (sign, rest) = match text.as_bytes().first()? {
        b'-' => (-1, &text[1..]),
        b'+' => (1, &text[1..]),
        _ => (1, text),
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let year: i128 = rest[..digits]
        .parse()
        .ok()
        .filter(|year| digits >= 4 && *year <= 6_000_000)?;
    Some((sign * year, &rest[digits - 4..]))
}

/// The year, month and day a literal writes.
fn day_spelled(text: &str) -> Option<(i64, u32, u32)> {
    let (year, rest) = year_spelled(text)?;
    let field = |from: usize, to: usize| {
        rest.get(from..to)?
            .parse::<u32>()
            .ok()
            .filter(|_| rest.is_char_boundary(from))
    };
    let marked = rest.len() == 10
        && rest.as_bytes()[4] == b'-'
        && rest.as_bytes()[7] == b'-'
        && rest.bytes().skip(5).all(|b| b != b'+');
    marked.then_some((year as i64, field(5, 7)?, field(8, 10)?))
}

/// Microseconds since 1970 of an RFC 3339 instant, by counting days. `None` when the text is
/// no instant, names a time no clock shows, or holds more than microseconds.
fn instant(text: &str) -> Option<i128> {
    let (year, text) = year_spelled(text)?;
    let number = |text: &str| {
        text.bytes().try_fold(0i128, |n, digit| {
            digit
                .is_ascii_digit()
                .then(|| n * 10 + i128::from(digit - b'0'))
        })
    };
    let field = |from: usize, to: usize| number(text.get(from..to)?);
    let mark = |at: usize, marks: &[u8]| {
        text.as_bytes()
            .get(at)
            .is_some_and(|byte| marks.contains(byte))
    };
    if !(mark(4, b"-") && mark(7, b"-") && mark(10, b"Tt") && mark(13, b":") && mark(16, b":")) {
        return None;
    }
    let (month, day) = (field(5, 7)?, field(8, 10)?);
    let (hour, minute, second) = (field(11, 13)?, field(14, 16)?, field(17, 19)?);
    let rest = text.get(19..)?;
    let (fraction, zone) = match rest.strip_prefix('.') {
        Some(after) => after.split_at(after.bytes().take_while(u8::is_ascii_digit).count()),
        None => ("", rest),
    };
    if rest.starts_with('.') && fraction.is_empty() {
        return None;
    }
    let padded = format!("{fraction:0<6}");
    if padded[6..].bytes().any(|digit| digit != b'0') {
        return None;
    }
    let offset = match zone.as_bytes() {
        b"Z" | b"z" => 0,
        &[sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let (hours, minutes) = (number(&zone[1..3])?, number(&zone[4..6])?);
            if hours > 23 || minutes > 59 {
                return None;
            }
            (hours * 3600 + minutes * 60) * if sign == b'-' { -1 } else { 1 }
        }
        _ => return None,
    };
    let leap = |year: i128| year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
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
    if !(1..=12).contains(&month)
        || day < 1
        || day > lengths[month as usize - 1]
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let year_days = |year: i128| if leap(year) { 366 } else { 365 };
    let since_1970: i128 = if year >= 1970 {
        (1970..year).map(year_days).sum()
    } else {
        -(year..1970).map(year_days).sum::<i128>()
    };
    let days = since_1970 + lengths[..month as usize - 1].iter().sum::<i128>() + day - 1;
    Some(
        (days * 86_400 + hour * 3_600 + minute * 60 + second - offset) * 1_000_000
            + number(&padded[..6])?,
    )
}

/// An accepted literal is bound as the value it spells. A number is taken as a number and a
/// string as the text, variant, bytes, day, instant, identifier or decimal it writes in full.
fn bound_as_spelled(col: usize, written: &J, bound: &Scalar) -> Checked {
    let same = match (written, bound) {
        (J::Num(number), _) => return bound_as_written(col, number, bound),
        (J::Null, Scalar::Null) => true,
        (J::Bool(written), Scalar::Bool(bound)) => written == bound,
        (J::Str(text), Scalar::Str(bound)) => text == bound,
        (J::Str(text), Scalar::Sym(symbol)) => text == symbol.name(),
        (J::Str(text), Scalar::Date(days)) => day_spelled(text) == Some(civil((*days).into())),
        (J::Str(text), Scalar::Timestamp(micros)) => instant(text) == Some(i128::from(*micros)),
        (J::Str(text), Scalar::Uuid(id)) => {
            let hex = format!("{id:032x}");
            let plain = text.to_lowercase();
            plain == hex || plain == uuid_text(*id)
        }
        (J::Str(text), Scalar::Decimal(decimal)) => {
            let numeral = text.trim();
            let digits = numeral.bytes().filter(u8::is_ascii_digit).count();
            let plain = numeral
                .bytes()
                .all(|byte| byte.is_ascii_digit() || b"+-.eE".contains(&byte));
            digits > 0
                && plain
                && exact(numeral)
                    .is_some_and(|written| Some(written) == exact(&decimal.to_string()))
        }
        // Bytes are hex, with or without `0x`. Padded base64 is read only after `base64:`.
        (J::Str(text), Scalar::Bytes(bytes)) => match text.strip_prefix("base64:") {
            Some(encoded) => encoded == base64(bytes, BASE64_STD, true),
            None => {
                text.strip_prefix("0x")
                    .or_else(|| text.strip_prefix("0X"))
                    .unwrap_or(text)
                    .to_lowercase()
                    == hex_text(bytes)
            }
        },
        _ => false,
    };
    prop_assert!(
        same,
        "`{}` took {:?} as {:?}",
        COLS[col].name,
        written,
        bound
    );
    Ok(())
}

fn leaf(col: usize, op: &str, operand: Option<J>) -> J {
    let mut entries = vec![
        ("field".to_owned(), J::str(COLS[col].name)),
        ("op".to_owned(), J::str(op)),
    ];
    entries.extend(operand.map(|value| ("value".to_owned(), value)));
    J::Obj(entries)
}

proptest! {
    #![proptest_config(cases(500))]

    /// A field the permit refuses is refused before its operand is read. Whatever operator
    /// and operand the request gives it, the reply is the same refusal, which names the field
    /// and the use and nothing else.
    #[test]
    fn a_refused_field_is_refused_whatever_the_request_says_of_it(
        rows in arb_rows(),
        policy in arb_policy(),
        pick in any::<Index>(),
        op in prop::sample::select(OPERATORS.to_vec()),
        operand in prop::option::weighted(0.9, prop_oneof![arb_scalar(), prop::collection::vec(arb_scalar(), 0..4).prop_map(J::Arr)]),
        wrap in 0u8..3,
        dir in prop::option::of(any::<bool>()),
    ) {
        let stage = Stage::new(&rows, &policy, WireLimits::default());
        for usage in [ColumnUsage::Filter, ColumnUsage::Sort, ColumnUsage::Project] {
            let refused: Vec<usize> = (0..COLS.len()).filter(|&c| !policy.allows(c, usage)).collect();
            if refused.is_empty() {
                continue;
            }
            let col = refused[pick.index(refused.len())];
            let name = COLS[col].name;
            let request = |part: J| J::obj([(match usage {
                ColumnUsage::Filter => "filter",
                ColumnUsage::Sort => "order_by",
                _ => "select",
            }, part)]);
            let (asked, plain) = match usage {
                ColumnUsage::Filter => {
                    let asked = leaf(col, op, operand.clone());
                    let asked = match wrap {
                        0 => asked,
                        1 => J::obj([("not", asked)]),
                        _ => J::obj([("or", J::Arr(vec![J::obj([("and", J::Arr(vec![]))]), asked]))]),
                    };
                    (asked, leaf(col, "is_null", None))
                }
                ColumnUsage::Sort => {
                    let key = |dir: Option<bool>| {
                        let mut key = vec![("field".to_owned(), J::str(name))];
                        key.extend(dir.map(|desc| ("dir".to_owned(), J::str(if desc { "desc" } else { "asc" }))));
                        J::Arr(vec![J::Obj(key)])
                    };
                    (key(dir), key(None))
                }
                _ => (J::Arr(vec![J::str(name)]), J::Arr(vec![J::str(name)])),
            };
            let (asked, plain) = (request(asked).text(), request(plain).text());
            let read = |text: &str| WireQuery::try_from(text).map_err(|error| TestCaseError::fail(format!("{text}: {error}")));
            let (asked_query, plain_query) = (read(&asked)?, read(&plain)?);
            for mode in [Mode::Argument, Mode::Both] {
                let reply = calm("rows", || stage.rows(&asked_query, mode))?;
                let Err(Refusal::Denied(denied)) = &reply else {
                    return Err(TestCaseError::fail(format!("{mode:?} replied {reply:?} to {asked}, which uses `{name}` for {usage:?}")));
                };
                prop_assert_eq!((denied.field.as_str(), denied.usage), (name, usage), "{}", asked);
                prop_assert_eq!(denied.to_string(), format!("access to {name} as {usage:?} was denied"));
                prop_assert_eq!(&reply, &stage.rows(&plain_query, mode), "{} and {} are refused differently", asked, plain);
                let page = calm("page", || stage.page(&asked_query, mode))?;
                prop_assert_eq!(page.err(), reply.clone().err(), "a page of {}", asked);
            }
            if usage == ColumnUsage::Filter {
                let compiled = stage.permit.compile(&predicate(&asked_query)).map(|_| ());
                prop_assert!(matches!(&compiled, Err(WireError::AccessDenied(denied)) if denied.field == name), "{} compiled to {:?}", asked, compiled);
            }
        }
    }
}

proptest! {
    #![proptest_config(cases(2000))]

    /// A literal that is accepted is a value of its column, and a number is the number
    /// written. Nothing is truncated, wrapped or rounded to another integer on the way in.
    #[test]
    fn an_accepted_literal_is_a_value_of_its_column(
        col in 0..COLS.len(),
        op in prop::sample::select(vec!["eq", "ne", "in"]),
        operand in prop_oneof![
            6 => arb_scalar(),
            2 => prop::collection::vec(arb_scalar(), 0..5).prop_map(J::Arr),
            1 => prop::collection::vec(arb_scalar(), 0..3).prop_map(|items| J::Arr(vec![J::Arr(items)])),
        ],
    ) {
        let text = J::obj([("filter", leaf(col, op, Some(operand.clone())))]).text();
        let query = WireQuery::try_from(text.as_str()).map_err(|error| TestCaseError::fail(format!("{text}: {error}")))?;
        match calm("compile", || query.compile::<Parcel>())? {
            Ok(compiled) => {
                let bound = compiled.params_unredacted();
                for scalar in bound {
                    prop_assert!(is_of(col, scalar), "{} bound {:?} to `{}`", text, scalar, COLS[col].name);
                }
                let written: Vec<&J> = match &operand {
                    J::Arr(items) => items.iter().collect(),
                    one => vec![one],
                };
                let values: Vec<&Scalar> = bound.iter().flat_map(|scalar| match scalar {
                    Scalar::List(items) => items.iter().collect(),
                    one => vec![one],
                }).collect();
                if values.len() == written.len() {
                    for (written, value) in written.iter().zip(values) {
                        bound_as_spelled(col, written, value)?;
                    }
                }
            }
            Err(WireError::TypeMismatch { field, .. } | WireError::ValueOutOfRange { field, .. }) => {
                prop_assert_eq!(field, COLS[col].name, "{}", text);
            }
            Err(other) => return Err(TestCaseError::fail(format!("{text} failed with {other:?}"))),
        }
    }
}

// ----------------------------------------------------------------------------
// The schema and the tool descriptor
// ----------------------------------------------------------------------------

fn words(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => out.push(text.clone()),
        Value::Array(items) => items.iter().for_each(|item| words(item, out)),
        Value::Object(entries) => entries.iter().for_each(|(key, item)| {
            out.push(key.clone());
            words(item, out);
        }),
        _ => {}
    }
}

fn names(list: &Value) -> Vec<&str> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// A well-formed operand for one operator on a column of this kind.
fn operand_for(kind: Kind, op: &str) -> Option<J> {
    let one = match kind {
        Kind::U64 | Kind::U8 | Kind::I64 | Kind::I16 | Kind::I32 => J::num(1),
        Kind::F64 | Kind::F32 => J::num(1.5),
        Kind::Bool => J::Bool(true),
        Kind::Text | Kind::Char => J::str("a"),
        Kind::Gem => J::str(GEMS[1]),
        Kind::Bytes => J::str("00ff"),
        Kind::Date => J::str("2024-03-15"),
        Kind::Time => J::str("2024-03-15T00:00:00Z"),
        Kind::Uuid => J::str("00000000-0000-0000-0000-000000000001"),
        Kind::Dec => J::str("1.25"),
    };
    match op {
        "is_null" | "is_not_null" => None,
        "in" => Some(J::Arr(vec![one])),
        _ => Some(one),
    }
}

proptest! {
    #![proptest_config(cases(200))]

    /// The entity schema and the tool descriptor list a field under exactly the uses the
    /// permit allows. A field refused for every use is named nowhere, nor are the variants of
    /// an enum only such fields hold. What the descriptor lists, a request can do.
    #[test]
    fn a_schema_and_a_descriptor_list_what_the_permit_allows(policy in arb_policy(), max_take in 0usize..600) {
        let permit = policy.permit();
        let allowed = |usage| (0..COLS.len()).filter(|&c| policy.allows(c, usage)).map(|c| COLS[c].name).collect::<Vec<_>>();
        let uses = |c| [("filter", ColumnUsage::Filter), ("sort", ColumnUsage::Sort), ("project", ColumnUsage::Project)]
            .into_iter().filter(|&(_, usage)| policy.allows(c, usage)).map(|(name, _)| name).collect::<Vec<_>>();

        let schema = calm("schema", || permit.schema())?;
        let properties = schema["properties"].as_object().expect("properties");
        prop_assert!(properties.keys().all(|name| col_named(name).is_some()), "{:?}", properties.keys().collect::<Vec<_>>());
        for (c, col) in COLS.iter().enumerate() {
            match properties.get(col.name) {
                Some(entry) => prop_assert_eq!(&entry["x-linqr-usages"], &json!(uses(c)), "`{}`", col.name),
                None => prop_assert!(uses(c).is_empty(), "`{}` is missing", col.name),
            }
        }
        let required: Vec<&str> = (0..COLS.len()).filter(|&c| !COLS[c].nullable && !uses(c).is_empty()).map(|c| COLS[c].name).collect();
        prop_assert_eq!(names(&schema["required"]), required);

        let tool = calm("describe_tool", || permit.answers(WireLimits { max_take, ..Default::default() }).describe_tool("parcels"))?;
        let input = &tool["inputSchema"];
        prop_assert_eq!(&input["x-linqr-entity"], &schema);
        prop_assert_eq!(&input["properties"]["take"]["maximum"], &json!(max_take));
        let branches: Vec<&Value> = input["$defs"]["filter"]["anyOf"].as_array().expect("filter branches").iter()
            .filter(|branch| branch["properties"].get("field").is_some()).collect();
        let mut filterable: Vec<&str> = Vec::new();
        for branch in &branches {
            if let Some(f) = branch["properties"]["field"]["const"].as_str()
                && !filterable.contains(&f)
            {
                filterable.push(f);
            }
        }
        prop_assert_eq!(&filterable, &allowed(ColumnUsage::Filter));
        prop_assert_eq!(names(&input["$defs"]["row_order_by"]["items"]["properties"]["field"]["enum"]), allowed(ColumnUsage::Sort));
        prop_assert_eq!(names(&input["properties"]["select"]["items"]["enum"]), allowed(ColumnUsage::Project));
        let expected_group: Vec<&str> = (0..COLS.len())
            .filter(|&c| {
                policy.allows(c, ColumnUsage::Filter)
                    && policy.allows(c, ColumnUsage::Sort)
                    && policy.allows(c, ColumnUsage::Project)
                    && !policy.veils(c)
            })
            .map(|c| COLS[c].name)
            .collect();
        prop_assert_eq!(names(&input["properties"]["group_by"]["items"]["enum"]), expected_group);

        let mut said = Vec::new();
        words(&schema, &mut said);
        words(&tool, &mut said);
        let hidden: Vec<usize> = (0..COLS.len()).filter(|&c| uses(c).is_empty()).collect();
        for &c in &hidden {
            prop_assert!(!said.iter().any(|word| word == COLS[c].name), "`{}` is refused for every use and named", COLS[c].name);
        }
        if (0..COLS.len()).filter(|&c| COLS[c].kind == Kind::Gem).all(|c| hidden.contains(&c)) {
            prop_assert!(!said.iter().any(|word| GEMS.contains(&word.as_str())), "the variants of a hidden enum are listed");
        }

        // A request can do what is listed and nothing else.
        let limits = WireLimits::default();
        let read = |doc: J| WireQuery::try_from(doc.text().as_str()).map_err(|error| TestCaseError::fail(format!("{}: {error}", doc.text())));
        for branch in &branches {
            let col = col_named(branch["properties"]["field"]["const"].as_str().unwrap()).unwrap();
            let mut ops = names(&branch["properties"]["op"]["enum"]);
            if let Some(single) = branch["properties"]["op"]["const"].as_str() {
                ops.push(single);
            }
            for op in ops {
                let query = read(J::obj([("filter", leaf(col, op, operand_for(COLS[col].kind, op)))]))?;
                let compiled = permit.compile(&query).map(|_| ());
                prop_assert_eq!(compiled, Ok(()), "`{}` lists `{}`", COLS[col].name, op);
            }
        }
        for (c, col) in COLS.iter().enumerate() {
            let name = col.name;
            let denied = |usage| move |error: &WireError| matches!(error, WireError::AccessDenied(denied) if denied.field == name && denied.usage == usage);
            let filter = permit.compile(&read(J::obj([("filter", leaf(c, "is_null", None))]))?).map(|_| ());
            prop_assert!(if policy.allows(c, ColumnUsage::Filter) { filter.is_ok() } else { filter.as_ref().is_err_and(denied(ColumnUsage::Filter)) }, "filter by `{}`: {:?}", name, filter);
            let sort = permit.answers(limits).compile(&read(J::obj([("order_by", J::Arr(vec![J::obj([("field", J::str(name))])]))]))?).map(|_| ());
            prop_assert!(if policy.allows(c, ColumnUsage::Sort) { sort.is_ok() } else { sort.as_ref().is_err_and(denied(ColumnUsage::Sort)) }, "sort by `{}`: {:?}", name, sort);
            let select = permit.answers(limits).compile(&read(J::obj([("select", J::Arr(vec![J::str(name)]))]))?).map(|_| ());
            prop_assert!(if policy.allows(c, ColumnUsage::Project) { select.is_ok() } else { select.as_ref().is_err_and(denied(ColumnUsage::Project)) }, "select `{}`: {:?}", name, select);
        }

        if policy.rules.is_none() {
            // A permit that only scopes rows lists what no permit lists.
            prop_assert_eq!(&schema, &Permit::<Parcel>::unrestricted().schema());
            prop_assert_eq!(&tool, &Permit::<Parcel>::unrestricted().answers(WireLimits { max_take, ..Default::default() }).describe_tool("parcels"));
        }
    }
}

// ----------------------------------------------------------------------------
// The documented limits, at the limit and one past it
// ----------------------------------------------------------------------------

type Wrap = fn(usize, Value) -> Value;

const WRAPS: [(&str, Wrap); 4] = [
    ("not", |_, inner| json!({ "not": inner })),
    ("and", |_, inner| json!({ "and": [inner] })),
    ("or", |_, inner| json!({ "or": [inner] })),
    ("mixed", |level, inner| match level % 3 {
        0 => json!({ "not": inner }),
        1 => json!({ "and": [inner] }),
        _ => json!({ "or": [inner, { "field": "id", "op": "in", "value": [] }] }),
    }),
];

/// A request whose filter is `levels` deep around one comparison, and whether the nesting
/// negates that comparison.
fn nested(levels: usize, wrap: Wrap) -> (Value, bool) {
    let filter = (1..levels).fold(
        json!({ "field": "live", "op": "eq", "value": true }),
        |inner, level| wrap(level, inner),
    );
    let negations = serde_json::to_string(&filter)
        .unwrap()
        .matches("\"not\"")
        .count();
    (
        json!({ "filter": filter, "select": ["id"], "order_by": [{ "field": "id" }] }),
        negations % 2 == 1,
    )
}

fn three_parcels() -> Vec<Parcel> {
    let parcel = |id, live| Parcel {
        id,
        tenant: 1,
        label: "a".into(),
        grade: 'a',
        weight: 1,
        slot: 1,
        ratio: 0.5,
        gain: 0.5,
        live,
        gem: Gem::Onyx,
        mood: None,
        memo: None,
        bonus: None,
        blob: vec![1],
        day: Date::from_ymd(2024, 3, 15).unwrap(),
        seen: None,
        uid: Uuid::from_u128(id.into()),
        price: Decimal::new(125, 2),
        depot: Depot {
            region: "north".into(),
            bay: None,
        },
    };
    vec![parcel(1, true), parcel(2, false), parcel(3, true)]
}

fn ids(rows: &[Value]) -> Vec<u64> {
    rows.iter()
        .map(|row| row["id"].as_u64().expect("an id"))
        .collect()
}

fn open_rows(query: &WireQuery, rows: &Vec<Parcel>, limits: WireLimits) -> Answer<Vec<Value>> {
    Stage::new(rows, &Policy::open(), limits).rows(query, Mode::Argument)
}

#[test]
fn a_filter_nests_sixty_four_levels_and_no_deeper() {
    let rows = three_parcels();
    for (name, wrap) in WRAPS {
        for levels in [1, 2, 3, 63, MAX_FILTER_DEPTH] {
            let (doc, negated) = nested(levels, wrap);
            let query = WireQuery::try_from(doc)
                .unwrap_or_else(|error| panic!("{levels} levels of `{name}`: {error}"));
            assert_eq!(filter_depth(query.filter.as_ref().unwrap()), levels);
            let expected: Vec<u64> = if negated { vec![2] } else { vec![1, 3] };
            assert_eq!(
                open_rows(&query, &rows, WireLimits::default()).map(|out| ids(&out)),
                Ok(expected.clone()),
                "{levels} levels of `{name}`"
            );
            let page = Stage::new(&rows, &Policy::open(), WireLimits::default())
                .page(&query, Mode::Argument)
                .map(|page| ids(&page.items));
            assert_eq!(page, Ok(expected), "a page of {levels} levels of `{name}`");
        }
        for levels in [MAX_FILTER_DEPTH + 1, MAX_FILTER_DEPTH + 2, 100] {
            let (doc, _) = nested(levels, wrap);
            let text = serde_json::to_string(&doc).unwrap();
            for read in [WireQuery::try_from(doc), WireQuery::try_from(text.as_str())] {
                assert!(
                    matches!(read, Err(WireError::Json(_))),
                    "{levels} levels of `{name}` read as {read:?}"
                );
            }
        }
    }
    // As text, the levels that fit inside the JSON reader's own nesting limit read the same,
    // and a chain of `and` or `or` one level deeper is refused by that reader.
    for (name, wrap, levels) in [
        ("not", WRAPS[0].1, MAX_FILTER_DEPTH),
        ("mixed", WRAPS[3].1, MAX_FILTER_DEPTH),
        ("and", WRAPS[1].1, 63),
        ("or", WRAPS[2].1, 63),
    ] {
        let (doc, _) = nested(levels, wrap);
        let text = serde_json::to_string(&doc).unwrap();
        assert_eq!(
            WireQuery::try_from(text.as_str()),
            WireQuery::try_from(doc),
            "{levels} levels of `{name}`"
        );
    }
    for (name, wrap) in [("and", WRAPS[1].1), ("or", WRAPS[2].1)] {
        let text = serde_json::to_string(&nested(MAX_FILTER_DEPTH, wrap).0).unwrap();
        assert!(
            matches!(WireQuery::try_from(text.as_str()), Err(WireError::Json(_))),
            "64 levels of `{name}` as text"
        );
    }
}

#[test]
fn a_filter_at_the_depth_limit_runs_on_a_one_megabyte_stack() {
    let run = std::thread::Builder::new().stack_size(1 << 20).spawn(|| {
        let rows = three_parcels();
        for (name, wrap) in WRAPS {
            let (doc, negated) = nested(MAX_FILTER_DEPTH, wrap);
            let query = WireQuery::try_from(doc).unwrap();
            let expected: Vec<u64> = if negated { vec![2] } else { vec![1, 3] };
            assert_eq!(
                open_rows(&query, &rows, WireLimits::default()).map(|out| ids(&out)),
                Ok(expected.clone()),
                "`{name}`"
            );
            let guarded =
                Stage::new(&rows, &Policy::open(), WireLimits::default()).page(&query, Mode::Both);
            assert_eq!(
                guarded.map(|page| ids(&page.items)),
                Ok(expected),
                "`{name}`"
            );
        }
    });
    run.unwrap().join().expect("a filter 64 levels deep ran");
}

#[test]
fn the_lists_of_a_filter_hold_1024_values_together() {
    let rows = three_parcels();
    let list = |field: &str, len: usize| json!({ "field": field, "op": "in", "value": (0..len).collect::<Vec<_>>() });
    let run = |filter: Value| {
        let doc = json!({ "filter": filter, "select": ["id"] });
        let text = serde_json::to_string(&doc).unwrap();
        let (by_value, by_text) = (
            WireQuery::try_from(doc).unwrap(),
            WireQuery::try_from(text.as_str()).unwrap(),
        );
        assert_eq!(by_value, by_text);
        open_rows(&by_value, &rows, WireLimits::default()).map(|out| ids(&out))
    };
    let too_many = |field: &str| {
        Err(Refusal::Wire(WireError::TooManyListValues {
            field: field.into(),
            max: MAX_IN_VALUES,
        }))
    };

    assert_eq!(run(list("id", MAX_IN_VALUES - 1)), Ok(vec![1, 2, 3]));
    assert_eq!(run(list("id", MAX_IN_VALUES)), Ok(vec![1, 2, 3]));
    assert_eq!(run(list("id", MAX_IN_VALUES + 1)), too_many("id"));
    assert_eq!(
        run(json!({ "field": "id", "op": "in", "value": vec![1; MAX_IN_VALUES] })),
        Ok(vec![1])
    );
    assert_eq!(
        run(json!({ "field": "id", "op": "in", "value": vec![1; MAX_IN_VALUES + 1] })),
        too_many("id")
    );
    assert_eq!(
        run(json!({ "or": [list("id", 512), list("weight", 512)] })),
        Ok(vec![1, 2, 3])
    );
    assert_eq!(
        run(json!({ "or": [list("id", 512), list("weight", 513)] })),
        too_many("weight")
    );
    assert_eq!(
        run(json!({ "not": { "and": [list("slot", 1), { "not": list("id", MAX_IN_VALUES) }] } })),
        too_many("id")
    );
    let spread = |lists: usize| json!({ "or": (0..lists).map(|_| json!({ "not": { "and": [list("tenant", 4)] } })).collect::<Vec<_>>() });
    assert_eq!(run(spread(MAX_IN_VALUES / 4)), Ok(vec![]));
    assert_eq!(run(spread(MAX_IN_VALUES / 4 + 1)), too_many("tenant"));
    // Other comparisons beside a full list are still accepted.
    assert_eq!(
        run(
            json!({ "and": [list("id", MAX_IN_VALUES), { "field": "weight", "op": "eq", "value": 1 }, { "field": "slot", "op": "ne", "value": 7 }] })
        ),
        Ok(vec![1, 2, 3])
    );
}

#[test]
fn a_request_returns_no_more_rows_than_its_limits_allow() {
    let rows: Vec<Parcel> = (0..10)
        .flat_map(|_| three_parcels())
        .zip(0u64..)
        .map(|(mut parcel, id)| {
            parcel.id = id;
            parcel
        })
        .collect();
    let run = |doc: Value, limits: WireLimits| {
        open_rows(&WireQuery::try_from(doc).unwrap(), &rows, limits).map(|out| out.len())
    };
    let limits = WireLimits {
        default_take: 3,
        max_take: 5,
    };
    let over = |requested: usize, max: usize| {
        Err(Refusal::Wire(WireError::TakeExceedsLimit {
            requested,
            max,
        }))
    };
    assert_eq!(run(json!({}), limits), Ok(3));
    assert_eq!(run(json!({ "take": 5 }), limits), Ok(5));
    assert_eq!(run(json!({ "take": 0 }), limits), Ok(0));
    assert_eq!(run(json!({ "take": 6 }), limits), over(6, 5));
    assert_eq!(
        run(json!({ "take": usize::MAX }), limits),
        over(usize::MAX, 5)
    );
    assert_eq!(run(json!({ "skip": usize::MAX, "take": 5 }), limits), Ok(0));
    assert_eq!(run(json!({ "skip": 28 }), limits), Ok(2));
    // A default above the maximum is the maximum.
    assert_eq!(
        run(
            json!({}),
            WireLimits {
                default_take: 9,
                max_take: 5
            }
        ),
        Ok(5)
    );
    assert_eq!(
        run(
            json!({}),
            WireLimits {
                default_take: usize::MAX,
                max_take: 0
            }
        ),
        Ok(0)
    );
    assert_eq!(
        run(
            json!({ "take": 1 }),
            WireLimits {
                default_take: 9,
                max_take: 0
            }
        ),
        over(1, 0)
    );
    for count in [
        "18446744073709551616",
        "-1",
        "1.5",
        "\"1\"",
        "null",
        "[1]",
        "1e400",
    ] {
        for key in ["take", "skip"] {
            let text = format!(r#"{{"{key}":{count}}}"#);
            match WireQuery::try_from(text.as_str()) {
                Err(WireError::Json(_)) => {}
                Ok(query) if count == "null" => assert_eq!((query.take, query.skip), (None, None)),
                other => panic!("{text} read as {other:?}"),
            }
        }
    }
}

#[test]
fn a_field_sorts_once_and_is_selected_once() {
    let rows = three_parcels();
    let keys = |names: &[&str]| {
        names
            .iter()
            .map(|name| json!({ "field": name }))
            .collect::<Vec<_>>()
    };
    let all: Vec<&str> = COLS.iter().map(|col| col.name).collect();
    let run = |doc: Value| {
        open_rows(
            &WireQuery::try_from(doc).unwrap(),
            &rows,
            WireLimits::default(),
        )
        .map(|out| out.len())
    };
    assert_eq!(run(json!({ "order_by": keys(&all) })), Ok(3));
    assert_eq!(run(json!({ "select": all })), Ok(3));
    for (i, col) in COLS.iter().enumerate() {
        let mut twice = all.clone();
        twice.insert((i * 7) % all.len(), col.name);
        let mut order = keys(&twice);
        order[(i * 7) % all.len()]["dir"] = json!("desc");
        assert_eq!(
            run(json!({ "order_by": order.clone() })),
            Err(Refusal::Wire(WireError::DuplicateSort(col.name.into())))
        );
        let page = WireQuery::try_from(json!({ "order_by": order })).unwrap();
        let page =
            Stage::new(&rows, &Policy::open(), WireLimits::default()).page(&page, Mode::Argument);
        assert_eq!(
            page,
            Err(Refusal::Wire(WireError::DuplicateSort(col.name.into())))
        );
        assert_eq!(
            run(json!({ "select": twice })),
            Err(Refusal::Wire(WireError::DuplicateProjection(
                col.name.into()
            )))
        );
    }
    assert_eq!(
        run(json!({ "select": [] })),
        Err(Refusal::Wire(WireError::EmptyProjection))
    );
}

// ----------------------------------------------------------------------------
// Defects the properties found, each at its smallest input
// ----------------------------------------------------------------------------

/// `-0` is zero. As text it kept its sign until the column was known, and an unsigned column
/// then refused it as no integer, while the same request read from a value was accepted.
#[test]
fn a_negative_zero_is_zero_on_every_numeric_column() {
    let mut rows = three_parcels();
    rows[0].id = 0;
    rows[0].tenant = 0;
    rows[0].weight = 0;
    rows[0].slot = 0;
    rows[0].ratio = -0.0;
    rows[0].gain = 0.0;
    rows[0].bonus = Some(0);
    rows[0].seen = Some(Timestamp::from_micros(0));
    rows[0].price = Decimal::new(0, 0);
    rows[0].depot.bay = Some(0);
    for field in [
        "id",
        "tenant",
        "weight",
        "slot",
        "ratio",
        "gain",
        "bonus",
        "seen",
        "price",
        "depot.bay",
    ] {
        for zero in ["-0", "0"] {
            for op in [
                format!(r#""eq","value":{zero}"#),
                format!(r#""in","value":[{zero}]"#),
            ] {
                let text =
                    format!(r#"{{"filter":{{"field":"{field}","op":{op}}},"select":["uid"]}}"#);
                let by_text = WireQuery::try_from(text.as_str()).unwrap();
                let by_value =
                    WireQuery::try_from(serde_json::from_str::<Value>(&text).unwrap()).unwrap();
                for query in [by_text, by_value] {
                    let found = open_rows(&query, &rows, WireLimits::default());
                    assert_eq!(
                        found,
                        Ok(vec![
                            json!({ "uid": "00000000-0000-0000-0000-000000000001" })
                        ]),
                        "{text}"
                    );
                }
            }
        }
    }
}

/// Whether a decimal literal is malformed or out of range was decided by looking for the
/// words `range` and `scale` in a message that quotes the literal, so the literal chose.
#[test]
fn a_string_that_is_no_decimal_is_a_type_mismatch_whatever_it_says() {
    let rows = three_parcels();
    let run = |literal: &str| {
        let query = WireQuery::try_from(
            json!({ "filter": { "field": "price", "op": "eq", "value": literal } }),
        )
        .unwrap();
        open_rows(&query, &rows, WireLimits::default()).map(|out| out.len())
    };
    for literal in [
        "range",
        "scale",
        "strange",
        "out of range",
        "scaled",
        "1 scale",
        "e",
        "1e",
        "--1",
        "1.2.3",
        "",
        "junk",
    ] {
        let reply = run(literal);
        assert!(
            matches!(&reply, Err(Refusal::Wire(WireError::TypeMismatch { field, .. })) if field == "price"),
            "`{literal}` is {reply:?}"
        );
    }
    for literal in [
        "1e400",
        "1e-40",
        "79228162514264337593543950336",
        "0.00000000000000000000000000001",
    ] {
        let reply = run(literal);
        assert!(
            matches!(&reply, Err(Refusal::Wire(WireError::ValueOutOfRange { field, .. })) if field == "price"),
            "`{literal}` is {reply:?}"
        );
    }
    for literal in ["1.25", "+1.250", " 125e-2 ", "0.0125E2"] {
        assert_eq!(run(literal), Ok(3), "`{literal}`");
    }
}

/// Text that is both hex and base64 spells different bytes in each. Bare text is hex, the
/// form a returned row has, and is never taken for base64.
#[test]
fn a_byte_literal_without_a_prefix_is_hex() {
    let rows = three_parcels();
    let bound = |literal: &str| {
        let query = WireQuery::try_from(
            json!({ "filter": { "field": "blob", "op": "eq", "value": literal } }),
        )
        .unwrap();
        query
            .compile::<Parcel>()
            .map(|compiled| compiled.params_unredacted().to_vec())
    };
    let bytes = |bytes: &[u8]| Ok(vec![Scalar::Bytes(bytes.to_vec())]);
    for (literal, expected) in [
        ("AAAA", &[0xaa, 0xaa][..]),
        ("base64:AAAA", &[0, 0, 0]),
        ("cafe", &[0xca, 0xfe]),
        ("0xCAFE", &[0xca, 0xfe]),
        ("base64:cafe", &[0x71, 0xa7, 0xde]),
        ("base64:q80=", &[0xab, 0xcd]),
        ("", &[]),
    ] {
        assert_eq!(bound(literal), bytes(expected), "`{literal}`");
    }
    for literal in ["q80=", "AAA=", "Zm9v", "base64:q80", "0xq80=", "abc"] {
        assert!(
            matches!(bound(literal), Err(WireError::TypeMismatch { .. })),
            "`{literal}` is {:?}",
            bound(literal)
        );
    }
    // A returned value is a literal for the same bytes.
    let returned = open_rows(
        &WireQuery::try_from(r#"{"select":["blob"],"take":1}"#).unwrap(),
        &rows,
        WireLimits::default(),
    )
    .unwrap();
    assert_eq!(
        bound(returned[0]["blob"].as_str().unwrap()),
        bytes(&rows[0].blob)
    );
}

/// A key column that may be sorted, projected and used as a cursor, and not filtered.
fn no_filter_on_the_key() -> Policy {
    let mut rules = vec![model::Rule::OPEN; COLS.len()];
    rules[ID].filter = Decision::Deny;
    Policy {
        scope: Scope::All,
        rules: Some(rules),
        strict: false,
        beside: None,
    }
}

/// Resuming after a cursor is a use of the cursor, so every page of a key that refuses a
/// filter can be followed.
#[test]
fn a_page_that_was_served_can_be_followed() {
    let (rows, policy) = (three_parcels(), no_filter_on_the_key());
    let stage = Stage::new(&rows, &policy, WireLimits::default());
    let first =
        WireQuery::try_from(r#"{"order_by":[{"field":"id"}],"select":["id"],"take":2}"#).unwrap();
    for mode in MODES {
        let page = stage.page(&first, mode).expect("the first page");
        assert_eq!((ids(&page.items), page.has_more), (vec![1, 2], true));
        let next = WireQuery {
            cursor: page.next_cursor,
            ..first.clone()
        };
        assert_eq!(
            stage.page(&next, mode).map(|page| ids(&page.items)),
            Ok(vec![3]),
            "{mode:?}"
        );
    }
}

/// A column whose values are enum variants, refused for filtering.
fn no_filter_on_the_gem() -> Policy {
    let mut rules = vec![model::Rule::OPEN; COLS.len()];
    rules[col_named("gem").unwrap()].filter = Decision::Deny;
    Policy {
        scope: Scope::All,
        rules: Some(rules),
        strict: false,
        beside: None,
    }
}

/// A request is checked against its compiling grant before parsing operands.
/// A narrower source rechecks an already compiled request before reading.
#[test]
fn compilation_and_execution_each_enforce_their_own_grant() {
    let (rows, policy) = (three_parcels(), no_filter_on_the_gem());
    let stage = Stage::new(&rows, &policy, WireLimits::default());
    let refused = WireQuery::try_from(r#"{"filter":{"field":"gem","op":"is_null"}}"#).unwrap();
    let wrong =
        WireQuery::try_from(r#"{"filter":{"field":"gem","op":"eq","value":"Granite"}}"#).unwrap();
    for mode in [Mode::Argument, Mode::Both] {
        let reply = stage.rows(&wrong, mode);
        assert!(
            matches!(&reply, Err(Refusal::Denied(denied)) if denied.field == "gem"),
            "{mode:?} replied {reply:?}"
        );
        assert_eq!(reply, stage.rows(&refused, mode), "{mode:?}");
        assert_eq!(
            stage.page(&wrong, mode).err(),
            reply.err(),
            "a page, {mode:?}"
        );
    }
    // Compiling is a step of its own and knows only the permit it is given.
    assert!(matches!(
        stage.permit.answers(stage.limits).compile(&wrong),
        Err(WireError::AccessDenied(_))
    ));
    assert!(matches!(
        Permit::<Parcel>::unrestricted()
            .answers(stage.limits)
            .compile(&wrong),
        Err(WireError::TypeMismatch { .. })
    ));
    let q = Permit::<Parcel>::unrestricted()
        .answers(stage.limits)
        .compile(&refused)
        .unwrap();
    let unread = rows.under(&stage.permit).ask(&q);
    assert!(
        matches!(unread, Err(WireExecError::Wire(WireError::AccessDenied(ref d))) if d.field == "gem" && d.usage == ColumnUsage::Filter)
    );
}

/// A day or an instant a row returns is one a request can ask for, in any year. A year
/// outside 0000 to 9999 is written with its sign and read back with it.
#[test]
fn a_day_that_was_returned_can_be_asked_for() {
    let limits = WireLimits::default();
    let first = WireQuery::try_from(
        r#"{"filter":{"field":"id","op":"eq","value":1},"select":["day","seen"]}"#,
    )
    .unwrap();
    for (year, day, seen) in [
        (-1, "-0001-01-01", "-0001-01-01T00:00:00.000000Z"),
        (0, "0000-01-01", "0000-01-01T00:00:00.000000Z"),
        (10_000, "+10000-01-01", "+10000-01-01T00:00:00.000000Z"),
        (-12_345, "-12345-01-01", "-12345-01-01T00:00:00.000000Z"),
    ] {
        let mut rows = three_parcels();
        rows[0].day = Date::from_ymd(year, 1, 1).unwrap();
        rows[0].seen = Some(rows[0].day.start());
        let returned = open_rows(&first, &rows, limits).expect("the row");
        assert_eq!(returned, [json!({ "day": day, "seen": seen })]);
        for field in ["day", "seen"] {
            let asked = WireQuery::try_from(json!({ "filter": { "field": field, "op": "eq", "value": returned[0][field] }, "select": ["id"] })).unwrap();
            assert_eq!(
                open_rows(&asked, &rows, limits).map(|out| ids(&out)),
                Ok(vec![1]),
                "`{field}` was returned as {}",
                returned[0][field]
            );
        }
    }
    // A year too large for any day is out of range, and a year of three digits is no date.
    let ask = |day: &str| {
        let query =
            WireQuery::try_from(json!({ "filter": { "field": "day", "op": "eq", "value": day } }))
                .unwrap();
        open_rows(&query, &three_parcels(), limits)
    };
    assert!(matches!(
        ask("99999999999-01-01"),
        Err(Refusal::Wire(WireError::ValueOutOfRange { .. }))
    ));
    for day in [
        "-001-01-01",
        "999-01-01",
        "+-2024-01-01",
        "2024-1-01",
        "20240101",
    ] {
        assert!(
            matches!(ask(day), Err(Refusal::Wire(WireError::TypeMismatch { .. }))),
            "`{day}`"
        );
    }
}

#[test]
fn the_oracle_reads_a_number_exactly() {
    assert_eq!(exact("1.50e3"), Some((false, "15".into(), 2)));
    assert_eq!(exact("-0.00120"), Some((true, "12".into(), -4)));
    assert_eq!(exact("-0"), Some((false, String::new(), 0)));
    assert_eq!(exact("0e99"), Some((false, String::new(), 0)));
    assert_eq!(exact("16777217"), Some((false, "16777217".into(), 0)));
    assert_eq!(exact("1e999999999"), None);
    assert!(
        bound_as_written(
            col_named("gain").unwrap(),
            "16777216.0",
            &Scalar::F64(linqr::ir::Real(16_777_216.0))
        )
        .is_ok()
    );
    assert!(
        bound_as_written(
            col_named("gain").unwrap(),
            "16777217",
            &Scalar::F64(linqr::ir::Real(16_777_216.0))
        )
        .is_err()
    );
    assert!(
        bound_as_written(
            col_named("ratio").unwrap(),
            "1e-400",
            &Scalar::F64(linqr::ir::Real(0.0))
        )
        .is_err()
    );
    assert!(bound_as_written(col_named("weight").unwrap(), "10", &Scalar::I64(1)).is_err());
    assert_eq!(instant("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(instant("1969-12-31t23:59:59.999999z"), Some(-1));
    assert_eq!(
        instant("2024-02-29T05:30:00.1200000+05:30"),
        Some(1_709_164_800_120_000)
    );
    assert_eq!(
        instant("0001-01-01T00:00:00Z"),
        Some(-62_135_596_800_000_000)
    );
    assert_eq!(
        instant("-0001-01-01T00:00:00Z"),
        Some(-62_198_755_200_000_000)
    );
    for no_instant in [
        "2024-02-30T00:00:00Z",
        "2024-01-01T24:00:00Z",
        "2024-01-01T23:59:60Z",
        "2024-01-01T00:00:00.1234567Z",
        "2024-01-01T00:00:00",
        "2024-01-01T00:00:00.Z",
    ] {
        assert_eq!(instant(no_instant), None, "{no_instant}");
    }
}

#[test]
fn the_model_names_the_schema() {
    let columns = &Parcel::schema().columns;
    assert_eq!(columns.len(), COLS.len());
    for (column, model) in columns.iter().zip(COLS) {
        assert_eq!(
            (column.path.join("."), column.nullable),
            (model.name.to_owned(), model.nullable)
        );
    }
    assert_eq!(Parcel::KEY, &[linqr::ir::FieldId(ID as u16)]);
    // The limits the generators aim at are the documented ones.
    assert_eq!((MAX_FILTER_DEPTH, MAX_IN_VALUES), (64, 1_024));
    let _ = (
        Permit::<Parcel>::unrestricted().schema(),
        Permit::<Parcel>::unrestricted()
            .answers(WireLimits {
                max_take: 1,
                ..Default::default()
            })
            .describe_tool("p"),
        json!(null),
    );
}

// ----------------------------------------------------------------------------
// Analytical wire surface (`ask`, `terminal`,
// `aggregate`, `group_by`, `distinct`): exactness, veil safety, non-interference
// ----------------------------------------------------------------------------

fn is_numeric_kind(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::U64
            | Kind::U8
            | Kind::I64
            | Kind::I16
            | Kind::I32
            | Kind::F64
            | Kind::F32
            | Kind::Dec
    )
}

#[derive(Clone, Debug)]
enum AnalyticalSpec {
    Terminal {
        exists: bool,
        filter: Option<MFilter>,
    },
    Distinct {
        filter: Option<MFilter>,
        select: Option<Vec<usize>>,
        order: Vec<(usize, bool)>,
        skip: Option<usize>,
        take: Option<usize>,
    },
    Aggregate {
        filter: Option<MFilter>,
        measures: Vec<(String, &'static str, Option<usize>)>,
    },
    GroupBy {
        filter: Option<MFilter>,
        keys: Vec<usize>,
        measures: Vec<(String, &'static str, Option<usize>)>,
        order_slot: Option<(usize, bool)>,
        skip: Option<usize>,
        take: Option<usize>,
    },
    ConflictingModes,
}

fn arb_measure() -> BoxedStrategy<(&'static str, Option<usize>)> {
    prop_oneof![
        2 => Just(("count", None)),
        2 => (0..COLS.len()).prop_map(|c| ("min", Some(c))),
        2 => (0..COLS.len()).prop_map(|c| ("max", Some(c))),
        1 => (0..COLS.len()).prop_map(|c| ("sum", Some(c))),
        1 => (0..COLS.len()).prop_map(|c| ("avg", Some(c))),
    ]
    .boxed()
}

fn arb_analytical() -> BoxedStrategy<AnalyticalSpec> {
    let opt_filter = prop::option::of(arb_filter());
    let opt_skip = prop::option::of(0usize..4);
    let opt_take = prop::option::of(0usize..8);
    prop_oneof![
        2 => (any::<bool>(), opt_filter.clone())
            .prop_map(|(exists, filter)| AnalyticalSpec::Terminal { exists, filter }),
        3 => (
            opt_filter.clone(),
            prop::option::of(prop::collection::vec(0..COLS.len(), 1..=3)),
            prop::collection::vec((0..COLS.len(), any::<bool>()), 0..=2),
            opt_skip.clone(),
            opt_take.clone(),
        )
            .prop_map(|(filter, select, order, skip, take)| AnalyticalSpec::Distinct {
                filter,
                select,
                order,
                skip,
                take,
            }),
        3 => (opt_filter.clone(), prop::collection::vec(arb_measure(), 1..=3)).prop_map(
            |(filter, raw)| {
                let measures = raw
                    .into_iter()
                    .enumerate()
                    .map(|(i, (op, col))| (format!("m{i}"), op, col))
                    .collect();
                AnalyticalSpec::Aggregate { filter, measures }
            }
        ),
        3 => (
            opt_filter,
            prop::collection::vec(0..COLS.len(), 1..=3),
            prop::collection::vec(arb_measure(), 0..=2),
            prop::option::of((0usize..5, any::<bool>())),
            opt_skip,
            opt_take,
        )
            .prop_map(|(filter, keys, raw, order_slot, skip, take)| {
                let measures = raw
                    .into_iter()
                    .enumerate()
                    .map(|(i, (op, col))| (format!("agg_{i}"), op, col))
                    .collect();
                AnalyticalSpec::GroupBy {
                    filter,
                    keys,
                    measures,
                    order_slot,
                    skip,
                    take,
                }
            }),
        1 => Just(AnalyticalSpec::ConflictingModes),
    ]
    .boxed()
}

fn analytical_to_wire(spec: &AnalyticalSpec) -> WireQuery {
    let mut map = serde_json::Map::new();
    let put_filter = |m: &mut serde_json::Map<String, Value>, f: &Option<MFilter>| {
        if let Some(filter) = f {
            m.insert(
                "filter".into(),
                serde_json::from_str(&filter_json(filter).text()).unwrap(),
            );
        }
    };
    let build_aggs = |measures: &[(String, &'static str, Option<usize>)]| {
        let mut aggs = serde_json::Map::new();
        for (alias, op, col) in measures {
            let mut obj = serde_json::Map::new();
            obj.insert("op".into(), json!(op));
            if let Some(c) = col {
                obj.insert("field".into(), json!(COLS[*c].name));
            }
            aggs.insert(alias.clone(), Value::Object(obj));
        }
        Value::Object(aggs)
    };
    match spec {
        AnalyticalSpec::Terminal { exists, filter } => {
            put_filter(&mut map, filter);
            map.insert(
                "terminal".into(),
                json!(if *exists { "exists" } else { "count" }),
            );
        }
        AnalyticalSpec::Distinct {
            filter,
            select,
            order,
            skip,
            take,
        } => {
            put_filter(&mut map, filter);
            map.insert("distinct".into(), json!(true));
            if let Some(cols) = select {
                map.insert(
                    "select".into(),
                    json!(cols.iter().map(|&c| COLS[c].name).collect::<Vec<_>>()),
                );
            }
            if !order.is_empty() {
                map.insert(
                    "order_by".into(),
                    json!(order
                        .iter()
                        .map(|(c, desc)| json!({ "field": COLS[*c].name, "dir": if *desc { "desc" } else { "asc" } }))
                        .collect::<Vec<_>>()),
                );
            }
            if let Some(s) = skip {
                map.insert("skip".into(), json!(s));
            }
            if let Some(t) = take {
                map.insert("take".into(), json!(t));
            }
        }
        AnalyticalSpec::Aggregate { filter, measures } => {
            put_filter(&mut map, filter);
            map.insert("aggregate".into(), build_aggs(measures));
        }
        AnalyticalSpec::GroupBy {
            filter,
            keys,
            measures,
            order_slot,
            skip,
            take,
        } => {
            put_filter(&mut map, filter);
            let key_names: Vec<&str> = keys.iter().map(|&c| COLS[c].name).collect();
            map.insert("group_by".into(), json!(key_names));
            if !measures.is_empty() {
                map.insert("aggregate".into(), build_aggs(measures));
            }
            if let Some((slot, desc)) = order_slot {
                let mut names: Vec<String> =
                    keys.iter().map(|&c| COLS[c].name.to_owned()).collect();
                names.extend(measures.iter().map(|(a, _, _)| a.clone()));
                if let Some(target) = names.get(*slot % names.len().max(1)) {
                    map.insert(
                        "order_by".into(),
                        json!([{ "field": target, "dir": if *desc { "desc" } else { "asc" } }]),
                    );
                }
            }
            if let Some(s) = skip {
                map.insert("skip".into(), json!(s));
            }
            if let Some(t) = take {
                map.insert("take".into(), json!(t));
            }
        }
        AnalyticalSpec::ConflictingModes => {
            map.insert("terminal".into(), json!("count"));
            map.insert("aggregate".into(), json!({ "n": { "op": "count" } }));
        }
    }
    WireQuery::try_from(Value::Object(map)).expect("analytical spec builds valid WireQuery")
}

proptest! {
    #![proptest_config(cases(250))]

    /// Every analytical mode (`terminal`, `distinct`, `aggregate`, `group_by`) agrees between
    /// sync and async, obeys `WireLimits`, refuses denied/veiled aggregation and grouping
    /// columns, never leaks out-of-scope or unobservable data, and matches the plain-Rust
    /// reference oracle on valid count/exists queries.
    #[test]
    fn analytical_queries_obey_limits_veils_and_non_interference(
        rows in arb_rows(),
        other in arb_rows(),
        policy in arb_policy(),
        limits in arb_limits(),
        spec in arb_analytical(),
    ) {
        let query = analytical_to_wire(&spec);
        let stage = Stage::new(&rows, &policy, limits);
        let changed = with_columns_from(stage.rows, &other, &policy.unobservable());
        let elsewhere = stage.over(&changed);
        let visible: Vec<Parcel> = rows.iter().filter(|row| policy.holds(row)).cloned().collect();
        let mut unreadable = rows.clone();
        for row in unreadable.iter_mut().filter(|row| !policy.holds(row)) {
            (row.ratio, row.gain) = (f64::NAN, f32::INFINITY);
        }
        let hidden = visible.len() < rows.len();
        let (without, poisoned) = (stage.over(&visible), stage.over(&unreadable));

        for &mode in stage.modes() {
            let reply = calm("ask", || stage.answer(&query, mode))?;
            // Non-interference: unobservable columns & out-of-scope rows never influence the reply.
            prop_assert_eq!(
                &reply,
                &calm("ask", || elsewhere.answer(&query, mode))?,
                "analytical answer depends on unobservable columns {:?}, {:?}",
                policy.unobservable(),
                mode
            );
            if hidden {
                prop_assert_eq!(
                    &reply,
                    &calm("ask", || without.answer(&query, mode))?,
                    "analytical answer depends on out-of-scope rows, {:?}",
                    mode
                );
                prop_assert_eq!(
                    &reply,
                    &calm("ask", || poisoned.answer(&query, mode))?,
                    "analytical answer read out-of-scope rows, {:?}",
                    mode
                );
            }

            // Mode-specific invariants and reference oracle checks.
            match (&spec, &reply) {
                (AnalyticalSpec::ConflictingModes, _) => {
                    let is_mismatch = matches!(reply, Err(Refusal::Wire(WireError::TypeMismatch { .. })));
                    prop_assert!(is_mismatch, "expected TypeMismatch, got {reply:?}");
                }
                (AnalyticalSpec::Terminal { exists, filter }, Ok(resp)) => {
                    if let Some(f) = filter {
                        let mut cols = Vec::new();
                        f.columns(&mut cols);
                        prop_assert!(cols.iter().all(|&c| policy.allows(c, ColumnUsage::Filter)));
                    }
                    let expected_count = visible
                        .iter()
                        .filter(|r| filter.as_ref().is_none_or(|f| f.holds(r)))
                        .count() as u64;
                    if *exists {
                        prop_assert_eq!(resp, &WireResponse::Exists(expected_count > 0));
                    } else {
                        prop_assert_eq!(resp, &WireResponse::Count(expected_count));
                    }
                }
                (AnalyticalSpec::Distinct { select, order, .. }, Ok(WireResponse::Rows(out))) => {
                    prop_assert!(out.len() <= row_limit(&query, limits));
                    if let Some(cols) = select {
                        for &c in cols {
                            prop_assert!(policy.allows(c, ColumnUsage::Project));
                            prop_assert!(!policy.veils(c), "distinct accepted veiled `{}`", COLS[c].name);
                        }
                    }
                    for &(c, _) in order {
                        prop_assert!(policy.allows(c, ColumnUsage::Sort));
                    }
                }
                (AnalyticalSpec::Aggregate { measures, .. }, Ok(WireResponse::Summary(map))) => {
                    prop_assert_eq!(map.len(), measures.len());
                    for (_, op, col) in measures {
                        if let Some(c) = col {
                            prop_assert!(policy.allows(*c, ColumnUsage::Filter));
                            prop_assert!(policy.allows(*c, ColumnUsage::Project));
                            prop_assert!(!policy.veils(*c), "aggregate accepted veiled `{}`", COLS[*c].name);
                            if matches!(*op, "sum" | "avg") {
                                prop_assert!(is_numeric_kind(COLS[*c].kind));
                            }
                        }
                    }
                }
                (AnalyticalSpec::GroupBy { keys, measures, .. }, Ok(WireResponse::Groups(groups))) => {
                    prop_assert!(groups.len() <= row_limit(&query, limits));
                    for &c in keys {
                        prop_assert!(policy.allows(c, ColumnUsage::Filter));
                        prop_assert!(policy.allows(c, ColumnUsage::Sort));
                        prop_assert!(policy.allows(c, ColumnUsage::Project));
                        prop_assert!(!policy.veils(c), "group_by accepted veiled `{}`", COLS[c].name);
                    }
                    for (_, op, col) in measures {
                        if let Some(c) = col {
                            prop_assert!(policy.allows(*c, ColumnUsage::Filter));
                            prop_assert!(policy.allows(*c, ColumnUsage::Project));
                            prop_assert!(!policy.veils(*c), "group aggregate accepted veiled `{}`", COLS[*c].name);
                            if matches!(*op, "sum" | "avg") {
                                prop_assert!(is_numeric_kind(COLS[*c].kind));
                            }
                        }
                    }
                }
                (_, Err(_)) => {}
                (spec, ok) => {
                    return Err(TestCaseError::fail(format!("unexpected response {ok:?} for {spec:?}")));
                }
            }
        }
    }
}
