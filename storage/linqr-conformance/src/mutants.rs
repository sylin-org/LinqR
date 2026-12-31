use super::*;

mod sabotage;
use sabotage::*;

type Sabotage = fn(&mut PhysicalTemplate);
/// Alters one value on its way into the driver, as an adapter that changes what it stores or binds.
type Corruption = fn(&mut Scalar);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CallKind {
    Rows,
    Count,
    Exists,
    Aggregate,
    Projected,
    MultiProjected,
}

#[derive(PartialEq, Eq, Hash)]
struct CallKey {
    kind: CallKind,
    tpl: PhysicalTemplate,
    left_seed: Vec<Vec<Scalar>>,
    right_seed: Vec<Vec<Scalar>>,
    params: Vec<Scalar>,
}

impl CallKey {
    fn single<T: TckEntity>(
        kind: CallKind,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Self {
        Self {
            kind,
            tpl: tpl.clone(),
            left_seed: seed.iter().map(|r| r.leaf_scalars()).collect(),
            right_seed: Vec::new(),
            params: params.to_vec(),
        }
    }

    fn multi<L: TckEntity, R: TckEntity>(
        left_seed: &[L],
        right_seed: &[R],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Self {
        Self {
            kind: CallKind::MultiProjected,
            tpl: tpl.clone(),
            left_seed: left_seed.iter().map(|r| r.leaf_scalars()).collect(),
            right_seed: right_seed.iter().map(|r| r.leaf_scalars()).collect(),
            params: params.to_vec(),
        }
    }
}

#[derive(Clone)]
enum RecordedError {
    Unsupported(String),
    Value(String),
    Eval(EvalError),
    Engine(String),
}

impl RecordedError {
    fn from_storage(err: &StorageError) -> Self {
        match err {
            StorageError::Unsupported(r) => Self::Unsupported(r.to_string()),
            StorageError::Value(r) => Self::Value(r.to_string()),
            StorageError::Eval(e) => Self::Eval(e.clone()),
            StorageError::Engine(r) => Self::Engine(r.to_string()),
        }
    }

    fn to_storage(&self) -> StorageError {
        match self {
            Self::Unsupported(msg) => StorageError::unsupported(msg.clone()),
            Self::Value(msg) => StorageError::value(msg.clone()),
            Self::Eval(e) => StorageError::Eval(e.clone()),
            Self::Engine(msg) => StorageError::engine(msg.clone()),
        }
    }
}

#[derive(Clone)]
enum RecordedResult {
    Rows(Result<Vec<Vec<Scalar>>, RecordedError>),
    Count(Result<usize, RecordedError>),
    Exists(Result<bool, RecordedError>),
    Aggregate(Result<Vec<Scalar>, RecordedError>),
    Projected(Result<Vec<Vec<Scalar>>, RecordedError>),
    MultiProjected(Result<Vec<Vec<Scalar>>, RecordedError>),
}

type HonestCache = HashMap<CallKey, RecordedResult>;

/// Wraps the honest driver during `certify` to record exact per-query outcomes so
/// mutants that leave a template and its inputs unchanged do not re-run the same
/// database query 27 times.
struct RecordingDriver<'a, D> {
    driver: &'a D,
    cache: RefCell<HonestCache>,
}

impl<'a, D> RecordingDriver<'a, D> {
    fn new(driver: &'a D) -> Self {
        Self {
            driver,
            cache: RefCell::new(HashMap::new()),
        }
    }

    fn into_cache(self) -> HonestCache {
        self.cache.into_inner()
    }
}

impl<D: ConformanceTarget> ConformanceTarget for RecordingDriver<'_, D> {
    const NAME: &'static str = D::NAME;
    const SIGNED_STORAGE: bool = D::SIGNED_STORAGE;

