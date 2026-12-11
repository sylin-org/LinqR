//! Server-side `$group` and whole-query `TerminalDemand::Aggregate` pipelines for MongoDB.
//!
//! Preserves checked 64-bit integer prefix overflow (`$setWindowFields` with `partitionBy` for
//! infallible `I64` sums; `$push` + `$reduce` for fallible/`F64` sums and overflow-safe `F64`
//! `Avg`), declaration-order enum ranking/unranking for `Min`/`Max`, and `Bytes` order refusals.
use super::*;
use mongodb::error::ErrorKind;
use std::cell::RefCell;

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

fn build_reduce_sum(element: Tpl, total: ValueKind) -> Tpl {
    let current = lit("$$value");
    let next = op("$add", current.clone(), lit("$$element"));
    let (zero, add) = match total {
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
            ("input", lit("$__items")),
            ("initialValue", zero),
            ("in", step),
        ]),
    )]);
    if total == ValueKind::U64 {
        d([("$toString", fold)])
    } else {
        fold
    }
}

fn build_reduce_avg(element: Tpl) -> Tpl {
    let init = d([
        ("c", lit(0i64)),
        ("s", lit(0.0)),
        ("r", lit(false)),
        ("m", lit(0.0)),
    ]);
    let val = lit("$$value");
    let elem = lit("$$element");
    let c_next = op("$add", lit("$$value.c"), lit(1i64));
    let n_f64 = d([("$toDouble", c_next.clone())]);
    let s_try = op("$add", lit("$$value.s"), elem.clone());
    let s_fits = between(s_try.clone(), lit(-f64::MAX), lit(f64::MAX));
    let update_running = |prev_mean: Tpl| {
        d([
            ("c", c_next.clone()),
            ("s", lit("$$value.s")),
            ("r", lit(true)),
            (
                "m",
                op(
                    "$add",
                    prev_mean.clone(),
                    op("$divide", op("$subtract", elem.clone(), prev_mean), n_f64.clone()),
                ),
            ),
        ])
    };
    let fallback_prev_mean = cond(
        op("$gt", lit("$$value.c"), lit(0i64)),
        op("$divide", lit("$$value.s"), d([("$toDouble", lit("$$value.c"))])),
        lit(0.0),
    );
    let step_non_null = cond(
        lit("$$value.r"),
        update_running(lit("$$value.m")),
        cond(
            s_fits,
            d([
                ("c", c_next.clone()),
                ("s", s_try),
                ("r", lit(false)),
                ("m", lit(0.0)),
            ]),
            update_running(fallback_prev_mean),
        ),
    );
    let step = d([(
        "$let",
        d([
            ("vars", d([("element", element)])),
            (
                "in",
                cond(op("$eq", lit("$$element"), null()), val, step_non_null),
            ),
        ]),
    )]);
    let reduced = d([(
        "$reduce",
        d([
            ("input", lit("$__items")),
            ("initialValue", init),
            ("in", step),
        ]),
    )]);
    d([(
        "$let",
        d([
            ("vars", d([("st", reduced)])),
            (
                "in",
                cond(
                    op("$eq", lit("$$st.c"), lit(0i64)),
                    null(),
                    cond(
                        lit("$$st.r"),
                        lit("$$st.m"),
                        op("$divide", lit("$$st.s"), d([("$toDouble", lit("$$st.c"))])),
                    ),
                ),
            ),
        ]),
    )])
}

