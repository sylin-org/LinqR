use super::*;

pub(super) struct DefaultColumnScalar<'a>(pub(super) &'a crate::entity::ColumnDef);

impl<T: Queryable> ColumnVisitor<T> for DefaultColumnScalar<'_> {
    type Out = Option<Scalar>;

    fn indirect(self, _: FieldId) -> Self::Out {
        default_domain_scalar(self.0)
    }

    fn column<C: ColumnType>(self, _: impl Fn(&T) -> &C) -> Self::Out {
        if let Some(s) = default_domain_scalar(self.0)
            && C::try_from_scalar(s.clone()).is_ok()
        {
            return Some(s);
        }
        let candidates = match self.0.ty {
            ColType::Bool => vec![Scalar::Bool(false), Scalar::Bool(true)],
            ColType::U64 => vec![Scalar::U64(0), Scalar::U64(1)],
            ColType::I64 => vec![Scalar::I64(0), Scalar::I64(1)],
            ColType::F64 => vec![Scalar::F64(Real(0.0)), Scalar::F64(Real(1.0))],
            ColType::Text => vec![Scalar::Str(String::new()), Scalar::Str("a".into())],
            ColType::Sym => {
                let variants = self.0.variants.unwrap_or(&[]);
                if variants.is_empty() {
                    return None;
                }
                vec![Scalar::Sym(SymVal { ord: 0, variants })]
            }
            ColType::Bytes => vec![Scalar::Bytes(Vec::new())],
            ColType::Timestamp => vec![Scalar::Timestamp(0)],
            ColType::Duration => vec![Scalar::Duration(0)],
            ColType::Date => vec![Scalar::Date(0)],
            ColType::Uuid => vec![Scalar::Uuid(0)],
            ColType::Decimal => vec![Scalar::Decimal(Decimal::ZERO)],
            ColType::Vector(dim) => vec![Scalar::Vector(crate::ir::VectorData::from_slice(&vec![
                0.0f32;
                usize::from(dim)
            ]))],
            ColType::Array(_) => vec![Scalar::Array(Vec::new())],
        };
        candidates
            .into_iter()
            .find(|s| C::try_from_scalar(s.clone()).is_ok())
    }
}

pub(super) fn default_domain_scalar(col: &crate::entity::ColumnDef) -> Option<Scalar> {
    match col.domain {
        ScalarDomain::Bool => Some(Scalar::Bool(false)),
        ScalarDomain::Signed { min, max } => Some(Scalar::I64(0i64.clamp(min, max))),
        ScalarDomain::Unsigned { min, max } => Some(Scalar::U64(0u64.clamp(min, max))),
        ScalarDomain::F32 | ScalarDomain::F64 => Some(Scalar::F64(Real(0.0))),
        ScalarDomain::Decimal => Some(Scalar::Decimal(Decimal::ZERO)),
        ScalarDomain::Char => Some(Scalar::Str("a".into())),
        ScalarDomain::Text => Some(Scalar::Str(String::new())),
        ScalarDomain::Bytes => Some(Scalar::Bytes(Vec::new())),
        ScalarDomain::Date { min, max } => Some(Scalar::Date(0i32.clamp(min, max))),
        ScalarDomain::Timestamp { min, max } => Some(Scalar::Timestamp(0i64.clamp(min, max))),
        ScalarDomain::Duration { min, max } => Some(Scalar::Duration(0i64.clamp(min, max))),
        ScalarDomain::Uuid => Some(Scalar::Uuid(0)),
        ScalarDomain::Enum(variants) => {
            (!variants.is_empty()).then_some(Scalar::Sym(SymVal { ord: 0, variants }))
        }
        ScalarDomain::Vector(dim) => {
            Some(Scalar::Vector(crate::ir::VectorData::from_slice(&vec![
            0.0f32;
            usize::from(dim)
        ])))
        }
        ScalarDomain::Array(_) => Some(Scalar::Array(Vec::new())),
        ScalarDomain::Custom => None,
    }
}

pub(super) struct DomainSamples {
    pub(super) values: Vec<Scalar>,
    /// True iff `values` is order-type complete for `k = density` over this column's Rust domain.
    pub(super) complete: bool,
}

pub(super) struct Representatives<'a> {
    pub(super) col: &'a crate::entity::ColumnDef,
    pub(super) constraints: &'a FieldConstraints,
    pub(super) density: usize,
}

