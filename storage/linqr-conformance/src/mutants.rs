use super::*;

// ============================================================================
// Certification: the suite, plus proof that the suite can fail for this driver
// ============================================================================

/// Runs the suite on `driver`, then on every mutant wrapped around it.
///
/// `Ok(report)` means the driver is compliant and each mutant was caught on every capability it
/// sabotages that the honest driver verified. A driver passes nothing by refusing everything
/// (mandatory baseline) and the suite is shown able to fail against this very driver (mutants).
pub fn certify<D: ConformanceTarget>(driver: &D) -> Result<TckReport, String> {
    use CapabilityTag::*;

    let recorder = RecordingDriver::new(driver);
    let report = run_conformance_suite(&recorder);
    if !report.is_compliant() {
        return Err(format!(
            "{} is not compliant: missing mandatory {:?}, outcomes {:#?}",
            report.driver_name, report.missing_mandatory, report.outcomes
        ));
    }
    if let Some(plan) = driver.store_contract().map_err(|e| format!("{} store contract: {e}", driver.name()))? {
        check_scope(&plan).map_err(|why| format!("{}: {why}", driver.name()))?;
        catch_leaking_explain(plan)?;
    }
    let honest = recorder.into_cache();

    let judged = |mutant: Mutated<'_, D>, sabotaged: &[CapabilityTag], exact: bool| -> Result<(), String> {
        let mutant = run_conformance_suite(&mutant);
        let expected: Vec<_> = sabotaged.iter().copied().filter(|c| report.verified_capabilities.contains(c)).collect();
        if let Some(missed) = expected.iter().find(|c| !mutant.failed(**c)) {
            return Err(format!("{} around {} was not caught on {missed:?}", mutant.driver_name, report.driver_name));
        }
        let failed: BTreeSet<_> = CapabilityTag::ALL.iter().copied().filter(|c| mutant.failed(*c)).collect();
        let allowed: BTreeSet<_> = sabotaged.iter().copied().collect();
        if exact && !failed.is_subset(&allowed) {
            return Err(format!("{} around {} failed {failed:?}, expected subset of {allowed:?} covering {expected:?}", mutant.driver_name, report.driver_name));
        }
        Ok(())
    };
    let caught = |name: &'static str, sabotage: Sabotage, sabotaged: &[CapabilityTag], exact: bool| {
        judged(Mutated { driver, honest: &honest, name, sabotage, corruption: None }, sabotaged, exact)
    };
    let caught_corrupting = |name: &'static str, corruption: Corruption, sabotaged: &[CapabilityTag]| {
        judged(Mutated { driver, honest: &honest, name, sabotage: |_| {}, corruption: Some(corruption) }, sabotaged, true)
    };
    caught(
        "Mutant::FilterDroppingDriver", drop_filters,
        &[
            BasicFilter,
            NullableTwoValuedEq,
            NestedValuePath,
            IntegerWidths,
            CharColumn,
            BytesEquality,
            FloatOrder,
            TimestampOrder,
            DateOrder,
            UuidColumn,
            CheckedSum,
            WholeQueryExtremesAndAvg,
            GroupByAggregate,
            StringContains,
            TextPattern,
            DecimalColumnAndArith,
            ExactDecimalDivision,
            InnerJoinProjectAndGroup,
            StringEndsWith,
            CaseFold,
            UnsignedAndFloatArith,
            OptionOrder,
        ],
        false,
    )?;
    caught(
        "Mutant::HavingDroppingDriver", drop_having,
        &[GroupByAggregate, InnerJoinProjectAndGroup],
        true,
    )?;
    caught("Mutant::MembershipIgnoringDriver", ignore_membership, &[InSet], true)?;
    caught(
        "Mutant::SortReversingDriver", reverse_sort,
        &[
            TotalOrderSort,
            EnumDeclarationOrderSort,
            IntegerWidths,
            CharColumn,
            BytesOrder,
            FloatOrder,
            TimestampOrder,
            SubMillisecondTimestamps,
            DateOrder,
            UuidColumn,
            CheckedSum,
            GroupByAggregate,
            DistinctStage,
            DecimalColumnAndArith,
            SemiJoinWithWithout,
            InnerJoinProjectAndGroup,
            OptionOrder,
            CompositeAndLeftJoin,
        ],
        false,
    )?;
    caught(
        "Mutant::OffsetIgnoringDriver", ignore_offset,
        &[
            WindowTakeOffset,
            WindowedCount,
            WindowedExists,
            CheckedSum,
            CountAndCheckedSum,
            GroupByAggregate,
            DistinctStage,
        ],
        false,
    )?;
    caught("Mutant::EarlierCountWindowDroppingDriver", drop_earlier_count_windows, &[BoundedCount], false)?;
    // Evaluate the projection as a sort key on every candidate, before the window.
    caught("Mutant::PrematureProjection", |t| {
        let TerminalDemand::Rows(ProjectionShape::Exprs(ids)) = &t.demand else { return; };
        let Some(block) = t.blocks.last_mut() else { return; };
        if block.window == PhysicalWindow::Unbounded { return; }
        if let PhysicalOrdering::By(keys) = &mut block.ordering {
            for &expr in ids {
                if expression_is_fallible(&t.nodes, expr) {
                    // Force this block to evaluate the extra key even on stable inputs.
                    keys.insert(block.local_order_len, SortSpec { expr, dir: SortDir::Asc });
                    block.local_order_len += 1;
                }
            }
        }
    }, &[CheckedProjection], false)?;
    // A unique key can make an earlier sort redundant for ordering alone.
    caught("Mutant::DroppedCheckedSort", |t| {
        for block in &mut t.blocks {
            if block.checked_order() {
                block.order_checks.clear();
                block.local_order_len = 0;
                block.ordering = PhysicalOrdering::Unordered;
            }
        }
    }, &[MultiBlockStageBarrier], false)?;
    // Simulate an optimizer that prunes a checked division when no row escapes.
    caught("Mutant::UncheckedGroupCardinality", |t| {
        if matches!(t.demand, TerminalDemand::Count | TerminalDemand::Exists)
            && t.groups.iter().any(|g| g.must_evaluate)
        {
            for i in 0..t.nodes.len() {
                if let ExprNode::Arith(ArithOp::Div, lhs, _) = t.nodes[i].op {
                    t.nodes[i] = t.nodes[lhs.0 as usize].clone();
                }
            }
        }
    }, &[GroupByAggregate, DistinctStage], true)?;
    // Ordering enums by stored name breaks enum-order sort/comparison/extremes and nothing else.
    caught(
        "Mutant::LexicalEnumSortDriver", sort_enums_lexically,
        &[
            EnumDeclarationOrderSort,
            EnumOrderedComparison,
            WholeQueryExtremesAndAvg,
            GroupByAggregate,
            DistinctStage,
        ],
        true,
    )?;
    caught("Mutant::BoundaryIgnoringDriver", |template| {
        for node in &mut template.nodes {
            if let ExprNode::Matches(_, _, separator) = &mut node.op {
                *separator = None;
            }
        }
    }, &[TextPattern], true)?;
    caught(
        "Mutant::ContainsIgnoringDriver", ignore_contains,
        &[StringContains, CaseFold],
        true,
    )?;
    caught(
        "Mutant::DistinctDroppingDriver", drop_distinct,
        &[DistinctStage],
        true,
    )?;
    caught(
        "Mutant::SemiJoinInvertingDriver", invert_semi_joins,
        &[SemiJoinWithWithout],
        true,
    )?;
    caught(
        "Mutant::JoinFilterDroppingDriver", drop_join_filters,
        &[InnerJoinProjectAndGroup, CompositeAndLeftJoin],
        true,
    )?;
    caught(
        "Mutant::InputFilterDroppingDriver", drop_input_filters,
        &[SemiJoinWithWithout, InnerJoinProjectAndGroup, CompositeAndLeftJoin],
        true,
    )?;
    // These two change only the order in which an engine tests what it was given.
    caught(
        "Mutant::GroupKeyFilterSinkingDriver", sink_group_key_filter,
        &[GroupByAggregate, DistinctStage],
        true,
    )?;
    caught(
        "Mutant::JoinInputFilterDeferringDriver", defer_join_input_filters,
        &[InnerJoinProjectAndGroup],
        true,
    )?;
    caught(
        "Mutant::EndsWithToStartsWithDriver", swap_ends_with_to_starts_with,
        &[StringEndsWith, CaseFold],
        true,
    )?;
    caught(
        "Mutant::CaseFoldIgnoringDriver", drop_case_fold,
        &[CaseFold],
        true,
    )?;
    caught(
        "Mutant::UnsignedFloatAddSubSwapDriver", swap_u64_f64_add_sub,
        &[UnsignedAndFloatArith],
        true,
    )?;
    caught(
        "Mutant::NullableSortDirectionFlipDriver", flip_nullable_sort_dir,
        &[FloatOrder, TimestampOrder, GroupByAggregate, DistinctStage, OptionOrder],
        true,
    )?;
    caught(
        "Mutant::LeftJoinToInnerDriver", left_join_to_inner,
        &[CompositeAndLeftJoin],
        true,
    )?;
    caught(
        "Mutant::SecondJoinKeyDroppingDriver", drop_second_join_key,
        &[CompositeAndLeftJoin],
        true,
    )?;
    caught(
        "Mutant::LengthUnitSwappingDriver", swap_length_units,
        &[Utf8ByteLen, UnicodeCharCount],
        true,
    )?;
    caught(
        "Mutant::VectorMetricSwappingDriver",
        |template| {
            for node in &mut template.nodes {
                if let ExprNode::VectorDistance { metric, .. } = &mut node.op {
                    *metric = match *metric {
                        linqr::VectorMetric::L2 => linqr::VectorMetric::InnerProduct,
                        linqr::VectorMetric::Cosine => linqr::VectorMetric::L2,
                        linqr::VectorMetric::InnerProduct => linqr::VectorMetric::Cosine,
                    };
                }
            }
        },
        &[VectorDistance],
        true,
    )?;
    caught_corrupting("Mutant::NulTruncatingDriver", truncate_text_at_nul, &[NulInText])?;
    caught_corrupting("Mutant::NonFiniteCoercingDriver", coerce_non_finite_floats, &[NonFiniteFloatGuard])?;
    Ok(report)
}

