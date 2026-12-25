use super::*;

pub(crate) fn joins<D: ConformanceTarget>(driver: &D, outcomes: &mut Vec<TckOutcome>) {
    // 27. SemiJoinWithWithout: `.with(..)` and `.without(..)` lowered via `StorageRelation<()>` +
    //     `lower_relation_to_physical` and compared against `eval_fused_multi_projected` and
    //     in-memory execution.
    {
        use linqr::prelude::{ScopeExt, With};

        let orders_seed = tck_join_orders();
        let lines_seed = tck_join_lines();

        let run_semi = |outcomes: &mut Vec<TckOutcome>,
                        case_name: &'static str,
                        rel_src: TckRelated<LedgerOrder>,
                        trailing_plan: Plan<LedgerOrder>,
                        order_state: OrderState,
                        mem_rows: Vec<&LedgerOrder>| {
            let (tpl, params, rels) =
                lower_relation_to_physical(&rel_src.0, &trailing_plan, Fetch::All)
                    .expect("valid semi-join lowering");
            let mem_scalars: Vec<Vec<Scalar>> =
                mem_rows.into_iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                outcomes,
                &orders_seed,
                &lines_seed,
                case_name,
                CapabilityTag::SemiJoinWithWithout,
                &tpl,
                &params,
                rels.len(),
                order_state,
                Some(&mem_scalars),
            );
        };

        // 1. Basic `.with(..)` (unordered bag and total order; verifies non-duplication on 1-to-many matches).
        {
            let q = TckTable::<LedgerOrder>::new()
                .with(TckTable::<LedgerLine>::new().on(|o, l| o.id == l.order_id));
            let (src, plan) = q.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .with((&lines_seed).on(|o, l| o.id == l.order_id))
                .all()
                .expect("valid conformance fixture");
            run_semi(
                outcomes,
                "semi_join_basic_with_unordered",
                src,
                plan,
                OrderState::UnorderedBag,
                mem,
            );
        }
        {
            let q = TckTable::<LedgerOrder>::new()
                .with(TckTable::<LedgerLine>::new().on(|o, l| o.id == l.order_id))
                .order_by(|o| o.id);
            let (src, plan) = q.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .with((&lines_seed).on(|o, l| o.id == l.order_id))
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            run_semi(
                outcomes,
                "semi_join_basic_with_ordered",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );
        }

        // A qualified membership test returns a left row once per qualifying key.
        {
            let q = TckTable::<LedgerOrder>::new()
                .with(
                    linqr::Rel::<LedgerOrder, LedgerLine>::new(|o, l| o.id == l.order_id)
                        .on(TckTable::<LedgerLine>::new())
                        .at_least(2),
                )
                .order_by(|o| o.id);
            let (src, plan) = q.into_parts();
            let mut expected: Vec<_> = orders_seed
                .iter()
                .filter(|o| lines_seed.iter().filter(|l| l.order_id == o.id).count() >= 2)
                .collect();
            expected.sort_by_key(|o| o.id);
            run_semi(
                outcomes,
                "semi_join_qualified_by_count",
                src,
                plan,
                OrderState::TotalOrder,
                expected,
            );
        }

        // 2. Basic `.without(..)`.
        {
            let q = TckTable::<LedgerOrder>::new()
                .without(TckTable::<LedgerLine>::new().on(|o, l| o.id == l.order_id))
                .order_by(|o| o.id);
            let (src, plan) = q.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .without((&lines_seed).on(|o, l| o.id == l.order_id))
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            run_semi(
                outcomes,
                "semi_join_basic_without",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );
        }

        // 3. Filtered right subquery (`lines.query(|l| l.line_no >= 2)` and `q!`).
        {
            let q = TckTable::<LedgerOrder>::new()
                .with(
                    TckTable::<LedgerLine>::new()
                        .query(|l| l.line_no >= 2)
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id);
            let (src, plan) = q.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .with(
                    (&lines_seed)
                        .query(|l| l.line_no >= 2)
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            run_semi(
                outcomes,
                "semi_join_with_filtered_right",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );
        }
        {
            let q = TckTable::<LedgerOrder>::new()
                .without(
                    TckTable::<LedgerLine>::new()
                        .query(q!(|l| l.line_no >= 2))
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id);
            let (src, plan) = q.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .without(
                    (&lines_seed)
                        .query(q!(|l| l.line_no >= 2))
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            run_semi(
                outcomes,
                "semi_join_without_filtered_right_explicit",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );
        }

        // 4. Sealed mandatory scopes on BOTH left (`tenant_id == 7`) and right (`rebate.is_none()`).
        {
            let left_scoped =
                TckTable::<LedgerOrder>::scoped(LedgerOrder::plan().query(|o| o.tenant_id == 7));
            let right_scoped =
                TckTable::<LedgerLine>::scoped(LedgerLine::plan().query(|l| l.rebate.is_none()));
            let q = left_scoped
                .clone()
                .with(
                    right_scoped
                        .clone()
                        .query(|l| l.line_no >= 2)
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id);
            let (src, plan) = q.into_parts();
            let mem_left = (&orders_seed).scoped(|o| o.tenant_id == 7);
            let mem_right = (&lines_seed).scoped(|l| l.rebate.is_none());
            let mem: Vec<&LedgerOrder> = mem_left
                .with(
                    mem_right
                        .query(|l| l.line_no >= 2)
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            assert!(
                mem.is_empty(),
                "every tenant-7 line with line_no >= 2 has a rebate and must be sealed out by right scope"
            );
            run_semi(
                outcomes,
                "semi_join_sealed_scopes_left_and_right_excludes_rebated_lines",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );

            let q2 = left_scoped
                .with(
                    right_scoped
                        .query(|l| l.line_no >= 1)
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id);
            let (src2, plan2) = q2.into_parts();
            let mem_left2 = (&orders_seed).scoped(|o| o.tenant_id == 7);
            let mem_right2 = (&lines_seed).scoped(|l| l.rebate.is_none());
            let mem2: Vec<&LedgerOrder> = mem_left2
                .with(
                    mem_right2
                        .query(|l| l.line_no >= 1)
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            run_semi(
                outcomes,
                "semi_join_sealed_scopes_left_and_right_matches_tenant_7_only",
                src2,
                plan2,
                OrderState::TotalOrder,
                mem2,
            );
        }

        // 5. Window barrier ahead of semi-join (`orders.order_by(|o| o.id).take(2).with(..)`).
        {
            let q = TckTable::<LedgerOrder>::new()
                .order_by(|o| o.id)
                .take(2)
                .with(TckTable::<LedgerLine>::new().on(|o, l| o.id == l.order_id));
            let (src, plan) = q.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .order_by(|o| o.id)
                .take(2)
                .with((&lines_seed).on(|o, l| o.id == l.order_id))
                .all()
                .expect("valid conformance fixture");
            assert_eq!(mem.len(), 1, "take(2) keeps [1, 2], then .with keeps [1]");
            run_semi(
                outcomes,
                "semi_join_after_take_window_barrier",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );
        }

        // 6. Chained `.with(..).without(..)` (`RelationSlot(0)` = orders, `RelationSlot(1..=2)` = lines).
        {
            let q = TckTable::<LedgerOrder>::new()
                .with(
                    TckTable::<LedgerLine>::new()
                        .query(|l| l.line_no == 1)
                        .on(|o, l| o.id == l.order_id),
                )
                .without(
                    TckTable::<LedgerLine>::new()
                        .query(|l| l.line_no >= 2)
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id);
            let (src, plan) = q.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .with(
                    (&lines_seed)
                        .query(|l| l.line_no == 1)
                        .on(|o, l| o.id == l.order_id),
                )
                .without(
                    (&lines_seed)
                        .query(|l| l.line_no >= 2)
                        .on(|o, l| o.id == l.order_id),
                )
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            assert_eq!(mem.len(), 1);
            assert_eq!(mem[0].id, 3);
            run_semi(
                outcomes,
                "semi_join_chained_with_then_without",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );
        }

        // 7. Count quantifiers (`at_most`, `exactly`) and `RelatedSum` bounds (`at_least`, `below`, `at_most`).
        {
            let rel = linqr::Rel::<LedgerOrder, LedgerLine>::new(|o, l| o.id == l.order_id);
            let q_at_most = TckTable::<LedgerOrder>::new()
                .with(
                    rel.on(TckTable::<LedgerLine>::new().query(|l| l.line_no >= 1))
                        .at_most(1),
                )
                .order_by(|o| o.id);
            let (src, plan) = q_at_most.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .with(rel.on((&lines_seed).query(|l| l.line_no >= 1)).at_most(1))
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            run_semi(
                outcomes,
                "semi_join_at_most_one",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );

            let q_exactly = TckTable::<LedgerOrder>::new()
                .with(
                    rel.on(TckTable::<LedgerLine>::new().query(|l| l.line_no >= 1))
                        .exactly(1),
                )
                .order_by(|o| o.id);
            let (src, plan) = q_exactly.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .with(rel.on((&lines_seed).query(|l| l.line_no >= 1)).exactly(1))
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            run_semi(
                outcomes,
                "semi_join_exactly_one",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );
        }

        // 8. Correlated semi-join residual (`Rel::new(|o, l| o.id == l.order_id && ...)`) and `.every_with(|o, l| ...)`.
        {
            let min_line = 1_i64;
            let corr_rel = linqr::Rel::<LedgerOrder, LedgerLine>::new(move |o, l| {
                o.id == l.order_id && l.line_no >= min_line && l.sku > o.customer
            });
            let q_corr = TckTable::<LedgerOrder>::new()
                .with(corr_rel.on(TckTable::<LedgerLine>::new()))
                .order_by(|o| o.id);
            let (src, plan) = q_corr.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .with(corr_rel.on(&lines_seed))
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            assert_eq!(mem.iter().map(|o| o.id).collect::<Vec<_>>(), vec![1, 3, 4]);
            run_semi(
                outcomes,
                "semi_join_correlated_residual",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );

            // Non-capturing inline `.on(|o, l| ...)` with correlated column comparison.
            let q_inline = TckTable::<LedgerOrder>::new()
                .with(
                    TckTable::<LedgerLine>::new()
                        .on(|o, l| o.id == l.order_id && l.sku > o.customer),
                )
                .order_by(|o| o.id);
            let (src_in, plan_in) = q_inline.into_parts();
            let mem_in: Vec<&LedgerOrder> = (&orders_seed)
                .with((&lines_seed).on(|o, l| o.id == l.order_id && l.sku > o.customer))
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            run_semi(
                outcomes,
                "semi_join_inline_correlated_residual",
                src_in,
                plan_in,
                OrderState::TotalOrder,
                mem_in,
            );

            let rel = linqr::Rel::<LedgerOrder, LedgerLine>::new(|o, l| o.id == l.order_id);
            let q_every = TckTable::<LedgerOrder>::new()
                .with(
                    rel.on(TckTable::<LedgerLine>::new())
                        .every_with(move |o, l| l.line_no >= 0 && l.sku > o.customer),
                )
                .order_by(|o| o.id);
            let (src, plan) = q_every.into_parts();
            let mem: Vec<&LedgerOrder> = (&orders_seed)
                .with(
                    rel.on(&lines_seed)
                        .every_with(move |o, l| l.line_no >= 0 && l.sku > o.customer),
                )
                .order_by(|o| o.id)
                .all()
                .expect("valid conformance fixture");
            assert_eq!(
                mem.iter().map(|o| o.id).collect::<Vec<_>>(),
                vec![1, 2, 3, 4]
            );
            run_semi(
                outcomes,
                "semi_join_every_with_correlated",
                src,
                plan,
                OrderState::TotalOrder,
                mem,
            );
        }
    }

    // 28. InnerJoinProjectAndGroup: multi-relation equijoin `.join(..)` + post-join `.query(..)` +
    //     `.select(..)` + `group_by` + `HAVING` + `ORDER BY`, including sealed mandatory scope on `orders_tbl`.
    {
        use linqr::prelude::ScopeExt;

        let orders_seed = tck_join_orders();
        let lines_seed = tck_join_lines();

        // 1. 1-to-many equijoin with post-join `.query(|o, l| ..)` and `.select(|o, l| (o.customer, l.sku, l.unit_price * l.qty))`
        //    followed by `.order_by(..)`, verifying multiplicity and exact `Decimal` product.
        {
            let two = Decimal::from(2);
            let q1 = TckTable::<LedgerOrder>::new()
                .join(TckTable::<LedgerLine>::new().on(|o, l| o.id == l.order_id))
                .query(move |o, l| o.tenant_id == 7 && l.qty >= two)
                .select(|o, l| (o.customer, l.sku, l.unit_price * l.qty))
                .order_by(|r| (r.0, r.1, r.2));
            let (src1, plan1) = q1.into_parts();
            let (tpl1, params1, rels1) = lower_join_to_physical(src1.tree(), &plan1, Fetch::All)
                .expect("valid inner join projection lowering");
            let mem1: Vec<(String, String, Decimal)> = (&orders_seed)
                .join((&lines_seed).on(|o, l| o.id == l.order_id))
                .query(move |o, l| o.tenant_id == 7 && l.qty >= two)
                .select(|o, l| (o.customer, l.sku, l.unit_price * l.qty))
                .order_by(|r| (r.0, r.1, r.2))
                .all()
                .expect("valid conformance fixture");
            let mem1_scalars: Vec<Vec<Scalar>> = mem1.iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                outcomes,
                &orders_seed,
                &lines_seed,
                "join_1_to_many_filter_project_and_sort",
                CapabilityTag::InnerJoinProjectAndGroup,
                &tpl1,
                &params1,
                rels1.len(),
                OrderState::TotalOrder,
                Some(&mem1_scalars),
            );
        }

        // 2. Joined rollup: sealed mandatory scope on `orders_tbl` (`tenant_id == 7`) ->
        //    `join(lines.query(line_no >= 1))` -> `select` -> `group_by` -> `HAVING (count >= 2)` -> `ORDER BY`.
        {
            let scoped_orders =
                TckTable::<LedgerOrder>::scoped(LedgerOrder::plan().query(|o| o.tenant_id == 7));
            let q2 = scoped_orders
                .join(
                    TckTable::<LedgerLine>::new()
                        .query(|l| l.line_no >= 1)
                        .on(|o, l| o.id == l.order_id),
                )
                .select(|o, l| (o.region, l.unit_price * l.qty))
                .group_by(|r| r.0)
                .select(|g| (g.key(), g.count(), g.1.sum()))
                .query(|g| g.1 >= 2)
                .order_by(|g| g.0);
            let (src2, plan2) = q2.into_parts();
            let order_state2 = plan2.order_state(OrderState::UnorderedBag);
            assert_eq!(order_state2, OrderState::TotalOrder);
            let (tpl2, params2, rels2) = lower_join_to_physical(src2.tree(), &plan2, Fetch::All)
                .expect("valid joined rollup lowering");
            let mem_orders = (&orders_seed).scoped(|o| o.tenant_id == 7);
            let mem2: Vec<(String, u64, Decimal)> = mem_orders
                .join(
                    (&lines_seed)
                        .query(|l| l.line_no >= 1)
                        .on(|o, l| o.id == l.order_id),
                )
                .select(|o, l| (o.region, l.unit_price * l.qty))
                .group_by(|r| r.0)
                .select(|g| (g.key(), g.count(), g.1.sum()))
                .query(|g| g.1 >= 2)
                .order_by(|g| g.0)
                .all()
                .expect("valid conformance fixture");
            assert_eq!(
                mem2,
                vec![
                    ("APAC".to_owned(), 2, dec("600")),
                    ("NA".to_owned(), 4, dec("701")),
                ]
            );
            let mem2_scalars: Vec<Vec<Scalar>> = mem2.iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                outcomes,
                &orders_seed,
                &lines_seed,
                "join_scoped_rollup_group_by_having_and_order_by",
                CapabilityTag::InnerJoinProjectAndGroup,
                &tpl2,
                &params2,
                rels2.len(),
                order_state2,
                Some(&mem2_scalars),
            );
        }

        // 3. Sealed scopes on both inputs, then a filter over the join that fails on a line the
        //    right scope hides (`line_no == 0`). That scope is four comparisons and the filter is
        //    one division: an engine that merges an input into the join and orders the
        //    predicates by cost divides first.
        {
            assert!(lines_seed.iter().any(|l| l.line_no == 0 && l.order_id == 3));
            let scoped_orders =
                TckTable::<LedgerOrder>::scoped(LedgerOrder::plan().query(|o| o.tenant_id == 7));
            let scoped_lines =
                TckTable::<LedgerLine>::scoped(LedgerLine::plan().query(|l| {
                    l.line_no == 1 || l.line_no == 2 || l.line_no == 3 || l.line_no == 4
                }));
            let q3 = scoped_orders
                .join(scoped_lines.on(|o, l| o.id == l.order_id))
                .query(|_, l| 12 / l.line_no >= 4)
                .select(|o, l| (o.id, l.id))
                .order_by(|r| r.1);
            let (src3, plan3) = q3.into_parts();
            let (tpl3, params3, rels3) = lower_join_to_physical(src3.tree(), &plan3, Fetch::All)
                .expect("valid scoped join lowering");
            let mem_orders = (&orders_seed).scoped(|o| o.tenant_id == 7);
            let mem_lines = (&lines_seed)
                .scoped(|l| l.line_no == 1 || l.line_no == 2 || l.line_no == 3 || l.line_no == 4);
            let mem3: Vec<(u64, u64)> = mem_orders
                .join(mem_lines.on(|o, l| o.id == l.order_id))
                .query(|_, l| 12 / l.line_no >= 4)
                .select(|o, l| (o.id, l.id))
                .order_by(|r| r.1)
                .all()
                .expect("the scope hides the line the filter fails on");
            assert_eq!(mem3.len(), 7);
            let mem3_scalars: Vec<Vec<Scalar>> = mem3.iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                outcomes,
                &orders_seed,
                &lines_seed,
                "join_filter_stays_behind_the_scopes_of_its_inputs",
                CapabilityTag::InnerJoinProjectAndGroup,
                &tpl3,
                &params3,
                rels3.len(),
                OrderState::TotalOrder,
                Some(&mem3_scalars),
            );
        }

        // 4. RelatedSum bounds (`at_least`, `below`, `at_most`) and Decimal arithmetic correlated semi-join.
        {
            use linqr::prelude::With;
            let rel = linqr::Rel::<LedgerOrder, LedgerLine>::new(|o, l| o.id == l.order_id);
            let four = dec("4");
            let run_rel_sum = |outcomes: &mut Vec<TckOutcome>,
                               case_name: &'static str,
                               src: TckRelated<LedgerOrder>,
                               plan: Plan<LedgerOrder>,
                               mem: Vec<&LedgerOrder>| {
                let (tpl, params, rels) =
                    lower_relation_to_physical(&src.0, &plan, Fetch::All).expect("valid lowering");
                let mem_scalars: Vec<Vec<Scalar>> =
                    mem.into_iter().map(Queryable::leaf_scalars).collect();
                check_multi_projected(
                    driver,
                    outcomes,
                    &orders_seed,
                    &lines_seed,
                    case_name,
                    CapabilityTag::InnerJoinProjectAndGroup,
                    &tpl,
                    &params,
                    rels.len(),
                    OrderState::TotalOrder,
                    Some(&mem_scalars),
                );
            };
            let (s1, p1) = TckTable::<LedgerOrder>::new()
                .with(
                    rel.on(TckTable::<LedgerLine>::new())
                        .sum(|l| l.qty)
                        .at_least(four),
                )
                .order_by(|o| o.id)
                .into_parts();
            run_rel_sum(
                outcomes,
                "semi_join_related_sum_at_least",
                s1,
                p1,
                (&orders_seed)
                    .with(rel.on(&lines_seed).sum(|l| l.qty).at_least(four))
                    .order_by(|o| o.id)
                    .all()
                    .expect("valid conformance fixture"),
            );
            let (s2, p2) = TckTable::<LedgerOrder>::new()
                .with(
                    rel.on(TckTable::<LedgerLine>::new())
                        .sum(|l| l.qty)
                        .below(four),
                )
                .order_by(|o| o.id)
                .into_parts();
            run_rel_sum(
                outcomes,
                "semi_join_related_sum_below",
                s2,
                p2,
                (&orders_seed)
                    .with(rel.on(&lines_seed).sum(|l| l.qty).below(four))
                    .order_by(|o| o.id)
                    .all()
                    .expect("valid conformance fixture"),
            );
            let (s3, p3) = TckTable::<LedgerOrder>::new()
                .with(
                    rel.on(TckTable::<LedgerLine>::new())
                        .sum(|l| l.qty)
                        .at_most(four),
                )
                .order_by(|o| o.id)
                .into_parts();
            run_rel_sum(
                outcomes,
                "semi_join_related_sum_at_most",
                s3,
                p3,
                (&orders_seed)
                    .with(rel.on(&lines_seed).sum(|l| l.qty).at_most(four))
                    .order_by(|o| o.id)
                    .all()
                    .expect("valid conformance fixture"),
            );
            let twenty = dec("20.00");
            let high_tax_line = linqr::Rel::<LedgerOrder, LedgerLine>::new(move |o, l| {
                o.id == l.order_id && l.unit_price * o.tax_rate >= twenty
            });
            let (s4, p4) = TckTable::<LedgerOrder>::new()
                .with(high_tax_line.on(TckTable::<LedgerLine>::new()))
                .order_by(|o| o.id)
                .into_parts();
            run_rel_sum(
                outcomes,
                "semi_join_correlated_decimal_arith",
                s4,
                p4,
                (&orders_seed)
                    .with(high_tax_line.on(&lines_seed))
                    .order_by(|o| o.id)
                    .all()
                    .expect("valid conformance fixture"),
            );
        }
    }
}
