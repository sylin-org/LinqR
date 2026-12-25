use super::*;

pub(crate) fn distinct<D: ConformanceTarget>(
    driver: &D,
    outcomes: &mut Vec<TckOutcome>,
    seed: &[Product],
) {
    // 25. DistinctStage: whole entity rows, single projected column, nullable column (collapsing
    //     multiple `None`s into ONE `None`), enum column, composite tuple projection + sort +
    //     skip/take window, and `.distinct().count()`.
    {
        // Whole-entity `.distinct()` over duplicate keyless `WorkMeta` rows (`5 -> 3` rows) and keyed `Product` rows.
        let meta_dups = vec![
            WorkMeta {
                updated_at: 100,
                priority: Priority::Low,
                reviewer: None,
            },
            WorkMeta {
                updated_at: 100,
                priority: Priority::Low,
                reviewer: None,
            },
            WorkMeta {
                updated_at: 200,
                priority: Priority::High,
                reviewer: Some("ana".into()),
            },
            WorkMeta {
                updated_at: 200,
                priority: Priority::High,
                reviewer: Some("ana".into()),
            },
            WorkMeta {
                updated_at: 300,
                priority: Priority::Medium,
                reviewer: Some("bo".into()),
            },
        ];
        let whole_meta_distinct = WorkMeta::plan().distinct();
        check_projected(
            driver,
            outcomes,
            &meta_dups,
            "distinct_whole_entity_rows_collapse_duplicates",
            CapabilityTag::DistinctStage,
            &whole_meta_distinct,
            whole_meta_distinct.order_state(OrderState::UnorderedBag),
        );
        let whole_product_distinct = Product::plan()
            .query(|p| p.available)
            .distinct()
            .order_by(|p| p.id);
        check_projected(
            driver,
            outcomes,
            seed,
            "distinct_whole_keyed_entity_ordered",
            CapabilityTag::DistinctStage,
            &whole_product_distinct,
            whole_product_distinct.order_state(OrderState::UnorderedBag),
        );

        // Unwindowed single projected column with duplicates (`5 -> 2` rows) in both frontends.
        let cat_distinct = Product::plan().select(|p| p.category).distinct();
        check_projected(
            driver,
            outcomes,
            seed,
            "distinct_single_column_unwindowed",
            CapabilityTag::DistinctStage,
            &cat_distinct,
            cat_distinct.order_state(OrderState::UnorderedBag),
        );
        let cat_distinct_q = Product::plan().select(q!(|p| p.category)).distinct();
        check_projected(
            driver,
            outcomes,
            seed,
            "distinct_single_column_explicit",
            CapabilityTag::DistinctStage,
            &cat_distinct_q,
            cat_distinct_q.order_state(OrderState::UnorderedBag),
        );

        // Nullable column: multiple `None`s (rows 1, 4, 5) MUST collapse into ONE `None`.
        let tag_distinct = Product::plan().select(|p| p.tag).distinct();
        let tag_expected = eval_unfused_projected(None, &tag_distinct, seed).unwrap();
        assert_eq!(
            tag_expected
                .iter()
                .filter(|r| r.as_slice() == [Scalar::Null])
                .count(),
            1,
            "reference oracle collapses multiple None tags into one None"
        );
        check_projected(
            driver,
            outcomes,
            seed,
            "distinct_nullable_collapses_nones",
            CapabilityTag::DistinctStage,
            &tag_distinct,
            tag_distinct.order_state(OrderState::UnorderedBag),
        );
        let tag_distinct_sorted = Product::plan()
            .select(|p| p.tag)
            .distinct()
            .order_by(|t| *t);
        check_projected(
            driver,
            outcomes,
            seed,
            "distinct_nullable_sorted",
            CapabilityTag::DistinctStage,
            &tag_distinct_sorted,
            tag_distinct_sorted.order_state(OrderState::UnorderedBag),
        );

        // Enum column: `.select(|p| p.tier).distinct().order_by(|t| *t)`.
        let tier_distinct = Product::plan()
            .select(|p| p.tier)
            .distinct()
            .order_by(|t| *t);
        check_projected(
            driver,
            outcomes,
            seed,
            "distinct_enum_ordered",
            CapabilityTag::DistinctStage,
            &tier_distinct,
            tier_distinct.order_state(OrderState::UnorderedBag),
        );
        let tier_distinct_q = Product::plan()
            .select(q!(|p| p.tier))
            .distinct()
            .order_by(|t| (*t, SortDir::Desc));
        check_projected(
            driver,
            outcomes,
            seed,
            "distinct_enum_ordered_explicit",
            CapabilityTag::DistinctStage,
            &tier_distinct_q,
            tier_distinct_q.order_state(OrderState::UnorderedBag),
        );

        // Composite tuple projection followed by `.order_by(..)` and `.skip(..).take(..)`.
        let tuple_distinct = Product::plan()
            .select(|p| (p.category, p.tier))
            .distinct()
            .order_by(q!(|r| (r.0, r.1)))
            .skip(1)
            .take(2);
        check_projected(
            driver,
            outcomes,
            seed,
            "distinct_composite_tuple_sorted_windowed",
            CapabilityTag::DistinctStage,
            &tuple_distinct,
            tuple_distinct.order_state(OrderState::UnorderedBag),
        );

        // `.distinct().count()` on non-null and nullable projections (`None` counts as one distinct row).
        for (case_name, dist_plan) in [
            ("distinct_count_single_column", &*cat_distinct),
            ("distinct_count_nullable_column", &*tag_distinct),
        ] {
            let expected_cnt = eval_unfused_projected(None, dist_plan, seed).unwrap().len();
            let (cnt_tpl, cnt_params) =
                lower_to_physical(None, &dist_plan.clone().counting(None), Fetch::All).unwrap();
            assert_eq!(
                eval_fused_count(&cnt_tpl, &cnt_params, seed).unwrap(),
                expected_cnt
            );
            outcomes.push(match driver.execute_count(seed, &cnt_tpl, &cnt_params) {
                Ok(c) if c == expected_cnt => TckOutcome::Verified(CapabilityTag::DistinctStage),
                Err(e) if e.is_refusal() => TckOutcome::Unsupported(CapabilityTag::DistinctStage),
                other => TckOutcome::Failed {
                    case_name,
                    capability: CapabilityTag::DistinctStage,
                    reason: format!("expected distinct count {expected_cnt}, got {other:?}"),
                },
            });
        }
    }
}
