use super::*;

pub(crate) fn types<D: ConformanceTarget>(
    driver: &D,
    outcomes: &mut Vec<TckOutcome>,
    work: &[WorkItem],
    seed: &[Product],
) -> (Vec<Reading>, Vec<Event>) {
    // 11. EnumDeclarationOrderSort: `Low < Medium < High < Critical`, with `id` as
    //     tie-breaker so the expected sequence is exact. A provider that sorts the stored names
    //     returns Critical, High, Low, Medium.
    check_rows(
        driver,
        outcomes,
        work,
        "enum_sort_follows_declaration_order",
        CapabilityTag::EnumDeclarationOrderSort,
        WorkItem::plan().order_by(|w| (w.meta.priority, w.id)),
    );
    check_rows(
        driver,
        outcomes,
        work,
        "enum_sort_descending_then_window",
        CapabilityTag::EnumDeclarationOrderSort,
        WorkItem::plan()
            .order_by(|w| ((w.meta.priority, SortDir::Desc), w.id))
            .take(3),
    );

    // 12. EnumOrderedComparison: `priority >= High` keeps High and Critical only.
    check_rows(
        driver,
        outcomes,
        work,
        "enum_ordered_comparison",
        CapabilityTag::EnumOrderedComparison,
        WorkItem::plan()
            .query(q!(|w| w.meta.priority >= Priority::High))
            .order_by(|w| w.id),
    );

    // 13. NestedValuePath: filter and sort on fields of the nested value struct.
    check_rows(
        driver,
        outcomes,
        work,
        "nested_path_filter_and_sort",
        CapabilityTag::NestedValuePath,
        WorkItem::plan()
            .query(|w| !w.done && w.meta.updated_at >= 100 && w.meta.reviewer.is_none())
            .order_by(|w| ((w.meta.updated_at, SortDir::Desc), w.id)),
    );
    check_rows(
        driver,
        outcomes,
        work,
        "nested_path_nullable_eq",
        CapabilityTag::NestedValuePath,
        WorkItem::plan()
            .query(|w| w.meta.reviewer == Some("ana") || w.meta.priority == Priority::Low),
    );

    // 14. IntegerWidths: the limits of each width survive the round trip and compare as numbers.
    // Values on both sides of the signed boundary must remain distinct.
    for value in [(i64::MAX as u64) + 1, u64::MAX] {
        let mut wide = seed[..3].to_vec();
        wide[0].tenant_id = value;
        wide[2].tenant_id = i64::MAX as u64;
        let plan = Product::plan().query(|p| p.tenant_id == value);
        let cap = CapabilityTag::IntegerWidths;
        outcomes.push(match driver.execute_rows(&wide, &plan) {
            Ok(rows) if !D::SIGNED_STORAGE && rows == wide[..1] => TckOutcome::Verified(cap),
            Err(StorageError::Value(_)) if D::SIGNED_STORAGE => TckOutcome::Verified(cap),
            actual => TckOutcome::Failed {
                case_name: "unsigned_above_i64_max",
                capability: cap,
                reason: format!(
                    "filter {value}, signed storage {}: got {actual:?}",
                    D::SIGNED_STORAGE
                ),
            },
        });
    }
    let readings = tck_readings();
    check_rows(
        driver,
        outcomes,
        &readings,
        "integer_widths_signed_filter_and_sort",
        CapabilityTag::IntegerWidths,
        Reading::plan()
            .query(|r| r.tiny < 0 && r.medium >= 1000)
            .order_by(|r| ((r.small, SortDir::Desc), r.id)),
    );
    check_rows(
        driver,
        outcomes,
        &readings,
        "integer_widths_unsigned_limits",
        CapabilityTag::IntegerWidths,
        Reading::plan()
            .query(|r| r.word == 65535 || r.byte > 200 || r.hits >= 3_000_000_000)
            .order_by(|r| ((r.hits, SortDir::Desc), r.id)),
    );
    check_rows(
        driver,
        outcomes,
        &readings,
        "integer_widths_nullable_and_explicit",
        CapabilityTag::IntegerWidths,
        Reading::plan()
            .query(q!(|r| r.offset == Some(-5)
                || r.offset.is_none()
                || r.small <= i16::MIN))
            .order_by(|r| ((r.tiny, SortDir::Asc), r.id)),
    );

    // 15. CharColumn: equality on one character, and code point order beyond ASCII.
    check_rows(
        driver,
        outcomes,
        &readings,
        "char_equality",
        CapabilityTag::CharColumn,
        Reading::plan()
            .query(|r| r.grade == 'B' || r.mark == Some('\u{e9}') || r.grade == '\u{1F600}'),
    );
    check_rows(
        driver,
        outcomes,
        &readings,
        "char_code_point_sort",
        CapabilityTag::CharColumn,
        Reading::plan()
            .query(|r| r.id >= 1)
            .order_by(|r| ((r.grade, SortDir::Desc), r.id)),
    );

    // 16. BytesEquality: NUL bytes and the empty string are values, and distinct from null.
    check_rows(
        driver,
        outcomes,
        &readings,
        "bytes_equality_with_nul",
        CapabilityTag::BytesEquality,
        Reading::plan().query(|r| r.digest == b"\x00\xff" || r.digest == b""),
    );
    check_rows(
        driver,
        outcomes,
        &readings,
        "bytes_nullable_and_explicit",
        CapabilityTag::BytesEquality,
        Reading::plan().query(q!(|r| r.extra.is_none() || r.digest == b"ab")),
    );

    // 17. BytesOrder: byte-wise, so a prefix sorts before every longer string that starts with it.
    check_rows(
        driver,
        outcomes,
        &readings,
        "bytes_bytewise_sort",
        CapabilityTag::BytesOrder,
        Reading::plan()
            .query(|r| r.id >= 1)
            .order_by(|r| ((r.digest, SortDir::Desc), r.id)),
    );

    // 18. FloatOrder: numeric comparison and order across magnitudes, both widths, and both zeros.
    let measurements = tck_measurements();
    check_rows(
        driver,
        outcomes,
        &measurements,
        "float_filter_and_sort",
        CapabilityTag::FloatOrder,
        Measurement::plan()
            .query(|m| m.ratio > 0.0 && m.level <= 1.5)
            .order_by(|m| ((m.ratio, SortDir::Desc), m.id)),
    );
    check_rows(
        driver,
        outcomes,
        &measurements,
        "float_negative_zero_equals_zero",
        CapabilityTag::FloatOrder,
        Measurement::plan()
            .query(|m| m.ratio == 0.0 || m.level == 0.1f32)
            .order_by(|m| ((m.level, SortDir::Asc), m.id)),
    );
    check_rows(
        driver,
        outcomes,
        &measurements,
        "float_nullable_and_explicit",
        CapabilityTag::FloatOrder,
        Measurement::plan()
            .query(q!(|m| m.drift == Some(2.5)
                || m.drift.is_none()
                || m.ratio < -1.0))
            .order_by(|m| ((m.drift, SortDir::Desc), m.id)),
    );
    check_rows(
        driver,
        outcomes,
        &measurements,
        "float_sort_by_ratio",
        CapabilityTag::FloatOrder,
        Measurement::plan()
            .query(|m| m.id >= 1)
            .order_by(|m| ((m.ratio, SortDir::Asc), (m.id, SortDir::Desc))),
    );

    // 19. NonFiniteFloatGuard: a driver must refuse NaN and infinity, never store or compare them.
    {
        let refused = |case_name: &'static str, seed: &[Measurement], plan: Plan<Measurement>| {
            assert_eq!(
                eval_unfused_rows(None, &plan, seed).err(),
                Some(EvalError::NonFiniteFloat),
                "the reference refuses {case_name}"
            );
            match driver.execute_rows(seed, &plan) {
                Err(StorageError::Value(_)) => {
                    TckOutcome::Verified(CapabilityTag::NonFiniteFloatGuard)
                }
                Err(e) if e.is_refusal() => {
                    TckOutcome::Unsupported(CapabilityTag::NonFiniteFloatGuard)
                }
                Ok(_) => TckOutcome::Failed {
                    case_name,
                    capability: CapabilityTag::NonFiniteFloatGuard,
                    reason: "the driver accepted a float that is not finite".into(),
                },
                Err(other) => TckOutcome::Failed {
                    case_name,
                    capability: CapabilityTag::NonFiniteFloatGuard,
                    reason: format!("unexpected engine error: {other:?}"),
                },
            }
        };
        let mut with_nan = tck_measurements();
        with_nan[2].ratio = f64::NAN;
        let mut with_infinity = tck_measurements();
        with_infinity[4].drift = Some(f64::NEG_INFINITY);
        let (nan, clean) = (f64::NAN, tck_measurements());
        outcomes.push(refused(
            "nan_in_the_data",
            &with_nan,
            Measurement::plan().query(|m| m.ratio >= 0.0),
        ));
        outcomes.push(refused(
            "infinity_in_the_data",
            &with_infinity,
            Measurement::plan()
                .query(|m| m.drift.is_some())
                .order_by(|m| (m.drift, m.id)),
        ));
        outcomes.push(refused(
            "nan_as_a_bound_value",
            &clean,
            Measurement::plan().query(|m| m.ratio > nan),
        ));
    }

    // 20. TimestampOrder: chronological across the epoch, to the millisecond.
    let events = tck_events();
    let (pivot, epoch) = (
        Timestamp::from_millis(1_700_000_000_123).expect("in range"),
        Timestamp::EPOCH,
    );
    check_rows(
        driver,
        outcomes,
        &events,
        "timestamp_filter_and_sort",
        CapabilityTag::TimestampOrder,
        Event::plan()
            .query(|e| e.at < epoch || e.at >= pivot)
            .order_by(|e| ((e.at, SortDir::Desc), e.id)),
    );
    check_rows(
        driver,
        outcomes,
        &events,
        "timestamp_nullable_and_explicit",
        CapabilityTag::TimestampOrder,
        Event::plan()
            .query(q!(|e| e.ended == Some(epoch)
                || e.ended.is_none()
                || e.at == pivot))
            .order_by(|e| ((e.ended, SortDir::Asc), e.id)),
    );

    // 21. SubMillisecondTimestamps: microseconds are kept. An engine that cannot keep them refuses.
    {
        let mut fine = tck_events();
        fine[0].at = Timestamp::from_micros(1);
        fine[2].at = Timestamp::from_micros(1_700_000_000_123_456);
        fine[3].ended = Some(Timestamp::from_micros(-1));
        let cut = Timestamp::from_micros(1_700_000_000_123_455);
        check_rows(
            driver,
            outcomes,
            &fine,
            "timestamp_microseconds_survive",
            CapabilityTag::SubMillisecondTimestamps,
            Event::plan()
                .query(|e| e.at > cut || e.at == Timestamp::from_micros(1))
                .order_by(|e| ((e.at, SortDir::Asc), e.id)),
        );
    }

    // 22. DateOrder: days compare as days, across leap days and year boundaries.
    let (leap, first) = (
        Date::from_ymd(2024, 2, 29).expect("a leap day"),
        Date::from_ymd(1970, 1, 1).expect("the epoch"),
    );
    check_rows(
        driver,
        outcomes,
        &events,
        "date_filter_and_sort",
        CapabilityTag::DateOrder,
        Event::plan()
            .query(|e| e.day <= first || e.day == leap)
            .order_by(|e| ((e.day, SortDir::Desc), e.id)),
    );
    check_rows(
        driver,
        outcomes,
        &events,
        "date_explicit_sort",
        CapabilityTag::DateOrder,
        Event::plan()
            .query(q!(|e| e.day > first))
            .order_by(q!(|e| (e.day, e.id))),
    );

    // 23. UuidColumn: equality, and byte order (the high byte decides, not the low one).
    let (nil, max) = (Uuid::NIL, Uuid::from_u128(u128::MAX));
    check_rows(
        driver,
        outcomes,
        &events,
        "uuid_equality",
        CapabilityTag::UuidColumn,
        Event::plan().query(|e| e.token == nil || e.parent == Some(max) || e.token == max),
    );
    check_rows(
        driver,
        outcomes,
        &events,
        "uuid_byte_order_sort",
        CapabilityTag::UuidColumn,
        Event::plan()
            .query(q!(|e| e.token >= nil))
            .order_by(|e| ((e.token, SortDir::Desc), e.id)),
    );

    let mut labels = seed.to_vec();
    labels[0].name = "blue/red".to_owned();
    labels[1].name = "red".to_owned();
    check_rows(
        driver,
        outcomes,
        &labels,
        "pattern_single_component",
        CapabilityTag::TextPattern,
        Product::plan().query(|p| p.name.matches_pattern("*red", Some('/'))),
    );
    check_rows(
        driver,
        outcomes,
        &labels,
        "pattern_component_sequence",
        CapabilityTag::TextPattern,
        Product::plan().query(q!(|p| p.name.matches_pattern("**/r?d", Some('/')))),
    );

    // 24. StringContains: `.contains(..)` in unadorned closures and `q!` over empty, ASCII,
    //     multi-byte UTF-8, non-matching, and nullable `Option<String>` columns.
    check_rows(
        driver,
        outcomes,
        seed,
        "string_contains_empty_unadorned",
        CapabilityTag::StringContains,
        Product::plan()
            .query(|p| p.name.contains(""))
            .order_by(|p| p.id),
    );
    check_rows(
        driver,
        outcomes,
        seed,
        "string_contains_empty_explicit",
        CapabilityTag::StringContains,
        Product::plan()
            .query(q!(|p| p.name.contains("")))
            .order_by(|p| p.id),
    );
    check_rows(
        driver,
        outcomes,
        seed,
        "string_contains_ascii_unadorned",
        CapabilityTag::StringContains,
        Product::plan()
            .query(|p| p.name.contains("30"))
            .order_by(|p| p.id),
    );
    check_rows(
        driver,
        outcomes,
        seed,
        "string_contains_ascii_explicit",
        CapabilityTag::StringContains,
        Product::plan()
            .query(q!(|p| p.name.contains("Board")))
            .order_by(|p| p.id),
    );
    check_rows(
        driver,
        outcomes,
        seed,
        "string_contains_utf8_multibyte_unadorned",
        CapabilityTag::StringContains,
        Product::plan().query(|p| p.name.contains("é")),
    );
    check_rows(
        driver,
        outcomes,
        seed,
        "string_contains_utf8_emoji_explicit",
        CapabilityTag::StringContains,
        Product::plan().query(q!(|p| p.name.contains("🦀"))),
    );
    check_rows(
        driver,
        outcomes,
        seed,
        "string_contains_no_match_unadorned",
        CapabilityTag::StringContains,
        Product::plan().query(|p| p.name.contains("ZZZ_NO_MATCH")),
    );
    check_rows(
        driver,
        outcomes,
        seed,
        "string_contains_no_match_explicit",
        CapabilityTag::StringContains,
        Product::plan().query(q!(|p| p.name.contains("ZZZ_NO_MATCH"))),
    );
    check_rows(
        driver,
        outcomes,
        seed,
        "string_contains_nullable_is_some_and",
        CapabilityTag::StringContains,
        Product::plan().query(|p| p.tag.is_some_and(|t| t.contains("SHIP"))),
    );
    check_rows(
        driver,
        outcomes,
        seed,
        "string_contains_nullable_is_some_and_empty",
        CapabilityTag::StringContains,
        Product::plan()
            .query(|p| p.tag.is_some_and(|t| t.contains("")))
            .order_by(|p| p.id),
    );
    check_rows(
        driver,
        outcomes,
        seed,
        "string_contains_nullable_unwrap_or_explicit",
        CapabilityTag::StringContains,
        Product::plan().query(q!(|p| p.tag.unwrap_or("").contains("TERN"))),
    );
    check_rows(
        driver,
        outcomes,
        seed,
        "string_contains_nullable_unwrap_or_empty_explicit",
        CapabilityTag::StringContains,
        Product::plan()
            .query(q!(|p| p.tag.unwrap_or("").contains("")))
            .order_by(|p| p.id),
    );

    (readings, events)
}
