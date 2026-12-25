//! Checked arithmetic, `$group` / `distinct`, whole-query `Aggregate`, and counted-projection
//! pipeline stages for `linqr-store`'s document compiler.

use super::{
    Cx, DocDialect, DocShapeRefusal, DocVal, FoldCaptures, arr, d, lit_bool, lit_f64, lit_i32,
    lit_i64, lit_str, null, present,
};
use crate::plan::{
    AggregateOp, AnalyticSlot, AnalyticSpec, ArithOp, ExprId, ExprNode, FrameBound, GroupSegment,
    GroupSlot, GroupSpec, PhysicalOrdering, PhysicalWindow, ProjectionShape, QueryBlock, SortDir,
    SortSpec, ValueKind, ValueType, WindowFrame, WindowOp, expression_is_fallible,
};
use std::borrow::Cow;
use std::cell::RefCell;

/// Sentinel tag emitted in document pipelines when checked integer or decimal arithmetic overflows.
pub const OVERFLOW_TAG: &str = "linqr.sum.overflow:";
/// Sentinel tag emitted in document pipelines when checked division encounters a zero divisor.
pub const ZERO_DIVISOR_TAG: &str = "linqr.sum.zero-divisor:";
/// Sentinel tag emitted in document pipelines when checked floating-point math produces a non-finite result.
pub const NON_FINITE_TAG: &str = "linqr.sum.non-finite:";
/// Sentinel tag emitted in document pipelines when an input column contains an invalid value.
pub const INVALID_COLUMN_TAG: &str = "linqr.sum.invalid-column:";

/// Wrapper field name holding each row document in a counted-total pipeline output.
pub const COUNTED_ROW_FIELD: &str = "row";
/// Field name holding the exact total matching row count in a counted-total pipeline output.
pub const COUNTED_TOTAL_FIELD: &str = "total";

const DECIMAL_MAX_STR: &str = "79228162514264337593543950335";
const DECIMAL_MIN_STR: &str = "-79228162514264337593543950335";

const POW10_STRS: [&str; 29] = [
    "1",
    "10",
    "100",
    "1000",
    "10000",
    "100000",
    "1000000",
    "10000000",
    "100000000",
    "1000000000",
    "10000000000",
    "100000000000",
    "1000000000000",
    "10000000000000",
    "100000000000000",
    "1000000000000000",
    "10000000000000000",
    "100000000000000000",
    "1000000000000000000",
    "10000000000000000000",
    "100000000000000000000",
    "1000000000000000000000",
    "10000000000000000000000",
    "100000000000000000000000",
    "1000000000000000000000000",
    "10000000000000000000000000",
    "100000000000000000000000000",
    "1000000000000000000000000000",
    "10000000000000000000000000000",
];

fn op(name: &'static str, left: DocVal, right: DocVal) -> DocVal {
    d([(name, arr([left, right]))])
}

pub(crate) fn cond(test: DocVal, yes: DocVal, no: DocVal) -> DocVal {
    d([("$cond", arr([test, yes, no]))])
}

fn to_decimal(x: DocVal) -> DocVal {
    d([("$toDecimal", x)])
}

fn decimal_lit(s: &str) -> DocVal {
    to_decimal(lit_str(s))
}

fn max_unsigned() -> DocVal {
    decimal_lit("18446744073709551615")
}

fn between(x: DocVal, lo: DocVal, hi: DocVal) -> DocVal {
    op("$and", op("$gte", x.clone(), lo), op("$lte", x, hi))
}

fn any_null(l: DocVal, r: DocVal) -> DocVal {
    op("$or", op("$lte", l, null()), op("$lte", r, null()))
}

/// Evaluates a failing conversion only on the selected branch. Depending on `$_id` prevents
/// engines from constant-folding an unselected error branch.
pub(crate) fn fail(tag: &str) -> DocVal {
    d([(
        "$toLong",
        op("$concat", lit_str(tag), d([("$type", lit_str("$_id"))])),
    )])
}

fn checked_long(x: DocVal) -> DocVal {
    d([(
        "$convert",
        d([
            ("input", x),
            ("to", lit_str("long")),
            ("onError", fail(OVERFLOW_TAG)),
        ]),
    )])
}

/// Checked MongoDB `Timestamp +/- Duration -> Timestamp` arithmetic.
/// Converts `Bson::DateTime` via `$toLong` (ms), verifies `dur` is millisecond-aligned
/// (refusing sub-millisecond deltas rather than truncating), checks `i64` microsecond range,
/// and converts back via `$toDate`.
pub(crate) fn checked_mongo_timestamp_arith(kind: ArithOp, ts: DocVal, dur: DocVal) -> DocVal {
    let ts_v = lit_str("$$ts");
    let dur_v = lit_str("$$dur");
    let rem = op("$mod", dur_v.clone(), lit_i64(1_000));
    let dur_ms = d([("$trunc", op("$divide", dur_v.clone(), lit_i64(1_000)))]);
    let ts_ms = d([("$toLong", ts_v.clone())]);
    // Also verify microsecond-scale overflow (`ts_ms * 1000 +/- dur` fits in i64).
    let ts_us = op("$multiply", to_decimal(ts_ms.clone()), decimal_lit("1000"));
    let dur_dec = to_decimal(dur_v.clone());
    let us_expr = match kind {
        ArithOp::Add => op("$add", ts_us, dur_dec),
        ArithOp::Sub => op("$subtract", ts_us, dur_dec),
        _ => unreachable!("timestamp arithmetic supports only add/sub"),
    };
    let checked_us = checked_long(us_expr);
    let res_ms = checked_i64_arith(kind, ts_ms, dur_ms);
    let as_date = cond(
        op("$ne", d([("$type", checked_us)]), lit_str("")),
        d([("$toDate", res_ms)]),
        null(),
    );
    let body = cond(
        op("$eq", rem, lit_i64(0)),
        as_date,
        fail(INVALID_COLUMN_TAG),
    );
    d([(
        "$let",
        d([
            ("vars", d([("ts", ts), ("dur", dur)])),
            ("in", cond(any_null(ts_v, dur_v), null(), body)),
        ]),
    )])
}

/// Checked signed 64-bit integer arithmetic via Decimal128 intermediates and `$convert { to: "long" }`.
pub(crate) fn checked_i64_arith(kind: ArithOp, a: DocVal, b: DocVal) -> DocVal {
    let (l, r) = (lit_str("$$l"), lit_str("$$r"));
    let body = match kind {
        ArithOp::Add => checked_long(op("$add", l.clone(), r.clone())),
        ArithOp::Sub => checked_long(op("$subtract", l.clone(), r.clone())),
        ArithOp::Mul => checked_long(op("$multiply", l.clone(), r.clone())),
        ArithOp::Div => cond(
            op("$eq", r.clone(), decimal_lit("0")),
            fail(ZERO_DIVISOR_TAG),
            checked_long(op("$divide", l.clone(), r.clone())),
        ),
    };
    with_vars(
        d([("l", to_decimal(a)), ("r", to_decimal(b))]),
        cond(any_null(l, r), null(), body),
    )
}

