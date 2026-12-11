//! Server-side checked sums. A signed integer fold must check every prefix, including a
//! prefix whose overflow would be hidden by subsequent negative values.
use super::*;
use mongodb::error::ErrorKind;
use std::cell::RefCell;
use std::collections::BTreeSet;

const OVERFLOW: &str = "linqr.sum.overflow:";
const ZERO_DIVISOR: &str = "linqr.sum.zero-divisor:";
const NON_FINITE: &str = "linqr.sum.non-finite:";

fn op(name: &str, left: Tpl, right: Tpl) -> Tpl {
    d([(name, arr([left, right]))])
}
fn cond(test: Tpl, yes: Tpl, no: Tpl) -> Tpl {
    d([("$cond", arr([test, yes, no]))])
}
fn decimal(x: Tpl) -> Tpl {
    d([("$toDecimal", x)])
}
fn max_unsigned() -> Tpl {
    decimal(lit("18446744073709551615"))
}
fn between(x: Tpl, lo: Tpl, hi: Tpl) -> Tpl {
    op("$and", op("$gte", x.clone(), lo), op("$lte", x, hi))
}

// The failing conversion is evaluated only on the selected branch. Its argument depends on
// the document so the server cannot fold it during optimization of an unselected branch.
fn fail(tag: &str) -> Tpl {
    d([(
        "$toLong",
        op("$concat", lit(tag), d([("$type", lit("$_id"))])),
    )])
}
fn checked_long(x: Tpl) -> Tpl {
    d([(
        "$convert",
        d([
            ("input", x),
            ("to", lit("long")),
            ("onError", fail(OVERFLOW)),
        ]),
    )])
}

pub(super) fn arithmetic(kind: ArithOp, a: Tpl, b: Tpl) -> Tpl {
    let (l, r) = (lit("$$l"), lit("$$r"));
    let body = match kind {
        ArithOp::Add => checked_long(op("$add", l, r)),
        ArithOp::Sub => checked_long(op("$subtract", l, r)),
        ArithOp::Mul => checked_long(op("$multiply", l, r)),
        ArithOp::Div => cond(
            op("$eq", r.clone(), lit(0)),
            fail(ZERO_DIVISOR),
            checked_long(op("$divide", l, r)),
        ),
    };
    d([(
        "$let",
        d([
            ("vars", d([("l", decimal(a)), ("r", decimal(b))])),
            ("in", body),
        ]),
    )])
}

fn finite(x: Tpl, tag: &str) -> Tpl {
    cond(
        between(x.clone(), lit(-f64::MAX), lit(f64::MAX)),
        x,
        fail(tag),
    )
}

