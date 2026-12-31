use super::*;

pub(crate) fn pagination<D: ConformanceTarget>(
    driver: &D,
    outcomes: &mut Vec<TckOutcome>,
    seed: &[Product],
    readings: &[Reading],
    events: &[Event],
) {
    // 32. OptionOrder: `Option<T>` ordering (`None` first in `Asc`, last in `Desc`) and
    //     stateless `seek_after` keyset pagination over `PreparedSeek`.
    {
        let cap = CapabilityTag::OptionOrder;
        check_rows(
            driver,
            outcomes,
            readings,
            "option_order_i32_asc_unadorned",
            cap,
            Reading::plan().order_by(|r| (r.offset, r.id)),
        );
        check_rows(
            driver,
            outcomes,
            readings,
            "option_order_i32_desc_explicit",
            cap,
            Reading::plan().order_by(q!(|r| ((r.offset, SortDir::Desc), r.id))),
        );
        check_rows(
            driver,
            outcomes,
            seed,
            "option_order_string_asc_unadorned",
            cap,
            Product::plan().order_by(|p| (p.tag, p.id)),
        );
        check_rows(
            driver,
            outcomes,
            seed,
            "option_order_string_desc_explicit",
            cap,
            Product::plan().order_by(q!(|p| ((p.tag, SortDir::Desc), p.id))),
        );
        check_rows(
            driver,
            outcomes,
            events,
            "option_order_timestamp_desc_unadorned",
            cap,
            Event::plan().order_by(|e| ((e.ended, SortDir::Desc), e.id)),
        );

        fn check_seek<
            D: ConformanceTarget,
            T: TckEntity,
            Out: FromRow + PartialEq + std::fmt::Debug,
            M,
        >(
            driver: &D,
            outcomes: &mut Vec<TckOutcome>,
            seed: &[T],
            capability: CapabilityTag,
            case_name: &'static str,
            plan: Plan<T, Out, M>,
            page_size: usize,
        ) {
            let mut cursor: Option<linqr::Cursor> = None;
            let mut remaining = seed.len() + 1;
            loop {
                assert!(
                    remaining > 0,
                    "reference cursor did not advance on {case_name}"
                );
                remaining -= 1;
                let mem_page = seed
                    .ask(&plan.seek_after(cursor.as_ref(), page_size))
                    .expect("reference seek_after succeeded");
                let prepared = plan
                    .prepare_seek(cursor.as_ref(), page_size)
                    .expect("valid seek plan");
                let (tpl, params) =
                    lower_to_physical(None, prepared.logical_plan(), Fetch::All).unwrap();
                let fused_rows = eval_fused_projected(&tpl, &params, seed)
                    .expect("fused seek reference succeeded");
                assert_eq!(prepared.finish_rows(fused_rows).unwrap(), mem_page);
                match driver.execute_projected(seed, &tpl, &params) {
                    Ok(raw_rows) => match prepared.finish_rows(raw_rows) {
                        Ok(actual_page) if actual_page == mem_page => {
                            outcomes.push(TckOutcome::Verified(capability));
                            if !actual_page.has_more {
                                break;
                            }
                            cursor = actual_page.next_cursor;
                        }
                        Ok(actual_page) => {
                            outcomes.push(TckOutcome::Failed {
                                case_name,
                                capability,
                                reason: format!(
                                    "seek page mismatch: expected {mem_page:?}, got {actual_page:?}"
                                ),
                            });
                            break;
                        }
                        Err(err) => {
                            outcomes.push(TckOutcome::Failed {
                                case_name,
                                capability,
                                reason: format!("seek finish_rows failed: {err:?}"),
                            });
                            break;
                        }
                    },
                    Err(e) if e.is_refusal() => {
                        outcomes.push(TckOutcome::Unsupported(capability));
                        break;
                    }
                    Err(other) => {
                        outcomes.push(TckOutcome::Failed {
                            case_name,
                            capability,
                            reason: format!("unexpected seek error: {other:?}"),
                        });
                        break;
                    }
                }
            }
        }

        check_seek(
            driver,
            outcomes,
            readings,
            cap,
            "seek_after_nullable_i32_asc_whole_row",
            Reading::plan().order_by(|r| (r.offset, r.id)),
            2,
        );
        check_seek(
            driver,
            outcomes,
            readings,
            cap,
            "seek_after_nullable_i32_desc_whole_row_explicit",
            Reading::plan().order_by(q!(|r| ((r.offset, SortDir::Desc), r.id))),
            2,
        );
        check_seek(
            driver,
            outcomes,
            seed,
            cap,
            "seek_after_nullable_i64_asc_projected",
            Product::plan()
                .select(|p| (p.id, p.discount, p.tag))
                .order_by(|r| (r.1, r.0)),
            2,
        );
        check_seek(
            driver,
            outcomes,
            seed,
            cap,
            "seek_after_nullable_string_desc_projected_explicit",
            Product::plan()
                .select(q!(|p| (p.id, p.discount, p.tag)))
                .order_by(q!(|r| ((r.2, SortDir::Desc), r.0))),
            2,
        );

        // The resume predicate must run on completed groups. Neither component
        // alone identifies a group, and a page boundary falls on a null key.
        check_seek(
            driver,
            outcomes,
            seed,
            CapabilityTag::GroupedSeek,
            "seek_after_composite_group",
            Product::plan()
                .group_by(|p| (p.available, p.discount))
                .select(|g| (g.key(), g.count()))
                .order_by(|r| (r.1.desc(), r.0.1, r.0.0.desc())),
            1,
        );
    }
}
