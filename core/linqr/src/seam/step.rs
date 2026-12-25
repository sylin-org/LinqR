use super::*;

// Branch fields are strictly increasing. Scatter backwards and gather
// forwards so an unread cell is never overwritten.
fn expand_pruned_row(pruned: ScalarRow, needed: &[FieldId], width: usize) -> Vec<Scalar> {
    let mut row = pruned.into_vec();
    row.resize(width, Scalar::Null);
    for (i, field) in needed.iter().enumerate().rev() {
        row.swap(i, usize::from(field.0));
    }
    row
}

pub(super) fn shrink_expanded_row(mut row: Vec<Scalar>, needed: &[FieldId]) -> ScalarRow {
    for (i, field) in needed.iter().enumerate() {
        row.swap(i, usize::from(field.0));
    }
    row.truncate(needed.len());
    ScalarRow(row)
}

#[test]
fn branch_slots_and_the_last_match_reuse_owned_values() {
    let fields = [FieldId(1), FieldId(3)];
    let mut cells = Vec::with_capacity(4);
    let text = String::from("payload");
    let string = text.as_ptr();
    cells.extend([Scalar::U64(2), Scalar::Str(text)]);
    let buffer = cells.as_ptr();
    let expanded = expand_pruned_row(ScalarRow(cells), &fields, 4);
    assert_eq!(expanded.as_ptr(), buffer);
    assert_eq!(expanded[0], Scalar::Null);
    assert_eq!(expanded[2], Scalar::Null);
    let left = shrink_expanded_row(expanded, &fields).into_vec();
    assert_eq!(left.as_ptr(), buffer);
    let step = JoinStep {
        budget: Budget::new(1, 1),
        fields: vec![FieldId(0)],
        test: JoinTest::Keys(vec![(FieldId(0), FieldId(0))]),
        width: 1,
    };
    let right = vec![vec![Scalar::U64(2)]; 2];
    let rows = step.join(vec![left], &right, false).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], rows[1]);
    assert_eq!(rows[1].as_ptr(), buffer);
    assert!(matches!(&rows[1][1], Scalar::Str(s) if s.as_ptr() == string));
    assert!(matches!(&rows[0][1], Scalar::Str(s) if s.as_ptr() != string));
}

// Push down only non-null keys. Partition on the most selective column,
// retaining first-seen order for each disjoint batch. Only bound lists need
// owned values.
fn build_pushdown_batches(
    rows: &[Vec<Scalar>],
    pairs: &[(FieldId, FieldId)],
) -> Vec<PushdownBatch> {
    let valid: Vec<_> = rows
        .iter()
        .filter(|row| {
            pairs
                .iter()
                .all(|(l, _)| row[usize::from(l.0)] != Scalar::Null)
        })
        .collect();
    let mut primary = 0;
    let mut values = Vec::new();
    for (i, (l, _)) in pairs.iter().enumerate() {
        let mut seen = HashSet::new();
        let distinct: Vec<_> = valid
            .iter()
            .map(|r| &r[usize::from(l.0)])
            .filter(|v| seen.insert(*v))
            .collect();
        if distinct.len() > values.len() {
            primary = i;
            values = distinct;
        }
    }
    let (l, r) = pairs[primary];
    let mut batches = Vec::with_capacity(values.len().div_ceil(SEAM_IN_BATCH));
    for chunk in values.chunks(SEAM_IN_BATCH) {
        let mut filters = vec![(r, chunk.iter().copied().cloned().collect())];
        if pairs.len() > 1 {
            let included: HashSet<_> = chunk.iter().copied().collect();
            for (i, (other, target)) in pairs.iter().enumerate() {
                if i == primary {
                    continue;
                }
                let mut seen = HashSet::new();
                let secondary: Vec<_> = valid
                    .iter()
                    .filter(|row| included.contains(&row[usize::from(l.0)]))
                    .map(|row| &row[usize::from(other.0)])
                    .filter(|v| seen.insert(*v))
                    .take(SEAM_IN_BATCH + 1)
                    .collect();
                if secondary.len() <= SEAM_IN_BATCH {
                    filters.push((*target, secondary.into_iter().cloned().collect()));
                }
            }
        }
        batches.push(filters);
    }
    batches
}

pub(super) struct Demand {
    fields: BTreeSet<FieldId>,
    budget: Budget,
}

impl Demand {
    pub(super) fn leaf(&self, width: usize) -> (Vec<FieldId>, Budget) {
        (branch_fields(&self.fields, 0, width), self.budget.clone())
    }

    pub(super) fn step(&self, on: &JoinExpression, left_width: usize, width: usize) -> JoinStep {
        JoinStep::new(on, left_width, width, &self.fields, self.budget.clone())
    }
}