// Validate the typed column before it reaches a MongoDB accumulator. Native $sum silently
// skips strings and missing fields, and only a nullable LinqR column may skip a missing value.
fn numeric(x: Tpl, ty: ValueType) -> Tpl {
    let v = lit("$$v");
    let bson_type = d([("$type", v.clone())]);
    let integral = op("$in", bson_type.clone(), arr([lit("int"), lit("long")]));
    let (valid, value) = match ty.kind {
        ValueKind::F64 => (
            op("$eq", bson_type.clone(), lit("double")),
            finite(v.clone(), NON_FINITE),
        ),
        ValueKind::U64 => (
            op("$and", integral, op("$gte", v.clone(), lit(0))),
            decimal(v.clone()),
        ),
        _ => (integral, decimal(v.clone())),
    };
    let invalid = fail("linqr.sum.invalid-column:");
    let otherwise = if ty.nullable {
        cond(
            op("$in", bson_type, arr([lit("null"), lit("missing")])),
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

impl Cx<'_> {
    fn sum_group(&self, mut totals: Vec<(String, Tpl)>, out: &mut Vec<Tpl>) {
        totals.push(("_id".to_owned(), null()));
        if matches!(self.tpl.demand, TerminalDemand::Summary { .. }) {
            totals.push(("count".to_owned(), d([("$sum", lit(1i64))])));
        }
        out.push(d([("$group", Tpl::Doc(totals))]));
    }

    fn sum_projection(&self, answer: Tpl, out: &mut Vec<Tpl>) {
        let mut fields = vec![("_id".to_owned(), lit(0)), ("n".to_owned(), answer)];
        if matches!(self.tpl.demand, TerminalDemand::Summary { .. }) {
            fields.push(("count".to_owned(), lit(1)));
        }
        out.push(d([("$project", Tpl::Doc(fields))]));
    }

    pub(super) fn sum_pipeline(
        &self,
        expr: ExprId,
        total: ValueKind,
        order: &[SortSpec],
        out: &mut Vec<Tpl>,
    ) -> Result<(), MongoRefusal> {
        let input = self.tpl.ty(expr);
        let ty = ValueType::of(total, input.nullable);
        if (input.kind != total && input.kind != ValueKind::Null)
            || !matches!(total, ValueKind::I64 | ValueKind::U64 | ValueKind::F64)
        {
            return Err(MongoRefusal::Operator("sum of a non-numeric expression"));
        }
        if expression_is_fallible(&self.tpl.nodes, expr) || ty.kind == ValueKind::F64 {
            self.ordered_sum(expr, ty, order, out);
            return Ok(());
        }

        let mut projection = vec![("v".to_owned(), numeric(self.agg(expr), ty))];
        let mut totals = vec![("n".to_owned(), d([("$sum", lit("$v"))]))];
        let answer = match ty.kind {
            ValueKind::I64 => {
                // Re-establish the effective order inside the window, including the adapter's
                // deterministic _id tie breaker. A project isolates scratch names from user fields.
                let mut sort = Vec::new();
                for (i, key) in order.iter().enumerate() {
                    let name = format!("k{i}");
                    projection.push((name.clone(), self.ranked(key.expr)));
                    sort.push((name, lit(if key.dir == SortDir::Asc { 1 } else { -1 })));
                }
                sort.push(("_id".to_owned(), lit(1)));
                out.push(d([("$project", Tpl::Doc(projection))]));
                let prefix = d([
                    ("$sum", lit("$v")),
                    (
                        "window",
                        d([("documents", arr([lit("unbounded"), lit("current")]))]),
                    ),
                ]);
                out.push(d([(
                    "$setWindowFields",
                    d([
                        ("sortBy", Tpl::Doc(sort)),
                        ("output", d([("prefix", prefix)])),
                    ]),
                )]));
                totals.push(("lo".to_owned(), d([("$min", lit("$prefix"))])));
                totals.push(("hi".to_owned(), d([("$max", lit("$prefix"))])));
                let fits = op(
                    "$and",
                    op("$gte", lit("$lo"), lit(i64::MIN)),
                    op("$lte", lit("$hi"), lit(i64::MAX)),
                );
                cond(fits, d([("$toLong", lit("$n"))]), fail(OVERFLOW))
            }
            _ => {
                out.push(d([("$project", Tpl::Doc(projection))]));
                // Non-negative inputs cannot cancel an overflowing prefix. Decimal128 can
                // exactly represent every in-range u64, including values above BSON Long's max.
                cond(
                    op("$lte", lit("$n"), max_unsigned()),
                    d([("$toString", lit("$n"))]),
                    fail(OVERFLOW),
                )
            }
        };
        self.sum_group(totals, out);
        self.sum_projection(answer, out);
        Ok(())
    }

    // MongoDB's double $sum uses compensated arithmetic. A left-to-right $reduce preserves
    // Rust rounding and the first error of an expression/accumulator. Buffer only column
    // values used by the selector. This path is subject to the server's $push memory limit.
    fn ordered_sum(&self, expr: ExprId, ty: ValueType, order: &[SortSpec], out: &mut Vec<Tpl>) {
        if order.is_empty() {
            out.push(d([("$sort", d([("_id", lit(1))]))]));
        }
        let fields = RefCell::new(BTreeSet::new());
        let folded = Cx {
            tpl: self.tpl,
            fold_fields: Some(&fields),
        };
        let element = numeric(folded.agg(expr), ty);
        let item = Tpl::Doc(
            fields
                .into_inner()
                .into_iter()
                .map(|f| (format!("f{}", f.0), self.field(f)))
                .collect(),
        );
        self.sum_group(vec![("items".to_owned(), d([("$push", item)]))], out);
        let current = lit("$$value");
        let next = op("$add", current.clone(), lit("$$element"));
        let (zero, add) = match ty.kind {
            ValueKind::F64 => (lit(0.0), finite(next, OVERFLOW)),
            ValueKind::I64 => (lit(0i64), checked_long(next)),
            _ => (
                decimal(lit(0)),
                cond(
                    op("$lte", next.clone(), max_unsigned()),
                    next,
                    fail(OVERFLOW),
                ),
            ),
        };
        let step = d([(
            "$let",
            d([
                ("vars", d([("element", element)])),
                (
                    "in",
                    cond(op("$eq", lit("$$element"), null()), current, add),
                ),
            ]),
        )]);
        let fold = d([(
            "$reduce",
            d([
                ("input", lit("$items")),
                ("initialValue", zero),
                ("in", step),
            ]),
        )]);
        let answer = if ty.kind == ValueKind::U64 {
            d([("$toString", fold)])
        } else {
            fold
        };
        self.sum_projection(answer, out);
    }
}

fn sum_error(error: mongodb::error::Error) -> StorageError {
    if let ErrorKind::Command(command) = error.kind.as_ref() {
        if command.code == 241 {
            for (tag, cause) in [
                (OVERFLOW, EvalError::ArithmeticOverflow),
                (ZERO_DIVISOR, EvalError::DivisionByZero),
                (NON_FINITE, EvalError::NonFiniteFloat),
            ] {
                if command.message.contains(tag) {
                    return cause.into();
                }
            }
        }
    }
    StorageError::engine(error)
}

impl<T: MongoEntity> MongoCollection<T> {
    /// Executes the scalar pipeline. Empty input has no group and yields the typed zero.
    pub fn exec_sum(&self, art: &MongoArtifact, params: &[Scalar]) -> Result<Scalar, StorageError> {
        let [ty] = art.outputs.as_slice() else {
            return Err(engine("expected one sum output"));
        };
        read_sum(&self.coll, art.bind(params)?, ty.kind, self.simple_collation)
    }

    /// Executes one aggregation producing a count and checked sum.
    pub fn exec_summary(&self, art: &MongoArtifact, params: &[Scalar]) -> Result<(u64, Scalar), StorageError> {
        decode_summary(art, read_measure(&self.coll, art.bind(params)?, self.simple_collation)?.as_ref())
    }
}

pub(super) async fn async_sum(
    coll: &mongodb::Collection<Document>,
    art: &MongoArtifact,
    params: &[Scalar],
    use_simple_collation: bool,
) -> Result<Scalar, StorageError> {
    let [ty] = art.outputs.as_slice() else {
        return Err(engine("expected one sum output"));
    };
    let mut aggregate = coll.aggregate(art.bind(params)?);
    if use_simple_collation {
        aggregate = aggregate.collation(simple_collation());
    }
    let mut cursor = aggregate.await.map_err(sum_error)?;
    if cursor.advance().await.map_err(sum_error)? {
        let result = cursor.deserialize_current().map_err(sum_error)?;
        decode_sum(Some(&result), ty.kind)
    } else {
        decode_sum(None, ty.kind)
    }
}

pub(super) async fn async_summary(
    coll: &mongodb::Collection<Document>,
    art: &MongoArtifact,
    params: &[Scalar],
    use_simple_collation: bool,
) -> Result<(u64, Scalar), StorageError> {
    let mut aggregate = coll.aggregate(art.bind(params)?);
    if use_simple_collation {
        aggregate = aggregate.collation(simple_collation());
    }
    let mut cursor = aggregate.await.map_err(sum_error)?;
    if cursor.advance().await.map_err(sum_error)? {
        let result = cursor.deserialize_current().map_err(sum_error)?;
        decode_summary(art, Some(&result))
    } else {
        decode_summary(art, None)
    }
}

fn decode_summary(art: &MongoArtifact, result: Option<&Document>) -> Result<(u64, Scalar), StorageError> {
    let [count_ty, sum_ty] = art.outputs.as_slice() else {
        return Err(engine("expected two summary outputs"));
    };
    if *count_ty != ValueType::of(ValueKind::U64, false) {
        return Err(engine("expected an unsigned summary count"));
    }
    let count = match result.map(|row| row.get("count")) {
        None => 0,
        Some(Some(Bson::Int64(n))) => u64::try_from(*n).map_err(engine)?,
        _ => return Err(engine("unexpected summary count")),
    };
    Ok((count, decode_sum(result, sum_ty.kind)?))

}

pub(super) fn read_sum(
    coll: &mongodb::sync::Collection<Document>,
    pipeline: Vec<Document>,
    kind: ValueKind,
    use_simple_collation: bool,
) -> Result<Scalar, StorageError> {
    decode_sum(read_measure(coll, pipeline, use_simple_collation)?.as_ref(), kind)
}

fn read_measure(
    coll: &mongodb::sync::Collection<Document>,
    pipeline: Vec<Document>,
    use_simple_collation: bool,
) -> Result<Option<Document>, StorageError> {
    off_runtime(|| {
        let mut aggregate = coll.aggregate(pipeline);
        if use_simple_collation {
            aggregate = aggregate.collation(simple_collation());
        }
        aggregate
            .run()
            .map_err(sum_error)?
            .next()
            .transpose()
            .map_err(sum_error)
    })
}

fn decode_sum(result: Option<&Document>, kind: ValueKind) -> Result<Scalar, StorageError> {
    match (kind, result.map(|r| r.get("n"))) {
        (ValueKind::I64, None) => Ok(Scalar::I64(0)),
        (ValueKind::U64, None) => Ok(Scalar::U64(0)),
        (ValueKind::F64, None) => Ok(Scalar::F64(Real(0.0))),
        (ValueKind::I64, Some(Some(Bson::Int64(n)))) => Ok(Scalar::I64(*n)),
        (ValueKind::U64, Some(Some(Bson::String(n)))) => {
            n.parse::<u64>().map(Scalar::U64).map_err(engine)
        }
        (ValueKind::F64, Some(Some(Bson::Double(n)))) if n.is_finite() => Ok(Scalar::F64(Real(*n))),
        _ => Err(engine("unexpected checked sum result")),
    }
}