impl Cx<'_> {
    pub(super) fn compile_group_stage(
        &self,
        spec: &GroupSpec,
        order: &[SortSpec],
        out: &mut Vec<Tpl>,
    ) -> Result<(), MongoRefusal> {
        let out_names: Vec<String> = (0..spec.slots.len())
            .map(|i| format!("__g{}_{i}", spec.generation))
            .collect();
        self.compile_fold_pipeline(&spec.keys, &spec.slots, &out_names, true, order, out)
    }

    pub(super) fn compile_aggregate_demand(
        &self,
        ops: &[AggregateOp],
        order: &[SortSpec],
        out: &mut Vec<Tpl>,
    ) -> Result<(), MongoRefusal> {
        let slots: Vec<GroupSlot> = ops.iter().copied().map(GroupSlot::Aggregate).collect();
        let out_names: Vec<String> = (0..ops.len()).map(|i| format!("c{i}")).collect();
        self.compile_fold_pipeline(&[], &slots, &out_names, false, order, out)
    }

    fn compile_fold_pipeline(
        &self,
        keys: &[ExprId],
        slots: &[GroupSlot],
        out_names: &[String],
        keep_id: bool,
        order: &[SortSpec],
        out: &mut Vec<Tpl>,
    ) -> Result<(), MongoRefusal> {
        // 1. Validate every aggregate operation up front.
        let mut needs_window_i64 = Vec::new();
        let mut needs_push_reduce = false;
        for (i, slot) in slots.iter().enumerate() {
            if let GroupSlot::Aggregate(agg) = *slot {
                match agg {
                    AggregateOp::Count => {}
                    AggregateOp::Min { expr } | AggregateOp::Max { expr } => {
                        if self.tpl.ty(expr).kind == ValueKind::Bytes {
                            return Err(MongoRefusal::Operator("min or max over a byte string"));
                        }
                    }
                    AggregateOp::Sum { expr, total } => {
                        let input = self.tpl.ty(expr);
                        if (input.kind != total && input.kind != ValueKind::Null)
                            || !matches!(total, ValueKind::I64 | ValueKind::U64 | ValueKind::F64)
                        {
                            return Err(MongoRefusal::Operator("sum of a non-numeric expression"));
                        }
                        if expression_is_fallible(&self.tpl.nodes, expr) || total == ValueKind::F64 {
                            needs_push_reduce = true;
                        } else if total == ValueKind::I64 {
                            needs_window_i64.push((i, expr, ValueType::of(total, input.nullable)));
                        }
                    }
                    AggregateOp::Avg { expr } => {
                        let input = self.tpl.ty(expr);
                        if !matches!(
                            input.kind,
                            ValueKind::I64 | ValueKind::U64 | ValueKind::F64 | ValueKind::Null
                        ) {
                            return Err(MongoRefusal::Operator("avg of a non-numeric expression"));
                        }
                        if expression_is_fallible(&self.tpl.nodes, expr)
                            || input.kind == ValueKind::F64
                        {
                            needs_push_reduce = true;
                        }
                    }
                }
            }
        }

        // 2. If any slot uses `$push` + `$reduce` and no explicit sort order was established,
        //    anchor document arrival order by `_id` before `$group`.
        if needs_push_reduce && order.is_empty() {
            out.push(d([("$sort", d([("_id", lit(1))]))]));
        }

        // 3. If any slot uses `$setWindowFields` for non-buffering prefix-checked `I64` sums,
        //    attach `__gk` (when grouped), `__sk_*` sort keys, and `__wv_*` validated decimals,
        //    run `$setWindowFields`, and keep the rest of the document via `$addFields` so other
        //    measures and `$push` captures still see every original field!
        if !needs_window_i64.is_empty() {
            let mut add_fields = Vec::new();
            if !keys.is_empty() {
                let gk_doc: Vec<(String, Tpl)> = keys
                    .iter()
                    .enumerate()
                    .map(|(ki, &ke)| (format!("k{ki}"), self.group_key_expr(ke)))
                    .collect();
                add_fields.push(("__gk".to_owned(), Tpl::Doc(gk_doc)));
            }
            let mut win_sort = Vec::new();
            for (si, sk) in order.iter().enumerate() {
                let sname = format!("__sk{si}");
                add_fields.push((sname.clone(), self.ranked(sk.expr)));
                win_sort.push((sname, lit(if sk.dir == SortDir::Asc { 1 } else { -1 })));
            }
            win_sort.push(("_id".to_owned(), lit(1)));
            let mut win_outputs = Vec::new();
            for &(slot_i, expr, ty) in &needs_window_i64 {
                let vname = format!("__wv{slot_i}");
                let pname = format!("__wp{slot_i}");
                add_fields.push((vname.clone(), numeric(self.agg(expr), ty)));
                win_outputs.push((
                    pname,
                    d([
                        ("$sum", lit(format!("${vname}"))),
                        (
                            "window",
                            d([("documents", arr([lit("unbounded"), lit("current")]))]),
                        ),
                    ]),
                ));
            }
            out.push(d([("$addFields", Tpl::Doc(add_fields))]));
            let mut win_spec = Vec::new();
            if !keys.is_empty() {
                win_spec.push(("partitionBy".to_owned(), lit("$__gk")));
            }
            win_spec.push(("sortBy".to_owned(), Tpl::Doc(win_sort)));
            win_spec.push(("output".to_owned(), Tpl::Doc(win_outputs)));
            out.push(d([("$setWindowFields", Tpl::Doc(win_spec))]));
        }

        // 4. Build the `$group` stage and post-group `$project` expressions.
        let group_id = if keys.is_empty() {
            null()
        } else if !needs_window_i64.is_empty() {
            lit("$__gk")
        } else {
            let gk_doc: Vec<(String, Tpl)> = keys
                .iter()
                .enumerate()
                .map(|(ki, &ke)| (format!("k{ki}"), self.group_key_expr(ke)))
                .collect();
            Tpl::Doc(gk_doc)
        };

        let captures = RefCell::new(FoldCaptures::default());
        let folded = Cx {
            tpl: self.tpl,
            fold: Some(&captures),
        };

        let mut group_doc: Vec<(String, Tpl)> = vec![("_id".to_owned(), group_id)];
        let mut post_project: Vec<(String, Tpl)> = vec![(
            "_id".to_owned(),
            if keep_id { lit(1) } else { lit(0) },
        )];

        for (i, (&slot, out_name)) in slots.iter().zip(out_names).enumerate() {
            let answer = match slot {
                GroupSlot::Key(ki) => lit(format!("$_id.k{ki}")),
                GroupSlot::Aggregate(AggregateOp::Count) => {
                    let acc = format!("__a{i}");
                    group_doc.push((acc.clone(), d([("$sum", lit(1i64))])));
                    lit(format!("${acc}"))
                }
                GroupSlot::Aggregate(AggregateOp::Min { expr })
                | GroupSlot::Aggregate(AggregateOp::Max { expr }) => {
                    let is_max = matches!(slot, GroupSlot::Aggregate(AggregateOp::Max { .. }));
                    let mop = if is_max { "$max" } else { "$min" };
                    let acc = format!("__a{i}");
                    if let Some(meta) = self.tpl.ty(expr).enum_meta() {
                        let names = Bson::Array(
                            meta.variants
                                .iter()
                                .map(|v| Bson::String((*v).to_owned()))
                                .collect(),
                        );
                        let e = self.agg(expr);
                        let ranked = cond(
                            present(e.clone()),
                            d([("$indexOfArray", arr([Tpl::Lit(names.clone()), e]))]),
                            null(),
                        );
                        group_doc.push((acc.clone(), d([(mop, ranked)])));
                        let r_ref = lit(format!("${acc}"));
                        cond(
                            present(r_ref.clone()),
                            d([("$arrayElemAt", arr([Tpl::Lit(names), r_ref]))]),
                            null(),
                        )
                    } else {
                        group_doc.push((acc.clone(), d([(mop, self.agg(expr))])));
                        lit(format!("${acc}"))
                    }
                }
                GroupSlot::Aggregate(AggregateOp::Sum { expr, total }) => {
                    let input = self.tpl.ty(expr);
                    let ty = ValueType::of(total, input.nullable);
                    if expression_is_fallible(&self.tpl.nodes, expr) || total == ValueKind::F64 {
                        let element = numeric(folded.agg(expr), ty);
                        build_reduce_sum(element, total)
                    } else if total == ValueKind::I64 {
                        let vref = lit(format!("$__wv{i}"));
                        let pref = lit(format!("$__wp{i}"));
                        let n_acc = format!("__n{i}");
                        let lo_acc = format!("__lo{i}");
                        let hi_acc = format!("__hi{i}");
                        group_doc.push((n_acc.clone(), d([("$sum", vref)])));
                        group_doc.push((lo_acc.clone(), d([("$min", pref.clone())])));
                        group_doc.push((hi_acc.clone(), d([("$max", pref)])));
                        let fits = op(
                            "$and",
                            op("$gte", lit(format!("${lo_acc}")), lit(i64::MIN)),
                            op("$lte", lit(format!("${hi_acc}")), lit(i64::MAX)),
                        );
                        cond(
                            fits,
                            d([("$toLong", lit(format!("${n_acc}")))]),
                            fail(OVERFLOW),
                        )
                    } else {
                        // Infallible `U64` via Decimal128 `$sum`
                        let n_acc = format!("__n{i}");
                        group_doc.push((n_acc.clone(), d([("$sum", numeric(self.agg(expr), ty))])));
                        let nref = lit(format!("${n_acc}"));
                        cond(
                            op("$lte", nref.clone(), max_unsigned()),
                            d([("$toString", nref)]),
                            fail(OVERFLOW),
                        )
                    }
                }
                GroupSlot::Aggregate(AggregateOp::Avg { expr }) => {
                    let input = self.tpl.ty(expr);
                    if expression_is_fallible(&self.tpl.nodes, expr)
                        || input.kind == ValueKind::F64
                    {
                        let ty = ValueType::of(ValueKind::F64, input.nullable);
                        let element = numeric(folded.agg(expr), ty);
                        build_reduce_avg(element)
                    } else {
                        // Infallible integer `Avg` via exact Decimal128 `$sum` + non-null count
                        let s_acc = format!("__as{i}");
                        let c_acc = format!("__ac{i}");
                        let validated = numeric(self.agg(expr), input);
                        group_doc.push((s_acc.clone(), d([("$sum", validated.clone())])));
                        group_doc.push((
                            c_acc.clone(),
                            d([(
                                "$sum",
                                cond(present(validated), lit(1i64), lit(0i64)),
                            )]),
                        ));
                        let cref = lit(format!("${c_acc}"));
                        let sref = lit(format!("${s_acc}"));
                        cond(
                            op("$eq", cref.clone(), lit(0i64)),
                            null(),
                            op(
                                "$divide",
                                d([("$toDouble", sref)]),
                                d([("$toDouble", cref)]),
                            ),
                        )
                    }
                }
            };
            post_project.push((out_name.clone(), answer));
        }

        if needs_push_reduce {
            let cap = captures.into_inner();
            let mut item_fields = Vec::with_capacity(cap.fields.len() + cap.group_slots.len());
            for f in cap.fields {
                item_fields.push((format!("f{}", f.0), self.field(f)));
            }
            for (g, s) in cap.group_slots {
                item_fields.push((format!("g{g}_{s}"), self.group_slot(g, s)));
            }
            group_doc.push(("__items".to_owned(), d([("$push", Tpl::Doc(item_fields))])));
        }

        out.push(d([("$group", Tpl::Doc(group_doc))]));
        out.push(d([("$project", Tpl::Doc(post_project))]));
        Ok(())
    }

    fn group_key_expr(&self, id: ExprId) -> Tpl {
        let base = self.null_or(id);
        if self.tpl.ty(id).kind == ValueKind::F64 {
            // Normalize `-0.0` to `0.0` so both collapse into one float key with `0.0`.
            cond(op("$eq", base.clone(), lit(0.0)), lit(0.0), base)
        } else {
            base
        }
    }
}