impl<T: Queryable> ColumnVisitor<T> for Representatives<'_> {
    type Out = Option<DomainSamples>;

    fn indirect(self, _: FieldId) -> Self::Out {
        sample_for_domain(self.col, self.constraints, self.density, &|s| {
            self.col.domain.contains(s)
        })
    }

    fn column<C: ColumnType>(self, _: impl Fn(&T) -> &C) -> Self::Out {
        sample_for_domain(self.col, self.constraints, self.density, &|s| {
            C::try_from_scalar(s.clone()).is_ok()
        })
    }
}

pub(super) fn sample_for_domain(
    col: &crate::entity::ColumnDef,
    constraints: &FieldConstraints,
    density: usize,
    accept_non_null: &dyn Fn(&Scalar) -> bool,
) -> Option<DomainSamples> {
    let k = density.max(1);
    let mut values = BTreeSet::new();
    if col.nullable {
        values.insert(Scalar::Null);
    }
    let mut complete = !matches!(col.domain, ScalarDomain::Custom)
        && (!col.validates || matches!(col.domain, ScalarDomain::F32 | ScalarDomain::F64));
    let push_valid = |s: Scalar, set: &mut BTreeSet<Scalar>, comp: &mut bool| {
        if accept_non_null(&s) {
            set.insert(s);
        } else {
            *comp = false;
        }
    };

    match col.domain {
        ScalarDomain::Bool => {
            push_valid(Scalar::Bool(false), &mut values, &mut complete);
            push_valid(Scalar::Bool(true), &mut values, &mut complete);
        }
        ScalarDomain::Enum(variants) => {
            for ord in 0..variants.len() {
                push_valid(
                    Scalar::Sym(SymVal {
                        ord: ord as u16,
                        variants,
                    }),
                    &mut values,
                    &mut complete,
                );
            }
        }
        ScalarDomain::Signed { min, max } => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::I64(n) => cuts.push(*n),
                    _ => return None,
                }
            }
            for n in sample_integers(min, max, cuts, k) {
                push_valid(Scalar::I64(n), &mut values, &mut complete);
            }
        }
        ScalarDomain::Unsigned { min, max } => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::U64(n) => cuts.push(*n),
                    _ => return None,
                }
            }
            for n in sample_integers(min, max, cuts, k) {
                push_valid(Scalar::U64(n), &mut values, &mut complete);
            }
        }
        ScalarDomain::Date { min, max } => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Date(n) => cuts.push(*n),
                    _ => return None,
                }
            }
            for n in sample_integers(min, max, cuts, k) {
                push_valid(Scalar::Date(n), &mut values, &mut complete);
            }
        }
        ScalarDomain::Timestamp { min, max } => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Timestamp(n) => cuts.push(*n),
                    _ => return None,
                }
            }
            for n in sample_integers(min, max, cuts, k) {
                push_valid(Scalar::Timestamp(n), &mut values, &mut complete);
            }
        }
        ScalarDomain::Duration { min, max } => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Duration(n) => cuts.push(*n),
                    _ => return None,
                }
            }
            for n in sample_integers(min, max, cuts, k) {
                push_valid(Scalar::Duration(n), &mut values, &mut complete);
            }
        }
        ScalarDomain::Uuid => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Uuid(u) => cuts.push(*u),
                    _ => return None,
                }
            }
            for u in sample_integers(0, u128::MAX, cuts, k) {
                push_valid(Scalar::Uuid(u), &mut values, &mut complete);
            }
        }
        ScalarDomain::Decimal => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Decimal(d) => cuts.push(*d),
                    _ => return None,
                }
            }
            for d in sample_ordered(cuts, k, Decimal::ZERO, Decimal::next_down, Decimal::next_up) {
                push_valid(Scalar::Decimal(d), &mut values, &mut complete);
            }
        }
        ScalarDomain::F32 => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::F64(r) if r.is_finite() => push_f32_bracket_ranks(r.0, &mut cuts),
                    _ => return None,
                }
            }
            for rank in sample_integers(-F32_MAX_RANK, F32_MAX_RANK, cuts, k) {
                let v = f64::from(rank_to_f32(rank));
                push_valid(Scalar::F64(Real(v)), &mut values, &mut complete);
            }
        }
        ScalarDomain::F64 => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::F64(r) if r.is_finite() => cuts.push(f64_to_rank(r.0)),
                    _ => return None,
                }
            }
            for rank in sample_integers(-F64_MAX_RANK, F64_MAX_RANK, cuts, k) {
                let v = rank_to_f64(rank);
                push_valid(Scalar::F64(Real(v)), &mut values, &mut complete);
            }
        }
        ScalarDomain::Char => {
            if constraints.uses_affix() {
                return None;
            }
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Str(st) => {
                        let mut chars = st.chars();
                        if let (Some(ch), None) = (chars.next(), chars.next()) {
                            cuts.push(ch);
                        } else if let Some(first) = st.chars().next() {
                            cuts.push(first);
                        }
                    }
                    _ => return None,
                }
            }
            for ch in sample_chars(&cuts, k) {
                push_valid(Scalar::Str(ch.to_string()), &mut values, &mut complete);
            }
        }
        ScalarDomain::Text => {
            let mut exact_cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Str(st) => exact_cuts.push(st.clone()),
                    _ => return None,
                }
            }
            if constraints.uses_affix() {
                if constraints.uses_order || k > 1 {
                    return None;
                }
                for st in
                    sample_strings_affix(&exact_cuts, &constraints.prefixes, &constraints.suffixes)?
                {
                    push_valid(Scalar::Str(st), &mut values, &mut complete);
                }
            } else {
                for st in sample_strings_order(&exact_cuts, k) {
                    push_valid(Scalar::Str(st), &mut values, &mut complete);
                }
            }
        }
        ScalarDomain::Bytes => {
            let mut cuts = Vec::new();
            for s in &constraints.cuts {
                match s {
                    Scalar::Null => {}
                    Scalar::Bytes(b) => cuts.push(b.clone()),
                    _ => return None,
                }
            }
            for b in sample_bytes_order(&cuts, k) {
                push_valid(Scalar::Bytes(b), &mut values, &mut complete);
            }
        }
        ScalarDomain::Custom => {
            complete = false;
            for s in &constraints.cuts {
                if !matches!(s, Scalar::Null | Scalar::Invalid(_) | Scalar::List(_)) {
                    push_valid(s.clone(), &mut values, &mut complete);
                }
            }
            match col.ty {
                ColType::I64 => {
                    let cuts = constraints
                        .cuts
                        .iter()
                        .filter_map(|s| match s {
                            Scalar::I64(n) => Some(*n),
                            _ => None,
                        })
                        .collect();
                    for n in sample_integers(i64::MIN, i64::MAX, cuts, k) {
                        push_valid(Scalar::I64(n), &mut values, &mut complete);
                    }
                }
                ColType::U64 => {
                    let cuts = constraints
                        .cuts
                        .iter()
                        .filter_map(|s| match s {
                            Scalar::U64(n) => Some(*n),
                            _ => None,
                        })
                        .collect();
                    for n in sample_integers(u64::MIN, u64::MAX, cuts, k) {
                        push_valid(Scalar::U64(n), &mut values, &mut complete);
                    }
                }
                _ => return None,
            }
        }
        ScalarDomain::Vector(_) | ScalarDomain::Array(_) => return None,
    }

    Some(DomainSamples {
        values: values.into_iter().collect(),
        complete,
    })
}