pub(super) fn join_fields<M: LocalTiming, T: Queryable>(
    tree: &JoinTree<LocalBackend<'_, M>>,
    plan: &LogicalPlan<T>,
    whole: bool,
) -> Demand {
    // Recombining handles from different tuples cannot relax either limit.
    fn limit<M: LocalTiming>(tree: &JoinTree<LocalBackend<'_, M>>) -> usize {
        match tree {
            JoinTree::Invalid(_) => 0,
            JoinTree::Source(leaf) => leaf.limit,
            JoinTree::Filter(inner, _) => limit(inner),
            JoinTree::Inner { left, right, .. } | JoinTree::Left { left, right, .. } => {
                limit(left).min(right.limit)
            }
        }
    }
    let limit = limit(tree);
    let mut fields = BTreeSet::new();
    plan.visit_columns(whole, |id, _| {
        fields.insert(id);
    });
    tree.visit_fields(&mut |id| {
        fields.insert(id);
    });
    // Cap the left pull, never the source. Rejected rows can require more pulls.
    let batch = plan
        .stages()
        .iter()
        .filter_map(|stage| match stage {
            LogicalStage::Take(n) => Some(*n),
            _ => None,
        })
        .chain(plan.count_limit())
        .min()
        .unwrap_or(SEAM_IN_BATCH)
        .clamp(1, SEAM_IN_BATCH);
    Demand {
        fields,
        budget: Budget::new(limit, batch),
    }
}

fn branch_fields(fields: &BTreeSet<FieldId>, offset: usize, width: usize) -> Vec<FieldId> {
    let mut needed = crate::join::local_fields(fields, offset, width);
    // A scalar projection must still preserve the branch's multiplicity.
    if needed.is_empty() && width > 0 {
        needed.push(FieldId(0));
    }
    needed
}

pub(super) fn expand_rows(
    rows: Vec<ScalarRow>,
    fields: &[FieldId],
    width: usize,
) -> Vec<Vec<Scalar>> {
    rows.into_iter()
        .map(|row| expand_pruned_row(row, fields, width))
        .collect()
}

pub(super) fn filter_rows(
    mut rows: Vec<Vec<Scalar>>,
    expr: &JoinExpression,
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    try_retain(&mut rows, |row| {
        expr.matches(&|fid| crate::ir::FieldValue::borrowed(&row[usize::from(fid.0)]))
    })?;
    Ok(rows)
}

enum JoinTest {
    Keys(Vec<(FieldId, FieldId)>),
    Predicate(JoinExpression),
}

// The same key pairs determine both what can be requested from the right
// branch and what constitutes an exact match after the rows arrive.
pub(super) struct JoinStep {
    budget: Budget,
    test: JoinTest,
    fields: Vec<FieldId>,
    width: usize,
}

impl JoinStep {
    fn new(
        on: &JoinExpression,
        left_width: usize,
        width: usize,
        fields: &BTreeSet<FieldId>,
        budget: Budget,
    ) -> Self {
        let test = match on.equality_key_pairs(left_width) {
            Ok(pairs) => JoinTest::Keys(pairs),
            Err(_) => JoinTest::Predicate(on.clone()),
        };
        Self {
            test,
            budget,
            fields: branch_fields(fields, left_width, width),
            width,
        }
    }

    pub(super) fn semi<T: Queryable>(
        on: &JoinExpression,
        left_width: usize,
        right_width: usize,
        caller: &[FieldId],
        post: &LogicalPlan<T>,
        budget: Budget,
    ) -> (Vec<FieldId>, Self) {
        let mut fields: BTreeSet<_> = caller.iter().copied().collect();
        post.visit_columns(false, |id, _| {
            fields.insert(id);
        });
        on.arena.visit_fields(on.root, &mut |id| {
            fields.insert(id);
        });
        (
            branch_fields(&fields, 0, left_width),
            Self::new(on, left_width, right_width, &fields, budget),
        )
    }

    // The branch reports windows across its whole semi-join chain. Decide
    // here before forwarding a probe through any of those joins.
    fn probe_keys(&self, windowed: bool) -> Option<&[(FieldId, FieldId)]> {
        match &self.test {
            JoinTest::Keys(pairs) if !windowed => Some(pairs),
            _ => None,
        }
    }

