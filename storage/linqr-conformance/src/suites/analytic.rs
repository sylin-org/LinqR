use super::*;
use linqr::FrameBound;

pub(crate) fn analytic<D: ConformanceTarget>(
    driver: &D,
    outcomes: &mut Vec<TckOutcome>,
    seed: &[Product],
) {
    // A shared capture error can fool every provider. Pin the answers before
    // comparing the unfused and fused plans with the driver's result.
    {
        let rows = [1, 2, 3].map(|id| Product {
            id,
            tenant_id: if id == 3 { 2 } else { 3 },
            available: id != 2,
            ..seed[0].clone()
        });
        let plan = Product::plan()
            .window()
            .order_by(|p| p.id)
            .select(|w| {
                let chosen = w.value(|p| if p.available { p.tenant_id } else { p.id });
                (
                    w.id,
                    w.available,
                    w.lag(w.tenant_id, 1),
                    w.lag(w.id, 1),
                    w.lag(chosen, 1),
                    w.running_sum(w.id),
                    w.partition().sum(w.id),
                )
            })
            .select(|r| (r.0, if r.1.is_true() { r.2 } else { r.3 }, r.4, r.5, r.6))
            .order_by(|r| r.0);
        assert_eq!(
            plan.on(&rows[..]).all().unwrap(),
            [
                (1, None, None, 1, 6),
                (2, Some(1), Some(3), 3, 6),
                (3, Some(3), Some(2), 6, 6),
            ]
        );
        check_projected(
            driver,
            outcomes,
            &rows,
            "analytic_choice_and_unsigned_totals",
            CapabilityTag::AnalyticWindow,
            &plan,
            OrderState::TotalOrder,
        );
    }

    // 1. Partitioned `row_number`, `lag`, `lead`, and running aggregates over a tie-free order.
    {
        let plan_c = Product::plan()
            .window_by(|p| p.category)
            .order_by(|p| (p.price, p.id))
            .select(|w| {
                (
                    w.id,
                    w.row_number(),
                    w.lag(w.price, 1),
                    w.lead(w.price, 1),
                    w.running_sum(w.price),
                    w.running_count(),
                    w.running_min(w.price),
                    w.running_max(w.price),
                )
            })
            .order_by(|r| r.0);

        let plan_q = Product::plan()
            .window_by(q!(|p| p.category))
            .order_by(q!(|p| (p.price, p.id)))
            .select(|w| {
                let price = w.value(q!(|p| p.price));
                (
                    w.value(q!(|p| p.id)),
                    w.row_number(),
                    w.lag(price, 1),
                    w.lead(price, 1),
                    w.running_sum(price),
                    w.running_count(),
                    w.running_min(price),
                    w.running_max(price),
                )
            })
            .order_by(q!(|r| r.0));

        assert_eq!(
            eval_unfused_projected(None, &plan_c, seed),
            eval_unfused_projected(None, &plan_q, seed),
            "closure and q! analytic window plans must agree"
        );

        check_projected(
            driver,
            outcomes,
            seed,
            "analytic_partitioned_running_and_shift",
            CapabilityTag::AnalyticWindow,
            &plan_c,
            OrderState::TotalOrder,
        );
    }

    // 2. Single-key `rank` vs `dense_rank` over deliberate ties inside partitions.
    {
        let tied = vec![
            Product {
                id: 1,
                category: "A".into(),
                price: 100,
                ..seed[0].clone()
            },
            Product {
                id: 2,
                category: "A".into(),
                price: 100,
                ..seed[0].clone()
            },
            Product {
                id: 3,
                category: "A".into(),
                price: 200,
                ..seed[0].clone()
            },
            Product {
                id: 4,
                category: "A".into(),
                price: 200,
                ..seed[0].clone()
            },
            Product {
                id: 5,
                category: "A".into(),
                price: 300,
                ..seed[0].clone()
            },
            Product {
                id: 6,
                category: "B".into(),
                price: 100,
                ..seed[0].clone()
            },
            Product {
                id: 7,
                category: "B".into(),
                price: 250,
                ..seed[0].clone()
            },
        ];

        let plan = Product::plan()
            .window_by(|p| p.category)
            .order_by(|p| p.price)
            .select(|w| (w.id, w.rank(), w.dense_rank()))
            .order_by(|r| r.0);

        check_projected(
            driver,
            outcomes,
            &tied,
            "analytic_rank_and_dense_rank_ties",
            CapabilityTag::AnalyticWindow,
            &plan,
            OrderState::TotalOrder,
        );
    }

    // 3. Explicit sliding row frame (`Preceding(1)..CurrentRow`) and full `partition()` frame
    //    plus `running_avg` and downstream post-window filtering & sorting.
    {
        let plan = Product::plan()
            .window_by(|p| p.category)
            .order_by(|p| (p.price, p.id))
            .select(|w| {
                let win = w.rows(FrameBound::Preceding(1), FrameBound::CurrentRow);
                let part = w.partition();
                (
                    w.id,
                    w.row_number(),
                    win.count(),
                    win.sum(w.price),
                    win.avg(w.price),
                    part.sum(w.price),
                    part.count(),
                )
            })
            .query(|r| r.1 <= 2u64)
            .order_by(|r| r.0);

        check_projected(
            driver,
            outcomes,
            seed,
            "analytic_sliding_and_partition_frames_with_post_filter",
            CapabilityTag::AnalyticWindow,
            &plan,
            OrderState::TotalOrder,
        );
    }

    // 4. Unpartitioned `.window().order_by(..).select(..)` across the whole dataset.
    {
        let plan = Product::plan()
            .window()
            .order_by(|p| p.id)
            .select(|w| {
                (
                    w.id,
                    w.row_number(),
                    w.lag(w.price, 2),
                    w.running_sum(w.price),
                )
            })
            .order_by(|r| r.0);

        check_projected(
            driver,
            outcomes,
            seed,
            "analytic_unpartitioned_window",
            CapabilityTag::AnalyticWindow,
            &plan,
            OrderState::TotalOrder,
        );
    }

    // 5. Checked running sum overflow fails with `EvalError::ArithmeticOverflow`.
    {
        let huge = vec![
            Product {
                id: 1,
                category: "X".into(),
                price: i64::MAX,
                ..seed[0].clone()
            },
            Product {
                id: 2,
                category: "X".into(),
                price: 1,
                ..seed[0].clone()
            },
        ];

        let plan = Product::plan()
            .window_by(|p| p.category)
            .order_by(|p| p.id)
            .select(|w| (w.id, w.running_sum(w.price)))
            .order_by(|r| r.0);

        check_projected_error(
            driver,
            outcomes,
            &huge,
            "analytic_running_sum_overflow",
            CapabilityTag::AnalyticWindow,
            &plan,
            EvalError::ArithmeticOverflow,
        );
    }
}