pub(super) const F32_MAX_RANK: i128 = 0x7f7f_ffff;
pub(super) const F64_MAX_RANK: i128 = 0x7fef_ffff_ffff_ffff;

pub(super) fn f32_to_rank(v: f32) -> i128 {
    debug_assert!(v.is_finite());
    if v == 0.0 {
        0
    } else if v > 0.0 {
        i128::from(v.to_bits())
    } else {
        -i128::from((-v).to_bits())
    }
}

pub(super) fn rank_to_f32(rank: i128) -> f32 {
    debug_assert!((-F32_MAX_RANK..=F32_MAX_RANK).contains(&rank));
    if rank == 0 {
        0.0
    } else if rank > 0 {
        f32::from_bits(rank as u32)
    } else {
        -f32::from_bits((-rank) as u32)
    }
}

pub(super) fn push_f32_bracket_ranks(v: f64, out: &mut Vec<i128>) {
    if v >= f64::from(f32::MAX) {
        out.push(F32_MAX_RANK);
        return;
    }
    if v <= f64::from(f32::MIN) {
        out.push(-F32_MAX_RANK);
        return;
    }
    let approx = v as f32;
    let approx_w = f64::from(approx);
    let r = f32_to_rank(approx);
    out.push(r);
    if approx_w < v && r < F32_MAX_RANK {
        out.push(r + 1);
    } else if approx_w > v && r > -F32_MAX_RANK {
        out.push(r - 1);
    }
}

