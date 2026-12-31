use super::*;

pub(crate) fn decimal<D: ConformanceTarget>(driver: &D, outcomes: &mut Vec<TckOutcome>) {
    // 26. DecimalColumnAndArith: exact `Decimal` storage, round-trip, trailing-zero equivalence,
    //     numeric-vs-lexical ordering, nullable 2VL equality, checked `+`/`-`/`*` arithmetic &
    //     overflow, whole-query `sum`/`min`/`max`/`avg`, and `group_by` on a `Decimal` key.
    {
        let dec_orders = tck_decimal_orders();
        let dec_lines = tck_decimal_lines();
        assert_eq!(dec("12.50"), dec("12.5"));

        // Round-trip `execute_rows` & `ORDER BY` asc/desc across negative, zero, scale 0..=18,
        // and values where lexical string order disagrees with numeric order.
        check_rows(
            driver,
            outcomes,
            &dec_orders,
            "decimal_orders_round_trip_and_sort_asc",
            CapabilityTag::DecimalColumnAndArith,
            LedgerOrder::plan().order_by(|o| (o.tax_rate, o.id)),
        );
        check_rows(
            driver,
            outcomes,
            &dec_lines,
            "decimal_lines_round_trip_and_sort_asc",
            CapabilityTag::DecimalColumnAndArith,
            LedgerLine::plan().order_by(|l| (l.unit_price, l.id)),
        );
        check_rows(
            driver,
            outcomes,
            &dec_lines,
            "decimal_lines_sort_desc_explicit",
            CapabilityTag::DecimalColumnAndArith,
            LedgerLine::plan().order_by(q!(|l| ((l.unit_price, SortDir::Desc), l.id))),
        );

        // Equality (including trailing-zero equivalence `"12.5"` == `"12.50"`) & ordered comparisons (`<`, `>=`).
        let d_12_5 = dec("12.5");
        let d_2 = dec("2.0");
        let d_neg2 = dec("-2.0");
        check_rows(
            driver,
            outcomes,
            &dec_lines,
            "decimal_trailing_zero_equality",
            CapabilityTag::DecimalColumnAndArith,
            LedgerLine::plan().query(move |l| l.unit_price == d_12_5),
        );
        check_rows(
            driver,
            outcomes,
            &dec_lines,
            "decimal_ordered_ge_numeric_vs_lexical",
            CapabilityTag::DecimalColumnAndArith,
            LedgerLine::plan()
                .query(move |l| l.unit_price >= d_2)
                .order_by(|l| (l.unit_price, l.id)),
        );
        check_rows(
            driver,
            outcomes,
            &dec_lines,
            "decimal_ordered_lt_negative_explicit",
            CapabilityTag::DecimalColumnAndArith,
            LedgerLine::plan()
                .query(q!(|l| l.unit_price < d_neg2))
                .order_by(|l| (l.unit_price, l.id)),
        );

        // Nullable `Option<Decimal>` two-valued equality (`None != Some(5.0)` is `true`).
        let c5 = Some(dec("5.0"));
        check_rows(
            driver,
            outcomes,
            &dec_orders,
            "decimal_nullable_2vl_ne_some",
            CapabilityTag::DecimalColumnAndArith,
            LedgerOrder::plan()
                .query(move |o| o.credit != c5)
                .order_by(|o| o.id),
        );
        check_rows(
            driver,
            outcomes,
            &dec_orders,
            "decimal_nullable_eq_none_and_some_explicit",
            CapabilityTag::DecimalColumnAndArith,
            LedgerOrder::plan()
                .query(q!(|o| o.credit.is_none() || o.credit == Some(d_12_5)))
                .order_by(|o| o.id),
        );

        // Checked `+`, `-`, `*` arithmetic in filters (`0.1 + 0.2 == 0.3`, `12.50 - 0.25 == 12.25`) and projections.
        let d_03 = dec("0.3");
        let d_12_25 = dec("12.25");
        let d_10 = dec("10.0");
        check_rows(
            driver,
            outcomes,
            &dec_lines,
            "decimal_exact_base10_add_sub_filter",
            CapabilityTag::DecimalColumnAndArith,
            LedgerLine::plan()
                .query(move |l| {
                    l.unit_price + l.rebate.unwrap_or(Decimal::ZERO) == d_03
                        || l.unit_price - l.rebate.unwrap_or(Decimal::ZERO) == d_12_25
                })
                .order_by(|l| l.id),
        );
        let arith_proj = LedgerLine::plan()
            .query(q!(|l| l.qty * l.unit_price
                - l.rebate.unwrap_or(Decimal::ZERO)
                >= d_10))
            .order_by(|l| l.id)
            .select(|l| {
                (
                    l.id,
                    l.qty * l.unit_price,
                    l.unit_price + l.rebate.unwrap_or(Decimal::ZERO),
                    l.qty * l.unit_price - l.rebate.unwrap_or(Decimal::ZERO),
                )
            });
        check_projected(
            driver,
            outcomes,
            &dec_lines,
            "decimal_checked_arith_filter_and_projection",
            CapabilityTag::DecimalColumnAndArith,
            &arith_proj,
            arith_proj.order_state(OrderState::UnorderedBag),
        );
        let arith_proj_q = LedgerLine::plan()
            .query(|l| l.id <= 9)
            .order_by(|l| l.id)
            .select(q!(|l| (
                l.id,
                l.unit_price * l.qty + l.rebate.unwrap_or(Decimal::ZERO)
            )));
        check_projected(
            driver,
            outcomes,
            &dec_lines,
            "decimal_checked_arith_projection_explicit",
            CapabilityTag::DecimalColumnAndArith,
            &arith_proj_q,
            arith_proj_q.order_state(OrderState::UnorderedBag),
        );

        // Checked arithmetic overflow: multiplying `Decimal::MAX_MANTISSA` (`2^96 - 1`) by `2`,
        // and checked `Sum` overflow before cancellation.
        let max_dec = Decimal::try_new(Decimal::MAX_MANTISSA, 0).expect("valid max Decimal");
        let overflow_lines = vec![LedgerLine {
            id: 1,
            order_id: 1,
            line_no: 1,
            sku: "OVF".into(),
            qty: Decimal::from(2),
            unit_price: max_dec,
            rebate: None,
        }];
        let tiny = Decimal::new(1, Decimal::MAX_SCALE);
        for (case_name, plan) in [
            (
                "decimal_mul_overflow",
                LedgerLine::plan().select(|l| l.unit_price * l.qty),
            ),
            (
                "decimal_addition_cannot_round_away_left_operand",
                LedgerLine::plan().select(q!(|l| tiny + l.unit_price)),
            ),
            (
                "decimal_subtraction_cannot_round_away_right_operand",
                LedgerLine::plan().select(q!(|l| l.unit_price - tiny)),
            ),
        ] {
            check_projected_error(
                driver,
                outcomes,
                &overflow_lines,
                case_name,
                CapabilityTag::DecimalColumnAndArith,
                &plan,
                EvalError::ArithmeticOverflow,
            );
        }

        let precise_product = LedgerLine {
            id: 1,
            order_id: 1,
            line_no: 1,
            sku: "EXACT".into(),
            // A 36-digit coefficient that normalizes to the integer 10000001.
            unit_price: dec("37252902984619140625e-28"),
            qty: dec("2684354828435456"),
            rebate: None,
        };
        let almost_one = dec("1.0000000000000000000000000001");
        let rounded_product = LedgerLine {
            unit_price: almost_one,
            qty: almost_one,
            ..precise_product.clone()
        };
        let product = LedgerLine::plan().select(q!(|l| l.unit_price * l.qty));
        check_projected(
            driver,
            outcomes,
            &[precise_product],
            "decimal_product_normalizes_exactly",
            CapabilityTag::DecimalColumnAndArith,
            &product,
            OrderState::UnorderedBag,
        );
        check_projected_error(
            driver,
            outcomes,
            &[rounded_product],
            "decimal_product_detects_rounded_digits",
            CapabilityTag::DecimalColumnAndArith,
            &product,
            EvalError::ArithmeticOverflow,
        );

        let sum_ovf_lines = vec![
            LedgerLine {
                id: 1,
                order_id: 1,
                line_no: 1,
                sku: "A".into(),
                qty: Decimal::ONE,
                unit_price: max_dec,
                rebate: None,
            },
            LedgerLine {
                id: 2,
                order_id: 1,
                line_no: 2,
                sku: "B".into(),
                qty: Decimal::ONE,
                unit_price: Decimal::ONE,
                rebate: None,
            },
            LedgerLine {
                id: 3,
                order_id: 1,
                line_no: 3,
                sku: "C".into(),
                qty: Decimal::ONE,
                unit_price: -Decimal::ONE,
                rebate: None,
            },
        ];
        let sum_ovf_plan = LedgerLine::plan()
            .order_by(|l| l.id)
            .select(|l| l.unit_price);
        let sum = sum_ovf_plan.sum(|price| *price);
        assert_eq!(
            eval_unfused_aggregate(None, sum.plan(), &sum_ovf_lines),
            Err(EvalError::ArithmeticOverflow),
        );
        let (sum_ovf_tpl, sum_ovf_params) =
            lower_to_physical(None, sum.plan(), Fetch::All).unwrap();
        outcomes.push(
            match driver.execute_aggregate(&sum_ovf_lines, &sum_ovf_tpl, &sum_ovf_params) {
                Err(StorageError::Eval(EvalError::ArithmeticOverflow)) => {
                    TckOutcome::Verified(CapabilityTag::DecimalColumnAndArith)
                }
                Err(e) if e.is_refusal() => {
                    TckOutcome::Unsupported(CapabilityTag::DecimalColumnAndArith)
                }
                other => TckOutcome::Failed {
                    case_name: "decimal_sum_overflow_before_cancellation",
                    capability: CapabilityTag::DecimalColumnAndArith,
                    reason: format!("expected checked Decimal sum overflow, got {other:?}"),
                },
            },
        );

        // Whole-query aggregates through `Executor::exec_aggregate` (`Count`, `Sum`, `Min`, `Max`, `Avg` via `TerminalDemand::Aggregate`).
        // Rows `{2, 4, 7, 9}` have `unit_price` in `[-2.25, 0, 2.0, 12.5]` (sum = `12.25`, count = `4`,
        // avg = `3.0625`, an exact binary fraction `49 / 16` with zero IEEE-754 rounding drift).
        let dyadic_sel = LedgerLine::plan()
            .query(|l| l.id == 2 || l.id == 4 || l.id == 7 || l.id == 9)
            .order_by(|l| l.id)
            .select(|l| (l.unit_price, l.rebate));
        let summary = dyadic_sel.aggregate(|g| {
            (
                g.count(),
                g.0.sum(),
                (g.0.min(), g.0.max(), g.0.avg()),
                (g.1.min(), g.1.max()),
            )
        });
        let expected_dec_agg = eval_unfused_aggregate(None, summary.plan(), &dec_lines)
            .expect("reference Decimal aggregate succeeded");
        let (dec_agg_tpl, dec_agg_params) =
            lower_to_physical(None, summary.plan(), Fetch::All).unwrap();
        assert_eq!(
            eval_fused_aggregate(&dec_agg_tpl, &dec_agg_params, &dec_lines).unwrap(),
            expected_dec_agg,
        );
        outcomes.push(
            match driver.execute_aggregate(&dec_lines, &dec_agg_tpl, &dec_agg_params) {
                Ok(actual) if actual == expected_dec_agg => {
                    TckOutcome::Verified(CapabilityTag::DecimalColumnAndArith)
                }
                Err(e) if e.is_refusal() => {
                    TckOutcome::Unsupported(CapabilityTag::DecimalColumnAndArith)
                }
                other => TckOutcome::Failed {
                    case_name: "decimal_whole_query_sum_min_max_avg",
                    capability: CapabilityTag::DecimalColumnAndArith,
                    reason: format!("expected {expected_dec_agg:?}, got {other:?}"),
                },
            },
        );

        let empty_dec_sel = LedgerLine::plan()
            .query(|l| l.id > 9_999)
            .select(|l| l.unit_price);
        let empty = empty_dec_sel.aggregate(|g| (g.count(), g.sum(), g.min(), g.max(), g.avg()));
        let expected_empty_dec = eval_unfused_aggregate(None, empty.plan(), &dec_lines).unwrap();
        let (empty_dec_tpl, empty_dec_params) =
            lower_to_physical(None, empty.plan(), Fetch::All).unwrap();
        outcomes.push(
            match driver.execute_aggregate(&dec_lines, &empty_dec_tpl, &empty_dec_params) {
                Ok(actual) if actual == expected_empty_dec => {
                    TckOutcome::Verified(CapabilityTag::DecimalColumnAndArith)
                }
                Err(e) if e.is_refusal() => {
                    TckOutcome::Unsupported(CapabilityTag::DecimalColumnAndArith)
                }
                other => TckOutcome::Failed {
                    case_name: "decimal_whole_query_empty_aggregates",
                    capability: CapabilityTag::DecimalColumnAndArith,
                    reason: format!("expected {expected_empty_dec:?}, got {other:?}"),
                },
            },
        );

        // `group_by` on a `Decimal` key (`0.08` and `0.080` collapse into one group) and summing a `Decimal` measure.
        let by_tax = LedgerOrder::plan()
            .group_by(|o| o.tax_rate)
            .select(|g| {
                (
                    g.key(),
                    g.count(),
                    (g.credit.unwrap_or(Decimal::ZERO)).sum(),
                )
            })
            .order_by(|r| r.0);
        check_projected(
            driver,
            outcomes,
            &dec_orders,
            "decimal_group_by_key_and_sum_measure",
            CapabilityTag::DecimalColumnAndArith,
            &by_tax,
            by_tax.order_state(OrderState::UnorderedBag),
        );

        let by_line_price = LedgerLine::plan()
            .query(|l| l.id <= 9)
            .group_by(|l| l.qty)
            .select(|g| (g.key(), g.count(), (g.qty * g.unit_price).sum()))
            .order_by(|r| r.0);
        check_projected(
            driver,
            outcomes,
            &dec_lines,
            "decimal_group_by_qty_and_sum_product",
            CapabilityTag::DecimalColumnAndArith,
            &by_line_price,
            by_line_price.order_state(OrderState::UnorderedBag),
        );
    }

    // ExactDecimalDivision: the same checked quotient in predicates and projections.
    {
        let capability = CapabilityTag::ExactDecimalDivision;
        let line = |id, numerator, denominator| LedgerLine {
            id,
            order_id: 1,
            line_no: 1,
            sku: "DIV".into(),
            qty: dec(denominator),
            unit_price: dec(numerator),
            rebate: None,
        };
        let rows = [
            line(1, "21", "14"),
            line(2, "-6", "0.5"),
            line(3, "2e-28", "2"),
            line(4, "1", "3"),
        ];
        let safe = LedgerLine::plan().query(|l| l.id < 4).order_by(|l| l.id);
        let plan = safe.select(|l| (l.id, l.unit_price / l.qty));
        check_projected(
            driver,
            outcomes,
            &rows,
            "decimal_division_projects_exact_values",
            capability,
            &plan,
            OrderState::TotalOrder,
        );
        let zero = Decimal::ZERO;
        check_rows(
            driver,
            outcomes,
            &rows[..3],
            "decimal_division_filters_exact_values",
            capability,
            LedgerLine::plan()
                .query(q!(|l| l.unit_price / l.qty > zero))
                .order_by(|l| l.id),
        );

        // A unit price can require more significant digits than an engine's
        // default quotient. Neither a rounded value nor eager evaluation of
        // the rejected zero-quantity row is acceptable.
        let precision = [
            line(1, "79228162514264337593543950335", "1e1"),
            line(
                2,
                "12345678901234567890123456789",
                "-10000000000000000000000000000",
            ),
            line(3, "0", "0"),
        ];
        check_projected(
            driver,
            outcomes,
            &precision,
            "decimal_division_preserves_all_digits_after_guard",
            capability,
            &LedgerLine::plan()
                .query(q!(|l| l.qty != zero))
                .order_by(|l| l.id)
                .select(q!(|l| l.unit_price / l.qty)),
            OrderState::TotalOrder,
        );
        let plan = LedgerLine::plan().select(q!(|l| l.unit_price / l.qty));
        for (row, expected, case_name) in [
            (
                line(1, "0", "0"),
                EvalError::DivisionByZero,
                "decimal_division_zero",
            ),
            (
                line(1, "1", "3"),
                EvalError::InexactDivision,
                "decimal_division_repeats",
            ),
            (
                line(1, "1e-28", "2"),
                EvalError::InexactDivision,
                "decimal_division_exceeds_scale",
            ),
            (
                line(1, "79228162514264337593543950335", "2"),
                EvalError::ArithmeticOverflow,
                "decimal_division_overflows_coefficient",
            ),
        ] {
            check_projected_error(
                driver,
                outcomes,
                &[row],
                case_name,
                capability,
                &plan,
                expected,
            );
        }
    }
}