/// Checked unsigned 64-bit integer arithmetic via Decimal128 intermediates, `$trunc` toward zero
/// on division, and explicit `[0, u64::MAX]` range checks.
pub(crate) fn checked_u64_arith(kind: ArithOp, a: DocVal, b: DocVal) -> DocVal {
    let (l, r, res) = (lit_str("$$u_l"), lit_str("$$u_r"), lit_str("$$u_res"));
    let raw = match kind {
        ArithOp::Add => op("$add", l.clone(), r.clone()),
        ArithOp::Sub => op("$subtract", l.clone(), r.clone()),
        ArithOp::Mul => op("$multiply", l.clone(), r.clone()),
        ArithOp::Div => cond(
            op("$eq", r.clone(), decimal_lit("0")),
            fail(ZERO_DIVISOR_TAG),
            d([(
                "$trunc",
                arr([op("$divide", l.clone(), r.clone()), lit_i32(0)]),
            )]),
        ),
    };
    let checked = with_vars(
        d([("u_res", raw)]),
        cond(
            between(res.clone(), decimal_lit("0"), max_unsigned()),
            res,
            fail(OVERFLOW_TAG),
        ),
    );
    with_vars(
        d([("u_l", to_decimal(a)), ("u_r", to_decimal(b))]),
        cond(any_null(l, r), null(), checked),
    )
}

/// Checked IEEE-754 `f64` arithmetic with explicit `0.0` divisor and finiteness guards.
pub(crate) fn checked_f64_arith(kind: ArithOp, a: DocVal, b: DocVal) -> DocVal {
    let (l, r, res) = (lit_str("$$f_l"), lit_str("$$f_r"), lit_str("$$f_res"));
    let raw = match kind {
        ArithOp::Add => op("$add", l.clone(), r.clone()),
        ArithOp::Sub => op("$subtract", l.clone(), r.clone()),
        ArithOp::Mul => op("$multiply", l.clone(), r.clone()),
        ArithOp::Div => cond(
            op("$eq", r.clone(), lit_f64(0.0)),
            fail(ZERO_DIVISOR_TAG),
            op("$divide", l.clone(), r.clone()),
        ),
    };
    let checked = with_vars(d([("f_res", raw)]), finite(res, OVERFLOW_TAG));
    with_vars(
        d([("f_l", a), ("f_r", b)]),
        cond(any_null(l, r), null(), checked),
    )
}

fn pow10_decimal(idx: DocVal) -> DocVal {
    let table = DocVal::Arr(POW10_STRS.iter().map(|s| lit_str(*s)).collect());
    to_decimal(d([("$arrayElemAt", arr([table, idx]))]))
}

fn with_vars(vars: DocVal, body: DocVal) -> DocVal {
    d([("$let", d([("vars", vars), ("in", body)]))])
}

/// Finds the minimum number of fractional places that retains this valid fixed-point value.
fn decimal_scale(x: DocVal) -> DocVal {
    let fraction = lit_str("$$fraction");
    let previous = lit_str("$$value");
    let next = lit_str("$$next");
    let truncated = d([("$trunc", arr([fraction.clone(), next.clone()]))]);
    // Starting at zero, find the last place where truncation still changes the fraction.
    let steps = arr([lit_i32(16), lit_i32(8), lit_i32(4), lit_i32(2), lit_i32(1)]);
    let advance = with_vars(
        d([("next", op("$add", previous.clone(), lit_str("$$this")))]),
        cond(op("$eq", truncated, fraction.clone()), previous, next),
    );
    let find = d([(
        "$reduce",
        d([
            ("input", steps),
            ("initialValue", lit_i32(0)),
            ("in", advance),
        ]),
    )]);
    let integer = d([("$trunc", x.clone())]);
    with_vars(
        d([("fraction", op("$subtract", x, integer))]),
        cond(
            op("$eq", fraction, lit_i32(0)),
            lit_i32(0),
            op("$add", find, lit_i32(1)),
        ),
    )
}

/// Decimal128 can round a 58-digit coefficient by less than 10^24. At the sum of the
/// operands' scales, equal residues modulo 10^24 therefore prove the product is exact.
/// Two base-10^12 limbs suffice to compute the residue without any rounded intermediates.
fn exact_decimal128_product(l: DocVal, r: DocVal, product: DocVal) -> DocVal {
    let base = decimal_lit("1000000000000");
    let modulus = decimal_lit("1000000000000000000000000");
    let (l_factor, r_factor) = (lit_str("$$l_factor"), lit_str("$$r_factor"));
    let (lm, rm) = (lit_str("$$lm"), lit_str("$$rm"));
    let (lo_l, hi_l, lo_r, hi_r) = (
        lit_str("$$lo_l"),
        lit_str("$$hi_l"),
        lit_str("$$lo_r"),
        lit_str("$$hi_r"),
    );
    let abs = |value| d([("$abs", value)]);
    let scale = |value, factor| op("$multiply", abs(value), factor);
    let low = |m| op("$mod", m, base.clone());
    let high = |m| low(d([("$floor", op("$divide", m, base.clone()))]));
    let cross = op(
        "$add",
        op("$multiply", hi_l, lo_r.clone()),
        op("$multiply", hi_r, lo_l.clone()),
    );
    let low_product = op(
        "$add",
        op("$multiply", lo_l, lo_r),
        op("$multiply", low(cross), base.clone()),
    );
    let residue = op("$mod", low_product, modulus.clone());
    let product_factor = op("$multiply", l_factor.clone(), r_factor.clone());
    let actual = op("$mod", scale(product, product_factor), modulus);
    let compare = with_vars(
        d([
            ("lo_l", low(lm.clone())),
            ("hi_l", high(lm)),
            ("lo_r", low(rm.clone())),
            ("hi_r", high(rm)),
        ]),
        op("$eq", residue, actual),
    );
    with_vars(
        d([
            ("l_factor", pow10_decimal(decimal_scale(l.clone()))),
            ("r_factor", pow10_decimal(decimal_scale(r.clone()))),
        ]),
        with_vars(
            d([("lm", scale(l, l_factor)), ("rm", scale(r, r_factor))]),
            compare,
        ),
    )
}