pub(super) fn f64_to_rank(v: f64) -> i128 {
    debug_assert!(v.is_finite());
    if v == 0.0 {
        0
    } else if v > 0.0 {
        i128::from(v.to_bits())
    } else {
        -i128::from((-v).to_bits())
    }
}

pub(super) fn rank_to_f64(rank: i128) -> f64 {
    debug_assert!((-F64_MAX_RANK..=F64_MAX_RANK).contains(&rank));
    if rank == 0 {
        0.0
    } else if rank > 0 {
        f64::from_bits(rank as u64)
    } else {
        -f64::from_bits((-rank) as u64)
    }
}

/// With k comparable fields, at most k distinct values can occupy any open
/// interval between literals. Keep every cut and walk the actual domain up
/// to k steps into each gap. Adjacent cuts have no representatives between them.
pub(super) fn sample_ordered<T: Ord + Copy>(
    mut cuts: Vec<T>,
    k: usize,
    anchor: T,
    previous: impl Fn(T) -> Option<T>,
    next: impl Fn(T) -> Option<T>,
) -> BTreeSet<T> {
    cuts.sort_unstable();
    cuts.dedup();
    let mut out = BTreeSet::new();
    let Some(&first) = cuts.first() else {
        out.extend(std::iter::successors(Some(anchor), |&x| next(x)).take(k));
        let remaining = k - out.len();
        out.extend(std::iter::successors(previous(anchor), |&x| previous(x)).take(remaining));
        return out;
    };
    out.extend(std::iter::successors(previous(first), |&x| previous(x)).take(k));
    for (i, &cut) in cuts.iter().enumerate() {
        out.insert(cut);
        let upper = cuts.get(i + 1);
        out.extend(
            std::iter::successors(next(cut), |&x| next(x))
                .take_while(|x| upper.is_none_or(|end| x < end))
                .take(k),
        );
    }
    out
}

pub(super) fn sample_integers<T>(min: T, max: T, mut cuts: Vec<T>, k: usize) -> BTreeSet<T>
where
    T: Ord + Copy + From<u8> + std::ops::Add<Output = T> + std::ops::Sub<Output = T>,
{
    cuts.retain(|&x| (min..=max).contains(&x));
    sample_ordered(
        cuts,
        k,
        T::from(0).clamp(min, max),
        |x| (x > min).then(|| x - T::from(1)),
        |x| (x < max).then(|| x + T::from(1)),
    )
}

pub(super) fn char_to_dense(c: char) -> u32 {
    let u = c as u32;
    if u > 0xDFFF { u - 0x800 } else { u }
}

pub(super) fn dense_to_char(d: u32) -> Option<char> {
    let u = if d >= 0xD800 { d + 0x800 } else { d };
    char::from_u32(u)
}

pub(super) fn sample_chars(raw_cuts: &[char], k: usize) -> Vec<char> {
    let max_d = char_to_dense(char::MAX);
    let cuts = raw_cuts.iter().copied().map(char_to_dense).collect();
    sample_integers(0, max_d, cuts, k)
        .into_iter()
        .filter_map(dense_to_char)
        .collect()
}

pub(super) fn sample_strings_between(lo: &str, hi: &str, k: usize, out: &mut BTreeSet<String>) {
    debug_assert!(lo < hi);
    if let Some(rem) = hi.strip_prefix(lo) {
        if rem.bytes().all(|b| b == 0) {
            // Only `lo + "\0"^t` for `1 <= t < rem.len()` exist in `(lo, hi)`.
            for t in 1..rem.len().min(k + 1) {
                let mut s = String::with_capacity(lo.len() + t);
                s.push_str(lo);
                for _ in 0..t {
                    s.push('\0');
                }
                out.insert(s);
            }
        } else {
            let lead_nuls = rem.bytes().take_while(|&b| b == 0).count();
            for step in 1..=k {
                let nuls = lead_nuls + step;
                let mut s = String::with_capacity(lo.len() + nuls);
                s.push_str(lo);
                for _ in 0..nuls {
                    s.push('\0');
                }
                if s.as_str() > lo && s.as_str() < hi {
                    out.insert(s);
                }
            }
        }
    } else {
        for step in 1..=k {
            let mut s = String::with_capacity(lo.len() + step);
            s.push_str(lo);
            for _ in 0..step {
                s.push('\0');
            }
            if s.as_str() > lo && s.as_str() < hi {
                out.insert(s);
            }
        }
    }
}