fn check_scope(plan: &ExecutionPlan) -> Result<(), &'static str> {
    let literal = PRIVATE_TENANT.to_string();
    for step in &plan.steps {
        let text = step.operation.to_ascii_lowercase();
        if text.contains(&literal) || text.contains("tenant_id")
            || text.split_whitespace().any(|word| matches!(word, "where" | "select" | "having"))
        {
            return Err("scoped explain disclosed a predicate or raw statement");
        }
    }
    Ok(())
}

// Sabotage a real report after execution. Test each leak independently so
// a check for one token cannot conceal a missing check for the others.
fn catch_leaking_explain(mut plan: ExecutionPlan) -> Result<(), String> {
    for leaked in [PRIVATE_TENANT.to_string(), "tenant_id".into(), "WHERE hidden = ?".into()] {
        plan.steps.push(PlanStep::new(leaked, StepKind::Other));
        if check_scope(&plan).is_ok() {
            return Err("Mutant::LeakingExplain was not caught".into());
        }
        plan.steps.pop();
    }
    Ok(())
}

#[test]
fn detects_scoped_explain_mutants() {
    let plan = ExecutionPlan {
        engine: "test", logical: String::new(), cache_hit: false,
        steps: vec![PlanStep::new("Scan", StepKind::Scan)],
    };
    check_scope(&plan).unwrap();
    catch_leaking_explain(plan).unwrap();
}