/// Guards a Decimal128 result `$$dec_r` against `linqr::Decimal`'s exact domain:
/// finite, `|mantissa| <= 2^96 - 1`, and normalized scale `<= 28`, with an exactness
/// guard to catch Decimal128 rounding.
fn check_decimal_domain(exact_guard: DocVal) -> DocVal {
    let r = lit_str("$$dec_r");
    let zero = decimal_lit("0");
    let max_d = decimal_lit(DECIMAL_MAX_STR);
    let min_d = decimal_lit(DECIMAL_MIN_STR);
    let abs_r = lit_str("$$dec_abs");
    let p0 = lit_str("$$dec_p0");
    let p = lit_str("$$dec_p");

    let est_p0 = d([(
        "$min",
        arr([
            lit_i32(28),
            d([(
                "$max",
                arr([
                    lit_i32(0),
                    d([(
                        "$toInt",
                        d([(
                            "$floor",
                            d([("$log10", op("$divide", max_d.clone(), abs_r.clone()))]),
                        )]),
                    )]),
                ]),
            )]),
        ]),
    )]);

    let p0_plus_1 = op("$add", p0.clone(), lit_i32(1));
    let exact_p = cond(
        op(
            "$and",
            op("$lt", p0.clone(), lit_i32(28)),
            op(
                "$lte",
                op("$multiply", abs_r.clone(), pow10_decimal(p0_plus_1.clone())),
                max_d.clone(),
            ),
        ),
        p0_plus_1,
        cond(
            op(
                "$lte",
                op("$multiply", abs_r, pow10_decimal(p0.clone())),
                max_d.clone(),
            ),
            p0.clone(),
            op("$subtract", p0, lit_i32(1)),
        ),
    );

    let trunc_matches = op("$eq", r.clone(), d([("$trunc", arr([r.clone(), p]))]));
    let check_non_zero = d([(
        "$let",
        d([
            ("vars", d([("dec_abs", d([("$abs", r.clone())]))])),
            (
                "in",
                d([(
                    "$let",
                    d([
                        ("vars", d([("dec_p0", est_p0)])),
                        (
                            "in",
                            d([(
                                "$let",
                                d([("vars", d([("dec_p", exact_p)])), ("in", trunc_matches)]),
                            )]),
                        ),
                    ]),
                )]),
            ),
        ]),
    )]);

    cond(
        cond(
            between(r.clone(), min_d, max_d),
            cond(op("$eq", r.clone(), zero), lit_bool(true), check_non_zero),
            lit_bool(false),
        ),
        cond(exact_guard, r, fail(OVERFLOW_TAG)),
        fail(OVERFLOW_TAG),
    )
}

pub(crate) fn checked_decimal_arith(
    dialect: DocDialect,
    kind: ArithOp,
    a: DocVal,
    b: DocVal,
) -> DocVal {
    match kind {
        ArithOp::Add | ArithOp::Sub => checked_decimal128_arith(kind, a, b),
        ArithOp::Mul => {
            if dialect.native_exact_decimal_mul {
                d([("$exactDecimalMul", arr([a, b]))])
            } else {
                lower_decimal128_product(a, b)
            }
        }
        ArithOp::Div => d([("$exactDecimalDiv", arr([a, b]))]),
    }
}

/// Lowers an exact product using Decimal128 aggregation operators and checked intermediates.
pub fn lower_decimal128_product(a: DocVal, b: DocVal) -> DocVal {
    checked_decimal128_arith(ArithOp::Mul, a, b)
}

fn checked_decimal128_arith(kind: ArithOp, a: DocVal, b: DocVal) -> DocVal {
    let l = lit_str("$$dec_l");
    let r = lit_str("$$dec_rv");
    let res = lit_str("$$dec_r");
    let (raw_expr, exact_guard) = match kind {
        ArithOp::Add => (
            op("$add", l.clone(), r.clone()),
            op(
                "$and",
                op("$eq", op("$subtract", res.clone(), l.clone()), r.clone()),
                op("$eq", op("$subtract", res.clone(), r.clone()), l.clone()),
            ),
        ),
        ArithOp::Sub => (
            op("$subtract", l.clone(), r.clone()),
            op(
                "$and",
                op("$eq", op("$add", res.clone(), r.clone()), l.clone()),
                op("$eq", op("$subtract", l.clone(), res.clone()), r.clone()),
            ),
        ),
        ArithOp::Mul => (
            op("$multiply", l.clone(), r.clone()),
            exact_decimal128_product(l.clone(), r.clone(), res.clone()),
        ),
        ArithOp::Div => unreachable!("Decimal128 has no exact division operator"),
    };

    let guarded = d([(
        "$let",
        d([
            ("vars", d([("dec_r", raw_expr)])),
            ("in", check_decimal_domain(exact_guard)),
        ]),
    )]);

    d([(
        "$let",
        d([
            ("vars", d([("dec_l", a), ("dec_rv", b)])),
            ("in", cond(any_null(l, r), null(), guarded)),
        ]),
    )])
}

/// Checked `Decimal` addition for non-null `$reduce` accumulator steps.
pub(crate) fn checked_decimal_add(a: DocVal, b: DocVal) -> DocVal {
    checked_decimal128_arith(ArithOp::Add, a, b)
}

fn finite(x: DocVal, tag: &str) -> DocVal {
    cond(
        between(x.clone(), lit_f64(-f64::MAX), lit_f64(f64::MAX)),
        x,
        fail(tag),
    )
}

/// Validates a typed numeric column or expression before it enters an accumulator.
fn numeric(x: DocVal, ty: ValueType, allow_u64_decimal: bool) -> DocVal {
    let v = lit_str("$$v");
    let bson_type = d([("$type", v.clone())]);
    let integral = op(
        "$in",
        bson_type.clone(),
        arr([lit_str("int"), lit_str("long")]),
    );
    let (valid, value) = match ty.kind {
        ValueKind::F64 => (
            op("$eq", bson_type.clone(), lit_str("double")),
            finite(v.clone(), NON_FINITE_TAG),
        ),
        ValueKind::U64 => {
            let num_kind = if allow_u64_decimal {
                op(
                    "$in",
                    bson_type.clone(),
                    arr([lit_str("int"), lit_str("long"), lit_str("decimal")]),
                )
            } else {
                integral
            };
            (
                op("$and", num_kind, op("$gte", v.clone(), lit_i32(0))),
                to_decimal(v.clone()),
            )
        }
        ValueKind::Decimal => (op("$eq", bson_type.clone(), lit_str("decimal")), v.clone()),
        _ => (integral, to_decimal(v.clone())),
    };
    let invalid = fail(INVALID_COLUMN_TAG);
    let otherwise = if ty.nullable {
        cond(
            op("$in", bson_type, arr([lit_str("null"), lit_str("missing")])),
            null(),
            invalid,
        )
    } else {
        invalid
    };
    d([(
        "$let",
        d([
            ("vars", d([("v", x)])),
            ("in", cond(valid, value, otherwise)),
        ]),
    )])
}

fn reduce(initial: DocVal, step: DocVal) -> DocVal {
    d([(
        "$reduce",
        d([
            ("input", lit_str("$__items")),
            ("initialValue", initial),
            ("in", step),
        ]),
    )])
}

