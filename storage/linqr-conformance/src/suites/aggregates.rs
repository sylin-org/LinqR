use super::*;

pub(crate) fn aggregates<D: ConformanceTarget>(
    driver: &D,
    outcomes: &mut Vec<TckOutcome>,
    work: &[WorkItem],
) {
    let sum = WorkItem::plan()
        .query(|w| !w.done)
        .order_by(|w| w.id)
        .skip(1)
        .sum(|w| w.points);
    let (tpl, params) = lower_to_physical(None, sum.plan(), Fetch::All).unwrap();
    let want: i64 = work
        .iter()
        .filter(|w| !w.done)
        .skip(1)
        .map(|w| w.points)
        .sum();
    outcomes.push(match driver.execute_aggregate(work, &tpl, &params) {
        Ok(vals) if vals == [Scalar::I64(want)] => TckOutcome::Verified(CapabilityTag::CheckedSum),
        Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::CheckedSum),
        other => TckOutcome::Failed {
            case_name: "sum_filtered_window",
            capability: CapabilityTag::CheckedSum,
            reason: format!("expected [I64({want})], got {other:?}"),
        },
    });

    let mut extremes = work[..3].to_vec();
    for (row, points) in extremes.iter_mut().zip([i64::MAX, 1, -1]) {
        row.points = points;
    }
    for (case_name, selection) in [
        (
            "sum_associative_cancellation_asc",
            WorkItem::plan().order_by(|w| w.id).select(|w| w.points),
        ),
        (
            "sum_associative_cancellation_desc",
            WorkItem::plan()
                .order_by(|w| w.id.desc())
                .select(|w| w.points),
        ),
    ] {
        let sum = selection.sum(|points| *points);
        let (tpl, params) = lower_to_physical(None, sum.plan(), Fetch::All).unwrap();
        let want = eval_fused_aggregate(&tpl, &params, &extremes)
            .expect("associative i128 sum fits in i64");
        assert_eq!(want, vec![Scalar::I64(i64::MAX)]);
        outcomes.push(match driver.execute_aggregate(&extremes, &tpl, &params) {
            Ok(vals) if vals == want => TckOutcome::Verified(CapabilityTag::CheckedSum),
            Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::CheckedSum),
            other => TckOutcome::Failed {
                case_name,
                capability: CapabilityTag::CheckedSum,
                reason: format!(
                    "expected associative sum [I64({})], got {other:?}",
                    i64::MAX
                ),
            },
        });
    }

    let overflow_pair = extremes[..2].to_vec();
    let selection = WorkItem::plan().order_by(|w| w.id).select(|w| w.points);
    let sum = selection.sum(|points| *points);
    let (tpl, params) = lower_to_physical(None, sum.plan(), Fetch::All).unwrap();
    outcomes.push(
        match driver.execute_aggregate(&overflow_pair, &tpl, &params) {
            Err(StorageError::Eval(EvalError::ArithmeticOverflow)) => {
                TckOutcome::Verified(CapabilityTag::CheckedSum)
            }
            Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::CheckedSum),
            other => TckOutcome::Failed {
                case_name: "sum_final_total_overflow",
                capability: CapabilityTag::CheckedSum,
                reason: format!(
                    "expected overflow for final total outside i64 range, got {other:?}"
                ),
            },
        },
    );

    let selection = WorkItem::plan()
        .query(|w| !w.done)
        .order_by(|w| w.id)
        .skip(1)
        .take(2)
        .select(|w| w.points);
    let summary = selection.aggregate(|g| (g.count(), g.sum()));
    let (tpl, params) = lower_to_physical(None, summary.plan(), Fetch::All).unwrap();
    let want = eval_fused_aggregate(&tpl, &params, work).expect("valid summary fixture");
    outcomes.push(match driver.execute_aggregate(work, &tpl, &params) {
        Ok(result) if result == want => TckOutcome::Verified(CapabilityTag::CountAndCheckedSum),
        Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::CountAndCheckedSum),
        other => TckOutcome::Failed {
            case_name: "summary_filtered_window",
            capability: CapabilityTag::CountAndCheckedSum,
            reason: format!("expected {want:?}, got {other:?}"),
        },
    });

    let summary_sel = WorkItem::plan().order_by(|w| w.id).select(|w| w.points);
    let summary = summary_sel.aggregate(|g| (g.count(), g.sum()));
    let (tpl, params) = lower_to_physical(None, summary.plan(), Fetch::All).unwrap();
    let want = eval_fused_aggregate(&tpl, &params, &extremes).expect("valid associative summary");
    assert_eq!(want, vec![Scalar::U64(3), Scalar::I64(i64::MAX)]);
    outcomes.push(match driver.execute_aggregate(&extremes, &tpl, &params) {
        Ok(result) if result == want => TckOutcome::Verified(CapabilityTag::CountAndCheckedSum),
        Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::CountAndCheckedSum),
        other => TckOutcome::Failed {
            case_name: "summary_associative_cancellation",
            capability: CapabilityTag::CountAndCheckedSum,
            reason: format!("expected {want:?}, got {other:?}"),
        },
    });
    outcomes.push(
        match driver.execute_aggregate(&overflow_pair, &tpl, &params) {
            Err(StorageError::Eval(EvalError::ArithmeticOverflow)) => {
                TckOutcome::Verified(CapabilityTag::CountAndCheckedSum)
            }
            Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::CountAndCheckedSum),
            other => TckOutcome::Failed {
                case_name: "summary_final_total_overflow",
                capability: CapabilityTag::CountAndCheckedSum,
                reason: format!(
                    "expected overflow for final total outside i64 range, got {other:?}"
                ),
            },
        },
    );

    // WholeQueryExtremesAndAvg: `min`, `max` (including declaration-order enums & empty/null populations),
    // `avg`, and multi-measure `aggregate`.
    {
        let check_agg = |outcomes: &mut Vec<TckOutcome>,
                         case_name: &'static str,
                         data: &[WorkItem],
                         plan: &LogicalPlan<WorkItem>| {
            let expected =
                eval_unfused_aggregate(None, plan, data).expect("reference aggregate succeeded");
            let (tpl, params) = lower_to_physical(None, plan, Fetch::All).unwrap();
            assert_eq!(
                eval_fused_aggregate(&tpl, &params, data).expect("fused aggregate succeeded"),
                expected,
            );
            outcomes.push(match driver.execute_aggregate(data, &tpl, &params) {
                Ok(actual) if actual == expected => {
                    TckOutcome::Verified(CapabilityTag::WholeQueryExtremesAndAvg)
                }
                Err(e) if e.is_refusal() => {
                    TckOutcome::Unsupported(CapabilityTag::WholeQueryExtremesAndAvg)
                }
                other => TckOutcome::Failed {
                    case_name,
                    capability: CapabilityTag::WholeQueryExtremesAndAvg,
                    reason: format!("expected {expected:?}, got {other:?}"),
                },
            });
        };

        let mut cancellation = work[..3].to_vec();
        for (item, points) in cancellation
            .iter_mut()
            .zip([1_i64 << 54, 1, -(1_i64 << 54)])
        {
            item.points = points;
        }
        let pair = WorkItem::plan()
            .order_by(|w| w.id)
            .select(|w| (w.points, w.points + 0));
        let means = pair.aggregate(|g| (g.0.avg(), g.1.avg()));
        check_agg(
            outcomes,
            "equivalent_integer_means",
            &cancellation,
            means.plan(),
        );

        // A mean is finite even when neither the naive total nor the raw
        // difference in a running update is representable.
        let values =
            [(1, f64::MAX), (2, f64::MAX), (3, -f64::MAX)].map(|(id, ratio)| Measurement {
                id,
                ratio,
                level: 0.0,
                drift: None,
            });
        let plan = Measurement::plan().order_by(|m| m.id).select(|m| m.ratio);
        let mean = plan.aggregate(|g| g.avg());
        let (tpl, params) = lower_to_physical(None, mean.plan(), Fetch::All).unwrap();
        let target = f64::MAX / 3.0;
        let capability = CapabilityTag::WholeQueryExtremesAndAvg;
        outcomes.push(match driver.execute_aggregate(&values, &tpl, &params) {
            Ok(row)
                if matches!(&row[..], [Scalar::F64(Real(x))]
                if x.to_bits().abs_diff(target.to_bits()) <= 1) =>
            {
                TckOutcome::Verified(capability)
            }
            Err(e) if e.is_refusal() => TckOutcome::Unsupported(capability),
            other => TckOutcome::Failed {
                case_name: "finite_mean_overflowing_total",
                capability,
                reason: format!("expected {target:e} within one ULP, got {other:?}"),
            },
        });

        // 1. Multi-measure filtered extremes & exact power-of-two average (`5 + 8 + 3 + 2 = 18`, count 4, avg 4.5),
        //    plus declaration-order enum `Min`/`Max` (`Low` and `Critical`; lexical order would yield `Critical` and `Medium`).
        let open_proj = WorkItem::plan()
            .query(|w| !w.done)
            .select(|w| (w.points, w.meta.priority, w.meta.reviewer));
        let open = open_proj.aggregate(|g| {
            (
                g.count(),
                (g.0.min(), g.0.max(), g.0.avg()),
                (g.1.min(), g.1.max()),
                (g.2.min(), g.2.max()),
            )
        });
        check_agg(
            outcomes,
            "whole_query_open_extremes_enum_and_avg",
            work,
            open.plan(),
        );

        // 2. Empty population (`count = 0`, `min/max/avg = Null`).
        let empty_proj = WorkItem::plan()
            .query(|w| w.id > 9_999)
            .select(|w| (w.points, w.meta.priority));
        let empty =
            empty_proj.aggregate(|g| (g.count(), g.0.min(), g.0.max(), g.0.avg(), g.1.min()));
        check_agg(
            outcomes,
            "whole_query_empty_extremes_and_avg",
            work,
            empty.plan(),
        );

        // 3. Non-empty population where the nullable measure is all-null (`count = 3`, `min/max = Null`).
        let all_null_rev = WorkItem::plan()
            .query(|w| w.meta.reviewer.is_none())
            .aggregate(|g| (g.count(), g.meta.reviewer.min(), g.meta.reviewer.max()));
        check_agg(
            outcomes,
            "whole_query_all_null_measure_extremes",
            work,
            all_null_rev.plan(),
        );
    }

    // GroupByAggregate: single, nullable, enum, and composite keys + measures + post-group HAVING, ORDER BY, windows, Count & Exists.
    {
        let check_grouped = |outcomes: &mut Vec<TckOutcome>,
                             case_name: &'static str,
                             data: &[WorkItem],
                             plan: &LogicalPlan<WorkItem>,
                             order_state: OrderState| {
            let expected = eval_unfused_projected(None, plan, data)
                .expect("reference grouped query succeeded");
            let (tpl, params) = lower_to_physical(None, plan, Fetch::All).unwrap();
            assert_eq!(
                eval_fused_projected(&tpl, &params, data).expect("fused grouped query succeeded"),
                expected,
            );
            outcomes.push(match driver.execute_projected(data, &tpl, &params) {
                Ok(actual) if rows_match_by_order_state(&expected, &actual, order_state) => {
                    TckOutcome::Verified(CapabilityTag::GroupByAggregate)
                }
                Err(e) if e.is_refusal() => {
                    TckOutcome::Unsupported(CapabilityTag::GroupByAggregate)
                }
                other => TckOutcome::Failed {
                    case_name,
                    capability: CapabilityTag::GroupByAggregate,
                    reason: format!("expected {expected:?}, got {other:?}"),
                },
            });
        };

        // 1. Group by `done` with `count`, `min`, `max`, `avg`, and declaration-order enum extremes,
        //    followed by post-group `HAVING` (`count >= 3`) and total-order `ORDER BY`.
        let by_done = WorkItem::plan()
            .group_by(|w| w.done)
            .select(|g| {
                (
                    g.key(),
                    g.count(),
                    g.points.min(),
                    g.points.max(),
                    g.points.avg(),
                    (g.meta.priority.min(), g.meta.priority.max()),
                )
            })
            .query(|r| r.1 >= 3)
            .order_by(|r| r.0);
        check_grouped(
            outcomes,
            "group_by_bool_having_and_enum_extremes",
            work,
            &by_done,
            by_done.order_state(OrderState::UnorderedBag),
        );

        // 2. Group by nullable `Option<String>` (`None` forms its own group) + `sum` + post-group sort + skip/take window.
        let by_reviewer = WorkItem::plan()
            .query(|w| w.points >= 2)
            .group_by(|w| w.meta.reviewer)
            .select(|g| (g.key(), g.count(), g.points.sum(), g.points.max()))
            .order_by(|r| ((r.1, SortDir::Desc), r.0))
            .skip(1)
            .take(2);
        check_grouped(
            outcomes,
            "group_by_nullable_reviewer_windowed",
            work,
            &by_reviewer,
            by_reviewer.order_state(OrderState::UnorderedBag),
        );

        // 3. Associative per-group integer sum (`[i64::MAX, 1, -1]` cancels in `i128` to `i64::MAX`)
        //    and checked overflow when the final group sum exceeds `i64::MAX` (`[i64::MAX, 1]`).
        let mut group_extremes = work[..3].to_vec();
        for (row, points) in group_extremes.iter_mut().zip([i64::MAX, 1, -1]) {
            row.done = false;
            row.points = points;
        }
        let cancel_group = WorkItem::plan()
            .order_by(|w| w.id)
            .group_by(|w| w.done)
            .select(|g| (g.key(), g.points.sum()));
        check_grouped(
            outcomes,
            "group_by_associative_sum_cancellation",
            &group_extremes,
            &cancel_group,
            OrderState::UnorderedBag,
        );

        let group_overflow_rows = group_extremes[..2].to_vec();
        assert_eq!(
            eval_unfused_projected(None, &cancel_group, &group_overflow_rows),
            Err(EvalError::ArithmeticOverflow),
        );
        let (ov_tpl, ov_params) = lower_to_physical(None, &cancel_group, Fetch::All).unwrap();
        assert_eq!(
            eval_fused_projected(&ov_tpl, &ov_params, &group_overflow_rows),
            Err(EvalError::ArithmeticOverflow),
        );
        outcomes.push(
            match driver.execute_projected(&group_overflow_rows, &ov_tpl, &ov_params) {
                Err(StorageError::Eval(EvalError::ArithmeticOverflow)) => {
                    TckOutcome::Verified(CapabilityTag::GroupByAggregate)
                }
                Err(e) if e.is_refusal() => {
                    TckOutcome::Unsupported(CapabilityTag::GroupByAggregate)
                }
                other => TckOutcome::Failed {
                    case_name: "group_by_checked_sum_overflow",
                    capability: CapabilityTag::GroupByAggregate,
                    reason: format!("expected per-group checked overflow, got {other:?}"),
                },
            },
        );

        // 4. Group by composite key `(done, priority)` + post-group `Count` and `Exists`.
        let by_composite = WorkItem::plan()
            .group_by(|w| (w.done, w.meta.priority))
            .select(|g| (g.key(), g.count()))
            .query(q!(|r| r.0.0 || r.1 >= 1));
        check_grouped(
            outcomes,
            "group_by_composite_key",
            work,
            &by_composite,
            by_composite.order_state(OrderState::UnorderedBag),
        );
        let expected_group_cnt = eval_unfused_projected(None, &by_composite, work)
            .unwrap()
            .len();
        let (cnt_tpl, cnt_params) =
            lower_to_physical(None, by_composite.count().plan(), Fetch::All).unwrap();
        outcomes.push(match driver.execute_count(work, &cnt_tpl, &cnt_params) {
            Ok(c) if c == expected_group_cnt => {
                TckOutcome::Verified(CapabilityTag::GroupByAggregate)
            }
            Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::GroupByAggregate),
            other => TckOutcome::Failed {
                case_name: "group_by_post_group_count",
                capability: CapabilityTag::GroupByAggregate,
                reason: format!("expected count {expected_group_cnt}, got {other:?}"),
            },
        });
    }

    // Final output is evaluated after ordering and limiting. An engine that projects
    // while building its sort sees the discarded overflow on the first input row.
    let mut candidates = work[..2].to_vec();
    candidates[0].points = i64::MAX;
    candidates[1].points = -1;
    let selected = WorkItem::plan()
        .order_by(|w| (w.points, w.id))
        .take(1)
        .select(|w| w.points + 1);
    check_projected(
        driver,
        outcomes,
        &candidates,
        "checked_output_after_take",
        CapabilityTag::CheckedProjection,
        &selected,
        OrderState::TotalOrder,
    );

    // A terminal may suppress the row, never an error produced by the group or key.
    let mut pair = work[..2].to_vec();
    pair.sort_by_key(|r| r.id);
    pair[0].points = 2;
    pair[1].points = 0;
    // A cursor may return the answer before it encounters a later invalid row.
    // Reverse the established order to put the same failure inside the prefix.
    let capability = CapabilityTag::MultiBlockStageBarrier;
    for (name, plan, expected) in [
        (
            "decisive_prefix",
            WorkItem::plan().order_by(|w| w.id),
            Ok(true),
        ),
        (
            "failure_in_prefix",
            WorkItem::plan().order_by(|w| w.id.desc()),
            Err(EvalError::DivisionByZero),
        ),
    ] {
        let plan = plan.query(|w| 10 / w.points > 0);
        let (tpl, params) = lower_to_physical(None, plan.exists().plan(), Fetch::All).unwrap();
        outcomes.push(match driver.execute_exists(&pair, &tpl, &params) {
            Ok(v) if expected == Ok(v) => TckOutcome::Verified(capability),
            Err(StorageError::Eval(e)) if expected.as_ref().err() == Some(&e) => {
                TckOutcome::Verified(capability)
            }
            Err(e) if e.is_refusal() => TckOutcome::Unsupported(capability),
            other => TckOutcome::Failed {
                case_name: name,
                capability,
                reason: format!("expected {expected:?}, got {other:?}"),
            },
        });
    }
    let grouped = WorkItem::plan()
        .group_by(|w| w.id)
        .select(|g| (g.key(), ((g.points + 10) / g.points).sum()))
        .order_by(|g| g.0.desc())
        .take(1);
    let distinct = WorkItem::plan()
        .order_by(|w| w.id)
        .select(|w| (w.points + 10) / w.points)
        .distinct()
        .take(1);
    let ranked = WorkItem::plan()
        .order_by(|w| (w.points + 10) / w.points)
        .order_by(|w| w.id)
        .select(|w| w.id);
    for (capability, plan) in [
        (CapabilityTag::MultiBlockStageBarrier, &*ranked),
        (CapabilityTag::GroupByAggregate, &*grouped),
        (CapabilityTag::DistinctStage, &*distinct),
    ] {
        check_projected_error(
            driver,
            outcomes,
            &pair,
            "checked_stage_rows",
            capability,
            plan,
            EvalError::DivisionByZero,
        );
        for limit in [None, Some(1)] {
            let (tpl, params) =
                lower_to_physical(None, &plan.clone().counting(limit), Fetch::All).unwrap();
            let (case_name, result) = if tpl.demand == TerminalDemand::Exists {
                (
                    "checked_stage_exists",
                    driver.execute_exists(&pair, &tpl, &params).map(usize::from),
                )
            } else {
                (
                    "checked_stage_count",
                    driver.execute_count(&pair, &tpl, &params),
                )
            };
            outcomes.push(match result {
                Err(StorageError::Eval(EvalError::DivisionByZero)) => {
                    TckOutcome::Verified(capability)
                }
                Err(e) if e.is_refusal() => TckOutcome::Unsupported(capability),
                other => TckOutcome::Failed {
                    case_name,
                    capability,
                    reason: format!("expected division by zero, got {other:?}"),
                },
            });
        }
    }

    // A filter chooses the rows a later expression can see, and the row it hides here fails
    // the later one. The filter is four comparisons and the later predicate one division: an
    // engine that moves a predicate over a group key below the grouping, and orders what it
    // finds there by cost, divides first.
    let seen = WorkItem::plan()
        .query(|w| w.points == 1 || w.points == 2 || w.points == 3 || w.points == 4);
    let grouped = seen
        .clone()
        .group_by(|w| w.points)
        .select(|g| (g.key(), g.count()))
        .query(|g| 10 / g.0 > 0);
    let distinct = seen
        .select(|w| w.points)
        .distinct()
        .query(|points| 10 / *points > 0);
    for (capability, plan) in [
        (CapabilityTag::GroupByAggregate, &*grouped),
        (CapabilityTag::DistinctStage, &*distinct),
    ] {
        check_projected(
            driver,
            outcomes,
            &pair,
            "filter_over_group_key_stays_above_the_grouping",
            capability,
            plan,
            OrderState::UnorderedBag,
        );
    }
}