pub(super) fn mongo_error(error: mongodb::error::Error) -> StorageError {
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

pub(super) async fn async_aggregate(
    coll: &mongodb::Collection<Document>,
    art: &MongoArtifact,
    params: &[Scalar],
    use_simple_collation: bool,
) -> Result<Vec<Scalar>, StorageError> {
    let mut aggregate = coll.aggregate(art.bind(params)?);
    if use_simple_collation {
        aggregate = aggregate.collation(simple_collation());
    }
    let mut cursor = aggregate.await.map_err(mongo_error)?;
    if cursor.advance().await.map_err(mongo_error)? {
        let doc = cursor.deserialize_current().map_err(mongo_error)?;
        (0..art.outputs.len())
            .map(|i| decode(art.outputs[i], doc.get(format!("c{i}"))))
            .collect()
    } else {
        art.empty_defaults
            .clone()
            .ok_or_else(|| engine("expected an aggregate artifact"))
    }
}

pub(super) fn read_single_aggregate(
    coll: &mongodb::sync::Collection<Document>,
    pipeline: Vec<Document>,
    output_ty: ValueType,
    empty_default: Scalar,
    use_simple_collation: bool,
) -> Result<Scalar, StorageError> {
    let first_doc = off_runtime(|| {
        let mut aggregate = coll.aggregate(pipeline);
        if use_simple_collation {
            aggregate = aggregate.collation(simple_collation());
        }
        aggregate
            .run()
            .map_err(mongo_error)?
            .next()
            .transpose()
            .map_err(mongo_error)
    })?;
    match first_doc {
        Some(doc) => decode(output_ty, doc.get("c0")),
        None => Ok(empty_default),
    }
}
