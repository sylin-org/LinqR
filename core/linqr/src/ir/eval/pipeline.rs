use super::*;

pub(super) fn cmp_non_null(a: &Scalar, b: &Scalar) -> Option<Ordering> {
    match (a, b) {
        (Scalar::I64(x), Scalar::I64(y)) => x.partial_cmp(y),
        (Scalar::U64(x), Scalar::U64(y)) => x.partial_cmp(y),
        (Scalar::Str(x), Scalar::Str(y)) => x.partial_cmp(y),
        (Scalar::Bool(x), Scalar::Bool(y)) => x.partial_cmp(y),
        (Scalar::Sym(x), Scalar::Sym(y)) => x.ord.partial_cmp(&y.ord),
        (Scalar::Bytes(x), Scalar::Bytes(y)) => x.partial_cmp(y),
        (Scalar::F64(x), Scalar::F64(y)) => x.partial_cmp(y),
        (Scalar::Timestamp(x), Scalar::Timestamp(y)) => x.partial_cmp(y),
        (Scalar::Duration(x), Scalar::Duration(y)) => x.partial_cmp(y),
        (Scalar::Date(x), Scalar::Date(y)) => x.partial_cmp(y),
        (Scalar::Uuid(x), Scalar::Uuid(y)) => x.partial_cmp(y),
        (Scalar::Decimal(x), Scalar::Decimal(y)) => x.partial_cmp(y),
        _ => None,
    }
}

pub(crate) fn cmp_for_sort(a: &Scalar, b: &Scalar) -> Ordering {
    match (a, b) {
        (Scalar::Null, Scalar::Null) => Ordering::Equal,
        (Scalar::Null, _) => Ordering::Less,
        (_, Scalar::Null) => Ordering::Greater,
        _ => cmp_non_null(a, b).unwrap_or(Ordering::Equal),
    }
}

/// Stable sort of `rows` by `keys`, as the reference evaluator orders them.
pub fn sort_rows_by_keys<R: Queryable, I: std::borrow::Borrow<R>>(
    rows: &mut [I],
    nodes: &[TypedNode],
    params: &[Scalar],
    keys: &[SortSpec],
) -> Result<(), EvalError> {
    sort_by_keys(rows, keys, |id, row| {
        eval_expr(nodes, params, id, row.borrow())
    })
}

/// Evaluate keys in encounter order, then sort input positions stably.
/// Only the final permutation moves rows. A failed key leaves the input intact.
#[doc(hidden)]
pub fn sort_by_keys<I, E>(
    rows: &mut [I],
    keys: &[SortSpec],
    eval: impl Fn(ExprId, &I) -> Result<Scalar, E>,
) -> Result<(), E> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut values = Vec::with_capacity(rows.len() * keys.len());
    for row in rows.iter() {
        for key in keys {
            values.push(eval(key.expr, row)?);
        }
    }
    let mut order: Vec<_> = (0..rows.len()).collect();
    order.sort_by(|&a, &b| {
        for (i, key) in keys.iter().enumerate() {
            let ord = cmp_for_sort(&values[a * keys.len() + i], &values[b * keys.len() + i]);
            if ord != Ordering::Equal {
                return match key.dir {
                    SortDir::Asc => ord,
                    SortDir::Desc => ord.reverse(),
                };
            }
        }
        Ordering::Equal
    });
    // Each cycle rotates once. A position set to itself is already final.
    for start in 0..order.len() {
        let mut at = start;
        while order[at] != start {
            let next = std::mem::replace(&mut order[at], at);
            rows.swap(at, next);
            at = next;
        }
        order[at] = at;
    }
    Ok(())
}

