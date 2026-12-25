use super::*;
use crate::SegmentOp;

#[derive(Default)]
pub(crate) struct FoldCaptures {
    pub(crate) fields: BTreeSet<FieldId>,
    pub(crate) group_slots: BTreeSet<(u16, u16)>,
}

#[derive(Clone, Copy)]
pub(crate) struct SemiJoinLeft<'a> {
    pub(crate) left_width: u16,
    pub(crate) right_schema: &'static Schema,
    pub(crate) captures: &'a RefCell<BTreeSet<FieldId>>,
}

pub(crate) type DocFields = Vec<(Cow<'static, str>, DocVal)>;

pub(crate) struct Cx<'a> {
    pub(crate) schema: &'static Schema,
    pub(crate) nodes: &'a [TypedNode],
    pub(crate) strip_left_prefix: usize,
    pub(crate) fold: Option<&'a RefCell<FoldCaptures>>,
    pub(crate) semi_join_left: Option<SemiJoinLeft<'a>>,
    pub(crate) bytes_order_op: &'a Cell<Option<&'static str>>,
    pub(crate) syn: &'a str,
    pub(crate) dialect: DocDialect,
    pub(crate) array_depth: u16,
}

impl Cx<'_> {
    fn with_array_depth(&self, array_depth: u16) -> Self {
        Self {
            schema: self.schema,
            nodes: self.nodes,
            strip_left_prefix: self.strip_left_prefix,
            fold: self.fold,
            semi_join_left: self.semi_join_left,
            bytes_order_op: self.bytes_order_op,
            syn: self.syn,
            dialect: self.dialect,
            array_depth,
        }
    }
    pub(crate) fn node(&self, id: ExprId) -> &ExprNode {
        &self.nodes[id.0 as usize].op
    }

    pub(crate) fn ty(&self, id: ExprId) -> ValueType {
        self.nodes[id.0 as usize].ty
    }

    pub(crate) fn record_bytes_order(&self, op: &'static str) {
        if self.bytes_order_op.get().is_none() {
            self.bytes_order_op.set(Some(op));
        }
    }

    pub(crate) fn path(&self, f: FieldId) -> String {
        let full = &self.schema.col(f).path;
        let slice = if self.strip_left_prefix > 0 {
            debug_assert!(full.len() > self.strip_left_prefix);
            debug_assert!(
                full[..self.strip_left_prefix]
                    .iter()
                    .all(|&seg| seg == "left")
            );
            &full[self.strip_left_prefix..]
        } else {
            full.as_slice()
        };
        slice.join(".")
    }

    pub(crate) fn field(&self, f: FieldId) -> DocVal {
        if let Some(sj) = &self.semi_join_left {
            if f.0 < sj.left_width {
                sj.captures.borrow_mut().insert(f);
                return lit_str(format!("$$l{}", f.0));
            }
            let right_path = sj
                .right_schema
                .col(FieldId(f.0 - sj.left_width))
                .path
                .join(".");
            return lit_str(format!("${right_path}"));
        }
        if let Some(cap) = self.fold {
            cap.borrow_mut().fields.insert(f);
            lit_str(format!("$$this.f{}", f.0))
        } else {
            lit_str(format!("${}", self.path(f)))
        }
    }

    pub(crate) fn group_slot(&self, generation: u16, slot: u16) -> DocVal {
        if let Some(cap) = self.fold {
            cap.borrow_mut().group_slots.insert((generation, slot));
            lit_str(format!("$$this.g{generation}_{slot}"))
        } else {
            lit_str(format!("${}g{generation}_{slot}", self.syn))
        }
    }

    fn nullable(&self, id: ExprId) -> bool {
        self.ty(id).nullable
    }

    /// Whether a comparison guards this operand against an absent or null value. A stored
    /// document can lack a column the entity declares as required, so a column read is
    /// guarded whatever its declared type.
    fn guarded(&self, id: ExprId) -> bool {
        self.nullable(id) || matches!(self.node(id), ExprNode::Field(_))
    }

    /// A predicate in expression form. A Boolean column is compared with `true`, as the
    /// `{path: true}` query form compares it, so a stored value of another type is not
    /// truthy.
    pub(crate) fn test(&self, id: ExprId) -> DocVal {
        match self.node(id) {
            ExprNode::Field(_) | ExprNode::GroupSlot { .. } => {
                d([("$eq", arr([self.agg(id), lit_bool(true)]))])
            }
            _ => self.agg(id),
        }
    }

    /// The conjuncts of a checked filter that precede its first checked conjunct, in query
    /// operator form. A row that fails one of them fails the filter before anything can
    /// raise, so they can also run as an ordinary match ahead of the expression form. A
    /// mandatory scope sits there, and then decides the same rows whatever the caller's
    /// filter adds.
    pub(crate) fn safe_prefix(&self, id: ExprId) -> Option<DocVal> {
        if !matches!(self.node(id), ExprNode::And(_)) {
            return None;
        }
        let mut safe = Vec::new();
        crate::plan::visit_infallible_prefix(self.nodes, id, &mut |c| safe.push(self.matcher(c)));
        match safe.len() {
            0 => None,
            1 => safe.into_iter().next(),
            _ => Some(d([("$and", DocVal::Arr(safe))])),
        }
    }

    /// Aggregation expression with LinqR's two-valued, null-as-absent semantics.
    pub(crate) fn agg(&self, id: ExprId) -> DocVal {
        let many = |op: &'static str, v: &[ExprId]| {
            d([(op, DocVal::Arr(v.iter().map(|x| self.test(*x)).collect()))])
        };
        match self.node(id) {
            ExprNode::ConstBool(b) => d([("$literal", lit_bool(*b))]),
            ExprNode::Field(f) => self.field(*f),
            ExprNode::GroupSlot {
                generation, slot, ..
            } => self.group_slot(*generation, *slot),
            ExprNode::ArrayElem { depth, .. } => lit_str(format!("$$el{depth}")),
            ExprNode::ArrayLen(arr_id) => {
                let a = self.agg(*arr_id);
                let len = d([("$size", a.clone())]);
                if self.guarded(*arr_id) {
                    fold::cond(present(a), len, null())
                } else {
                    len
                }
            }
            ExprNode::ArrayContains(arr_id, elem_id) => {
                let a = self.agg(*arr_id);
                let e = self.agg(*elem_id);
                let mut guards = Vec::new();
                if self.guarded(*arr_id) {
                    guards.push(present(a.clone()));
                }
                if self.guarded(*elem_id) {
                    guards.push(present(e.clone()));
                }
                let check = d([("$in", arr([e, a]))]);
                if guards.is_empty() {
                    check
                } else {
                    let cond = if guards.len() == 1 {
                        guards.pop().unwrap()
                    } else {
                        d([("$and", DocVal::Arr(guards))])
                    };
                    fold::cond(cond, check, lit_bool(false))
                }
            }
            ExprNode::ArrayAny { array, pred, .. } => {
                let a = self.agg(*array);
                let var = format!("el{}", self.array_depth);
                let inner = self.with_array_depth(self.array_depth + 1);
                let mapped = d([(
                    "$map",
                    d([
                        ("input", a.clone()),
                        ("as", lit_str(var)),
                        ("in", inner.test(*pred)),
                    ]),
                )]);
                let res = d([("$anyElementTrue", arr([mapped]))]);
                if self.guarded(*array) {
                    fold::cond(present(a), res, lit_bool(false))
                } else {
                    res
                }
            }
            ExprNode::ArrayAll { array, pred, .. } => {
                let a = self.agg(*array);
                let var = format!("el{}", self.array_depth);
                let inner = self.with_array_depth(self.array_depth + 1);
                let mapped = d([(
                    "$map",
                    d([
                        ("input", a.clone()),
                        ("as", lit_str(var)),
                        ("in", inner.test(*pred)),
                    ]),
                )]);
                let res = d([("$allElementsTrue", arr([mapped]))]);
                if self.guarded(*array) {
                    fold::cond(present(a), res, lit_bool(false))
                } else {
                    res
                }
            }
            ExprNode::Param(p) => d([("$literal", DocVal::Param(*p))]),
            ExprNode::Not(x) => d([("$not", arr([self.test(*x)]))]),
            ExprNode::And(v) | ExprNode::Or(v) if expression_is_fallible(self.nodes, id) => {
                let and = matches!(self.node(id), ExprNode::And(_));
                v.iter().rev().fold(lit_bool(and), |rest, &child| {
                    let test = self.test(child);
                    let arms = if and {
                        [test, rest, lit_bool(false)]
                    } else {
                        [test, lit_bool(true), rest]
                    };
                    d([("$cond", arr(arms))])
                })
            }
            ExprNode::And(v) => many("$and", v),
            ExprNode::Or(v) => many("$or", v),
            ExprNode::Cmp(op, l, r) => {
                let name = comparison_name(*op);
                let ordered = op.is_ordered();
                if ordered
                    && (self.ty(*l).kind == ValueKind::Bytes
                        || self.ty(*r).kind == ValueKind::Bytes)
                {
                    self.record_bytes_order("byte-string ordering");
                }
                let side = |x: ExprId| if ordered { self.ranked(x) } else { self.agg(x) };
                let mut parts: Vec<DocVal> = [*l, *r]
                    .into_iter()
                    .filter(|x| self.guarded(*x))
                    .map(|x| present(self.agg(x)))
                    .collect();
                // A stored name that the enum does not declare has no rank, and no order.
                if ordered {
                    parts.extend(
                        [*l, *r]
                            .into_iter()
                            .filter(|x| {
                                self.ty(*x).is_enum()
                                    && !matches!(self.node(*x), ExprNode::Param(_))
                            })
                            .map(|x| d([("$gte", arr([self.ranked(x), lit_i32(0)]))])),
                    );
                }
                parts.push(d([(name, arr([side(*l), side(*r)]))]));
                if parts.len() == 1 {
                    parts.pop().expect("one part")
                } else {
                    d([("$and", DocVal::Arr(parts))])
                }
            }
            ExprNode::Arith(op, l, r) => {
                let (a, b) = (self.agg(*l), self.agg(*r));
                match self.ty(id).kind {
                    ValueKind::Decimal => fold::checked_decimal_arith(self.dialect, *op, a, b),
                    ValueKind::I64 => fold::checked_i64_arith(*op, a, b),
                    ValueKind::U64 => fold::checked_u64_arith(*op, a, b),
                    ValueKind::F64 => fold::checked_f64_arith(*op, a, b),
                    ValueKind::Duration => {
                        if !self.dialect.sub_ms_timestamps
                            && self.ty(*l).kind == ValueKind::Timestamp
                            && self.ty(*r).kind == ValueKind::Timestamp
                        {
                            // MongoDB `DateTime` values are milliseconds; multiply difference by 1000.
                            let ms = fold::checked_i64_arith(
                                ArithOp::Sub,
                                d([("$toLong", a)]),
                                d([("$toLong", b)]),
                            );
                            fold::checked_i64_arith(ArithOp::Mul, ms, lit_i64(1_000))
                        } else {
                            fold::checked_i64_arith(*op, a, b)
                        }
                    }
                    ValueKind::Timestamp => {
                        if self.dialect.sub_ms_timestamps {
                            fold::checked_i64_arith(*op, a, b)
                        } else {
                            let (ts, dur) = if self.ty(*l).kind == ValueKind::Duration
                                && self.ty(*r).kind == ValueKind::Timestamp
                            {
                                (b, a)
                            } else {
                                (a, b)
                            };
                            fold::checked_mongo_timestamp_arith(*op, ts, dur)
                        }
                    }
                    ValueKind::Null => null(),
                    other => unreachable!("unsupported arithmetic kind `{other:?}`"),
                }
            }
            ExprNode::VectorDistance { metric, lhs, rhs } => {
                let op_name = match metric {
                    linqr::VectorMetric::L2 => "$vecL2",
                    linqr::VectorMetric::Cosine => "$vecCosine",
                    linqr::VectorMetric::InnerProduct => "$vecInner",
                };
                d([(op_name, arr([self.agg(*lhs), self.agg(*rhs)]))])
            }
            ExprNode::IsNull(x) => d([("$lte", arr([self.agg(*x), null()]))]),
            ExprNode::IsNotNull(x) => present(self.agg(*x)),
            ExprNode::EqNullable(l, r) => d([("$eq", arr([self.null_or(*l), self.null_or(*r)]))]),
            ExprNode::NeNullable(l, r) => d([("$ne", arr([self.null_or(*l), self.null_or(*r)]))]),
            ExprNode::Coalesce(l, r) => d([("$ifNull", arr([self.agg(*l), self.agg(*r)]))]),
            ExprNode::Trim(x) => d([(
                "$trim",
                d([("input", self.agg(*x)), ("chars", lit_str(TRIM_WHITESPACE))]),
            )]),
            ExprNode::Lower(x) => self.unless_null(*x, "$toLower"),
            ExprNode::Upper(x) => self.unless_null(*x, "$toUpper"),
            ExprNode::ByteLen(x) => self.unless_null(*x, "$strLenBytes"),
            ExprNode::CharCount(x) => self.unless_null(*x, "$strLenCP"),
            ExprNode::StartsWith(x, p) | ExprNode::EndsWith(x, p) => {
                let input = self.agg(*x);
                let regex = if matches!(self.node(id), ExprNode::StartsWith(..)) {
                    DocVal::PrefixRegex(*p)
                } else {
                    DocVal::SuffixRegex(*p)
                };
                let test = d([(
                    "$regexMatch",
                    d([("input", input.clone()), ("regex", regex)]),
                )]);
                if self.nullable(*x) {
                    fold::cond(present(input), test, lit_bool(false))
                } else {
                    test
                }
            }
            ExprNode::Matches(..) => unreachable!("validated before document emission"),
            ExprNode::Contains(x, p) => {
                let input = self.agg(*x);
                let found = d([(
                    "$gte",
                    arr([
                        d([(
                            "$indexOfBytes",
                            arr([input.clone(), d([("$literal", DocVal::Param(*p))])]),
                        )]),
                        lit_i32(0),
                    ]),
                )]);
                if self.nullable(*x) {
                    fold::cond(present(input), found, lit_bool(false))
                } else {
                    found
                }
            }
            ExprNode::InSet(f, p) => {
                let field = self.agg(*f);
                let field = if self.nullable(*f) {
                    d([("$ifNull", arr([field, null()]))])
                } else {
                    field
                };
                d([("$in", arr([field, d([("$literal", DocVal::Param(*p))])]))])
            }
            ExprNode::CaseWhen { arms, else_expr } => {
                let branches = arms
                    .iter()
                    .map(|(c, v)| d([("case", self.test(*c)), ("then", self.agg(*v))]))
                    .collect();
                d([(
                    "$switch",
                    d([
                        ("branches", DocVal::Arr(branches)),
                        ("default", self.agg(*else_expr)),
                    ]),
                )])
            }
            _ => unreachable!("unsupported expression node rejected by validate_nodes"),
        }
    }

    pub(crate) fn null_or(&self, id: ExprId) -> DocVal {
        if self.nullable(id) {
            d([("$ifNull", arr([self.agg(id), null()]))])
        } else {
            self.agg(id)
        }
    }

    fn unless_null(&self, x: ExprId, op: &'static str) -> DocVal {
        let value = d([(op, self.agg(x))]);
        if self.nullable(x) {
            fold::cond(present(self.agg(x)), value, null())
        } else {
            value
        }
    }

    /// Declaration-order rank for an enum-typed expression, wherever order matters.
    pub(crate) fn ranked(&self, id: ExprId) -> DocVal {
        let ty = self.ty(id);
        let Some(meta) = ty.enum_meta() else {
            return self.agg(id);
        };
        let names = DocVal::Arr(meta.variants.iter().map(|v| lit_str(*v)).collect());
        let rank = d([("$indexOfArray", arr([names, self.agg(id)]))]);
        if ty.nullable {
            fold::cond(present(self.agg(id)), rank, null())
        } else {
            rank
        }
    }

    /// Compiles a predicate into a `$match` document, preferring two-valued query operators when
    /// equivalent and falling back to `$expr` otherwise.
    pub(crate) fn matcher(&self, id: ExprId) -> DocVal {
        let field = |x: ExprId| match self.node(x) {
            ExprNode::Field(f) => Some(self.path(*f)),
            ExprNode::GroupSlot {
                generation, slot, ..
            } => Some(format!("{}g{generation}_{slot}", self.syn)),
            _ => None,
        };
        let param = |x: ExprId| match self.node(x) {
            ExprNode::Param(p) => Some(*p),
            _ => None,
        };
        let on = |path: String, op: &'static str, value: DocVal| {
            DocVal::Doc(vec![(Cow::Owned(path), d([(op, value)]))])
        };
        let many = |op: &'static str, v: &[ExprId]| {
            d([(
                op,
                DocVal::Arr(v.iter().map(|x| self.matcher(*x)).collect()),
            )])
        };

        match self.node(id) {
            ExprNode::ConstBool(true) => DocVal::Doc(Vec::new()),
            ExprNode::And(_) | ExprNode::Or(_) if expression_is_fallible(self.nodes, id) => {
                // The expression keeps every conjunct in order. The safe prefix also runs as
                // an ordinary match, so both forms must accept a row.
                let checked = d([("$expr", self.agg(id))]);
                match self.safe_prefix(id) {
                    Some(prefix) => d([("$and", arr([prefix, checked]))]),
                    None => checked,
                }
            }
            ExprNode::And(v) => many("$and", v),
            ExprNode::Or(v) => many("$or", v),
            ExprNode::Not(x) => d([("$nor", arr([self.matcher(*x)]))]),
            ExprNode::Field(f) => DocVal::Doc(vec![(Cow::Owned(self.path(*f)), lit_bool(true))]),
            ExprNode::GroupSlot {
                generation, slot, ..
            } => DocVal::Doc(vec![(
                Cow::Owned(format!("{}g{generation}_{slot}", self.syn)),
                lit_bool(true),
            )]),
            ExprNode::Cmp(op, l, r) => {
                let ordered = op.is_ordered();
                if ordered
                    && (self.ty(*l).kind == ValueKind::Bytes
                        || self.ty(*r).kind == ValueKind::Bytes)
                {
                    self.record_bytes_order("byte-string ordering");
                }
                let sides = match (field(*l), param(*r), param(*l), field(*r)) {
                    (Some(path), Some(p), ..) => Some((path, *op, p, *l, *r)),
                    (_, _, Some(p), Some(path)) => Some((path, op.reversed(), p, *r, *l)),
                    _ => None,
                };
                if let Some((path, op, p, field_id, param_id)) = sides {
                    let null_param = self.ty(param_id).kind == ValueKind::Null;
                    let is_array = matches!(self.ty(field_id).kind, ValueKind::Array(_));
                    if !is_array && !(ordered && self.ty(field_id).is_enum()) && !null_param {
                        return if op == CmpOp::Ne {
                            on(path, "$nin", arr([DocVal::Param(p), null()]))
                        } else {
                            on(path, comparison_name(op), DocVal::Param(p))
                        };
                    }
                }
                d([("$expr", self.agg(id))])
            }
            ExprNode::IsNull(x) => match field(*x) {
                Some(path) => DocVal::Doc(vec![(Cow::Owned(path), null())]),
                None => d([("$expr", self.agg(id))]),
            },
            ExprNode::IsNotNull(x) => match field(*x) {
                Some(path) => on(path, "$ne", null()),
                None => d([("$expr", self.agg(id))]),
            },
            ExprNode::EqNullable(l, r) | ExprNode::NeNullable(l, r) => {
                let op = if matches!(self.node(id), ExprNode::EqNullable(..)) {
                    "$eq"
                } else {
                    "$ne"
                };
                match (field(*l), param(*r), param(*l), field(*r)) {
                    (Some(path), Some(p), ..)
                        if !matches!(self.ty(*l).kind, ValueKind::Array(_)) =>
                    {
                        on(path, op, DocVal::Param(p))
                    }
                    (_, _, Some(p), Some(path))
                        if !matches!(self.ty(*r).kind, ValueKind::Array(_)) =>
                    {
                        on(path, op, DocVal::Param(p))
                    }
                    _ => d([("$expr", self.agg(id))]),
                }
            }
            ExprNode::InSet(x, p) => match field(*x) {
                Some(path) if !matches!(self.ty(*x).kind, ValueKind::Array(_)) => {
                    on(path, "$in", DocVal::Param(*p))
                }
                _ => d([("$expr", self.agg(id))]),
            },
            ExprNode::StartsWith(x, p) => match field(*x) {
                Some(path) => on(path, "$regex", DocVal::PrefixRegex(*p)),
                None => d([("$expr", self.agg(id))]),
            },
            ExprNode::EndsWith(x, p) => match field(*x) {
                Some(path) => on(path, "$regex", DocVal::SuffixRegex(*p)),
                None => d([("$expr", self.agg(id))]),
            },
            _ => d([("$expr", self.agg(id))]),
        }
    }

    pub(crate) fn sort_fields(
        &self,
        keys: &[SortSpec],
        materialize: bool,
    ) -> (DocFields, DocFields) {
        let (mut computed, mut spec, mut seen) = (Vec::new(), Vec::new(), Vec::<String>::new());
        for (i, k) in keys.iter().enumerate() {
            let direct = match self.node(k.expr) {
                ExprNode::Field(f) if !self.ty(k.expr).is_enum() => Some(self.path(*f)),
                ExprNode::GroupSlot {
                    generation, slot, ..
                } if !self.ty(k.expr).is_enum() => {
                    Some(format!("{}g{generation}_{slot}", self.syn))
                }
                _ => None,
            };
            let temporary = format!("{SORT_FIELD_PREFIX}{i}");
            let source_name = direct.as_ref().unwrap_or(&temporary);
            let name = if direct.is_none() || materialize {
                computed.push((Cow::Owned(temporary.clone()), self.ranked(k.expr)));
                &temporary
            } else {
                source_name
            };
            if !seen.contains(source_name) {
                seen.push(source_name.clone());
                spec.push((
                    Cow::Owned(name.clone()),
                    lit_i32(if k.dir == SortDir::Asc { 1 } else { -1 }),
                ));
            }
        }
        spec.push((Cow::Borrowed("_id"), lit_i32(1)));
        (computed, spec)
    }

    fn sort(&self, keys: &[SortSpec], out: &mut Vec<DocVal>) {
        let (computed, spec) = self.sort_fields(keys, false);
        let temporaries: Vec<DocVal> = computed
            .iter()
            .map(|(name, _)| lit_str(name.as_ref()))
            .collect();
        if !computed.is_empty() {
            out.push(d([("$addFields", DocVal::Doc(computed))]));
        }
        out.push(d([("$sort", DocVal::Doc(spec))]));
        if !temporaries.is_empty() {
            out.push(d([("$unset", DocVal::Arr(temporaries))]));
        }
    }

    pub(crate) fn projected_fields<'a>(
        &'a self,
        exprs: &'a [ExprId],
    ) -> impl Iterator<Item = (Cow<'static, str>, DocVal)> + 'a {
        exprs
            .iter()
            .enumerate()
            .map(|(i, e)| (Cow::Owned(format!("c{i}")), self.agg(*e)))
    }

    fn compile_semi_join(
        &self,
        sj: &PhysicalSemiJoin,
        out: &mut Vec<DocVal>,
    ) -> Result<(), DocShapeRefusal> {
        let mut let_vars = Vec::with_capacity(sj.key_pairs.len());
        let mut match_preds = Vec::with_capacity(sj.key_pairs.len() * 3);

        for (i, ((left_key, right_slot), &(_, right_key))) in
            sj.key_slots().zip(sj.key_pairs.iter()).enumerate()
        {
            let left_col = self.schema.col(left_key);
            validate_join_key(left_col.ty)?;
            let right_col = sj.right.schema.col(right_key);
            validate_join_key(right_col.ty)?;

            let left_path = self.path(left_key);
            let right_path = match sj.right.groups.last() {
                Some(segment) => {
                    format!("{}g{}_{}", self.syn, segment.generation(), right_slot)
                }
                None => right_col.path.join("."),
            };

            let var_name = format!("k{i}");
            let var_ref = lit_str(format!("$${var_name}"));
            let right_ref = lit_str(format!("${right_path}"));
            let_vars.push((Cow::Owned(var_name), lit_str(format!("$left.{left_path}"))));
            match_preds.push(present(var_ref.clone()));
            match_preds.push(present(right_ref.clone()));
            match_preds.push(d([("$eq", arr([right_ref, var_ref]))]));
        }

        let mut foreign = Vec::new();
        compile_subquery(&sj.right, self.dialect, self.bytes_order_op, &mut foreign)?;
        if !match_preds.is_empty() {
            foreign.push(d([(
                "$match",
                d([("$expr", d([("$and", DocVal::Arr(match_preds))]))]),
            )]));
        }
        if let Some(res) = &sj.residual {
            validate_nodes(&res.nodes, self.dialect)?;
            let left_captures = RefCell::new(BTreeSet::new());
            let res_cx = Cx {
                schema: res.schema,
                nodes: &res.nodes,
                strip_left_prefix: 0,
                fold: None,
                semi_join_left: Some(SemiJoinLeft {
                    left_width: res.left_width,
                    right_schema: sj.right.schema,
                    captures: &left_captures,
                }),
                bytes_order_op: self.bytes_order_op,
                syn: self.syn,
                dialect: self.dialect,
                array_depth: 0,
            };
            let res_expr = res_cx.test(res.root);
            for lf in left_captures.into_inner() {
                let_vars.push((
                    Cow::Owned(format!("l{}", lf.0)),
                    lit_str(format!("$left.{}", self.path(lf))),
                ));
            }
            foreign.push(d([("$match", d([("$expr", res_expr)]))]));
        }
        foreign.push(d([("$limit", lit_i64(1))]));
        foreign.push(d([(
            "$project",
            d([
                ("_id", lit_i32(0)),
                ("matched", d([("$literal", lit_bool(true))])),
            ]),
        )]));

        out.push(d([("$replaceWith", d([("left", lit_str("$$ROOT"))]))]));
        out.push(d([(
            "$lookup",
            d([
                ("from", DocVal::Relation(sj.relation_slot)),
                ("let", DocVal::Doc(let_vars)),
                ("pipeline", DocVal::Arr(foreign)),
                ("as", lit_str("right")),
            ]),
        )]));
        out.push(d([(
            "$match",
            d([("right.0", d([("$exists", lit_bool(sj.presence))]))]),
        )]));
        out.push(d([("$replaceWith", lit_str("$left"))]));
        Ok(())
    }

    pub(super) fn compile_groups(
        &self,
        groups: &[GroupSegment],
        out: &mut Vec<DocVal>,
    ) -> Result<(), DocShapeRefusal> {
        for seg in groups {
            let order = self.compile_block_slice(&seg.blocks, out)?;
            match &seg.op {
                SegmentOp::Group(group) => self.compile_group_stage(group, &order, out)?,
                SegmentOp::Analytic(spec) => self.compile_analytic_stage(spec, out)?,
            }
            if seg.must_evaluate {
                self.consume_stage(&[], false, out);
            }
        }
        Ok(())
    }

    // A full-frame count consumes the complete row before any later match or
    // limit. Restore it through the envelope so a filter cannot cross the frame.
    fn consume_stage(&self, order: &[SortSpec], empty: bool, out: &mut Vec<DocVal>) {
        self.counted_rows(lit_str("$$ROOT"), order, out);
        let comparison = if empty { "$eq" } else { "$gt" };
        out.push(d([(
            "$match",
            d([(COUNTED_TOTAL_FIELD, d([(comparison, lit_i64(0))]))]),
        )]));
        out.push(d([(
            "$replaceWith",
            lit_str(format!("${COUNTED_ROW_FIELD}")),
        )]));
    }

    pub(super) fn compile_block_slice(
        &self,
        blocks: &[QueryBlock],
        out: &mut Vec<DocVal>,
    ) -> Result<Vec<SortSpec>, DocShapeRefusal> {
        let mut established: Vec<SortSpec> = Vec::new();
        let mut in_id_order = false;

        for (index, block) in blocks.iter().enumerate() {
            if let Some(gw) = &block.group_window {
                if gw
                    .order
                    .iter()
                    .any(|k| self.ty(k.expr).kind == ValueKind::Bytes)
                {
                    self.record_bytes_order("order by a byte string");
                }
                if !gw.order.is_empty() {
                    self.sort(&gw.order, out);
                } else if !in_id_order {
                    out.push(d([("$sort", d([("_id", lit_i32(1))]))]));
                }
                let group_id = if gw.keys.is_empty() {
                    null()
                } else {
                    DocVal::Doc(
                        gw.keys
                            .iter()
                            .enumerate()
                            .map(|(ki, &ke)| {
                                (Cow::Owned(format!("k{ki}")), self.group_key_expr(ke))
                            })
                            .collect(),
                    )
                };
                let rows_field = format!("{}gw_rows", self.syn);
                let rows_ref = lit_str(format!("${rows_field}"));
                out.push(d([(
                    "$group",
                    DocVal::Doc(vec![
                        (Cow::Borrowed("_id"), group_id),
                        (
                            Cow::Owned(rows_field.clone()),
                            d([("$push", lit_str("$$ROOT"))]),
                        ),
                    ]),
                )]));
                let sliced = match gw.window {
                    PhysicalWindow::Empty => DocVal::Arr(Vec::new()),
                    PhysicalWindow::Unbounded => rows_ref.clone(),
                    PhysicalWindow::Take(take) => {
                        d([("$slice", arr([rows_ref.clone(), DocVal::Param(take)]))])
                    }
                    PhysicalWindow::Offset {
                        skip,
                        take: Some(take),
                    } => d([(
                        "$slice",
                        arr([rows_ref.clone(), DocVal::Param(skip), DocVal::Param(take)]),
                    )]),
                    PhysicalWindow::Offset { skip, take: None } => d([(
                        "$slice",
                        arr([
                            rows_ref.clone(),
                            DocVal::Param(skip),
                            d([("$max", arr([lit_i32(1), d([("$size", rows_ref.clone())])]))]),
                        ]),
                    )]),
                };
                out.push(d([(
                    "$project",
                    DocVal::Doc(vec![
                        (Cow::Borrowed("_id"), lit_i32(0)),
                        (Cow::Owned(rows_field.clone()), sliced),
                    ]),
                )]));
                out.push(d([("$unwind", rows_ref.clone())]));
                out.push(d([("$replaceWith", rows_ref)]));
                established.clear();
                in_id_order = false;
                continue;
            }
            // Establish the input order before a fallible predicate. Sorting its
            // output to implement a limit would force all later predicates.
            let checked = block.checked_filter(self.nodes);
            if checked
                && block.window != PhysicalWindow::Unbounded
                && established.is_empty()
                && !in_id_order
            {
                out.push(d([("$sort", d([("_id", lit_i32(1))]))]));
                in_id_order = true;
            }
            if let Some(f) = block
                .filter
                .filter(|_| !checked || block.window != PhysicalWindow::Empty)
            {
                if checked && block.window != PhysicalWindow::Unbounded {
                    // A match can migrate into the source cursor and evaluate
                    // the rest of its batch. Keep this decision on the current
                    // document, downstream of the established order.
                    if let Some(prefix) = self.safe_prefix(f) {
                        out.push(d([("$match", prefix)]));
                    }
                    let keep = d([(
                        "$cond",
                        arr([self.test(f), lit_str("$$KEEP"), lit_str("$$PRUNE")]),
                    )]);
                    out.push(d([("$redact", keep)]));
                } else {
                    out.push(d([("$match", self.matcher(f))]));
                }
            }
            for sj in &block.semi_joins {
                self.compile_semi_join(sj, out)?;
            }
            if let PhysicalOrdering::By(keys) = &block.ordering {
                if keys
                    .iter()
                    .any(|k| self.ty(k.expr).kind == ValueKind::Bytes)
                {
                    self.record_bytes_order("order by a byte string");
                }
                // The block already includes the effective stable tie breakers.
                established.clone_from(keys);
            }
            // A computed sort already reads every key, even for a top-k window.
            // Protect it only where a later match can move ahead of that sort.
            let later_stage = index + 1 < blocks.len();
            let windowed = block.window != PhysicalWindow::Unbounded;
            let drain_filter = checked && later_stage && !windowed;
            let next_checks_input = blocks
                .get(index + 1)
                .is_some_and(|next| next.checked_filter(self.nodes) || next.checked_order());
            let protect_sort = (block.checked_order()
                && (block.window == PhysicalWindow::Empty || (later_stage && !windowed)))
                || (next_checks_input && !established.is_empty() && !windowed);
            if drain_filter || protect_sort {
                let empty = block.window == PhysicalWindow::Empty;
                self.consume_stage(&established, empty, out);
                if empty {
                    continue;
                }
                in_id_order = established.is_empty();
            } else if matches!(block.ordering, PhysicalOrdering::By(_)) {
                self.sort(&established, out);
            }
            if block.window != PhysicalWindow::Unbounded && established.is_empty() && !in_id_order {
                out.push(d([("$sort", d([("_id", lit_i32(1))]))]));
                in_id_order = true;
            }
            match block.window {
                PhysicalWindow::Unbounded => {}
                PhysicalWindow::Empty => {
                    out.push(d([(
                        "$match",
                        d([("_id", d([("$exists", lit_bool(false))]))]),
                    )]));
                }
                PhysicalWindow::Take(take) => out.push(d([("$limit", DocVal::Param(take))])),
                PhysicalWindow::Offset { skip, take } => {
                    out.push(d([("$skip", DocVal::Param(skip))]));
                    if let Some(take) = take {
                        out.push(d([("$limit", DocVal::Param(take))]));
                    }
                }
            }
        }

        Ok(established)
    }
}