pub(super) fn sample_strings_order(raw_cuts: &[String], k: usize) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut cuts = raw_cuts.to_vec();
    cuts.sort();
    cuts.dedup();

    if cuts.is_empty() {
        for len in 0..k {
            out.insert("a".repeat(len));
        }
        return out;
    }

    if !cuts[0].is_empty() {
        out.insert(String::new());
        if k > 1 {
            sample_strings_between("", &cuts[0], k - 1, &mut out);
        }
    }

    for (idx, c) in cuts.iter().enumerate() {
        out.insert(c.clone());
        if let Some(next) = cuts.get(idx + 1) {
            sample_strings_between(c, next, k, &mut out);
        } else {
            for step in 1..=k {
                let mut s = c.clone();
                for _ in 0..step {
                    s.push('a');
                }
                out.insert(s);
            }
        }
    }
    out
}

pub(super) fn sample_strings_affix(
    exact: &[String],
    prefixes: &BTreeSet<String>,
    suffixes: &BTreeSet<String>,
) -> Option<BTreeSet<String>> {
    let used_chars: BTreeSet<char> = exact
        .iter()
        .chain(prefixes.iter())
        .chain(suffixes.iter())
        .flat_map(|s| s.chars())
        .collect();

    let preferred = ['_', 'x', 'y', 'z', '~', '#', '@'];
    let sep = preferred
        .into_iter()
        .find(|c| !used_chars.contains(c))
        .or_else(|| ('\x01'..='\u{10FFFF}').find(|c| !used_chars.contains(c)))?;

    let mut p_set = Vec::with_capacity(prefixes.len() + 1);
    p_set.push(String::new());
    for p in prefixes {
        if !p.is_empty() {
            p_set.push(p.clone());
        }
    }

    let mut s_set = Vec::with_capacity(suffixes.len() + 1);
    s_set.push(String::new());
    for s in suffixes {
        if !s.is_empty() {
            s_set.push(s.clone());
        }
    }

    if p_set.len().saturating_mul(s_set.len()) > PRODUCT_BUDGET {
        return None;
    }

    let mut out: BTreeSet<String> = exact.iter().cloned().collect();
    for p in &p_set {
        for s in &s_set {
            let mut candidate = String::with_capacity(p.len() + sep.len_utf8() + s.len());
            candidate.push_str(p);
            candidate.push(sep);
            candidate.push_str(s);
            out.insert(candidate);
        }
    }
    Some(out)
}

pub(super) fn sample_bytes_between(lo: &[u8], hi: &[u8], k: usize, out: &mut BTreeSet<Vec<u8>>) {
    debug_assert!(lo < hi);
    if let Some(rem) = hi.strip_prefix(lo) {
        if rem.iter().all(|&b| b == 0) {
            for t in 1..rem.len().min(k + 1) {
                let mut b = Vec::with_capacity(lo.len() + t);
                b.extend_from_slice(lo);
                b.resize(lo.len() + t, 0);
                out.insert(b);
            }
        } else {
            let lead_nuls = rem.iter().take_while(|&&b| b == 0).count();
            for step in 1..=k {
                let nuls = lead_nuls + step;
                let mut b = Vec::with_capacity(lo.len() + nuls);
                b.extend_from_slice(lo);
                b.resize(lo.len() + nuls, 0);
                if b.as_slice() > lo && b.as_slice() < hi {
                    out.insert(b);
                }
            }
        }
    } else {
        for step in 1..=k {
            let mut b = Vec::with_capacity(lo.len() + step);
            b.extend_from_slice(lo);
            b.resize(lo.len() + step, 0);
            if b.as_slice() > lo && b.as_slice() < hi {
                out.insert(b);
            }
        }
    }
}

pub(super) fn sample_bytes_order(raw_cuts: &[Vec<u8>], k: usize) -> BTreeSet<Vec<u8>> {
    let mut out = BTreeSet::new();
    let mut cuts = raw_cuts.to_vec();
    cuts.sort();
    cuts.dedup();

    if cuts.is_empty() {
        for len in 0..k {
            out.insert(vec![1u8; len]);
        }
        return out;
    }

    if !cuts[0].is_empty() {
        out.insert(Vec::new());
        if k > 1 {
            sample_bytes_between(&[], &cuts[0], k - 1, &mut out);
        }
    }

    for (idx, c) in cuts.iter().enumerate() {
        out.insert(c.clone());
        if let Some(next) = cuts.get(idx + 1) {
            sample_bytes_between(c, next, k, &mut out);
        } else {
            for step in 1..=k {
                let mut b = c.clone();
                b.resize(c.len() + step, 1);
                out.insert(b);
            }
        }
    }
    out
}