/// The reference meaning of a whole-row plan: each `LogicalStage` applied in sequence, with no fusion.
/// Clones every surviving row; see `eval_unfused_items` for the form that does not.
pub fn window_by_group<I, E: From<EvalError>>(
    items: Vec<I>,
    spec: &GroupWindowSpec,
    eval: impl Fn(ExprId, &I) -> Result<Scalar, E>,
) -> Result<Vec<I>, E> {
    let mut index: HashMap<Vec<Scalar>, usize> = HashMap::new();
    let mut buckets: Vec<Vec<I>> = Vec::new();
    for item in items {
        let mut key = Vec::with_capacity(spec.keys.len());
        for &k in &spec.keys {
            key.push(eval(k, &item)?.checked()?);
        }
        let slot = if let Some(&slot) = index.get(&key) {
            slot
        } else {
            let slot = buckets.len();
            index.insert(key, slot);
            buckets.push(Vec::new());
            slot
        };
        buckets[slot].push(item);
    }
    let mut out = Vec::new();
    for mut bucket in buckets {
        if !spec.order.is_empty() {
            sort_by_keys(&mut bucket, &spec.order, &eval)?;
        }
        let iter = bucket.into_iter().skip(spec.skip);
        match spec.take {
            Some(n) => out.extend(iter.take(n)),
            None => out.extend(iter),
        }
    }
    Ok(out)
}

/// Partitions `items` by `spec.keys`, optionally sorts each bucket, and slices each bucket's window.
pub fn window_rows_by_group<R: Queryable, I: std::borrow::Borrow<R>>(
    items: Vec<I>,
    nodes: &[TypedNode],
    params: &[Scalar],
    spec: &GroupWindowSpec,
) -> Result<Vec<I>, EvalError> {
    window_by_group(items, spec, |expr, item| {
        eval_expr(nodes, params, expr, item.borrow())
    })
}

/// Evaluates `plan` (and optional `mandatory_scope`) unfused over `dataset`, duplicating surviving rows.
pub fn eval_unfused_rows<T: Queryable>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    dataset: &[T],
) -> Result<Vec<T>, EvalError> {
    let kept = eval_unfused_items(mandatory_scope, plan, dataset.iter().collect::<Vec<&T>>())?;
    Ok(kept.into_iter().map(T::duplicate).collect())
}

/// The reference meaning of any `LogicalPlan` (including `Group` stages and projections),
/// returning one `Vec<Scalar>` per output row.
pub fn eval_unfused_projected<T: Queryable>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    dataset: &[T],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    let arena = plan.arena();
    if let Some(group_pos) = plan
        .stages()
        .iter()
        .position(|s| matches!(s, LogicalStage::Group(_) | LogicalStage::Analytic(_)))
    {
        let mut prefix = Plan::<T>::new();
        {
            let p = prefix.logical.data_mut();
            p.arena = arena.clone();
            p.stages = plan.stages()[..group_pos].to_vec();
        }
        let items = eval_unfused_items(
            mandatory_scope,
            &prefix,
            dataset.iter().collect::<Vec<&T>>(),
        )?;
        let (first_gen, first_rows) = match &plan.stages()[group_pos] {
            LogicalStage::Group(spec) => {
                let mut fold = GroupFold::new(&arena.nodes, &arena.params, spec);
                for item in items {
                    fold.observe_entity(item)?;
                }
                (spec.generation, fold.finish()?)
            }
            LogicalStage::Analytic(spec) => {
                let rows = eval_analytic_by(items, spec, |id, item| {
                    eval_expr(&arena.nodes, &arena.params, id, *item)
                })?;
                (spec.generation, rows)
            }
            _ => unreachable!(),
        };
        let (generation, grouped) = select_scalar_rows(
            arena,
            &plan.stages()[group_pos + 1..],
            Some(first_gen),
            first_rows,
            usize::MAX,
        )?;
        project_group_rows(
            &arena.nodes,
            &arena.params,
            generation.expect("grouped input"),
            grouped,
            plan.projections(),
        )
    } else {
        let mut rows = Vec::new();
        visit_unfused_items(
            mandatory_scope,
            plan,
            dataset.iter().collect::<Vec<&T>>(),
            |row| {
                let values = if plan.projections().is_empty() {
                    row.leaf_scalars()
                        .into_iter()
                        .map(Scalar::checked)
                        .collect::<Result<_, _>>()?
                } else {
                    plan.projections()
                        .iter()
                        .map(|&p| eval_expr(&arena.nodes, &arena.params, p, row))
                        .collect::<Result<_, _>>()?
                };
                rows.push(values);
                Ok(())
            },
        )?;
        Ok(rows)
    }
}

