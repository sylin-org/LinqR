use super::*;

pub(crate) fn baseline<D: ConformanceTarget>(
    driver: &D,
    outcomes: &mut Vec<TckOutcome>,
    seed: &[Product],
    work: &[WorkItem],
) {
    // 1. BasicFilter (UnorderedBag multiset comparison)
    check_rows(
        driver,
        outcomes,
        seed,
        "basic_filter_available_price",
        CapabilityTag::BasicFilter,
        Product::plan().query(|p| p.available && p.price >= 400),
    );

    for (case, ids) in [
        ("membership_empty", vec![]),
        ("membership_three_values", vec![1, 3, 3]),
        (
            "membership_two_hundred_values",
            (100..299).chain([2]).collect(),
        ),
    ] {
        check_rows(
            driver,
            outcomes,
            seed,
            case,
            CapabilityTag::InSet,
            Product::plan().query(q!(|p| p.id.is_in(&ids))),
        );
    }
    check_rows(
        driver,
        outcomes,
        seed,
        "membership_matches_null",
        CapabilityTag::InSet,
        Product::plan().query(|p| p.discount.is_in([None, Some(10)])),
    );
    // The seed includes null discounts. Negation with no null list element must include them.
    check_rows(
        driver,
        outcomes,
        seed,
        "membership_negation_matches_null",
        CapabilityTag::InSet,
        Product::plan().query(q!(|p| !p.discount.is_in([Some(100)]))),
    );
    let mut escaped_seed = seed.to_vec();
    let escaped = "line\n\t\"\\é".to_owned();
    escaped_seed[0].name = escaped.clone();
    check_rows(
        driver,
        outcomes,
        &escaped_seed,
        "membership_escaped_text",
        CapabilityTag::InSet,
        Product::plan().query(q!(|p| p.name.is_in(std::slice::from_ref(&escaped)))),
    );

    // 2. NullableTwoValuedEq (`None != Some("INTERNAL")` -> `true`)
    check_rows(
        driver,
        outcomes,
        seed,
        "nullable_2vl_ne_some",
        CapabilityTag::NullableTwoValuedEq,
        Product::plan().query(|p| p.available && p.tag != Some("INTERNAL")),
    );

    // 3. TotalOrderSort (`price DESC, id ASC`: the tie on price=400 is broken deterministically)
    check_rows(
        driver,
        outcomes,
        seed,
        "total_order_sort_with_tie_breaker",
        CapabilityTag::TotalOrderSort,
        Product::plan()
            .query(|p| p.available)
            .order_by(|p| ((p.price, SortDir::Desc), p.id)),
    );

    check_rows(
        driver,
        outcomes,
        seed,
        "partial_order_price_ties",
        CapabilityTag::TotalOrderSort,
        Product::plan().order_by(|p| p.price),
    );

    // 4. WindowTakeOffset (`order_by(id).skip(1).take(2)`)
    check_rows(
        driver,
        outcomes,
        seed,
        "window_skip_take_on_total_order",
        CapabilityTag::WindowTakeOffset,
        Product::plan()
            .query(|p| p.available)
            .order_by(|p| p.id)
            .skip(1)
            .take(2),
    );

    // 5. MultiBlockStageBarrier (`order_by(id).take(2).query(|p| p.featured)` != `query(featured).take(2)`)
    check_rows(
        driver,
        outcomes,
        seed,
        "stage_barrier_take_then_filter",
        CapabilityTag::MultiBlockStageBarrier,
        Product::plan()
            .order_by(|p| p.id)
            .take(2)
            .query(|p| p.featured),
    );

    // 6. WindowedCount (`query(available).order_by(id).skip(3).take(2)` -> count must be 1; ignoring the offset gives 2)
    {
        let plan = Product::plan()
            .query(|p| p.available)
            .order_by(|p| p.id)
            .skip(3)
            .take(2);
        let expected_cnt = eval_unfused_rows(None, &plan, seed).unwrap().len();
        let (tpl, params) = lower_to_physical(None, plan.count().plan(), Fetch::All).unwrap();
        match driver.execute_count(seed, &tpl, &params) {
            Ok(actual_cnt) if actual_cnt == expected_cnt => {
                outcomes.push(TckOutcome::Verified(CapabilityTag::WindowedCount));
            }
            Ok(actual_cnt) => outcomes.push(TckOutcome::Failed {
                case_name: "windowed_count_respects_skip_take",
                capability: CapabilityTag::WindowedCount,
                reason: format!("expected count {expected_cnt}, got {actual_cnt}"),
            }),
            Err(e) if e.is_refusal() => {
                outcomes.push(TckOutcome::Unsupported(CapabilityTag::WindowedCount));
            }
            Err(e) => outcomes.push(TckOutcome::Failed {
                case_name: "windowed_count_respects_skip_take",
                capability: CapabilityTag::WindowedCount,
                reason: format!("{e:?}"),
            }),
        }
    }

    // 7. WindowedExists (`query(available).order_by(id).skip(10)` -> exists must be false)
    {
        let plan = Product::plan()
            .query(|p| p.available)
            .order_by(|p| p.id)
            .skip(10);
        let expected_exists = !eval_unfused_rows(None, &plan, seed).unwrap().is_empty();
        let (tpl, params) = lower_to_physical(None, plan.exists().plan(), Fetch::All).unwrap();
        match driver.execute_exists(seed, &tpl, &params) {
            Ok(actual) if actual == expected_exists => {
                outcomes.push(TckOutcome::Verified(CapabilityTag::WindowedExists));
            }
            Ok(actual) => outcomes.push(TckOutcome::Failed {
                case_name: "windowed_exists_respects_offset",
                capability: CapabilityTag::WindowedExists,
                reason: format!("expected exists={expected_exists}, got {actual}"),
            }),
            Err(e) if e.is_refusal() => {
                outcomes.push(TckOutcome::Unsupported(CapabilityTag::WindowedExists));
            }
            Err(e) => outcomes.push(TckOutcome::Failed {
                case_name: "windowed_exists_respects_offset",
                capability: CapabilityTag::WindowedExists,
                reason: format!("{e:?}"),
            }),
        }
    }

    // Exercise the bounded count with an exact two-ID scope, including on
    // providers that support unsigned equality but cannot push unsigned ranges.
    let scope = Product::plan().query(|p| p.id == 2u64 || p.id == 3u64);
    let plan = Product::plan()
        .order_by(|p| p.id)
        .take(1)
        .query(|p| p.featured || p.id == 3u64);
    outcomes.push(check_bounded_count(
        driver,
        seed,
        "bounded_count_respects_scope_and_preceding_window",
        Some(&scope),
        &plan,
        2,
    ));
    let plan = Product::plan()
        .order_by(|p| p.id)
        .take(5)
        .query(|p| p.id >= 3u64);
    outcomes.push(check_bounded_count(
        driver,
        seed,
        "bounded_count_caps_final_qualified_rows",
        None,
        &plan,
        2,
    ));

    // 8. Utf8ByteLen (`"Café 🦀".len() == 10` UTF-8 bytes)
    check_rows(
        driver,
        outcomes,
        seed,
        "utf8_byte_len_exact",
        CapabilityTag::Utf8ByteLen,
        Product::plan().query(|p| p.name.len() == 10usize),
    );

    // 9. UnicodeCharCount (`"Café 🦀".chars().count() == 6` Unicode scalar values)
    check_rows(
        driver,
        outcomes,
        seed,
        "unicode_char_count_exact",
        CapabilityTag::UnicodeCharCount,
        Product::plan().query(|p| p.name.chars().count() == 6usize),
    );

    let mut text = work[..2].to_vec();
    text[0].title = "\t\u{00a0}é☃\u{2003}".into();
    text[1].title = "\u{0085}\n".into();
    let lengths = WorkItem::plan().order_by(|w| w.id).select(|w| {
        (
            w.title.trim(),
            w.title.trim().len(),
            w.title.trim().chars().count(),
        )
    });
    check_projected(
        driver,
        outcomes,
        &text,
        "trimmed_lengths",
        CapabilityTag::UnicodeCharCount,
        &lengths,
        lengths.order_state(OrderState::UnorderedBag),
    );

    // 10. NulInText (`"a\0b"` must either match length 3 or return an honest refusal, never 1)
    {
        let mut nul_seed = seed.to_vec();
        nul_seed[0].name = "a\0b".to_owned();
        let plan = Product::plan().query(|p| p.name.chars().count() == 3usize);
        let expected = eval_unfused_rows(None, &plan, &nul_seed).unwrap();
        match driver.execute_rows(&nul_seed, &plan) {
            Ok(actual) => {
                if rows_match_by_order_state(
                    &relation_rows(&expected),
                    &relation_rows(&actual),
                    OrderState::UnorderedBag,
                ) {
                    outcomes.push(TckOutcome::Verified(CapabilityTag::NulInText));
                } else {
                    outcomes.push(TckOutcome::Failed {
                        case_name: "embedded_nul_char_count",
                        capability: CapabilityTag::NulInText,
                        reason: "driver silently truncated string at embedded NUL byte!".into(),
                    });
                }
            }
            Err(e) if e.is_refusal() => {
                // An honest domain rejection or refusal counts: the driver guards the NUL explicitly,
                // so NulInText is recorded as verified.
                outcomes.push(TckOutcome::Verified(CapabilityTag::NulInText));
            }
            Err(other) => outcomes.push(TckOutcome::Failed {
                case_name: "embedded_nul_char_count",
                capability: CapabilityTag::NulInText,
                reason: format!("unexpected error: {other:?}"),
            }),
        }
    }
}
