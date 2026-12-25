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
    }
}