/// The reference meaning of the global measures on `plan` (including after a `Group` stage).
pub fn eval_unfused_aggregate<T: Queryable>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    dataset: &[T],
) -> Result<Vec<Scalar>, EvalError> {
    let arena = plan.arena();
    let ops = plan.measures();
    let mut accs: Vec<AggregateAcc> = ops.iter().copied().map(AggregateAcc::from_op).collect();
    if let Some(group_pos) = plan
        .stages()
        .iter()
        .position(|s| matches!(s, LogicalStage::Group(_) | LogicalStage::Analytic(_)))
    {
        let mut prefix = Plan::<T>::new();
        {
            let p = prefix.logical.data_mut();
            p.arena = arena.clone();
            p.stages = plan.stages()[..group_pos].to_vec();
        }
        let items = eval_unfused_items(
            mandatory_scope,
            &prefix,
            dataset.iter().collect::<Vec<&T>>(),
        )?;
        let (first_gen, first_rows) = match &plan.stages()[group_pos] {
            LogicalStage::Group(spec) => {
                let mut fold = GroupFold::new(&arena.nodes, &arena.params, spec);
                for item in items {
                    fold.observe_entity(item)?;
                }
                (spec.generation, fold.finish()?)
            }
            LogicalStage::Analytic(spec) => {
                let rows = eval_analytic_by(items, spec, |id, item| {
                    eval_expr(&arena.nodes, &arena.params, id, *item)
                })?;
                (spec.generation, rows)
            }
            _ => unreachable!(),
        };
        let (generation, grouped) = select_scalar_rows(
            arena,
            &plan.stages()[group_pos + 1..],
            Some(first_gen),
            first_rows,
            usize::MAX,
        )?;
        for row in &grouped {
            AggregateAcc::step_row(&mut accs, ops, plan.projection_checks(), |id| {
                scalar_value(arena, generation, row, id)
            })?;
        }
    } else {
        visit_unfused_items(
            mandatory_scope,
            plan,
            dataset.iter().collect::<Vec<&T>>(),
            |row| {
                AggregateAcc::step_row(&mut accs, ops, plan.projection_checks(), |id| {
                    eval_expr(&arena.nodes, &arena.params, id, row)
                })
            },
        )?;
    }
    accs.into_iter().map(AggregateAcc::finish).collect()
}

/// `eval_unfused_rows` over items that are, or borrow, the entity: `&T` for a borrowed collection,
/// `T` for an owned one. Items are filtered, reordered and windowed by move; none is cloned.
pub fn eval_unfused_items<T: Queryable, I: std::borrow::Borrow<T>>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    items: Vec<I>,
) -> Result<Vec<I>, EvalError> {
    let mut out = Vec::new();
    visit_unfused_items(mandatory_scope, plan, items, |row| {
        out.push(row);
        Ok(())
    })?;
    Ok(out)
}