    // A probe belongs to one chunk. A windowed branch or general predicate
    // reads the same right rows for the whole cursor.
    pub(super) fn right_slot<'a>(
        &self,
        windowed: bool,
        fixed: &'a mut Option<Vec<Vec<Scalar>>>,
        batch: &'a mut Option<Vec<Vec<Scalar>>>,
    ) -> &'a mut Option<Vec<Vec<Scalar>>> {
        if self.probe_keys(windowed).is_some() {
            batch
        } else {
            fixed
        }
    }

    pub(super) fn fetch(
        &self,
        right: &SeamSyncBackend<'_>,
        left: &[Vec<Scalar>],
    ) -> Result<Vec<Vec<Scalar>>, SeamError> {
        let batches = self
            .probe_keys(right.has_skip_or_take)
            .map(|pairs| build_pushdown_batches(left, pairs));
        let rows = (right.fetch)(&self.fields, batches, self.budget.clone())?;
        Ok(expand_rows(rows, &self.fields, self.width))
    }

    pub(super) async fn fetch_async(
        &self,
        right: &SeamAsyncBackend<'_>,
        left: &[Vec<Scalar>],
    ) -> Result<Vec<Vec<Scalar>>, SeamError> {
        let batches = self
            .probe_keys(right.has_skip_or_take)
            .map(|pairs| build_pushdown_batches(left, pairs));
        let rows = (right.fetch)(self.fields.clone(), batches, self.budget.clone()).await?;
        Ok(expand_rows(rows, &self.fields, self.width))
    }

    pub(super) fn join(
        &self,
        left: Vec<Vec<Scalar>>,
        right: &[Vec<Scalar>],
        outer: bool,
    ) -> Result<Vec<Vec<Scalar>>, EvalError> {
        let mut out = Vec::new();
        let mut index = HashMap::<_, Vec<_>>::new();
        if let JoinTest::Keys(pairs) = &self.test {
            index.reserve(right.len());
            for row in right {
                if let Some(key) = join_key(row, pairs.iter().map(|p| p.1))? {
                    index.entry(key).or_default().push(row.as_slice());
                }
            }
        }
        for mut row in left {
            // The last match owns the left row. Only an additional match
            // needs another copy, including for a general predicate.
            let mut last = None;
            let mut matched = |other| {
                if let Some(previous) = last.replace(other) {
                    out.push([row.as_slice(), previous].concat());
                }
            };
            match &self.test {
                JoinTest::Keys(pairs) => {
                    let key = join_key(&row, pairs.iter().map(|p| p.0))?;
                    if let Some(matches) = key.and_then(|k| index.get(&k)) {
                        matches.iter().copied().for_each(matched);
                    }
                }
                JoinTest::Predicate(on) => {
                    for other in right {
                        if matches_pair(on, &row, other)? {
                            matched(other.as_slice());
                        }
                    }
                }
            }
            match last {
                Some(other) => row.extend_from_slice(other),
                None if outer => row.resize(row.len() + self.width, Scalar::Null),
                None => continue,
            }
            out.push(row);
        }
        Ok(out)
    }

    pub(super) fn retain(
        &self,
        mut left: Vec<Vec<Scalar>>,
        right: &[Vec<Scalar>],
        presence: bool,
    ) -> Result<Vec<Vec<Scalar>>, EvalError> {
        match &self.test {
            JoinTest::Keys(pairs) => {
                let mut keys = HashSet::with_capacity(right.len());
                for row in right {
                    if let Some(key) = join_key(row, pairs.iter().map(|p| p.1))? {
                        keys.insert(key);
                    }
                }
                try_retain(&mut left, |row| {
                    let key = join_key(row, pairs.iter().map(|p| p.0))?;
                    Ok::<_, EvalError>(key.is_some_and(|k| keys.contains(&k)) == presence)
                })?;
            }
            JoinTest::Predicate(on) => try_retain(&mut left, |row| {
                for other in right {
                    if matches_pair(on, row, other)? {
                        return Ok::<_, EvalError>(presence);
                    }
                }
                Ok(!presence)
            })?,
        }
        Ok(left)
    }
}

fn join_key(
    row: &[Scalar],
    fields: impl ExactSizeIterator<Item = FieldId>,
) -> Result<Option<Vec<&Scalar>>, EvalError> {
    let mut key = Vec::with_capacity(fields.len());
    for field in fields {
        let value = &row[usize::from(field.0)];
        value.validate()?;
        if *value == Scalar::Null {
            return Ok(None);
        }
        key.push(value);
    }
    Ok(Some(key))
}

fn matches_pair(on: &JoinExpression, left: &[Scalar], right: &[Scalar]) -> Result<bool, EvalError> {
    on.matches(&|field| {
        let i = usize::from(field.0);
        crate::ir::FieldValue::borrowed(if i < left.len() {
            &left[i]
        } else {
            &right[i - left.len()]
        })
    })
}