/// Associative Decimal128 accumulation for `I64`/`U64` (checked at completion via `finish_sum`),
/// per-step checked accumulation for `F64` and `Decimal`.
fn sum_step(element: DocVal, total: ValueKind) -> (DocVal, DocVal) {
    let current = lit_str("$$value");
    let elem = lit_str("$$element");
    let (zero, add) = match total {
        ValueKind::F64 => (
            lit_f64(0.0),
            finite(op("$add", current.clone(), elem), OVERFLOW_TAG),
        ),
        ValueKind::Decimal => (decimal_lit("0"), checked_decimal_add(current.clone(), elem)),
        ValueKind::I64 | ValueKind::U64 | _ => {
            (decimal_lit("0"), op("$add", current.clone(), elem))
        }
    };
    let step = d([(
        "$let",
        d([
            ("vars", d([("element", element)])),
            (
                "in",
                cond(op("$eq", lit_str("$$element"), null()), current, add),
            ),
        ]),
    )]);
    (zero, step)
}

/// Final completion range check for `I64` (`[i64::MIN, i64::MAX]`) and `U64` (`[0, u64::MAX]`).
fn finish_sum(val: DocVal, total: ValueKind) -> DocVal {
    match total {
        ValueKind::I64 | ValueKind::Duration => checked_long(val),
        ValueKind::U64 => cond(
            between(val.clone(), decimal_lit("0"), max_unsigned()),
            val,
            fail(OVERFLOW_TAG),
        ),
        _ => val,
    }
}

// Mirror the real-valued branch of Mean. Scale both operands before subtraction:
// a finite result can have both an overflowing sum and an overflowing difference.
fn mean_step(element: DocVal) -> (DocVal, DocVal) {
    let elem = lit_str("$$element");
    let mean = lit_str("$$value.m");
    let count = op("$add", lit_str("$$value.c"), lit_i64(1));
    let n = d([("$toDouble", count.clone())]);
    let delta = op(
        "$subtract",
        op("$divide", elem.clone(), n.clone()),
        op("$divide", mean.clone(), n),
    );
    // Once the sum overflows, null propagates through subsequent additions.
    let sum = op("$add", lit_str("$$value.s"), elem.clone());
    let wide = lit_str("$$sum");
    let finite_sum = with_vars(
        d([("sum", sum)]),
        cond(
            between(wide.clone(), lit_f64(-f64::MAX), lit_f64(f64::MAX)),
            wide,
            null(),
        ),
    );
    let next = d([
        ("c", count),
        ("s", finite_sum),
        ("m", op("$add", mean, delta)),
    ]);
    let step = with_vars(
        d([("element", element)]),
        cond(present(elem), next, lit_str("$$value")),
    );
    let initial = d([("c", lit_i64(0)), ("s", lit_f64(0.0)), ("m", lit_f64(0.0))]);
    (initial, step)
}

fn average(sum: DocVal, count: DocVal) -> DocVal {
    cond(
        op("$eq", count.clone(), lit_i64(0)),
        null(),
        op(
            "$divide",
            d([("$toDouble", sum)]),
            d([("$toDouble", count)]),
        ),
    )
}

fn finish_mean(reduced: DocVal) -> DocVal {
    let total = lit_str("$$st.s");
    let count = lit_str("$$st.c");
    let answer = cond(
        present(total.clone()),
        op("$divide", total, d([("$toDouble", count.clone())])),
        lit_str("$$st.m"),
    );
    with_vars(
        d([("st", reduced)]),
        cond(op("$eq", count, lit_i64(0)), null(), answer),
    )
}

