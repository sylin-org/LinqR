use super::*;

pub(crate) fn group_window<D: ConformanceTarget>(
    driver: &D,
    outcomes: &mut Vec<TckOutcome>,
    seed: &[Product],
) {
    // 1. Top 2 by price per category, then total-ordered by id.
    check_rows(
        driver,
        outcomes,
        seed,
        "group_window_top_2_per_category",
        CapabilityTag::GroupWindow,
        Product::plan()
            .group_by(|p| p.category)
            .top(2, |p| (p.price, p.id))
            .order_by(|p| p.id),
    );

    // 2. Bottom 1 by price per enum tier (declaration-order key), ordered by id.
    check_rows(
        driver,
        outcomes,
        seed,
        "group_window_bottom_1_per_enum_tier",
        CapabilityTag::GroupWindow,
        Product::plan()
            .group_by(|p| p.tier)
            .bottom(1, |p| (p.price, p.id))
            .order_by(|p| p.id),
    );

    // 3. Nullable partition key (`Option<i64>`) with skip + take (`skip(1).take(1)`).
    check_rows(
        driver,
        outcomes,
        seed,
        "group_window_nullable_key_skip_take",
        CapabilityTag::GroupWindow,
        Product::plan()
            .group_by(|p| p.discount)
            .order_by(|p| (p.price.desc(), p.id))
            .skip(1)
            .take(1)
            .order_by(|p| p.id),
    );

    // 4. Skip-only (unbounded take) per category.
    check_rows(
        driver,
        outcomes,
        seed,
        "group_window_skip_only",
        CapabilityTag::GroupWindow,
        Product::plan()
            .group_by(|p| p.category)
            .order_by(|p| p.id)
            .skip(1)
            .into_plan()
            .order_by(|p| p.id),
    );

    // 5. Per-group `take(0)` yields empty output.
    check_rows(
        driver,
        outcomes,
        seed,
        "group_window_take_zero",
        CapabilityTag::GroupWindow,
        Product::plan()
            .group_by(|p| p.category)
            .order_by(|p| p.id)
            .take(0),
    );

    // 6. Explicit `q!` macro parity.
    check_rows(
        driver,
        outcomes,
        seed,
        "group_window_q_macro_parity",
        CapabilityTag::GroupWindow,
        Product::plan()
            .group_by(q!(|p| p.category))
            .top(2, q!(|p| (p.price, p.id)))
            .order_by(q!(|p| p.id)),
    );

    // 7. Projected output + count after group window.
    {
        let plan = Product::plan()
            .group_by(|p| p.category)
            .top(2, |p| (p.price, p.id))
            .select(|p| (p.id, p.category, p.price))
            .order_by(|r| r.0);
        check_projected(
            driver,
            outcomes,
            seed,
            "group_window_then_project",
            CapabilityTag::GroupWindow,
            &plan,
            OrderState::TotalOrder,
        );

        let count_plan = Product::plan()
            .group_by(|p| p.category)
            .top(2, |p| (p.price, p.id));
        let expected_count = eval_unfused_rows(None, &count_plan, seed).unwrap().len();
        let count_q = count_plan.count();
        let (tpl, params) = lower_to_physical(None, count_q.plan(), Fetch::All).unwrap();
        outcomes.push(match driver.execute_count(seed, &tpl, &params) {
            Ok(actual) if actual == expected_count => {
                TckOutcome::Verified(CapabilityTag::GroupWindow)
            }
            Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::GroupWindow),
            other => TckOutcome::Failed {
                case_name: "group_window_count",
                capability: CapabilityTag::GroupWindow,
                reason: format!("expected count {expected_count}, got {other:?}"),
            },
        });
    }
}
