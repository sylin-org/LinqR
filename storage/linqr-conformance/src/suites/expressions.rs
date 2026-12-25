use super::*;

pub(crate) fn expressions<D: ConformanceTarget>(
    driver: &D,
    outcomes: &mut Vec<TckOutcome>,
    seed: &[Product],
) {
    // 29. StringEndsWith: `.ends_with(..)` over empty suffix, ASCII, multi-byte UTF-8,
    //     case-sensitive non-matches, wildcard-like chars (`%`, `_`, `.`, `$`), and nullable text.
    {
        let mut suffix_seed = seed.to_vec();
        suffix_seed[2].name = "item_100%.v1$".into();
        suffix_seed[3].name = "itemX100Y.v1Z".into();

        check_rows(
            driver,
            outcomes,
            &suffix_seed,
            "string_ends_with_empty_unadorned",
            CapabilityTag::StringEndsWith,
            Product::plan()
                .query(|p| p.name.ends_with(""))
                .order_by(|p| p.id),
        );
        check_rows(
            driver,
            outcomes,
            &suffix_seed,
            "string_ends_with_empty_explicit",
            CapabilityTag::StringEndsWith,
            Product::plan()
                .query(q!(|p| p.name.ends_with("")))
                .order_by(|p| p.id),
        );
        check_rows(
            driver,
            outcomes,
            &suffix_seed,
            "string_ends_with_ascii_unadorned",
            CapabilityTag::StringEndsWith,
            Product::plan().query(|p| p.name.ends_with("3060 Ti")),
        );
        check_rows(
            driver,
            outcomes,
            &suffix_seed,
            "string_ends_with_ascii_explicit",
            CapabilityTag::StringEndsWith,
            Product::plan().query(q!(|p| p.name.ends_with("Node"))),
        );
        check_rows(
            driver,
            outcomes,
            &suffix_seed,
            "string_ends_with_utf8_multibyte_unadorned",
            CapabilityTag::StringEndsWith,
            Product::plan().query(|p| p.name.ends_with("é 🦀")),
        );
        check_rows(
            driver,
            outcomes,
            &suffix_seed,
            "string_ends_with_utf8_emoji_explicit",
            CapabilityTag::StringEndsWith,
            Product::plan().query(q!(|p| p.name.ends_with("🦀"))),
        );
        check_rows(
            driver,
            outcomes,
            &suffix_seed,
            "string_ends_with_case_sensitive_non_match",
            CapabilityTag::StringEndsWith,
            Product::plan().query(|p| p.name.ends_with("ti")),
        );
        check_rows(
            driver,
            outcomes,
            &suffix_seed,
            "string_ends_with_wildcard_chars_unadorned",
            CapabilityTag::StringEndsWith,
            Product::plan().query(|p| p.name.ends_with("_100%.v1$")),
        );
        check_rows(
            driver,
            outcomes,
            &suffix_seed,
            "string_ends_with_wildcard_chars_explicit",
            CapabilityTag::StringEndsWith,
            Product::plan().query(q!(|p| p.name.ends_with("%.v1$"))),
        );
        check_rows(
            driver,
            outcomes,
            &suffix_seed,
            "string_ends_with_nullable_is_some_and",
            CapabilityTag::StringEndsWith,
            Product::plan().query(|p| p.tag.is_some_and(|t| t.ends_with("SHIP"))),
        );
        check_rows(
            driver,
            outcomes,
            &suffix_seed,
            "string_ends_with_nullable_unwrap_or_explicit",
            CapabilityTag::StringEndsWith,
            Product::plan().query(q!(|p| p.tag.unwrap_or("").ends_with("NAL"))),
        );
        check_rows(
            driver,
            outcomes,
            &suffix_seed,
            "string_ends_with_nullable_is_some_and_empty",
            CapabilityTag::StringEndsWith,
            Product::plan()
                .query(|p| p.tag.is_some_and(|t| t.ends_with("")))
                .order_by(|p| p.id),
        );
    }

    // 30. CaseFold: `.to_lowercase()`, `.to_uppercase()`, `.icontains`, `.istarts_with`,
    //     `.iends_with`, and `.ieq` in filters and projections across both frontends.
    {
        let mut fold_seed = seed.to_vec();
        fold_seed[0].name = "AlphaBeta".into();
        fold_seed[2].name = "GAMMA".into();
        fold_seed[3].name = "delta_END".into();

        check_rows(
            driver,
            outcomes,
            &fold_seed,
            "case_fold_to_lowercase_eq_unadorned",
            CapabilityTag::CaseFold,
            Product::plan().query(|p| p.name.to_lowercase() == "alphabeta"),
        );
        check_rows(
            driver,
            outcomes,
            &fold_seed,
            "case_fold_to_uppercase_eq_explicit",
            CapabilityTag::CaseFold,
            Product::plan().query(q!(|p| p.name.to_uppercase() == "DELTA_END")),
        );
        let fold_proj = Product::plan()
            .order_by(|p| p.id)
            .select(|p| (p.id, p.name.to_lowercase(), p.name.to_uppercase()));
        check_projected(
            driver,
            outcomes,
            &fold_seed,
            "case_fold_project_lower_upper_unadorned",
            CapabilityTag::CaseFold,
            &fold_proj,
            OrderState::TotalOrder,
        );
        let fold_proj_q = Product::plan().order_by(|p| p.id).select(q!(|p| (
            p.id,
            p.name.to_lowercase(),
            p.name.to_uppercase()
        )));
        check_projected(
            driver,
            outcomes,
            &fold_seed,
            "case_fold_project_lower_upper_explicit",
            CapabilityTag::CaseFold,
            &fold_proj_q,
            OrderState::TotalOrder,
        );
        check_rows(
            driver,
            outcomes,
            &fold_seed,
            "case_fold_icontains_unadorned",
            CapabilityTag::CaseFold,
            Product::plan().query(|p| p.name.icontains("PHAB")),
        );
        check_rows(
            driver,
            outcomes,
            &fold_seed,
            "case_fold_icontains_explicit",
            CapabilityTag::CaseFold,
            Product::plan().query(q!(|p| p.name.icontains("CAFÉ"))),
        );
        check_rows(
            driver,
            outcomes,
            &fold_seed,
            "case_fold_istarts_with_unadorned",
            CapabilityTag::CaseFold,
            Product::plan().query(|p| p.name.istarts_with("alpha")),
        );
        check_rows(
            driver,
            outcomes,
            &fold_seed,
            "case_fold_istarts_with_explicit",
            CapabilityTag::CaseFold,
            Product::plan().query(q!(|p| p.name.istarts_with("gamma"))),
        );
        check_rows(
            driver,
            outcomes,
            &fold_seed,
            "case_fold_iends_with_unadorned",
            CapabilityTag::CaseFold,
            Product::plan().query(|p| p.name.iends_with("beta")),
        );
        check_rows(
            driver,
            outcomes,
            &fold_seed,
            "case_fold_iends_with_explicit",
            CapabilityTag::CaseFold,
            Product::plan().query(q!(|p| p.name.iends_with("_end"))),
        );
        check_rows(
            driver,
            outcomes,
            &fold_seed,
            "case_fold_ieq_unadorned",
            CapabilityTag::CaseFold,
            Product::plan().query(|p| p.name.ieq("gamma")),
        );
        check_rows(
            driver,
            outcomes,
            &fold_seed,
            "case_fold_ieq_explicit",
            CapabilityTag::CaseFold,
            Product::plan().query(q!(|p| p.name.ieq("ALPHABETA"))),
        );
        check_rows(
            driver,
            outcomes,
            &fold_seed,
            "case_fold_nullable_ieq_is_some_and",
            CapabilityTag::CaseFold,
            Product::plan().query(|p| p.tag.is_some_and(|t| t.ieq("flagship"))),
        );
        check_rows(
            driver,
            outcomes,
            &fold_seed,
            "case_fold_nullable_icontains_unwrap_or_explicit",
            CapabilityTag::CaseFold,
            Product::plan().query(q!(|p| p.tag.unwrap_or("").icontains("tern"))),
        );
    }

    // 31. UnsignedAndFloatArith: checked `u64` and `f64` arithmetic in filters and projections,
    //     including underflow, overflow, division by zero, and non-finite result refusals.
    {
        let cap = CapabilityTag::UnsignedAndFloatArith;
        check_rows(
            driver,
            outcomes,
            seed,
            "u64_arith_filter_unadorned",
            cap,
            Product::plan()
                .query(|p| {
                    p.id + 10u64 == 12u64
                        || p.tenant_id - 40u64 == 2u64 && p.id * 2u64 / 2u64 == 4u64
                })
                .order_by(|p| p.id),
        );
        check_rows(
            driver,
            outcomes,
            seed,
            "u64_arith_filter_explicit",
            cap,
            Product::plan()
                .query(q!(|p| p.id * 3u64 / 3u64 == 3u64 || p.id + 100u64 == 101u64))
                .order_by(|p| p.id),
        );
        let u64_proj = Product::plan().order_by(|p| p.id).select(|p| {
            (
                p.id,
                p.id + 5u64,
                p.tenant_id - 2u64,
                p.id * 3u64,
                p.tenant_id / 2u64,
            )
        });
        check_projected(
            driver,
            outcomes,
            seed,
            "u64_arith_projection_unadorned",
            cap,
            &u64_proj,
            OrderState::TotalOrder,
        );
        let u64_proj_q = Product::plan().order_by(|p| p.id).select(q!(|p| (
            p.id,
            p.id + 5u64,
            p.tenant_id - 2u64,
            p.id * 3u64,
            p.tenant_id / 2u64
        )));
        check_projected(
            driver,
            outcomes,
            seed,
            "u64_arith_projection_explicit",
            cap,
            &u64_proj_q,
            OrderState::TotalOrder,
        );

        let mut u64_edge_row = seed[0].clone();
        u64_edge_row.id = i64::MAX as u64;
        u64_edge_row.tenant_id = 0;
        let u64_edge = [u64_edge_row];
        for (case_name, plan, expected) in [
            (
                "u64_add_overflow",
                Product::plan().select(|p| p.id + p.id + 2u64),
                EvalError::ArithmeticOverflow,
            ),
            (
                "u64_mul_overflow",
                Product::plan().select(q!(|p| p.id * 3u64)),
                EvalError::ArithmeticOverflow,
            ),
            (
                "u64_sub_underflow",
                Product::plan().select(|p| p.tenant_id - 1u64),
                EvalError::ArithmeticOverflow,
            ),
            (
                "u64_div_zero",
                Product::plan().select(q!(|p| p.id / p.tenant_id)),
                EvalError::DivisionByZero,
            ),
            (
                "u64_filter_underflow",
                Product::plan()
                    .query(|p| p.tenant_id - 1u64 == 0u64)
                    .select(|p| p.id),
                EvalError::ArithmeticOverflow,
            ),
            (
                "u64_filter_div_zero",
                Product::plan()
                    .query(q!(|p| p.id / p.tenant_id > 0u64))
                    .select(|p| p.id),
                EvalError::DivisionByZero,
            ),
        ] {
            check_projected_error(driver, outcomes, &u64_edge, case_name, cap, &plan, expected);
        }

        let m_clean = [
            Measurement {
                id: 1,
                ratio: 2.0,
                level: 1.5,
                drift: Some(1.0),
            },
            Measurement {
                id: 2,
                ratio: -1.5,
                level: 0.5,
                drift: None,
            },
            Measurement {
                id: 3,
                ratio: 4.5,
                level: 2.0,
                drift: Some(0.25),
            },
        ];
        check_rows(
            driver,
            outcomes,
            &m_clean,
            "f64_arith_filter_unadorned",
            cap,
            Measurement::plan()
                .query(|m| m.ratio + 1.5 > 2.0 && m.ratio - 0.5 < 5.0)
                .order_by(|m| m.id),
        );
        check_rows(
            driver,
            outcomes,
            &m_clean,
            "f64_arith_filter_explicit",
            cap,
            Measurement::plan()
                .query(q!(|m| m.ratio * 2.0 / 2.0 >= 2.0))
                .order_by(|m| m.id),
        );
        let f64_proj = Measurement::plan().order_by(|m| m.id).select(|m| {
            (
                m.id,
                m.ratio + 1.5,
                m.ratio - 0.5,
                m.ratio * 2.0,
                m.ratio / 2.0,
            )
        });
        check_projected(
            driver,
            outcomes,
            &m_clean,
            "f64_arith_projection_unadorned",
            cap,
            &f64_proj,
            OrderState::TotalOrder,
        );
        let f64_proj_q = Measurement::plan().order_by(|m| m.id).select(q!(|m| (
            m.id,
            m.ratio + 1.5,
            m.ratio - 0.5,
            m.ratio * 2.0,
            m.ratio / 2.0
        )));
        check_projected(
            driver,
            outcomes,
            &m_clean,
            "f64_arith_projection_explicit",
            cap,
            &f64_proj_q,
            OrderState::TotalOrder,
        );

        let f64_edge = [Measurement {
            id: 1,
            ratio: f64::MAX,
            level: 1.0,
            drift: Some(0.0),
        }];
        for (case_name, plan, expected) in [
            (
                "f64_add_non_finite",
                Measurement::plan().select(|m| m.ratio + f64::MAX),
                EvalError::ArithmeticOverflow,
            ),
            (
                "f64_sub_non_finite",
                Measurement::plan().select(q!(|m| m.ratio - (-f64::MAX))),
                EvalError::ArithmeticOverflow,
            ),
            (
                "f64_mul_non_finite",
                Measurement::plan().select(|m| m.ratio * 2.0),
                EvalError::ArithmeticOverflow,
            ),
            (
                "f64_div_non_finite",
                Measurement::plan().select(q!(|m| m.ratio / 1e-308)),
                EvalError::ArithmeticOverflow,
            ),
            (
                "f64_div_zero",
                Measurement::plan().select(|m| m.ratio / 0.0),
                EvalError::DivisionByZero,
            ),
            (
                "f64_filter_div_zero",
                Measurement::plan()
                    .query(q!(|m| m.ratio / m.drift.unwrap_or(1.0) > 0.0))
                    .select(|m| m.ratio),
                EvalError::DivisionByZero,
            ),
            (
                "f64_filter_non_finite",
                Measurement::plan()
                    .query(|m| m.ratio + f64::MAX > 0.0)
                    .select(|m| m.ratio),
                EvalError::ArithmeticOverflow,
            ),
        ] {
            check_projected_error(driver, outcomes, &f64_edge, case_name, cap, &plan, expected);
        }
    }
}
