use super::*;

pub(crate) fn left_join<D: ConformanceTarget>(driver: &D, outcomes: &mut Vec<TckOutcome>) {
    // 33. CompositeAndLeftJoin: multi-column equijoin (`a.k1 == b.k1 && a.k2 == b.k2`) and
    //     `left_join` preserving unmatched left rows with `None` right columns.
    {
        use linqr::prelude::{Join, LeftJoin, On, ScopeExt};

        let comp_orders = vec![
            LedgerOrder {
                id: 1,
                tenant_id: 7,
                region: "NA".into(),
                customer: "GPU-1".into(),
                tier: Tier::Vip,
                tax_rate: dec("0.08"),
                credit: None,
            },
            LedgerOrder {
                id: 2,
                tenant_id: 7,
                region: "NA".into(),
                customer: "NIC-1".into(),
                tier: Tier::Standard,
                tax_rate: dec("0.08"),
                credit: Some(dec("5.00")),
            },
            LedgerOrder {
                id: 3,
                tenant_id: 9,
                region: "EU".into(),
                customer: "OTHER".into(),
                tier: Tier::Vip,
                tax_rate: dec("0.20"),
                credit: None,
            },
        ];
        let comp_lines = vec![
            LedgerLine {
                id: 10,
                order_id: 1,
                line_no: 1,
                sku: "GPU-1".into(),
                qty: dec("2"),
                unit_price: dec("199.95"),
                rebate: None,
            },
            LedgerLine {
                id: 11,
                order_id: 1,
                line_no: 2,
                sku: "NIC-1".into(),
                qty: dec("1"),
                unit_price: dec("50.10"),
                rebate: None,
            },
            LedgerLine {
                id: 12,
                order_id: 3,
                line_no: 1,
                sku: "GPU-1".into(),
                qty: dec("10"),
                unit_price: dec("199.95"),
                rebate: None,
            },
        ];

        // 1. Composite inner join (both unadorned and `q!`).
        {
            let q = TckTable::<LedgerOrder>::new()
                .join(
                    TckTable::<LedgerLine>::new()
                        .on(|o, l| o.id == l.order_id && o.customer == l.sku),
                )
                .select(|o, l| (o.id, l.id, l.sku))
                .order_by(|r| r.0);
            let (src, plan) = q.into_parts();
            let (tpl, params, rels) = lower_join_to_physical(src.tree(), &plan, Fetch::All)
                .expect("valid composite inner join lowering");
            let mem: Vec<(u64, u64, String)> = (&comp_orders)
                .join(comp_lines.on(|o, l| o.id == l.order_id && o.customer == l.sku))
                .select(|o, l| (o.id, l.id, l.sku))
                .order_by(|r| r.0)
                .all()
                .expect("valid conformance fixture");
            assert_eq!(mem, vec![(1, 10, "GPU-1".to_owned())]);
            let mem_scalars: Vec<Vec<Scalar>> = mem.iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                outcomes,
                &comp_orders,
                &comp_lines,
                "composite_join_two_keys_unadorned",
                CapabilityTag::CompositeAndLeftJoin,
                &tpl,
                &params,
                rels.len(),
                OrderState::TotalOrder,
                Some(&mem_scalars),
            );
        }

        // 2. Composite `left_join` preserving unmatched left rows with `None` (unadorned and `q!`).
        {
            let q = TckTable::<LedgerOrder>::new()
                .left_join(
                    TckTable::<LedgerLine>::new()
                        .on(|o, l| o.id == l.order_id && o.customer == l.sku),
                )
                .select(|o, l| (o.id, l.id, l.sku))
                .order_by(|r| r.0);
            let (src, plan) = q.into_parts();
            let (tpl, params, rels) = lower_join_to_physical(src.tree(), &plan, Fetch::All)
                .expect("valid composite left join lowering");
            let mem: Vec<(u64, Option<u64>, Option<String>)> = (&comp_orders)
                .left_join(comp_lines.on(|o, l| o.id == l.order_id && o.customer == l.sku))
                .select(|o, l| (o.id, l.id, l.sku))
                .order_by(|r| r.0)
                .all()
                .expect("valid conformance fixture");
            assert_eq!(
                mem,
                vec![
                    (1, Some(10), Some("GPU-1".to_owned())),
                    (2, None, None),
                    (3, None, None),
                ]
            );
            let mem_scalars: Vec<Vec<Scalar>> = mem.iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                outcomes,
                &comp_orders,
                &comp_lines,
                "composite_left_join_unmatched_none_unadorned",
                CapabilityTag::CompositeAndLeftJoin,
                &tpl,
                &params,
                rels.len(),
                OrderState::TotalOrder,
                Some(&mem_scalars),
            );
        }
        {
            let q = TckTable::<LedgerOrder>::new()
                .left_join(
                    TckTable::<LedgerLine>::new()
                        .on(q!(|o, l| o.id == l.order_id && o.customer == l.sku)),
                )
                .select(q!(|o, l| (o.id, l.id, l.sku)))
                .order_by(|r| r.0);
            let (src, plan) = q.into_parts();
            let (tpl, params, rels) = lower_join_to_physical(src.tree(), &plan, Fetch::All)
                .expect("valid composite left join explicit lowering");
            let mem: Vec<(u64, Option<u64>, Option<String>)> = (&comp_orders)
                .left_join(comp_lines.on(q!(|o, l| o.id == l.order_id && o.customer == l.sku)))
                .select(q!(|o, l| (o.id, l.id, l.sku)))
                .order_by(|r| r.0)
                .all()
                .expect("valid conformance fixture");
            let mem_scalars: Vec<Vec<Scalar>> = mem.iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                outcomes,
                &comp_orders,
                &comp_lines,
                "composite_left_join_unmatched_none_explicit",
                CapabilityTag::CompositeAndLeftJoin,
                &tpl,
                &params,
                rels.len(),
                OrderState::TotalOrder,
                Some(&mem_scalars),
            );
        }

        // 3. Scoped `left_join` with filtered right input (`line_no >= 2` drops line 10, leaving order 1 unmatched).
        {
            let scoped_orders =
                TckTable::<LedgerOrder>::scoped(LedgerOrder::plan().query(|o| o.tenant_id == 7));
            let q = scoped_orders
                .left_join(
                    TckTable::<LedgerLine>::new()
                        .query(|l| l.line_no >= 2)
                        .on(|o, l| o.id == l.order_id && o.customer == l.sku),
                )
                .select(|o, l| (o.id, l.id))
                .order_by(|r| r.0);
            let (src, plan) = q.into_parts();
            let (tpl, params, rels) = lower_join_to_physical(src.tree(), &plan, Fetch::All)
                .expect("valid scoped filtered left join lowering");
            let mem_orders = (&comp_orders).scoped(|o| o.tenant_id == 7);
            let mem: Vec<(u64, Option<u64>)> = mem_orders
                .left_join(
                    (&comp_lines)
                        .query(|l| l.line_no >= 2)
                        .on(|o, l| o.id == l.order_id && o.customer == l.sku),
                )
                .select(|o, l| (o.id, l.id))
                .order_by(|r| r.0)
                .all()
                .expect("valid conformance fixture");
            assert_eq!(mem, vec![(1, None), (2, None)]);
            let mem_scalars: Vec<Vec<Scalar>> = mem.iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                outcomes,
                &comp_orders,
                &comp_lines,
                "composite_left_join_scoped_and_filtered_right",
                CapabilityTag::CompositeAndLeftJoin,
                &tpl,
                &params,
                rels.len(),
                OrderState::TotalOrder,
                Some(&mem_scalars),
            );
        }

        // 4. NonEquiOuterJoin: pure theta `left_join`, mixed equi+inequality `left_join`,
        //    unadorned + `q!` parity, and `ON` residual vs post-join filter distinction.
        {
            // Mixed equijoin + inequality residual on `left_join` (capturing via `Rel::new`):
            // With `qty >= 5`, order 1 is preserved with `None` right side (unlike a post-join `.query`).
            let min_qty = dec("5");
            let mixed_rel = linqr::Rel::<LedgerOrder, LedgerLine>::new(move |o, l| {
                o.id == l.order_id && l.qty >= min_qty
            });
            let q_mixed = TckTable::<LedgerOrder>::new()
                .left_join(mixed_rel.on(TckTable::<LedgerLine>::new()))
                .select(|o, l| (o.id, l.id, l.qty))
                .order_by(|r| (r.0, r.1));
            let (src, plan) = q_mixed.into_parts();
            let (tpl, params, rels) = lower_join_to_physical(src.tree(), &plan, Fetch::All)
                .expect("valid mixed non-equi left join lowering");
            let mem: Vec<(u64, Option<u64>, Option<Decimal>)> = (&comp_orders)
                .left_join(mixed_rel.on(&comp_lines))
                .select(|o, l| (o.id, l.id, l.qty))
                .order_by(|r| (r.0, r.1))
                .all()
                .expect("valid conformance fixture");
            assert_eq!(
                mem,
                vec![
                    (1, None, None),
                    (2, None, None),
                    (3, Some(12), Some(dec("10")))
                ]
            );
            let mem_scalars: Vec<Vec<Scalar>> = mem.iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                outcomes,
                &comp_orders,
                &comp_lines,
                "non_equi_mixed_left_join_unadorned",
                CapabilityTag::NonEquiOuterJoin,
                &tpl,
                &params,
                rels.len(),
                OrderState::TotalOrder,
                Some(&mem_scalars),
            );

            // Same mixed residual via `q!`.
            let mixed_rel_ex = linqr::Rel::<LedgerOrder, LedgerLine>::new(q!(|o, l| {
                o.id == l.order_id && l.qty >= min_qty
            }));
            let q_mixed_ex = TckTable::<LedgerOrder>::new()
                .left_join(mixed_rel_ex.on(TckTable::<LedgerLine>::new()))
                .select(q!(|o, l| (o.id, l.id, l.qty)))
                .order_by(|r| (r.0, r.1));
            let (src, plan) = q_mixed_ex.into_parts();
            let (tpl, params, rels) = lower_join_to_physical(src.tree(), &plan, Fetch::All)
                .expect("valid mixed non-equi left join explicit lowering");
            let mem_ex: Vec<(u64, Option<u64>, Option<Decimal>)> = (&comp_orders)
                .left_join(mixed_rel_ex.on(&comp_lines))
                .select(q!(|o, l| (o.id, l.id, l.qty)))
                .order_by(|r| (r.0, r.1))
                .all()
                .expect("valid conformance fixture");
            assert_eq!(mem_ex, mem);
            check_multi_projected(
                driver,
                outcomes,
                &comp_orders,
                &comp_lines,
                "non_equi_mixed_left_join_explicit",
                CapabilityTag::NonEquiOuterJoin,
                &tpl,
                &params,
                rels.len(),
                OrderState::TotalOrder,
                Some(&mem_scalars),
            );

            // Pure theta `left_join` (no equijoin keys at all): `l.order_id > o.id && l.line_no == 1`.
            // Order 1 matches line 12 (order_id 3 > 1); order 2 matches line 12 (3 > 2); order 3 has no match -> None.
            let q_theta = TckTable::<LedgerOrder>::new()
                .left_join(
                    TckTable::<LedgerLine>::new().on(|o, l| l.order_id > o.id && l.line_no == 1),
                )
                .select(|o, l| (o.id, l.id))
                .order_by(|r| (r.0, r.1));
            let (src, plan) = q_theta.into_parts();
            let (tpl, params, rels) = lower_join_to_physical(src.tree(), &plan, Fetch::All)
                .expect("valid pure theta left join lowering");
            let mem_theta: Vec<(u64, Option<u64>)> = (&comp_orders)
                .left_join(comp_lines.on(|o, l| l.order_id > o.id && l.line_no == 1))
                .select(|o, l| (o.id, l.id))
                .order_by(|r| (r.0, r.1))
                .all()
                .expect("valid conformance fixture");
            assert_eq!(mem_theta, vec![(1, Some(12)), (2, Some(12)), (3, None)]);
            let mem_theta_scalars: Vec<Vec<Scalar>> =
                mem_theta.iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                outcomes,
                &comp_orders,
                &comp_lines,
                "non_equi_pure_theta_left_join",
                CapabilityTag::NonEquiOuterJoin,
                &tpl,
                &params,
                rels.len(),
                OrderState::TotalOrder,
                Some(&mem_theta_scalars),
            );

            // Pure theta inner `join`: cross-column arithmetic inequality `l.unit_price * o.tax_rate > dec("15")`.
            let inner_rel = linqr::Rel::<LedgerOrder, LedgerLine>::new(|o, l| {
                l.unit_price * o.tax_rate > Decimal::new(15, 0)
            });
            let q_inner = TckTable::<LedgerOrder>::new()
                .join(inner_rel.on(TckTable::<LedgerLine>::new()))
                .select(|o, l| (o.id, l.id))
                .order_by(|r| (r.0, r.1));
            let (src, plan) = q_inner.into_parts();
            let (tpl, params, rels) = lower_join_to_physical(src.tree(), &plan, Fetch::All)
                .expect("valid pure theta inner join lowering");
            let mem_inner: Vec<(u64, u64)> = (&comp_orders)
                .join(inner_rel.on(&comp_lines))
                .select(|o, l| (o.id, l.id))
                .order_by(|r| (r.0, r.1))
                .all()
                .expect("valid conformance fixture");
            let mem_inner_scalars: Vec<Vec<Scalar>> =
                mem_inner.iter().map(Queryable::leaf_scalars).collect();
            check_multi_projected(
                driver,
                outcomes,
                &comp_orders,
                &comp_lines,
                "non_equi_pure_theta_inner_join",
                CapabilityTag::NonEquiOuterJoin,
                &tpl,
                &params,
                rels.len(),
                OrderState::TotalOrder,
                Some(&mem_inner_scalars),
            );
        }
    }
}