    fn name(&self) -> &'static str {
        self.driver.name()
    }

    fn execute_rows<T: TckEntity>(
        &self,
        seed: &[T],
        plan: &Plan<T>,
    ) -> Result<Vec<T>, StorageError> {
        let res = self.driver.execute_rows(seed, plan);
        let (tpl, params) = lower_to_physical(None, plan, Fetch::All).unwrap();
        let rec = match &res {
            Ok(rows) => Ok(rows.iter().map(|r| r.leaf_scalars()).collect()),
            Err(e) => Err(RecordedError::from_storage(e)),
        };
        self.cache.borrow_mut().insert(
            CallKey::single(CallKind::Rows, seed, &tpl, &params),
            RecordedResult::Rows(rec),
        );
        res
    }

    fn execute_count<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<usize, StorageError> {
        let res = self.driver.execute_count(seed, tpl, params);
        let rec = res.as_ref().copied().map_err(RecordedError::from_storage);
        self.cache.borrow_mut().insert(
            CallKey::single(CallKind::Count, seed, tpl, params),
            RecordedResult::Count(rec),
        );
        res
    }

    fn execute_exists<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<bool, StorageError> {
        let res = self.driver.execute_exists(seed, tpl, params);
        let rec = res.as_ref().copied().map_err(RecordedError::from_storage);
        self.cache.borrow_mut().insert(
            CallKey::single(CallKind::Exists, seed, tpl, params),
            RecordedResult::Exists(rec),
        );
        res
    }

    fn execute_aggregate<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Scalar>, StorageError> {
        let res = self.driver.execute_aggregate(seed, tpl, params);
        let rec = res.as_ref().cloned().map_err(RecordedError::from_storage);
        self.cache.borrow_mut().insert(
            CallKey::single(CallKind::Aggregate, seed, tpl, params),
            RecordedResult::Aggregate(rec),
        );
        res
    }

    fn execute_projected<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let res = self.driver.execute_projected(seed, tpl, params);
        let rec = res.as_ref().cloned().map_err(RecordedError::from_storage);
        self.cache.borrow_mut().insert(
            CallKey::single(CallKind::Projected, seed, tpl, params),
            RecordedResult::Projected(rec),
        );
        res
    }

    fn execute_multi_projected<L: TckEntity, R: TckEntity>(
        &self,
        left_seed: &[L],
        right_seed: &[R],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let res = self
            .driver
            .execute_multi_projected(left_seed, right_seed, tpl, params);
        let rec = res.as_ref().cloned().map_err(RecordedError::from_storage);
        self.cache.borrow_mut().insert(
            CallKey::multi(left_seed, right_seed, tpl, params),
            RecordedResult::MultiProjected(rec),
        );
        res
    }
}

/// Reuses the same instantiated test suite for every sabotage of a given driver.
struct Mutated<'a, D> {
    driver: &'a D,
    honest: &'a HonestCache,
    name: &'static str,
    sabotage: Sabotage,
    corruption: Option<Corruption>,
}

impl<D> Mutated<'_, D> {
    fn mutate(&self, template: &PhysicalTemplate) -> PhysicalTemplate {
        let mut template = template.clone();
        (self.sabotage)(&mut template);
        template
    }

    /// The rows and bound values the driver receives, or `None` when this mutant leaves them alone.
    /// A row keeps its values when none changes or when the change leaves a column's domain.
    fn corrupt<T: TckEntity>(
        &self,
        seed: &[T],
        params: &[Scalar],
    ) -> Option<(Vec<T>, Vec<Scalar>)> {
        let corruption = self.corruption?;
        let alter = |mut value: Scalar| {
            corruption(&mut value);
            value
        };
        let mut changed = false;
        let rows = seed
            .iter()
            .map(|row| {
                let stored = row.leaf_scalars();
                let altered: Vec<Scalar> = stored.iter().cloned().map(alter).collect();
                if altered == stored {
                    return row.duplicate();
                }
                match T::try_from_row(&mut altered.into_iter()) {
                    Ok(corrupted_row) => {
                        changed = true;
                        corrupted_row
                    }
                    Err(_) => row.duplicate(),
                }
            })
            .collect();
        let altered_params: Vec<Scalar> = params.iter().cloned().map(alter).collect();
        if altered_params != params {
            changed = true;
        }
        changed.then_some((rows, altered_params))
    }
}

/// An engine that keeps text as a C string stores it up to the first NUL.
fn truncate_text_at_nul(value: &mut Scalar) {
    if let Scalar::Str(text) = value
        && let Some(end) = text.find('\0')
    {
        text.truncate(end);
    }
}

/// Stores or binds zero in place of NaN and the infinities.
fn coerce_non_finite_floats(value: &mut Scalar) {
    if let Scalar::F64(float) = value
        && !float.0.is_finite()
    {
        float.0 = 0.0;
    }
}