/// Reference evaluation with a fallible consumer. Only a sort buffers a
/// segment. A consumer failure ends the run before the next row is examined.
#[doc(hidden)]
pub fn visit_unfused_items<T: Queryable, I: std::borrow::Borrow<T>>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    items: Vec<I>,
    mut visit: impl FnMut(I) -> Result<(), EvalError>,
) -> Result<(), EvalError> {
    plan.validate()?;
    if let Some(scope) = mandatory_scope {
        scope.validate()?;
    }
    let mut rows = items;
    // Reference interpreter. Pull through the written stages one row at a time.
    // A sort ends a segment and consumes all rows offered by its predecessor.
    let mut stages = plan.stages();
    let mut scope = mandatory_scope;
    loop {
        let end = stages
            .iter()
            .position(|s| matches!(s, LogicalStage::Sort(_) | LogicalStage::GroupWindow(_)))
            .unwrap_or(stages.len());
        let mut segment = stages[..end].to_vec();
        let mut kept = Vec::new();
        'input: for row in rows {
            if segment.iter().any(|s| matches!(s, LogicalStage::Take(0))) {
                break;
            }
            if let Some(scope) = scope {
                for stage in scope.stages() {
                    if let LogicalStage::Filter(id) = stage
                        && eval_expr(
                            &scope.arena().nodes,
                            &scope.arena().params,
                            *id,
                            row.borrow(),
                        )? != Scalar::Bool(true)
                    {
                        continue 'input;
                    }
                }
            }
            for stage in &mut segment {
                match stage {
                    LogicalStage::Filter(id) => {
                        if eval_expr(&plan.arena().nodes, &plan.arena().params, *id, row.borrow())?
                            != Scalar::Bool(true)
                        {
                            continue 'input;
                        }
                    }
                    LogicalStage::Skip(n) if *n > 0 => {
                        *n -= 1;
                        continue 'input;
                    }
                    LogicalStage::Skip(_) => {}
                    LogicalStage::Take(n) => *n -= 1,
                    _ => unreachable!("expected ungrouped row stages"),
                }
            }
            if end == stages.len() {
                visit(row)?;
            } else {
                kept.push(row);
            }
        }
        rows = kept;
        match stages.get(end) {
            Some(LogicalStage::Sort(keys)) => {
                sort_rows_by_keys(&mut rows, &plan.arena().nodes, &plan.arena().params, keys)?;
            }
            Some(LogicalStage::GroupWindow(spec)) => {
                rows = window_rows_by_group(rows, &plan.arena().nodes, &plan.arena().params, spec)?;
            }
            _ => break,
        }
        stages = &stages[end + 1..];
        scope = None;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Decimal;

    #[test]
    fn join_keys_ignore_ownership_and_preserve_slice_types() {
        let text = Scalar::Str("abc".into());
        let bytes = Scalar::Bytes(b"abc".to_vec());
        let keys = std::collections::HashSet::from([
            FieldValue::Text("abc".into()),
            FieldValue::Bytes(b"abc".as_slice().into()),
        ]);
        assert_eq!(keys.len(), 2);
        let data = Some(b"abc".to_vec());
        assert!(keys.contains(&FieldValue::read(&data, FieldId(0))));
        assert!(FieldValue::read(&None::<Vec<u8>>, FieldId(0)).is_null());
        for cell in [text, bytes] {
            assert!(keys.contains(&FieldValue::borrowed(&cell)));
            assert!(keys.contains(&FieldValue::owned(cell)));
        }
        assert!(!keys.contains(&FieldValue::owned(Scalar::Null)));
    }

    #[test]
    fn branches_lend_the_selected_substring_and_skip_unreached_reads() {
        let mut a = PlanArena::for_schema(<(Option<String>, String)>::schema());
        let field = a.intern(ExprNode::Field(FieldId(0)));
        let skipped = a.intern(ExprNode::Field(FieldId(1)));
        let fallback = a.bind_param(Scalar::Str("  default ".into()));
        let first = a.intern(ExprNode::Coalesce(field, fallback));
        let yes = a.intern(ExprNode::ConstBool(true));
        let case = a.intern(ExprNode::CaseWhen {
            arms: vec![(yes, first)],
            else_expr: skipped,
        });
        let trimmed = a.intern(ExprNode::Trim(case));
        let cell = Scalar::Str("  Δelta  ".into());
        let Scalar::Str(text) = &cell else {
            unreachable!()
        };
        let Scalar::Str(default) = &a.params[0] else {
            unreachable!()
        };
        for (input, expected) in [(&cell, text.trim()), (&Scalar::Null, default.trim())] {
            let result = eval_row(
                &a.nodes,
                &a.params,
                trimmed,
                &|f| {
                    assert_eq!(f, FieldId(0));
                    Ok::<_, EvalError>(FieldValue::borrowed(input))
                },
                None,
            )
            .unwrap();
            let FieldValue::Text(Cow::Borrowed(actual)) = result else {
                panic!("copied branch")
            };
            assert_eq!(actual, expected);
            assert_eq!(actual.as_ptr(), expected.as_ptr());
        }

        let original = text.clone();
        let ptr = original.as_ptr();
        let input = std::cell::Cell::new(Some(original));
        let result = eval_fields(&a.nodes, &a.params, trimmed, &|_| {
            FieldValue::owned(Scalar::Str(input.take().unwrap()))
        })
        .unwrap();
        let Scalar::Str(actual) = result else {
            panic!()
        };
        assert_eq!(actual, "Δelta");
        assert_eq!(actual.as_ptr(), ptr);
    }

    #[test]
    fn borrowed_groups_validate_on_demand_and_keep_byte_buffers() {
        let mut a = PlanArena::for_schema(Vec::<u8>::schema());
        let slot = a.intern_checked(ExprNode::GroupSlot {
            generation: 1,
            slot: 0,
            ty: ValueType::of(ValueKind::Bytes, false),
        });
        let slots = [Scalar::Bytes(vec![42; 4096])];
        let result =
            eval_row::<EvalError>(&a.nodes, &[], slot, &|_| unreachable!(), Some((1, &slots)))
                .unwrap();
        let Scalar::Bytes(data) = &slots[0] else {
            unreachable!()
        };
        assert!(
            matches!(result, FieldValue::Bytes(Cow::Borrowed(v)) if v.as_ptr() == data.as_ptr())
        );
        let checked = a.intern(ExprNode::IsNull(slot));
        assert_eq!(
            eval_group_row(&a.nodes, &[], checked, 1, &[Scalar::F64(Real(f64::NAN))]),
            Err(EvalError::NonFiniteFloat)
        );
    }

    #[test]
    fn text_pattern_checks_its_parameter_first_but_membership_reads_its_input_first() {
        let mut a = PlanArena::for_schema(String::schema());
        let field = a.intern(ExprNode::Field(FieldId(0)));
        let pattern = a.push_binding(Scalar::Str("x".into())).unwrap();
        let list = a
            .push_binding(Scalar::List(vec![Scalar::Str("x".into())]))
            .unwrap();
        let contains = a.intern(ExprNode::Contains(field, pattern));
        let member = a.intern(ExprNode::InSet(field, list));
        let invalid = Scalar::F64(Real(f64::NAN));
        let params = [invalid.clone(), Scalar::List(vec![invalid])];
        let read = |_| Err(EvalError::DivisionByZero);
        assert_eq!(
            try_eval_fields(&a.nodes, &params, contains, &read),
            Err(EvalError::NonFiniteFloat)
        );
        assert_eq!(
            try_eval_fields(&a.nodes, &params, member, &read),
            Err(EvalError::DivisionByZero)
        );
    }

    #[test]
    fn group_key_moves_to_its_last_slot_and_the_complete_row_can_be_taken() {
        let spec = GroupSpec {
            generation: 0,
            keys: vec![ExprId(0)],
            slots: vec![
                GroupSlot::Key(0),
                GroupSlot::Aggregate(AggregateOp::Count),
                GroupSlot::Key(0),
            ],
            distinct: false,
        };
        let text = String::from("Ada");
        let original = text.as_ptr();
        let key = std::cell::Cell::new(Some(text));
        let mut fold = GroupFold::new(&[], &[], &spec);
        fold.observe_by(|_| Ok::<_, EvalError>(Scalar::Str(key.take().unwrap())))
            .unwrap();
        let mut row = fold.finish().unwrap().pop().unwrap();
        let allocation = row.as_ptr();
        let taken = ScalarRow::take_row(&mut row).unwrap();
        assert!(row.is_empty());
        assert_eq!(taken.as_slice().as_ptr(), allocation);
        let [Scalar::Str(copy), Scalar::U64(1), Scalar::Str(moved)] = taken.as_slice() else {
            panic!()
        };
        assert_eq!(moved, "Ada");
        assert_eq!(copy, moved);
        assert_ne!(copy.as_ptr(), original);
        assert_eq!(moved.as_ptr(), original);
    }

    #[test]
    fn mixed_projection_moves_payloads_after_checks_and_reuses_the_previous_row() {
        let mut arena = PlanArena::for_schema(<(String, Vec<u8>)>::schema());
        let name = arena.intern(ExprNode::Field(FieldId(0)));
        let bytes = arena.intern(ExprNode::Field(FieldId(1)));
        let length = arena.intern(ExprNode::ByteLen(name));
        let ids = [bytes, name, length, name];
        let mut project = projector(&arena.nodes, &arena.params, None, &ids);
        let mut previous = None;
        for text in ["Ada", "Δ"] {
            let mut row = Vec::with_capacity(4);
            let name = text.to_owned();
            let data = vec![7u8; 12];
            let (name_ptr, data_ptr) = (name.as_ptr(), data.as_ptr());
            row.extend([Scalar::Str(name), Scalar::Bytes(data)]);
            let buffer = row.as_ptr();
            project(&mut row).unwrap();
            if let Some(ptr) = previous {
                assert_eq!(row.as_ptr(), ptr);
            }
            previous = Some(buffer);
            let (data, copy, len, moved) =
                <(Vec<u8>, String, u64, String)>::take_row(&mut row).unwrap();
            assert_eq!(data.as_ptr(), data_ptr);
            assert_eq!(len, text.len() as u64);
            assert_eq!(copy, text);
            assert_eq!(moved, text);
            assert_eq!(moved.as_ptr(), name_ptr);
            assert_ne!(copy.as_ptr(), name_ptr);
        }
    }

    #[test]
    fn direct_outputs_validate_in_expression_order_and_skip_unused_cells() {
        let mut arena = PlanArena::for_schema(<(u64, f64)>::schema());
        let n = arena.intern(ExprNode::Field(FieldId(0)));
        let bad = arena.intern(ExprNode::Field(FieldId(1)));
        let div = arena.intern(ExprNode::Arith(ArithOp::Div, n, n));
        let run = |ids: &[ExprId]| {
            let mut row = vec![Scalar::U64(0), Scalar::F64(Real(f64::NAN))];
            let ptr = row.as_ptr();
            projector(&arena.nodes, &arena.params, None, ids)(&mut row)?;
            assert_eq!(ptr, row.as_ptr());
            Ok::<_, EvalError>(row)
        };
        assert_eq!(run(&[n]), Ok(vec![Scalar::U64(0)]));
        assert_eq!(run(&[n, bad]), Err(EvalError::NonFiniteFloat));
        assert_eq!(run(&[div, bad]), Err(EvalError::DivisionByZero));
        assert_eq!(run(&[bad, div]), Err(EvalError::NonFiniteFloat));
    }

    #[test]
    fn sort_preserves_ties_and_leaves_rows_intact_on_a_failed_key() {
        let keys = [
            SortSpec {
                expr: ExprId(0),
                dir: SortDir::Asc,
            },
            SortSpec {
                expr: ExprId(1),
                dir: SortDir::Desc,
            },
        ];
        // Exhaust every permutation of six identities, including ties on both keys.
        for mut n in 0..720 {
            let mut rows = [0u64, 1, 2, 3, 4, 5];
            for end in (1..rows.len()).rev() {
                rows.swap(end, n % (end + 1));
                n /= end + 1;
            }
            let mut expected = rows;
            expected.sort_by_key(|&i| (i % 2, std::cmp::Reverse(i / 3)));
            sort_by_keys(&mut rows, &keys, |id, &i| {
                Ok::<_, ()>(Scalar::U64(if id == ExprId(0) { i % 2 } else { i / 3 }))
            })
            .unwrap();
            assert_eq!(rows, expected);
        }

        let mut rows = [3, 0, 2, 1];
        let calls = std::cell::Cell::new(0);
        let result = sort_by_keys(&mut rows, &keys, |id, &i| {
            calls.set(calls.get() + 1);
            if i == 0 && id == ExprId(1) {
                Err(i)
            } else {
                Ok(Scalar::U64(i))
            }
        });
        assert_eq!(result, Err(0));
        assert_eq!(calls.get(), 4);
        assert_eq!(rows, [3, 0, 2, 1]);
    }

    #[test]
    fn repeated_operands_match_individual_steps() {
        let expr = ExprId(0);
        let sum = |total| AggregateOp::Sum { expr, total };
        let avg = AggregateOp::Avg { expr };
        let real = |v| Scalar::F64(Real(v));
        let decimal = |v| Scalar::Decimal(Decimal::from(v));
        let check = |ops: &[AggregateOp], runs: &[(Scalar, u64)]| {
            let fold = |batch: bool| -> Result<Vec<Scalar>, EvalError> {
                let mut accs = ops
                    .iter()
                    .copied()
                    .map(AggregateAcc::from_op)
                    .collect::<Vec<_>>();
                for (v, n) in runs {
                    if batch {
                        AggregateAcc::step_run(&mut accs, ops, std::iter::empty(), *n, |_| {
                            Ok::<_, EvalError>(v.clone())
                        })?;
                    } else {
                        for _ in 0..*n {
                            for (acc, op) in accs.iter_mut().zip(ops) {
                                acc.step_scalar(if op.expr().is_none() {
                                    Scalar::Null
                                } else {
                                    v.clone()
                                })?;
                            }
                        }
                    }
                }
                accs.into_iter().map(AggregateAcc::finish).collect()
            };
            assert_eq!(fold(true), fold(false), "{runs:?}");
        };
        let i = Scalar::I64;
        check(
            &[
                AggregateOp::Count,
                sum(ValueKind::I64),
                avg,
                AggregateOp::Min { expr },
                AggregateOp::Max { expr },
            ],
            &[
                (Scalar::Null, 5),
                (i(i64::MAX), 2),
                (i(-1), 1),
                (i(-i64::MAX), 2),
            ],
        );
        check(&[sum(ValueKind::U64)], &[(Scalar::U64(u64::MAX), 2)]);
        check(
            &[sum(ValueKind::F64), avg],
            &[(real(0.1), 10), (real(-1.0), 1)],
        );
        check(&[avg], &[(real(f64::MAX), 4)]);
        check(&[sum(ValueKind::F64)], &[(real(f64::MAX), 2)]);
        check(
            &[sum(ValueKind::Decimal), avg],
            &[(decimal(3i64), 7), (Scalar::Null, 2)],
        );
        check(
            &[sum(ValueKind::Decimal)],
            &[(Scalar::Decimal(Decimal::MAX), 2)],
        );
        check(
            &[AggregateOp::Min { expr }],
            &[(real(f64::NAN), 0), (real(3.0), 5)],
        );
    }

    #[test]
    fn first_row_failure_precedes_overflow_on_a_later_copy() {
        let ops = [AggregateOp::Count, AggregateOp::Max { expr: ExprId(0) }];
        let run = |start, value: Result<Scalar, EvalError>| {
            let mut accs = [AggregateAcc::Count(start), AggregateAcc::Max(None)];
            AggregateAcc::step_run(&mut accs, &ops, std::iter::empty(), 2, |_| value.clone())
        };
        assert_eq!(
            run(u64::MAX - 1, Err(EvalError::DivisionByZero)),
            Err(EvalError::DivisionByZero)
        );
        assert_eq!(
            run(u64::MAX, Err(EvalError::DivisionByZero)),
            Err(EvalError::ArithmeticOverflow)
        );
        assert_eq!(
            run(u64::MAX - 1, Ok(Scalar::Null)),
            Err(EvalError::ArithmeticOverflow)
        );
    }
}
