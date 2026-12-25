use super::*;

pub(super) fn sort_docs(
    docs: &mut [JVal],
    spec: &[(Cow<'static, str>, DocVal)],
) -> Result<(), StorageError> {
    let mut keys: Vec<(&str, i32)> = Vec::with_capacity(spec.len());
    for (path, dir_val) in spec {
        let dir = match dir_val {
            DocVal::I32(d) => *d,
            DocVal::I64(d) => *d as i32,
            _ => return Err(StorageError::engine("$sort direction must be 1 or -1")),
        };
        keys.push((path.as_ref(), dir));
    }
    docs.sort_by(|a, b| {
        for &(path, dir) in &keys {
            let va = lookup_path(a, path);
            let vb = lookup_path(b, path);
            let o = sort_cmp(va, vb);
            if o != Ordering::Equal {
                return if dir >= 0 { o } else { o.reverse() };
            }
        }
        Ordering::Equal
    });
    Ok(())
}

pub(super) fn sum_add(acc: &mut Option<JVal>, val: JVal) -> Result<(), StorageError> {
    if val.is_null_or_missing() {
        return Ok(());
    }
    match acc {
        None => *acc = Some(val),
        Some(cur) => {
            let next = eval_arith("$add", cur.clone(), val)?;
            *cur = next;
        }
    }
    Ok(())
}

// Preserve the native document expression evaluator while sharing row demand.
pub(super) fn run_stages(
    mut stages: &[DocVal],
    mut cur: Vec<JVal>,
    env: &mut Env<'_>,
) -> Result<Vec<JVal>, StorageError> {
    while let Some(stage) = stages.first() {
        let [(op, spec)] = as_doc(stage)? else {
            return Err(StorageError::engine(
                "pipeline stage must have one operator",
            ));
        };
        stages = &stages[1..];
        match op.as_ref() {
            "$match" | "$redact" | "$skip" | "$limit" => {
                let mut selection = linqr::collections::prepared::RowSelection::default();
                let mut current = (op, spec);
                loop {
                    let (name, value) = current;
                    if name == "$match" || name == "$redact" {
                        selection.filter((name.as_ref(), value));
                    } else {
                        let n = eval_literal(value, env)?
                            .as_i128()
                            .and_then(|n| usize::try_from(n).ok())
                            .ok_or_else(|| {
                                StorageError::engine(format!("{name} expects a row count"))
                            })?;
                        if name == "$limit" {
                            selection.take(n);
                        } else {
                            selection.skip(n);
                        }
                    }
                    let Some(stage) = stages.first() else {
                        break;
                    };
                    let [(name, value)] = as_doc(stage)? else {
                        break;
                    };
                    if !matches!(name.as_ref(), "$match" | "$redact" | "$skip" | "$limit") {
                        break;
                    }
                    stages = &stages[1..];
                    current = (name, value);
                }
                selection.retain(&mut cur, |&(kind, spec), doc| {
                    if kind == "$match" {
                        return eval_match(spec, doc, env);
                    }
                    match eval_agg(spec, doc, env)? {
                        JVal::Str(action) if action == "$$KEEP" => Ok(true),
                        JVal::Str(action) if action == "$$PRUNE" => Ok(false),
                        _ => Err(StorageError::engine("expected a whole-document decision")),
                    }
                })?;
            }
            "$addFields" | "$set" => {
                let fields = as_doc(spec)?;
                for doc in &mut cur {
                    let mut updates = Vec::with_capacity(fields.len());
                    for (k, expr) in fields {
                        updates.push((k.as_ref().to_owned(), eval_agg(expr, doc, env)?));
                    }
                    for (k, v) in updates {
                        doc.set_field(k, v);
                    }
                }
            }
            "$unset" => {
                let names = as_arr(spec)?;
                for doc in &mut cur {
                    for name in names {
                        if let DocVal::Str(k) = name {
                            doc.remove_field(k);
                        }
                    }
                }
            }
            "$sort" => {
                let spec_doc = as_doc(spec)?;
                sort_docs(&mut cur, spec_doc)?;
            }
            "$replaceWith" => {
                let mut next = Vec::with_capacity(cur.len());
                for doc in &cur {
                    next.push(eval_agg(spec, doc, env)?);
                }
                cur = next;
            }
            "$lookup" => {
                let spec_doc = as_doc(spec)?;
                let DocVal::Relation(slot) = doc_get(spec_doc, "from")? else {
                    return Err(StorageError::engine(
                        "$lookup `from` must be a RelationSlot",
                    ));
                };
                let foreign_docs = env.relations.get(slot.0 as usize).ok_or_else(|| {
                    StorageError::engine(format!("missing relation for slot {}", slot.0))
                })?;
                let let_doc = as_doc(doc_get(spec_doc, "let")?)?;
                let sub_pipeline = as_arr(doc_get(spec_doc, "pipeline")?)?;
                let DocVal::Str(as_field) = doc_get(spec_doc, "as")? else {
                    return Err(StorageError::engine("$lookup `as` must be a string"));
                };
                if let Some((match_idx, right_paths, var_names)) =
                    detect_equijoin_lookup(let_doc, sub_pipeline)
                {
                    // Run prefix stages on the foreign collection once instead of per outer row.
                    let prepared_foreign = if match_idx == 0 {
                        foreign_docs.clone()
                    } else {
                        run_stages(&sub_pipeline[..match_idx], foreign_docs.clone(), env)?
                    };
                    let tail = &sub_pipeline[match_idx + 1..];
                    // Index prepared foreign rows by their non-null equijoin key tuple.
                    let mut index: HashMap<Vec<JValKey>, Vec<usize>> =
                        HashMap::with_capacity(prepared_foreign.len());
                    for (idx, fdoc) in prepared_foreign.iter().enumerate() {
                        let mut key = Vec::with_capacity(right_paths.len());
                        let mut all_present = true;
                        for path in &right_paths {
                            let val = lookup_path(fdoc, path);
                            if val.is_null_or_missing() {
                                all_present = false;
                                break;
                            }
                            key.push(JValKey(val.clone()));
                        }
                        if all_present {
                            index.entry(key).or_default().push(idx);
                        }
                    }
                    // Map let_doc order to var_names order.
                    let let_order: Vec<&DocVal> = var_names
                        .iter()
                        .map(|vn| {
                            let_doc
                                .iter()
                                .find(|(k, _)| k.as_ref() == *vn)
                                .map(|(_, v)| v)
                                .unwrap()
                        })
                        .collect();
                    for doc in &mut cur {
                        let mut key = Vec::with_capacity(let_order.len());
                        let mut all_present = true;
                        for expr in &let_order {
                            let val = eval_agg(expr, doc, env)?;
                            if val.is_null_or_missing() {
                                all_present = false;
                                break;
                            }
                            key.push(JValKey(val));
                        }
                        let matched = if !all_present {
                            Vec::new()
                        } else if let Some(indices) = index.get(&key) {
                            let rows: Vec<JVal> = indices
                                .iter()
                                .map(|&i| prepared_foreign[i].clone())
                                .collect();
                            if tail.is_empty() {
                                rows
                            } else {
                                run_stages(tail, rows, env)?
                            }
                        } else {
                            Vec::new()
                        };
                        doc.set_field(as_field.clone(), JVal::Arr(matched));
                    }
                } else {
                    for doc in &mut cur {
                        let mut bound = Vec::with_capacity(let_doc.len());
                        for (k, v) in let_doc {
                            bound.push((k.as_ref().to_owned(), eval_agg(v, doc, env)?));
                        }
                        let prev_len = env.vars.len();
                        env.vars.extend(bound);
                        let matched = run_stages(sub_pipeline, foreign_docs.clone(), env);
                        env.vars.truncate(prev_len);
                        doc.set_field(as_field.clone(), JVal::Arr(matched?));
                    }
                }
            }
            "$unwind" => {
                let (path, preserve) = match spec {
                    DocVal::Str(path) => (path.as_str(), false),
                    DocVal::Doc(pairs) => {
                        let DocVal::Str(path) = doc_get(pairs, "path")? else {
                            return Err(StorageError::engine("$unwind `path` must be a string"));
                        };
                        let preserve = match pairs
                            .iter()
                            .find(|(k, _)| k == "preserveNullAndEmptyArrays")
                        {
                            Some((_, DocVal::Bool(b))) => *b,
                            Some(_) => {
                                return Err(StorageError::engine(
                                    "$unwind `preserveNullAndEmptyArrays` must be a bool",
                                ));
                            }
                            None => false,
                        };
                        (path.as_str(), preserve)
                    }
                    _ => {
                        return Err(StorageError::engine(
                            "$unwind expects path string or options doc",
                        ));
                    }
                };
                let field_name = path.strip_prefix('$').unwrap_or(path);
                let mut next = Vec::new();
                for mut doc in cur {
                    match doc.get_field(field_name).cloned() {
                        Some(JVal::Arr(items)) if !items.is_empty() => {
                            for item in items {
                                let mut cloned = doc.clone();
                                cloned.set_field(field_name.to_owned(), item);
                                next.push(cloned);
                            }
                        }
                        Some(JVal::Arr(_)) if preserve => {
                            doc.remove_field(field_name);
                            next.push(doc);
                        }
                        Some(JVal::Null) | Some(JVal::Missing) | None if preserve => {
                            next.push(doc);
                        }
                        _ => {}
                    }
                }
                cur = next;
            }
            "$setWindowFields" => {
                let spec_doc = as_doc(spec)?;
                let partition_expr = spec_doc
                    .iter()
                    .find(|(k, _)| k == "partitionBy")
                    .map(|(_, v)| v);
                let sort_spec = spec_doc
                    .iter()
                    .find(|(k, _)| k == "sortBy")
                    .map(|(_, v)| as_doc(v))
                    .transpose()?;
                let outputs = as_doc(doc_get(spec_doc, "output")?)?;

                // Group indices into partitions preserving first-seen partition order.
                let mut partitions: Vec<(JVal, Vec<JVal>)> = Vec::new();
                let mut part_index: HashMap<JValKey, usize> = HashMap::new();
                for doc in cur {
                    let key = match partition_expr {
                        Some(pe) => eval_agg(pe, &doc, env)?,
                        None => JVal::Null,
                    };
                    let lookup = JValKey(key.clone());
                    if let Some(&idx) = part_index.get(&lookup) {
                        partitions[idx].1.push(doc);
                    } else {
                        let idx = partitions.len();
                        part_index.insert(lookup, idx);
                        partitions.push((key, vec![doc]));
                    }
                }

                let parse_win_bounds = |win_pairs: &[(Cow<'static, str>, DocVal)]|
                 -> Result<(Option<isize>, Option<isize>), StorageError> {
                    let Some((_, win_val)) = win_pairs.iter().find(|(k, _)| k.as_ref() == "window")
                    else {
                        return Ok((None, None));
                    };
                    let wdoc = as_doc(win_val)?;
                    let bounds = as_arr(doc_get(wdoc, "documents")?)?;
                    if bounds.len() != 2 {
                        return Err(StorageError::engine(
                            "$setWindowFields window.documents must have 2 bounds",
                        ));
                    }
                    let parse_b = |v: &DocVal| -> Result<Option<isize>, StorageError> {
                        match v {
                            DocVal::Str(s) if s == "unbounded" => Ok(None),
                            DocVal::Str(s) if s == "current" => Ok(Some(0)),
                            DocVal::I32(n) => Ok(Some(*n as isize)),
                            DocVal::I64(n) => Ok(Some(isize::try_from(*n).map_err(|_| {
                                StorageError::engine("window bound out of range")
                            })?)),
                            _ => Err(StorageError::engine(
                                "invalid $setWindowFields window bound",
                            )),
                        }
                    };
                    Ok((parse_b(&bounds[0])?, parse_b(&bounds[1])?))
                };

                let frame_slice = |idx: usize,
                                   len: usize,
                                   start_b: Option<isize>,
                                   end_b: Option<isize>|
                 -> std::ops::Range<usize> {
                    let i = idx as isize;
                    let lo = match start_b {
                        None => 0isize,
                        Some(off) => i + off,
                    };
                    let hi = match end_b {
                        None => (len as isize) - 1,
                        Some(off) => i + off,
                    };
                    if lo > hi || hi < 0 || lo >= len as isize {
                        return 0..0;
                    }
                    let s = lo.max(0) as usize;
                    let e = (hi.min((len as isize) - 1) as usize) + 1;
                    s..e
                };

                let mut next = Vec::new();
                for (_, mut members) in partitions {
                    if let Some(ss) = sort_spec {
                        sort_docs(&mut members, ss)?;
                    }
                    let n = members.len();
                    let sort_keys: Vec<&str> = sort_spec
                        .map(|ss| ss.iter().map(|(k, _)| k.as_ref()).collect())
                        .unwrap_or_default();
                    let peers = |a: &JVal, b: &JVal| -> bool {
                        sort_keys.iter().all(|&p| {
                            sort_cmp(lookup_path(a, p), lookup_path(b, p)) == Ordering::Equal
                        })
                    };

                    // Compute all outputs from the pre-output snapshot of `members`.
                    let mut computed: Vec<(&str, Vec<JVal>)> = Vec::with_capacity(outputs.len());
                    for (out_name, win_def) in outputs {
                        let win_pairs = as_doc(win_def)?;
                        let (start_b, end_b) = parse_win_bounds(win_pairs)?;
                        let mut vals = Vec::with_capacity(n);

                        if win_pairs
                            .iter()
                            .any(|(k, _)| k.as_ref() == "$documentNumber")
                        {
                            for i in 0..n {
                                vals.push(JVal::I64((i + 1) as i64));
                            }
                        } else if win_pairs.iter().any(|(k, _)| k.as_ref() == "$rank") {
                            let mut cur_rank = 1i64;
                            for i in 0..n {
                                if i > 0 && !peers(&members[i - 1], &members[i]) {
                                    cur_rank = (i + 1) as i64;
                                }
                                vals.push(JVal::I64(cur_rank));
                            }
                        } else if win_pairs.iter().any(|(k, _)| k.as_ref() == "$denseRank") {
                            let mut cur_rank = 1i64;
                            for i in 0..n {
                                if i > 0 && !peers(&members[i - 1], &members[i]) {
                                    cur_rank += 1;
                                }
                                vals.push(JVal::I64(cur_rank));
                            }
                        } else if let Some((_, shift_val)) =
                            win_pairs.iter().find(|(k, _)| k.as_ref() == "$shift")
                        {
                            let sdoc = as_doc(shift_val)?;
                            let out_expr = doc_get(sdoc, "output")?;
                            let by = match doc_get(sdoc, "by")? {
                                DocVal::I32(v) => *v as isize,
                                DocVal::I64(v) => isize::try_from(*v).map_err(|_| {
                                    StorageError::engine("$shift `by` out of range")
                                })?,
                                _ => {
                                    return Err(StorageError::engine(
                                        "$shift `by` must be an integer",
                                    ));
                                }
                            };
                            let default_expr = sdoc
                                .iter()
                                .find(|(k, _)| k.as_ref() == "default")
                                .map(|(_, v)| v);
                            let mut evald = Vec::with_capacity(n);
                            for doc in &members {
                                evald.push(eval_agg(out_expr, doc, env)?);
                            }
                            for (i, doc) in members.iter().enumerate() {
                                let target = (i as isize).checked_add(by);
                                if let Some(t) = target
                                    && t >= 0
                                    && (t as usize) < n
                                {
                                    vals.push(evald[t as usize].clone());
                                } else if let Some(de) = default_expr {
                                    vals.push(eval_agg(de, doc, env)?);
                                } else {
                                    vals.push(JVal::Null);
                                }
                            }
                        } else if win_pairs.iter().any(|(k, _)| k.as_ref() == "$count") {
                            for i in 0..n {
                                let range = frame_slice(i, n, start_b, end_b);
                                vals.push(JVal::I64(range.len() as i64));
                            }
                        } else if let Some((_, sum_expr)) =
                            win_pairs.iter().find(|(k, _)| k.as_ref() == "$sum")
                        {
                            let mut evald = Vec::with_capacity(n);
                            for doc in &members {
                                evald.push(eval_agg(sum_expr, doc, env)?);
                            }
                            for i in 0..n {
                                let range = frame_slice(i, n, start_b, end_b);
                                let mut acc: Option<JVal> = None;
                                for v in &evald[range] {
                                    sum_add(&mut acc, v.clone())?;
                                }
                                vals.push(acc.unwrap_or(JVal::I64(0)));
                            }
                        } else if let Some((_, min_expr)) =
                            win_pairs.iter().find(|(k, _)| k.as_ref() == "$min")
                        {
                            let mut evald = Vec::with_capacity(n);
                            for doc in &members {
                                evald.push(eval_agg(min_expr, doc, env)?);
                            }
                            for i in 0..n {
                                let range = frame_slice(i, n, start_b, end_b);
                                let mut best: Option<JVal> = None;
                                for v in &evald[range] {
                                    if !v.is_null_or_missing()
                                        && best
                                            .as_ref()
                                            .is_none_or(|b| expr_cmp(v, b) == Some(Ordering::Less))
                                    {
                                        best = Some(v.clone());
                                    }
                                }
                                vals.push(best.unwrap_or(JVal::Null));
                            }
                        } else if let Some((_, max_expr)) =
                            win_pairs.iter().find(|(k, _)| k.as_ref() == "$max")
                        {
                            let mut evald = Vec::with_capacity(n);
                            for doc in &members {
                                evald.push(eval_agg(max_expr, doc, env)?);
                            }
                            for i in 0..n {
                                let range = frame_slice(i, n, start_b, end_b);
                                let mut best: Option<JVal> = None;
                                for v in &evald[range] {
                                    if !v.is_null_or_missing()
                                        && best.as_ref().is_none_or(|b| {
                                            expr_cmp(v, b) == Some(Ordering::Greater)
                                        })
                                    {
                                        best = Some(v.clone());
                                    }
                                }
                                vals.push(best.unwrap_or(JVal::Null));
                            }
                        } else if let Some((_, avg_expr)) =
                            win_pairs.iter().find(|(k, _)| k.as_ref() == "$avg")
                        {
                            let mut evald = Vec::with_capacity(n);
                            for doc in &members {
                                evald.push(eval_agg(avg_expr, doc, env)?);
                            }
                            for i in 0..n {
                                let range = frame_slice(i, n, start_b, end_b);
                                let mut count = 0u64;
                                let mut acc_f64 = 0.0f64;
                                let mut mean_f64 = 0.0f64;
                                let mut acc_dec: Option<JVal> = None;
                                let mut is_float = false;
                                for v in &evald[range] {
                                    if v.is_null_or_missing() {
                                        continue;
                                    }
                                    count += 1;
                                    if matches!(v, JVal::F64(_)) {
                                        is_float = true;
                                    }
                                    if let Some(x) = v.as_f64() {
                                        acc_f64 += x;
                                        mean_f64 += (x - mean_f64) / (count as f64);
                                    }
                                    if !is_float {
                                        sum_add(&mut acc_dec, v.clone())?;
                                    }
                                }
                                if count == 0 {
                                    vals.push(JVal::Null);
                                } else if !is_float
                                    && let Some(sum_val) = acc_dec
                                    && let Some(sum_f) = sum_val.as_f64()
                                {
                                    vals.push(JVal::F64(sum_f / (count as f64)));
                                } else if acc_f64.is_finite() {
                                    vals.push(JVal::F64(acc_f64 / (count as f64)));
                                } else {
                                    vals.push(JVal::F64(mean_f64));
                                }
                            }
                        } else {
                            return Err(StorageError::engine(format!(
                                "unsupported $setWindowFields output `{out_name}`"
                            )));
                        }
                        computed.push((out_name.as_ref(), vals));
                    }
                    for (out_name, vals) in computed {
                        for (doc, val) in members.iter_mut().zip(vals) {
                            doc.set_field(out_name.to_owned(), val);
                        }
                    }
                    next.extend(members);
                }
                cur = next;
            }
            "$group" => {
                let spec_doc = as_doc(spec)?;
                let id_expr = doc_get(spec_doc, "_id")?;
                let acc_defs: Vec<(&str, &str, &DocVal)> = spec_doc
                    .iter()
                    .filter(|(k, _)| k.as_ref() != "_id")
                    .map(|(k, v)| {
                        let op_doc = as_doc(v)?;
                        Ok((k.as_ref(), op_doc[0].0.as_ref(), &op_doc[0].1))
                    })
                    .collect::<Result<_, StorageError>>()?;

                enum GroupAcc {
                    Sum(Option<JVal>),
                    Min(Option<JVal>),
                    Max(Option<JVal>),
                    Push(Vec<JVal>),
                }

                let mut groups: Vec<(JVal, Vec<GroupAcc>)> = Vec::new();
                let mut group_index: HashMap<JValKey, usize> = HashMap::new();
                for doc in &cur {
                    let gk = eval_agg(id_expr, doc, env)?;
                    let lookup = JValKey(gk.clone());
                    let pos = match group_index.get(&lookup) {
                        Some(&p) => p,
                        None => {
                            let accs = acc_defs
                                .iter()
                                .map(|(_, op_name, _)| match *op_name {
                                    "$sum" => Ok(GroupAcc::Sum(None)),
                                    "$min" => Ok(GroupAcc::Min(None)),
                                    "$max" => Ok(GroupAcc::Max(None)),
                                    "$push" => Ok(GroupAcc::Push(Vec::new())),
                                    other => Err(StorageError::engine(format!(
                                        "unsupported $group accumulator `{other}`"
                                    ))),
                                })
                                .collect::<Result<_, _>>()?;
                            let idx = groups.len();
                            group_index.insert(lookup, idx);
                            groups.push((gk, accs));
                            idx
                        }
                    };
                    for (acc, &(_, _, expr)) in groups[pos].1.iter_mut().zip(&acc_defs) {
                        let v = eval_agg(expr, doc, env)?;
                        match acc {
                            GroupAcc::Sum(sum) => sum_add(sum, v)?,
                            GroupAcc::Min(best) => {
                                if !v.is_null_or_missing()
                                    && best
                                        .as_ref()
                                        .is_none_or(|b| expr_cmp(&v, b) == Some(Ordering::Less))
                                {
                                    *best = Some(v);
                                }
                            }
                            GroupAcc::Max(best) => {
                                if !v.is_null_or_missing()
                                    && best
                                        .as_ref()
                                        .is_none_or(|b| expr_cmp(&v, b) == Some(Ordering::Greater))
                                {
                                    *best = Some(v);
                                }
                            }
                            GroupAcc::Push(items) => items.push(v),
                        }
                    }
                }

                let mut next = Vec::with_capacity(groups.len());
                for (gk, accs) in groups {
                    let mut entries = Vec::with_capacity(1 + accs.len());
                    entries.push(("_id".to_owned(), gk));
                    for ((name, _, _), acc) in acc_defs.iter().zip(accs) {
                        let val = match acc {
                            GroupAcc::Sum(s) => s.unwrap_or(JVal::I64(0)),
                            GroupAcc::Min(b) | GroupAcc::Max(b) => b.unwrap_or(JVal::Null),
                            GroupAcc::Push(items) => JVal::Arr(items),
                        };
                        entries.push(((*name).to_owned(), val));
                    }
                    next.push(JVal::Obj(entries));
                }
                cur = next;
            }
            "$project" => {
                let spec_doc = as_doc(spec)?;
                let is_id_exclusion_only = spec_doc.len() == 1
                    && spec_doc[0].0 == "_id"
                    && matches!(
                        spec_doc[0].1,
                        DocVal::I32(0) | DocVal::I64(0) | DocVal::Bool(false)
                    );
                if is_id_exclusion_only {
                    for doc in &mut cur {
                        doc.remove_field("_id");
                    }
                } else {
                    let mut next = Vec::with_capacity(cur.len());
                    for doc in &cur {
                        let mut entries = Vec::with_capacity(spec_doc.len());
                        for (k, v) in spec_doc {
                            if k == "_id"
                                && matches!(
                                    v,
                                    DocVal::I32(0) | DocVal::I64(0) | DocVal::Bool(false)
                                )
                            {
                                continue;
                            }
                            let val = if matches!(
                                v,
                                DocVal::I32(1) | DocVal::I64(1) | DocVal::Bool(true)
                            ) {
                                lookup_path(doc, k).clone()
                            } else {
                                eval_agg(v, doc, env)?
                            };
                            entries.push((k.as_ref().to_owned(), val));
                        }
                        next.push(JVal::Obj(entries));
                    }
                    cur = next;
                }
            }
            "$count" => {
                let DocVal::Str(field) = spec else {
                    return Err(StorageError::engine("$count expects field name string"));
                };
                if cur.is_empty() {
                    cur = Vec::new();
                } else {
                    cur = vec![JVal::Obj(vec![(
                        field.clone(),
                        JVal::I64(cur.len() as i64),
                    )])];
                }
            }
            other => {
                return Err(StorageError::engine(format!(
                    "unsupported document pipeline stage `{other}`"
                )));
            }
        }
    }
    Ok(cur)
}

/// Runs a compiled [`DocPipeline`] over `relations` (`relations[0]` = base collection, `relations[1..]` =
/// foreign collections referenced by [`RelationSlot`]) and returns the resulting JSON documents.
pub(crate) fn exec_pipeline_docs(
    art: &DocPipeline,
    relations: &[&[Value]],
    params: &[Scalar],
) -> Result<Vec<Value>, StorageError> {
    if let Some(err) = params.iter().find_map(Scalar::invalid_reason) {
        return Err(StorageError::value(err.clone()));
    }
    if params.iter().any(Scalar::non_finite) {
        return Err(StorageError::value(JsonDocRefusal::NonFiniteFloat));
    }
    if relations.len() < art.relation_slots {
        return Err(StorageError::engine(format!(
            "pipeline requires {} relations, got {}",
            art.relation_slots,
            relations.len()
        )));
    }
    let bound_params: Vec<JVal> = params
        .iter()
        .map(scalar_to_jval)
        .collect::<Result<_, _>>()?;

    let mut jrelations: Vec<Vec<JVal>> = Vec::with_capacity(relations.len());
    for rel in relations {
        let mut docs = Vec::with_capacity(rel.len());
        for (i, v) in rel.iter().enumerate() {
            let mut jv = from_json(v)?;
            if jv.get_field("_id").is_none() {
                jv.set_field("_id".to_owned(), JVal::I64(i as i64));
            }
            docs.push(jv);
        }
        jrelations.push(docs);
    }

    let initial = jrelations[0].clone();
    let mut env = Env {
        params: &bound_params,
        raw_params: params,
        relations: &jrelations,
        vars: Vec::new(),
    };
    let out = run_stages(&art.stages, initial, &mut env)?;
    out.into_iter().map(to_json).collect()
}

/// Renders a value-free [`DocVal`] into inspection JSON (`{"$param": n}`, `{"$relation": slot}`).
pub(crate) fn doc_val_to_json(v: &DocVal) -> Value {
    match v {
        DocVal::Null => Value::Null,
        DocVal::Bool(b) => Value::Bool(*b),
        DocVal::I32(n) => json!(n),
        DocVal::I64(n) => json!(n),
        DocVal::F64(x) => json!(x),
        DocVal::Str(s) => Value::String(s.clone()),
        DocVal::Param(p) => json!({ "$param": p.0 }),
        DocVal::PrefixRegex(p) => json!({ "$prefixRegex": p.0 }),
        DocVal::SuffixRegex(p) => json!({ "$suffixRegex": p.0 }),
        DocVal::Relation(slot) => json!({ "$relation": slot.0 }),
        DocVal::Arr(items) => Value::Array(items.iter().map(doc_val_to_json).collect()),
        DocVal::Doc(pairs) => {
            let mut map = Map::with_capacity(pairs.len());
            for (k, val) in pairs {
                map.insert(k.as_ref().to_owned(), doc_val_to_json(val));
            }
            Value::Object(map)
        }
    }
}

/// Detects the standard equijoin `$lookup` pattern emitted by `DocumentCompiler`:
/// `[prefix_stages (no let-var refs)..., { "$match": { "$expr": { "$and": [present($$ki), present($ri), { "$eq": [$ri, $$ki] }, ...] } } }, tail_stages (no let-var refs)...]`
pub(super) fn detect_equijoin_lookup<'a>(
    let_doc: &[(Cow<'static, str>, DocVal)],
    sub_pipeline: &'a [DocVal],
) -> Option<(usize, Vec<&'a str>, Vec<&'a str>)> {
    if let_doc.is_empty() {
        return None;
    }
    let let_names: Vec<&str> = let_doc.iter().map(|(k, _)| k.as_ref()).collect();
    let uses_let = |v: &DocVal| -> bool {
        fn walk(v: &DocVal, names: &[&str]) -> bool {
            match v {
                DocVal::Str(s) => s.strip_prefix("$$").is_some_and(|rest| {
                    let var = rest.split('.').next().unwrap_or(rest);
                    names.contains(&var)
                }),
                DocVal::Arr(items) => items.iter().any(|i| walk(i, names)),
                DocVal::Doc(pairs) => pairs.iter().any(|(_, iv)| walk(iv, names)),
                _ => false,
            }
        }
        walk(v, &let_names)
    };

    // Find the single stage that references let variables.
    let mut match_idx = None;
    for (idx, stage) in sub_pipeline.iter().enumerate() {
        if uses_let(stage) {
            if match_idx.is_some() {
                return None;
            }
            match_idx = Some(idx);
        }
    }
    let match_idx = match_idx?;
    let DocVal::Doc(stage_pairs) = &sub_pipeline[match_idx] else {
        return None;
    };
    if stage_pairs.len() != 1 || stage_pairs[0].0.as_ref() != "$match" {
        return None;
    }
    let DocVal::Doc(match_pairs) = &stage_pairs[0].1 else {
        return None;
    };
    if match_pairs.len() != 1 || match_pairs[0].0.as_ref() != "$expr" {
        return None;
    }
    let DocVal::Doc(expr_pairs) = &match_pairs[0].1 else {
        return None;
    };
    if expr_pairs.len() != 1 || expr_pairs[0].0.as_ref() != "$and" {
        return None;
    }
    let DocVal::Arr(preds) = &expr_pairs[0].1 else {
        return None;
    };
    if preds.len() != let_doc.len() * 3 {
        return None;
    }

    let mut right_paths = Vec::with_capacity(let_doc.len());
    let mut var_names = Vec::with_capacity(let_doc.len());
    for chunk in preds.as_chunks::<3>().0 {
        // Expect: ($gt [$$var, null]), ($gt [$rpath, null]), ($eq [$rpath, $$var])
        let DocVal::Doc(eq_pairs) = &chunk[2] else {
            return None;
        };
        if eq_pairs.len() != 1 || eq_pairs[0].0.as_ref() != "$eq" {
            return None;
        }
        let DocVal::Arr(eq_args) = &eq_pairs[0].1 else {
            return None;
        };
        if eq_args.len() != 2 {
            return None;
        }
        let (DocVal::Str(r_str), DocVal::Str(v_str)) = (&eq_args[0], &eq_args[1]) else {
            return None;
        };
        let r_path = r_str.strip_prefix('$')?;
        if r_path.starts_with('$') {
            return None;
        }
        let v_name = v_str.strip_prefix("$$")?;
        if !let_names.contains(&v_name) {
            return None;
        }
        right_paths.push(r_path);
        var_names.push(v_name);
    }
    Some((match_idx, right_paths, var_names))
}