/// Measures text in the other unit: bytes for `chars().count()`, scalar values for `len()`.
fn swap_length_units(t: &mut PhysicalTemplate) {
    for node in &mut t.nodes {
        node.op = match node.op {
            ExprNode::ByteLen(x) => ExprNode::CharCount(x),
            ExprNode::CharCount(x) => ExprNode::ByteLen(x),
            _ => continue,
        };
    }
}

impl<D: ConformanceTarget> ConformanceTarget for Mutated<'_, D> {
    const NAME: &'static str = "Mutant";
    const SIGNED_STORAGE: bool = D::SIGNED_STORAGE;

    fn name(&self) -> &'static str {
        self.name
    }

    fn execute_rows<T: TckEntity>(
        &self,
        seed: &[T],
        plan: &Plan<T>,
    ) -> Result<Vec<T>, StorageError> {
        let (tpl, params) = lower_to_physical(None, plan, Fetch::All).unwrap();
        let mutated = self.mutate(&tpl);
        // Only sabotaged inputs need physical dispatch. Honest observations
        // come from the public typed terminal, including native row decoders.
        if let Some((seed, params)) = self.corrupt(seed, &params) {
            return self.driver.execute_template_rows(&seed, &mutated, &params);
        }
        if mutated == tpl {
            let key = CallKey::single(CallKind::Rows, seed, &tpl, &params);
            if let Some(RecordedResult::Rows(rec)) = self.honest.get(&key) {
                return match rec {
                    Ok(rows) => decode_rows(rows.clone()),
                    Err(e) => Err(e.to_storage()),
                };
            }
            return self.driver.execute_rows(seed, plan);
        }
        self.driver.execute_template_rows(seed, &mutated, &params)
    }

    fn execute_count<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<usize, StorageError> {
        let mutated = self.mutate(tpl);
        match self.corrupt(seed, params) {
            Some((seed, params)) => self.driver.execute_count(&seed, &mutated, &params),
            None => {
                if mutated == *tpl
                    && let Some(RecordedResult::Count(rec)) =
                        self.honest
                            .get(&CallKey::single(CallKind::Count, seed, tpl, params))
                {
                    return rec.as_ref().copied().map_err(RecordedError::to_storage);
                }
                self.driver.execute_count(seed, &mutated, params)
            }
        }
    }

    fn execute_exists<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<bool, StorageError> {
        let mutated = self.mutate(tpl);
        match self.corrupt(seed, params) {
            Some((seed, params)) => self.driver.execute_exists(&seed, &mutated, &params),
            None => {
                if mutated == *tpl
                    && let Some(RecordedResult::Exists(rec)) =
                        self.honest
                            .get(&CallKey::single(CallKind::Exists, seed, tpl, params))
                {
                    return rec.as_ref().copied().map_err(RecordedError::to_storage);
                }
                self.driver.execute_exists(seed, &mutated, params)
            }
        }
    }

    fn execute_aggregate<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Scalar>, StorageError> {
        let mutated = self.mutate(tpl);
        match self.corrupt(seed, params) {
            Some((seed, params)) => self.driver.execute_aggregate(&seed, &mutated, &params),
            None => {
                if mutated == *tpl
                    && let Some(RecordedResult::Aggregate(rec)) =
                        self.honest
                            .get(&CallKey::single(CallKind::Aggregate, seed, tpl, params))
                {
                    return rec.as_ref().cloned().map_err(RecordedError::to_storage);
                }
                self.driver.execute_aggregate(seed, &mutated, params)
            }
        }
    }

    fn execute_projected<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let mutated = self.mutate(tpl);
        match self.corrupt(seed, params) {
            Some((seed, params)) => self.driver.execute_projected(&seed, &mutated, &params),
            None => {
                if mutated == *tpl
                    && let Some(RecordedResult::Projected(rec)) =
                        self.honest
                            .get(&CallKey::single(CallKind::Projected, seed, tpl, params))
                {
                    return rec.as_ref().cloned().map_err(RecordedError::to_storage);
                }
                self.driver.execute_projected(seed, &mutated, params)
            }
        }
    }

    fn execute_multi_projected<L: TckEntity, R: TckEntity>(
        &self,
        left_seed: &[L],
        right_seed: &[R],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let mutated = self.mutate(tpl);
        match (
            self.corrupt(left_seed, params),
            self.corrupt(right_seed, &[]),
        ) {
            (Some((left, params)), Some((right, _))) => self
                .driver
                .execute_multi_projected(&left, &right, &mutated, &params),
            (Some((left, params)), None) => self
                .driver
                .execute_multi_projected(&left, right_seed, &mutated, &params),
            (None, Some((right, _))) => self
                .driver
                .execute_multi_projected(left_seed, &right, &mutated, params),
            (None, None) => {
                if mutated == *tpl
                    && let Some(RecordedResult::MultiProjected(rec)) = self
                        .honest
                        .get(&CallKey::multi(left_seed, right_seed, tpl, params))
                {
                    return rec.as_ref().cloned().map_err(RecordedError::to_storage);
                }
                self.driver
                    .execute_multi_projected(left_seed, right_seed, &mutated, params)
            }
        }
    }
}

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
    if let Some(plan) = driver
        .store_contract()
        .map_err(|e| format!("{} store contract: {e}", driver.name()))?
    {
        check_scope(&plan).map_err(|why| format!("{}: {why}", driver.name()))?;
        catch_leaking_explain(plan)?;
    }
    let honest = recorder.into_cache();

    let judged = |mutant: Mutated<'_, D>,
                  sabotaged: &[CapabilityTag],
                  exact: bool|
     -> Result<(), String> {
        let mutant = run_conformance_suite(&mutant);
        let expected: Vec<_> = sabotaged
            .iter()
            .copied()
            .filter(|c| report.verified_capabilities.contains(c))
            .collect();
        if let Some(missed) = expected.iter().find(|c| !mutant.failed(**c)) {
            return Err(format!(
                "{} around {} was not caught on {missed:?}",
                mutant.driver_name, report.driver_name
            ));
        }
        let failed: BTreeSet<_> = CapabilityTag::ALL
            .iter()
            .copied()
            .filter(|c| mutant.failed(*c))
            .collect();
        let allowed: BTreeSet<_> = sabotaged.iter().copied().collect();
        if exact && !failed.is_subset(&allowed) {
            return Err(format!(
                "{} around {} failed {failed:?}, expected subset of {allowed:?} covering {expected:?}",
                mutant.driver_name, report.driver_name
            ));
        }
        Ok(())
    };
    let caught =
        |name: &'static str, sabotage: Sabotage, sabotaged: &[CapabilityTag], exact: bool| {
            judged(
                Mutated {
                    driver,
                    honest: &honest,
                    name,
                    sabotage,
                    corruption: None,
                },
                sabotaged,
                exact,
            )
        };
    let caught_corrupting =
        |name: &'static str, corruption: Corruption, sabotaged: &[CapabilityTag]| {
            judged(
                Mutated {
                    driver,
                    honest: &honest,
                    name,
                    sabotage: |_| {},
                    corruption: Some(corruption),
                },
                sabotaged,
                true,
            )
        };
    caught(
        "Mutant::FilterDroppingDriver",
        drop_filters,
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
        "Mutant::HavingDroppingDriver",
        drop_having,
        &[
            GroupByAggregate,
            GroupedSeek,
            InnerJoinProjectAndGroup,
            AnalyticWindow,
        ],
        true,
    )?;
    caught(
        "Mutant::MembershipIgnoringDriver",
        ignore_membership,
        &[InSet],
        true,
    )?;
    caught(
        "Mutant::SortReversingDriver",
        reverse_sort,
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
            NonEquiOuterJoin,
            DurationColumn,
            AnalyticWindow,
        ],
        false,
    )?;
    caught(
        "Mutant::OffsetIgnoringDriver",
        ignore_offset,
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
    caught(
        "Mutant::EarlierCountWindowDroppingDriver",
        drop_earlier_count_windows,
        &[BoundedCount],
        false,
    )?;
    // Evaluate the projection as a sort key on every candidate, before the window.
    caught(
        "Mutant::PrematureProjection",
        |t| {
            let TerminalDemand::Rows(ProjectionShape::Exprs(ids)) = &t.demand else {
                return;
            };
            let Some(block) = t.blocks.last_mut() else {
                return;
            };
            if block.window == PhysicalWindow::Unbounded {
                return;
            }
            if let PhysicalOrdering::By(keys) = &mut block.ordering {
                for &expr in ids {
                    if expression_is_fallible(&t.nodes, expr) {
                        // Force this block to evaluate the extra key even on stable inputs.
                        keys.insert(
                            block.local_order_len,
                            SortSpec {
                                expr,
                                dir: SortDir::Asc,
                            },
                        );
                        block.local_order_len += 1;
                    }
                }
            }
        },
        &[CheckedProjection],
        false,
    )?;
    // A unique key can make an earlier sort redundant for ordering alone.
    caught(
        "Mutant::DroppedCheckedSort",
        |t| {
            for block in &mut t.blocks {
                if block.checked_order() {
                    block.order_checks.clear();
                    block.local_order_len = 0;
                    block.ordering = PhysicalOrdering::Unordered;
                }
            }
        },
        &[MultiBlockStageBarrier],
        false,
    )?;
    // Simulate an optimizer that prunes a checked division when no row escapes.
    caught(
        "Mutant::UncheckedGroupCardinality",
        |t| {
            if matches!(t.demand, TerminalDemand::Count | TerminalDemand::Exists)
                && t.groups.iter().any(|g| g.must_evaluate)
            {
                for i in 0..t.nodes.len() {
                    if let ExprNode::Arith(ArithOp::Div, lhs, _) = t.nodes[i].op {
                        t.nodes[i] = t.nodes[lhs.0 as usize].clone();
                    }
                }
            }
        },
        &[GroupByAggregate, DistinctStage],
        true,
    )?;
    // Ordering enums by stored name breaks enum-order sort/comparison/extremes and nothing else.
    caught(
        "Mutant::LexicalEnumSortDriver",
        sort_enums_lexically,
        &[
            EnumDeclarationOrderSort,
            EnumOrderedComparison,
            WholeQueryExtremesAndAvg,
            GroupByAggregate,
            DistinctStage,
        ],
        true,
    )?;
    caught(
        "Mutant::BoundaryIgnoringDriver",
        |template| {
            for node in &mut template.nodes {
                if let ExprNode::Matches(_, _, separator) = &mut node.op {
                    *separator = None;
                }
            }
        },
        &[TextPattern],
        true,
    )?;
    caught(
        "Mutant::ContainsIgnoringDriver",
        ignore_contains,
        &[StringContains, CaseFold],
        true,
    )?;
    caught(
        "Mutant::DistinctDroppingDriver",
        drop_distinct,
        &[DistinctStage],
        true,
    )?;
    caught(
        "Mutant::SemiJoinInvertingDriver",
        invert_semi_joins,
        &[SemiJoinWithWithout, InnerJoinProjectAndGroup],
        true,
    )?;
    caught(
        "Mutant::JoinFilterDroppingDriver",
        drop_join_filters,
        &[InnerJoinProjectAndGroup, CompositeAndLeftJoin],
        true,
    )?;
    caught(
        "Mutant::InputFilterDroppingDriver",
        drop_input_filters,
        &[
            SemiJoinWithWithout,
            InnerJoinProjectAndGroup,
            CompositeAndLeftJoin,
        ],
        true,
    )?;
    // These two change only the order in which an engine tests what it was given.
    caught(
        "Mutant::GroupKeyFilterSinkingDriver",
        sink_group_key_filter,
        &[GroupByAggregate, DistinctStage],
        true,
    )?;
    caught(
        "Mutant::JoinInputFilterDeferringDriver",
        defer_join_input_filters,
        &[InnerJoinProjectAndGroup],
        true,
    )?;
    caught(
        "Mutant::EndsWithToStartsWithDriver",
        swap_ends_with_to_starts_with,
        &[StringEndsWith, CaseFold],
        true,
    )?;
    caught(
        "Mutant::CaseFoldIgnoringDriver",
        drop_case_fold,
        &[CaseFold],
        true,
    )?;
    caught(
        "Mutant::UnsignedFloatAddSubSwapDriver",
        swap_u64_f64_add_sub,
        &[UnsignedAndFloatArith],
        true,
    )?;
    caught(
        "Mutant::NullableSortDirectionFlipDriver",
        flip_nullable_sort_dir,
        &[
            FloatOrder,
            TimestampOrder,
            GroupByAggregate,
            DistinctStage,
            OptionOrder,
            GroupedSeek,
        ],
        true,
    )?;
    caught(
        "Mutant::LeftJoinToInnerDriver",
        left_join_to_inner,
        &[CompositeAndLeftJoin, NonEquiOuterJoin],
        true,
    )?;
    caught(
        "Mutant::SecondJoinKeyDroppingDriver",
        drop_second_join_key,
        &[CompositeAndLeftJoin],
        true,
    )?;
    caught(
        "Mutant::LengthUnitSwappingDriver",
        swap_length_units,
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
    caught(
        "Mutant::GroupWindowDroppingDriver",
        drop_group_window,
        &[GroupWindow],
        true,
    )?;
    caught(
        "Mutant::ArrayPredicateDroppingDriver",
        |template| {
            for node in &mut template.nodes {
                if matches!(
                    node.op,
                    ExprNode::ArrayContains(..)
                        | ExprNode::ArrayAny { .. }
                        | ExprNode::ArrayAll { .. }
                ) {
                    node.op = ExprNode::ConstBool(true);
                }
            }
        },
        &[ArrayColumn, DurationColumn],
        true,
    )?;
    caught(
        "Mutant::SemiJoinResidualDroppingDriver",
        drop_semi_join_residual,
        &[SemiJoinWithWithout, InnerJoinProjectAndGroup],
        true,
    )?;
    caught(
        "Mutant::JoinResidualDroppingDriver",
        drop_join_residual,
        &[NonEquiOuterJoin],
        true,
    )?;
    caught(
        "Mutant::IsolatedUnsignedWindowDriver",
        isolate_unsigned_window,
        &[AnalyticWindow],
        true,
    )?;
    caught(
        "Mutant::AnalyticWindowSabotageDriver",
        sabotage_analytic_window,
        &[AnalyticWindow],
        true,
    )?;
    caught_corrupting(
        "Mutant::NulTruncatingDriver",
        truncate_text_at_nul,
        &[NulInText],
    )?;
    caught_corrupting(
        "Mutant::NonFiniteCoercingDriver",
        coerce_non_finite_floats,
        &[NonFiniteFloatGuard],
    )?;
    caught_corrupting(
        "Mutant::DurationSignFlippingDriver",
        flip_duration_sign,
        &[DurationColumn],
    )?;
    Ok(report)
}

pub(super) fn check_scope(plan: &ExecutionPlan) -> Result<(), &'static str> {
    let literal = PRIVATE_TENANT.to_string();
    if plan.logical.contains(&literal) {
        return Err("scoped explain disclosed a private value in the logical description");
    }
    for step in &plan.steps {
        let text = step.operation.to_ascii_lowercase();
        if text.contains(&literal)
            || text.contains("tenant_id")
            || text
                .split_whitespace()
                .any(|word| matches!(word, "where" | "select" | "having"))
        {
            return Err("scoped explain disclosed a predicate or raw statement");
        }
    }
    Ok(())
}

// Sabotage a real report after execution. Test each leak independently so
// a check for one token cannot conceal a missing check for the others.
fn catch_leaking_explain(mut plan: ExecutionPlan) -> Result<(), String> {
    for leaked in [
        PRIVATE_TENANT.to_string(),
        "tenant_id".into(),
        "WHERE hidden = ?".into(),
    ] {
        plan.steps.push(PlanStep::new(leaked, StepKind::Other));
        if check_scope(&plan).is_ok() {
            return Err("Mutant::LeakingExplain was not caught".into());
        }
        plan.steps.pop();
    }
    plan.logical.push_str(&PRIVATE_TENANT.to_string());
    if check_scope(&plan).is_ok() {
        return Err("Mutant::LeakingExplain was not caught in the logical description".into());
    }
    Ok(())
}

#[test]
fn detects_scoped_explain_mutants() {
    let plan = ExecutionPlan {
        engine: "test",
        logical: String::new(),
        cache_hit: false,
        steps: vec![PlanStep::new("Scan", StepKind::Scan)],
    };
    check_scope(&plan).unwrap();
    catch_leaking_explain(plan).unwrap();
}