impl Cx<'_> {
    pub(crate) fn compile_group_stage(
        &self,
        spec: &GroupSpec,
        order: &[SortSpec],
        out: &mut Vec<DocVal>,
    ) -> Result<(), DocShapeRefusal> {
        let out_names: Vec<String> = (0..spec.slots.len())
            .map(|i| format!("{}g{}_{i}", self.syn, spec.generation))
            .collect();
        self.compile_fold_pipeline(&spec.keys, &spec.slots, &out_names, true, order, out)
    }

    pub(crate) fn compile_analytic_stage(
        &self,
        spec: &AnalyticSpec,
        out: &mut Vec<DocVal>,
    ) -> Result<(), DocShapeRefusal> {
        let has_rank = spec.slots.iter().any(|s| {
            matches!(
                s,
                AnalyticSlot::Window(WindowOp::Rank | WindowOp::DenseRank)
            )
        });
        if !self.dialect.sub_ms_timestamps && has_rank && spec.order_by.len() > 1 {
            return Err(DocShapeRefusal::Operator(
                "multi-key rank/dense_rank in MongoDB $setWindowFields",
            ));
        }
        if spec
            .order_by
            .iter()
            .any(|k| self.ty(k.expr).kind == ValueKind::Bytes)
        {
            self.record_bytes_order("analytic window order by a byte string");
        }

        // Pre-compute temporary sort keys and row slots before `$setWindowFields`.
        let mut pre_set: Vec<(Cow<'static, str>, DocVal)> = Vec::new();
        let mut sort_doc: Vec<(Cow<'static, str>, DocVal)> = Vec::new();
        for (i, k) in spec.order_by.iter().enumerate() {
            let fname = format!("{}ws{i}", self.syn);
            let dir = match k.dir {
                SortDir::Asc => lit_i32(1),
                SortDir::Desc => lit_i32(-1),
            };
            pre_set.push((Cow::Owned(fname.clone()), self.ranked(k.expr)));
            sort_doc.push((Cow::Owned(fname), dir));
        }
        if sort_doc.is_empty() {
            sort_doc.push((Cow::Borrowed("_id"), lit_i32(1)));
        }

        let part_expr = if spec.partition_by.is_empty() {
            None
        } else if spec.partition_by.len() == 1 {
            Some(self.group_key_expr(spec.partition_by[0]))
        } else {
            Some(DocVal::Doc(
                spec.partition_by
                    .iter()
                    .enumerate()
                    .map(|(i, &k)| (Cow::Owned(format!("k{i}")), self.group_key_expr(k)))
                    .collect(),
            ))
        };

        let gen_id = spec.generation;
        let doc_bound = |b: FrameBound| match b {
            FrameBound::UnboundedPreceding | FrameBound::UnboundedFollowing => lit_str("unbounded"),
            FrameBound::Preceding(0) | FrameBound::Following(0) | FrameBound::CurrentRow => {
                lit_str("current")
            }
            FrameBound::Preceding(n) => lit_i64(-(n as i64)),
            FrameBound::Following(n) => lit_i64(n as i64),
        };
        let win_doc = |frame: WindowFrame| {
            d([(
                "documents",
                arr([doc_bound(frame.start), doc_bound(frame.end)]),
            )])
        };

        let mut win_outputs: Vec<(Cow<'static, str>, DocVal)> = Vec::new();
        let mut post_project: Vec<(Cow<'static, str>, DocVal)> =
            vec![(Cow::Borrowed("_id"), lit_i32(1))];

        for (i, slot) in spec.slots.iter().enumerate() {
            let out_name = format!("{}g{gen_id}_{i}", self.syn);
            let raw_name = format!("{}wa{gen_id}_{i}", self.syn);
            match *slot {
                AnalyticSlot::Row(e) => {
                    pre_set.push((Cow::Owned(raw_name.clone()), self.agg(e)));
                    post_project.push((Cow::Owned(out_name), lit_str(format!("${raw_name}"))));
                }
                AnalyticSlot::Window(WindowOp::RowNumber) => {
                    // MongoDB's `$documentNumber` rejects multi-key `sortBy`, whereas a
                    // running `$count` over `documents: ["unbounded", "current"]` equals
                    // `1..=N` for any number of sort keys.
                    let op = if sort_doc.len() == 1 {
                        d([("$documentNumber", d([]))])
                    } else {
                        d([("$count", d([])), ("window", win_doc(WindowFrame::RUNNING))])
                    };
                    win_outputs.push((Cow::Owned(raw_name.clone()), op));
                    post_project.push((Cow::Owned(out_name), lit_str(format!("${raw_name}"))));
                }
                AnalyticSlot::Window(WindowOp::Rank) => {
                    if spec.order_by.is_empty() {
                        post_project.push((Cow::Owned(out_name), lit_i64(1)));
                    } else {
                        win_outputs.push((Cow::Owned(raw_name.clone()), d([("$rank", d([]))])));
                        post_project.push((Cow::Owned(out_name), lit_str(format!("${raw_name}"))));
                    }
                }
                AnalyticSlot::Window(WindowOp::DenseRank) => {
                    if spec.order_by.is_empty() {
                        post_project.push((Cow::Owned(out_name), lit_i64(1)));
                    } else {
                        win_outputs
                            .push((Cow::Owned(raw_name.clone()), d([("$denseRank", d([]))])));
                        post_project.push((Cow::Owned(out_name), lit_str(format!("${raw_name}"))));
                    }
                }
                AnalyticSlot::Window(WindowOp::Lag { expr, offset }) => {
                    let by = -(i64::try_from(offset)
                        .map_err(|_| DocShapeRefusal::Operator("window lag offset exceeds i64"))?);
                    win_outputs.push((
                        Cow::Owned(raw_name.clone()),
                        d([(
                            "$shift",
                            d([
                                ("output", self.agg(expr)),
                                ("by", lit_i64(by)),
                                ("default", null()),
                            ]),
                        )]),
                    ));
                    post_project.push((Cow::Owned(out_name), lit_str(format!("${raw_name}"))));
                }
                AnalyticSlot::Window(WindowOp::Lead { expr, offset }) => {
                    let by = i64::try_from(offset)
                        .map_err(|_| DocShapeRefusal::Operator("window lead offset exceeds i64"))?;
                    win_outputs.push((
                        Cow::Owned(raw_name.clone()),
                        d([(
                            "$shift",
                            d([
                                ("output", self.agg(expr)),
                                ("by", lit_i64(by)),
                                ("default", null()),
                            ]),
                        )]),
                    ));
                    post_project.push((Cow::Owned(out_name), lit_str(format!("${raw_name}"))));
                }
                AnalyticSlot::Window(WindowOp::Count(frame)) => {
                    win_outputs.push((
                        Cow::Owned(raw_name.clone()),
                        d([("$count", d([])), ("window", win_doc(frame))]),
                    ));
                    post_project.push((
                        Cow::Owned(out_name),
                        d([(
                            "$ifNull",
                            arr([lit_str(format!("${raw_name}")), lit_i64(0)]),
                        )]),
                    ));
                }
                AnalyticSlot::Window(WindowOp::Sum { expr, total, frame }) => {
                    let input = self.ty(expr);
                    if (input.kind != total && input.kind != ValueKind::Null)
                        || !matches!(
                            total,
                            ValueKind::I64
                                | ValueKind::U64
                                | ValueKind::F64
                                | ValueKind::Decimal
                                | ValueKind::Duration
                        )
                    {
                        return Err(DocShapeRefusal::Operator("sum of a non-numeric expression"));
                    }
                    let elem = self.numeric(expr);
                    win_outputs.push((
                        Cow::Owned(raw_name.clone()),
                        d([("$sum", elem), ("window", win_doc(frame))]),
                    ));
                    let raw_ref = lit_str(format!("${raw_name}"));
                    let default_zero = match total {
                        ValueKind::F64 => lit_f64(0.0),
                        _ => decimal_lit("0"),
                    };
                    let non_null = d([("$ifNull", arr([raw_ref, default_zero]))]);
                    let checked = match total {
                        ValueKind::F64 => finite(non_null, OVERFLOW_TAG),
                        ValueKind::Decimal => with_vars(
                            d([("dec_r", non_null)]),
                            check_decimal_domain(lit_bool(true)),
                        ),
                        _ => finish_sum(non_null, total),
                    };
                    post_project.push((Cow::Owned(out_name), checked));
                }
                AnalyticSlot::Window(
                    op @ (WindowOp::Min { expr, frame } | WindowOp::Max { expr, frame }),
                ) => {
                    if self.ty(expr).kind == ValueKind::Bytes {
                        self.record_bytes_order("min or max over a byte string");
                    }
                    let mop = if matches!(op, WindowOp::Max { .. }) {
                        "$max"
                    } else {
                        "$min"
                    };
                    if let Some(meta) = self.ty(expr).enum_meta() {
                        let names =
                            DocVal::Arr(meta.variants.iter().map(|v| lit_str(*v)).collect());
                        let e = self.agg(expr);
                        let ranked = cond(
                            present(e.clone()),
                            d([("$indexOfArray", arr([names.clone(), e]))]),
                            null(),
                        );
                        win_outputs.push((
                            Cow::Owned(raw_name.clone()),
                            d([(mop, ranked), ("window", win_doc(frame))]),
                        ));
                        let r_ref = lit_str(format!("${raw_name}"));
                        post_project.push((
                            Cow::Owned(out_name),
                            cond(
                                present(r_ref.clone()),
                                d([("$arrayElemAt", arr([names, r_ref]))]),
                                null(),
                            ),
                        ));
                    } else {
                        win_outputs.push((
                            Cow::Owned(raw_name.clone()),
                            d([(mop, self.agg(expr)), ("window", win_doc(frame))]),
                        ));
                        post_project.push((Cow::Owned(out_name), lit_str(format!("${raw_name}"))));
                    }
                }
                AnalyticSlot::Window(WindowOp::Avg { expr, frame }) => {
                    let elem = self.numeric(expr);
                    win_outputs.push((
                        Cow::Owned(raw_name.clone()),
                        d([("$avg", elem), ("window", win_doc(frame))]),
                    ));
                    let raw_ref = lit_str(format!("${raw_name}"));
                    post_project.push((
                        Cow::Owned(out_name),
                        cond(
                            present(raw_ref.clone()),
                            finite(d([("$toDouble", raw_ref)]), OVERFLOW_TAG),
                            null(),
                        ),
                    ));
                }
                AnalyticSlot::Window(_) => {
                    return Err(DocShapeRefusal::Operator("unsupported analytic window op"));
                }
            }
        }

        if !pre_set.is_empty() {
            out.push(d([("$set", DocVal::Doc(pre_set))]));
        }
        if !win_outputs.is_empty() {
            let mut swf_doc: Vec<(Cow<'static, str>, DocVal)> = Vec::new();
            if let Some(part) = part_expr {
                swf_doc.push((Cow::Borrowed("partitionBy"), part));
            }
            swf_doc.push((Cow::Borrowed("sortBy"), DocVal::Doc(sort_doc)));
            swf_doc.push((Cow::Borrowed("output"), DocVal::Doc(win_outputs)));
            out.push(d([("$setWindowFields", DocVal::Doc(swf_doc))]));
        }
        out.push(d([("$project", DocVal::Doc(post_project))]));
        Ok(())
    }

    fn capture_items(&self, cap: FoldCaptures) -> DocVal {
        let mut items = Vec::with_capacity(cap.fields.len() + cap.group_slots.len());
        for f in cap.fields {
            items.push((Cow::Owned(format!("f{}", f.0)), self.field(f)));
        }
        for (g, s) in cap.group_slots {
            items.push((Cow::Owned(format!("g{g}_{s}")), self.group_slot(g, s)));
        }
        d([("$push", DocVal::Doc(items))])
    }

    // Every BSON type has a nonempty name, including null and missing. The
    // nested conditions force output evaluation in order without filtering rows.
    fn check_outputs(&self, checks: &[ExprId], keep: DocVal) -> DocVal {
        checks.iter().fold(keep, |keep, &id| {
            let ty = d([("$type", self.agg(id))]);
            cond(keep, op("$ne", ty, lit_str("")), lit_bool(false))
        })
    }

    pub(crate) fn compile_aggregate_demand(
        &self,
        ops: &[AggregateOp],
        checks: &[ExprId],
        blocks: &[QueryBlock],
        out: &mut Vec<DocVal>,
    ) -> Result<(), DocShapeRefusal> {
        // A checked filter and a checked measure must advance together. Leave
        // sorts, joins and the safe prefix on the ordinary streaming path.
        let start = blocks
            .iter()
            .rposition(|b| {
                !b.semi_joins.is_empty()
                    || b.group_window.is_some()
                    || b.checked_order()
                    || matches!(b.ordering, PhysicalOrdering::By(_))
            })
            .map_or(0, |i| i + 1);
        let checked = !checks.is_empty()
            || ops.iter().any(|op| {
                op.checks_accumulator()
                    || op
                        .expr()
                        .is_some_and(|e| expression_is_fallible(self.nodes, e))
            });
        if checked
            && let Some(i) = blocks[start..]
                .iter()
                .position(|b| b.checked_filter(self.nodes))
        {
            let (prefix, tail) = blocks.split_at(start + i);
            let order = self.compile_block_slice(prefix, out)?;
            // The fold reads every row that reaches it into one group. Rows that its
            // first filter refuses before anything can raise, such as rows outside a
            // mandatory scope, are matched away ahead of the sort and the group.
            if let Some(safe) = tail[0].filter.and_then(|f| self.safe_prefix(f)) {
                out.push(d([("$match", safe)]));
            }
            if order.is_empty() {
                out.push(d([("$sort", d([("_id", lit_i32(1))]))]));
            }
            return self.compile_ordered_fold(ops, checks, tail, out);
        }
        let order = self.compile_block_slice(blocks, out)?;
        if !checks.is_empty() {
            out.push(d([(
                "$match",
                d([("$expr", self.check_outputs(checks, lit_bool(true)))]),
            )]));
        }
        let slots: Vec<GroupSlot> = ops.iter().copied().map(GroupSlot::Aggregate).collect();
        let out_names: Vec<String> = (0..ops.len()).map(|i| format!("c{i}")).collect();
        self.compile_fold_pipeline(&[], &slots, &out_names, false, &order, out)
    }

    // Preserve row order when a predicate and a measure can both fail.
    // A counter advances only for rows that reached that window. Once any
    // limit is full, no later row can enter even the first predicate.
    fn compile_ordered_fold(
        &self,
        ops: &[AggregateOp],
        checks: &[ExprId],
        blocks: &[QueryBlock],
        out: &mut Vec<DocVal>,
    ) -> Result<(), DocShapeRefusal> {
        let captures = RefCell::new(FoldCaptures::default());
        let row = Cx {
            fold: Some(&captures),
            ..*self
        };
        let mut initial: Vec<(Cow<'static, str>, DocVal)> = Vec::new();
        let mut next: Vec<(Cow<'static, str>, DocVal)> = Vec::new();
        let mut result: Vec<(Cow<'static, str>, DocVal)> = vec![(Cow::Borrowed("_id"), lit_i32(0))];
        let mut guards: Vec<(Cow<'static, str>, DocVal)> = Vec::new();
        let mut keep = lit_bool(true);
        let mut full = Vec::new();

        for (i, b) in blocks.iter().enumerate() {
            if let Some(f) = b.filter {
                keep = cond(keep, row.test(f), lit_bool(false));
            }
            let (skip, take) = match b.window {
                PhysicalWindow::Unbounded => continue,
                PhysicalWindow::Empty => {
                    keep = lit_bool(false);
                    break;
                }
                PhysicalWindow::Take(n) => (None, Some(n)),
                PhysicalWindow::Offset { skip, take } => (Some(skip), take),
            };
            let name = format!("w{i}");
            let seen = lit_str(format!("$$value.{name}"));
            let advanced = lit_str(format!("$${name}"));
            initial.push((Cow::Owned(name.clone()), lit_i64(0)));
            guards.push((
                Cow::Owned(name.clone()),
                cond(keep, op("$add", seen.clone(), lit_i64(1)), seen.clone()),
            ));
            next.push((Cow::Owned(name), advanced.clone()));
            keep = op("$gt", advanced, seen.clone());
            let consumed = if let Some(n) = skip {
                let passed = op("$subtract", seen, DocVal::Param(n));
                keep = cond(
                    keep,
                    op("$gte", passed.clone(), lit_i64(0)),
                    lit_bool(false),
                );
                passed
            } else {
                seen
            };
            if let Some(n) = take {
                full.push(op("$gte", consumed, DocVal::Param(n)));
            }
        }
        guards.push((Cow::Borrowed("keep"), row.check_outputs(checks, keep)));
        for (i, &measure) in ops.iter().enumerate() {
            let name = format!("c{i}");
            let old = lit_str(format!("$$value.{name}"));
            let answer = lit_str(format!("$__fold.{name}"));
            let (zero, step, final_value) = match measure {
                AggregateOp::Count => (
                    lit_i64(0),
                    op("$add", lit_str("$$value"), lit_i64(1)),
                    answer,
                ),
                AggregateOp::Sum { expr, total } => {
                    let (init, step) = sum_step(row.numeric(expr), total);
                    (init, step, finish_sum(answer, total))
                }
                AggregateOp::Avg { expr } if row.ty(expr).kind == ValueKind::F64 => {
                    let (init, step) = mean_step(row.numeric(expr));
                    (init, step, finish_mean(answer))
                }
                AggregateOp::Avg { expr } => {
                    let init = d([("s", decimal_lit("0")), ("c", lit_i64(0))]);
                    let advance = d([
                        ("s", op("$add", lit_str("$$value.s"), lit_str("$$v"))),
                        ("c", op("$add", lit_str("$$value.c"), lit_i64(1))),
                    ]);
                    let step = with_vars(
                        d([("v", row.numeric(expr))]),
                        cond(present(lit_str("$$v")), advance, lit_str("$$value")),
                    );
                    (
                        init,
                        step,
                        average(
                            lit_str(format!("$__fold.{name}.s")),
                            lit_str(format!("$__fold.{name}.c")),
                        ),
                    )
                }
                AggregateOp::Min { expr } | AggregateOp::Max { expr } => {
                    if row.ty(expr).kind == ValueKind::Bytes {
                        self.record_bytes_order("min or max over a byte string");
                    }
                    let cmp = if matches!(measure, AggregateOp::Max { .. }) {
                        "$gt"
                    } else {
                        "$lt"
                    };
                    let candidate = lit_str("$$v");
                    let prev = lit_str("$$value");
                    let better = cond(
                        present(prev.clone()),
                        op(cmp, candidate.clone(), prev.clone()),
                        lit_bool(true),
                    );
                    let step = with_vars(
                        d([("v", row.ranked(expr))]),
                        cond(
                            present(candidate.clone()),
                            cond(better, candidate, prev.clone()),
                            prev,
                        ),
                    );
                    let val = if let Some(meta) = row.ty(expr).enum_meta() {
                        let names =
                            DocVal::Arr(meta.variants.iter().map(|v| lit_str(*v)).collect());
                        cond(
                            present(answer.clone()),
                            d([("$arrayElemAt", arr([names, answer]))]),
                            null(),
                        )
                    } else {
                        answer
                    };
                    (null(), step, val)
                }
            };
            initial.push((Cow::Owned(name.clone()), zero));
            let update = with_vars(d([("value", old.clone())]), step);
            next.push((
                Cow::Owned(name.clone()),
                cond(lit_str("$$keep"), update, old),
            ));
            result.push((Cow::Owned(name), final_value));
        }

        let mut step = DocVal::Doc(next);
        for (name, value) in guards.into_iter().rev() {
            step = with_vars(DocVal::Doc(vec![(name, value)]), step);
        }
        if !full.is_empty() {
            step = cond(d([("$or", DocVal::Arr(full))]), lit_str("$$value"), step);
        }
        let items = self.capture_items(captures.into_inner());
        out.push(d([("$group", d([("_id", null()), ("__items", items)]))]));
        out.push(d([(
            "$project",
            d([
                ("_id", lit_i32(0)),
                ("__fold", reduce(DocVal::Doc(initial), step)),
            ]),
        )]));
        out.push(d([("$project", DocVal::Doc(result))]));
        Ok(())
    }

    fn numeric(&self, expr: ExprId) -> DocVal {
        let value = self.agg(expr);
        // Unsigned group totals and U64 arithmetic stay Decimal128 until final decoding.
        let allow_u64_decimal =
            self.ty(expr).kind == ValueKind::U64 && !matches!(self.node(expr), ExprNode::Field(_));
        if self.ty(expr).kind == ValueKind::U64
            && matches!(self.node(expr), ExprNode::GroupSlot { .. })
        {
            to_decimal(value)
        } else {
            numeric(value, self.ty(expr), allow_u64_decimal)
        }
    }

    fn compile_fold_pipeline(
        &self,
        keys: &[ExprId],
        slots: &[GroupSlot],
        out_names: &[String],
        keep_id: bool,
        order: &[SortSpec],
        out: &mut Vec<DocVal>,
    ) -> Result<(), DocShapeRefusal> {
        let mut needs_push_reduce = false;

        for slot in slots {
            if let GroupSlot::Aggregate(agg) = *slot {
                match agg {
                    AggregateOp::Count => {}
                    AggregateOp::Min { expr } | AggregateOp::Max { expr } => {
                        if self.ty(expr).kind == ValueKind::Bytes {
                            self.record_bytes_order("min or max over a byte string");
                        }
                    }
                    AggregateOp::Sum { expr, total } => {
                        let input = self.ty(expr);
                        if (input.kind != total && input.kind != ValueKind::Null)
                            || !matches!(
                                total,
                                ValueKind::I64
                                    | ValueKind::U64
                                    | ValueKind::F64
                                    | ValueKind::Decimal
                                    | ValueKind::Duration
                            )
                        {
                            return Err(DocShapeRefusal::Operator(
                                "sum of a non-numeric expression",
                            ));
                        }
                        if expression_is_fallible(self.nodes, expr)
                            || matches!(total, ValueKind::F64 | ValueKind::Decimal)
                        {
                            needs_push_reduce = true;
                        }
                    }
                    AggregateOp::Avg { expr } => {
                        let input = self.ty(expr);
                        if !matches!(
                            input.kind,
                            ValueKind::I64
                                | ValueKind::U64
                                | ValueKind::F64
                                | ValueKind::Decimal
                                | ValueKind::Null
                        ) {
                            return Err(DocShapeRefusal::Operator(
                                "avg of a non-numeric expression",
                            ));
                        }
                        if input.kind == ValueKind::F64 {
                            needs_push_reduce = true;
                        }
                    }
                }
            }
        }

        if needs_push_reduce && order.is_empty() {
            out.push(d([("$sort", d([("_id", lit_i32(1))]))]));
        }

        let group_id = if keys.is_empty() {
            null()
        } else {
            let gk_doc: Vec<(Cow<'static, str>, DocVal)> = keys
                .iter()
                .enumerate()
                .map(|(ki, &ke)| (Cow::Owned(format!("k{ki}")), self.group_key_expr(ke)))
                .collect();
            DocVal::Doc(gk_doc)
        };

        let captures = RefCell::new(FoldCaptures::default());
        let folded = Cx {
            schema: self.schema,
            nodes: self.nodes,
            strip_left_prefix: self.strip_left_prefix,
            fold: Some(&captures),
            semi_join_left: None,
            bytes_order_op: self.bytes_order_op,
            syn: self.syn,
            dialect: self.dialect,
            array_depth: 0,
        };

        let mut group_doc: Vec<(Cow<'static, str>, DocVal)> =
            vec![(Cow::Borrowed("_id"), group_id)];
        let mut post_project: Vec<(Cow<'static, str>, DocVal)> = vec![(
            Cow::Borrowed("_id"),
            if keep_id { lit_i32(1) } else { lit_i32(0) },
        )];

        for (i, (&slot, out_name)) in slots.iter().zip(out_names).enumerate() {
            let answer = match slot {
                GroupSlot::Key(ki) => lit_str(format!("$_id.k{ki}")),
                GroupSlot::Aggregate(AggregateOp::Count) => {
                    let acc = format!("__a{i}");
                    group_doc.push((Cow::Owned(acc.clone()), d([("$sum", lit_i64(1))])));
                    lit_str(format!("${acc}"))
                }
                GroupSlot::Aggregate(AggregateOp::Min { expr })
                | GroupSlot::Aggregate(AggregateOp::Max { expr }) => {
                    let is_max = matches!(slot, GroupSlot::Aggregate(AggregateOp::Max { .. }));
                    let mop = if is_max { "$max" } else { "$min" };
                    let acc = format!("__a{i}");
                    if let Some(meta) = self.ty(expr).enum_meta() {
                        let names =
                            DocVal::Arr(meta.variants.iter().map(|v| lit_str(*v)).collect());
                        let e = self.agg(expr);
                        let ranked = cond(
                            present(e.clone()),
                            d([("$indexOfArray", arr([names.clone(), e]))]),
                            null(),
                        );
                        group_doc.push((Cow::Owned(acc.clone()), d([(mop, ranked)])));
                        let r_ref = lit_str(format!("${acc}"));
                        cond(
                            present(r_ref.clone()),
                            d([("$arrayElemAt", arr([names, r_ref]))]),
                            null(),
                        )
                    } else {
                        group_doc.push((Cow::Owned(acc.clone()), d([(mop, self.agg(expr))])));
                        lit_str(format!("${acc}"))
                    }
                }
                GroupSlot::Aggregate(AggregateOp::Sum { expr, total }) => {
                    if expression_is_fallible(self.nodes, expr)
                        || matches!(total, ValueKind::F64 | ValueKind::Decimal)
                    {
                        let element = folded.numeric(expr);
                        let (zero, step) = sum_step(element, total);
                        finish_sum(reduce(zero, step), total)
                    } else {
                        // Infallible `I64` and `U64` use associative Decimal128 `$sum` and check
                        // `[i64::MIN, i64::MAX]` / `[0, u64::MAX]` at completion.
                        let n_acc = format!("__n{i}");
                        group_doc
                            .push((Cow::Owned(n_acc.clone()), d([("$sum", self.numeric(expr))])));
                        finish_sum(lit_str(format!("${n_acc}")), total)
                    }
                }
                GroupSlot::Aggregate(AggregateOp::Avg { expr }) => {
                    let input = self.ty(expr);
                    if input.kind == ValueKind::F64 {
                        let (zero, step) = mean_step(folded.numeric(expr));
                        finish_mean(reduce(zero, step))
                    } else {
                        // Evaluate checked selectors before the same wide sum as a direct field.
                        let s_acc = format!("__as{i}");
                        let c_acc = format!("__ac{i}");
                        let validated = self.numeric(expr);
                        group_doc
                            .push((Cow::Owned(s_acc.clone()), d([("$sum", validated.clone())])));
                        group_doc.push((
                            Cow::Owned(c_acc.clone()),
                            d([("$sum", cond(present(validated), lit_i64(1), lit_i64(0)))]),
                        ));
                        average(lit_str(format!("${s_acc}")), lit_str(format!("${c_acc}")))
                    }
                }
            };
            post_project.push((Cow::Owned(out_name.clone()), answer));
        }

        if needs_push_reduce {
            group_doc.push((
                Cow::Borrowed("__items"),
                self.capture_items(captures.into_inner()),
            ));
        }

        out.push(d([("$group", DocVal::Doc(group_doc))]));
        out.push(d([("$project", DocVal::Doc(post_project))]));
        Ok(())
    }

    pub(super) fn group_key_expr(&self, id: ExprId) -> DocVal {
        let base = self.null_or(id);
        if self.ty(id).kind == ValueKind::F64 {
            // Normalize `-0.0` to `0.0` so both collapse into one float key.
            cond(op("$eq", base.clone(), lit_f64(0.0)), lit_f64(0.0), base)
        } else {
            base
        }
    }

    /// The full frame consumes every input before emitting a row. Evaluate sort keys
    /// inside the envelope, then restore order explicitly after the window.
    pub(super) fn counted_rows(&self, row: DocVal, order: &[SortSpec], out: &mut Vec<DocVal>) {
        let (keys, ordering) = self.sort_fields(order, true);
        let mut envelope = vec![
            (Cow::Borrowed(COUNTED_ROW_FIELD), row),
            (Cow::Borrowed("_id"), lit_str("$_id")),
        ];
        envelope.extend(keys);
        out.push(d([("$replaceWith", DocVal::Doc(envelope))]));
        let window = d([(
            "documents",
            arr([lit_str("unbounded"), lit_str("unbounded")]),
        )]);
        let total = d([("$count", d([])), ("window", window)]);
        out.push(d([(
            "$setWindowFields",
            d([("output", d([(COUNTED_TOTAL_FIELD, total)]))]),
        )]));
        out.push(d([("$sort", DocVal::Doc(ordering))]));
    }

    pub(crate) fn counted_projection(
        &self,
        last_group: Option<&GroupSegment>,
        shape: &ProjectionShape,
        order: &[SortSpec],
        out: &mut Vec<DocVal>,
    ) -> Option<usize> {
        let (row, projected) = match shape {
            ProjectionShape::AllEntityColumns => {
                if let Some(last_seg) = last_group {
                    let g = last_seg.generation();
                    let width = last_seg.slot_count();
                    let doc_fields: Vec<(Cow<'static, str>, DocVal)> = (0..width)
                        .map(|i| {
                            (
                                Cow::Owned(format!("c{i}")),
                                lit_str(format!("${}g{g}_{i}", self.syn)),
                            )
                        })
                        .collect();
                    (DocVal::Doc(doc_fields), Some(width))
                } else {
                    (
                        d([(
                            "$unsetField",
                            d([("field", lit_str("_id")), ("input", lit_str("$$ROOT"))]),
                        )]),
                        None,
                    )
                }
            }
            ProjectionShape::Exprs(es) => (
                DocVal::Doc(self.projected_fields(es).collect()),
                Some(es.len()),
            ),
        };
        self.counted_rows(row, order, out);
        out.push(d([(
            "$project",
            d([
                ("_id", lit_i32(0)),
                (COUNTED_ROW_FIELD, lit_i32(1)),
                (COUNTED_TOTAL_FIELD, lit_i32(1)),
            ]),
        )]));
        projected
    }
}
