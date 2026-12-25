use super::*;

// ============================================================================
// Fixed-dimension finite f32 embedding vector (`Vector<const N: usize>`)
// ============================================================================

/// Computes the exact distance or inner product between two equal-dimension `f32` slices in `f64`.
///
/// - Rejects mismatched lengths or any non-finite coordinate with [`EvalError::NonFiniteFloat`].
/// - `VectorMetric::Cosine` returns [`EvalError::NonFiniteFloat`] when either vector has zero norm.
/// - Normalizes `-0.0` results to `0.0`.
pub fn vector_distance(
    metric: crate::ir::VectorMetric,
    a: &[f32],
    b: &[f32],
) -> Result<f64, EvalError> {
    if a.len() != b.len() || a.is_empty() {
        return Err(EvalError::NonFiniteFloat);
    }
    let result = match metric {
        crate::ir::VectorMetric::L2 => {
            let mut sum = 0.0f64;
            for (&x, &y) in a.iter().zip(b.iter()) {
                if !x.is_finite() || !y.is_finite() {
                    return Err(EvalError::NonFiniteFloat);
                }
                let d = f64::from(x) - f64::from(y);
                sum += d * d;
            }
            sum.sqrt()
        }
        crate::ir::VectorMetric::Cosine => {
            let mut dot = 0.0f64;
            let mut norm_a = 0.0f64;
            let mut norm_b = 0.0f64;
            for (&x, &y) in a.iter().zip(b.iter()) {
                if !x.is_finite() || !y.is_finite() {
                    return Err(EvalError::NonFiniteFloat);
                }
                let xf = f64::from(x);
                let yf = f64::from(y);
                dot += xf * yf;
                norm_a += xf * xf;
                norm_b += yf * yf;
            }
            let denom = norm_a.sqrt() * norm_b.sqrt();
            if denom == 0.0 || !denom.is_finite() {
                return Err(EvalError::NonFiniteFloat);
            }
            1.0 - (dot / denom)
        }
        crate::ir::VectorMetric::InnerProduct => {
            let mut dot = 0.0f64;
            for (&x, &y) in a.iter().zip(b.iter()) {
                if !x.is_finite() || !y.is_finite() {
                    return Err(EvalError::NonFiniteFloat);
                }
                dot += f64::from(x) * f64::from(y);
            }
            dot
        }
    };
    if !result.is_finite() {
        return Err(EvalError::NonFiniteFloat);
    }
    Ok(if result == 0.0 { 0.0 } else { result })
}

/// Fixed-dimension embedding vector of `N` finite `f32` coordinates (`1 <= N <= 65535`).
///
/// Negative zeros are normalized to `0.0`, and `NaN` or `±Inf` coordinates are rejected.
#[derive(Clone, Copy, Debug)]
pub struct Vector<const N: usize>([f32; N]);

impl<const N: usize> Vector<N> {
    const DIM_CHECK: () = assert!(
        N >= 1 && N <= u16::MAX as usize,
        "Vector dimension N must be in 1..=65535"
    );

    /// Validates that every coordinate is finite and normalizes `-0.0` to `0.0`.
    pub fn try_new(mut coords: [f32; N]) -> Result<Self, crate::entity::EncodeError> {
        let () = Self::DIM_CHECK;
        for c in &mut coords {
            if !c.is_finite() {
                return Err(crate::entity::EncodeError::new(
                    "vector coordinates must be finite",
                ));
            }
            if *c == 0.0 {
                *c = 0.0;
            }
        }
        Ok(Self(coords))
    }

    /// Constructs a `Vector<N>`, panicking if any coordinate is `NaN` or infinite.
    pub fn new(coords: [f32; N]) -> Self {
        Self::try_new(coords).expect("Vector coordinates must be finite")
    }

    /// Constructs a `Vector<N>` from a slice of exact length `N` with finite coordinates.
    pub fn from_slice(slice: &[f32]) -> Result<Self, crate::entity::EncodeError> {
        let arr: [f32; N] = slice.try_into().map_err(|_| {
            crate::entity::EncodeError::new(format!(
                "expected vector of dimension {N}, got {}",
                slice.len()
            ))
        })?;
        Self::try_new(arr)
    }

    /// Compile-time vector dimension as `u16`.
    pub const fn dim() -> u16 {
        let () = Self::DIM_CHECK;
        N as u16
    }

    /// Borrows the coordinates as a slice of length `N`.
    #[inline]
    pub fn as_slice(&self) -> &[f32] {
        &self.0
    }

    /// Borrows the underlying `[f32; N]` coordinate array.
    #[inline]
    pub fn as_array(&self) -> &[f32; N] {
        &self.0
    }

    /// Consumes `self` and returns the underlying `[f32; N]` coordinate array.
    #[inline]
    pub fn into_array(self) -> [f32; N] {
        self.0
    }

    /// Euclidean (L2) distance `sqrt(sum_i (a_i - b_i)^2)`.
    pub fn l2_distance(&self, other: &Self) -> Result<f64, EvalError> {
        vector_distance(crate::ir::VectorMetric::L2, &self.0, &other.0)
    }

    /// Cosine distance `1 - (a · b) / (||a|| * ||b||)`, returning `EvalError::NonFiniteFloat` on zero-norm vectors.
    pub fn cosine_distance(&self, other: &Self) -> Result<f64, EvalError> {
        vector_distance(crate::ir::VectorMetric::Cosine, &self.0, &other.0)
    }

    /// Exact inner product `sum_i (a_i * b_i)`.
    pub fn inner_product(&self, other: &Self) -> Result<f64, EvalError> {
        vector_distance(crate::ir::VectorMetric::InnerProduct, &self.0, &other.0)
    }
}

impl<const N: usize> PartialEq for Vector<N> {
    fn eq(&self, other: &Self) -> bool {
        self.0.iter().zip(other.0.iter()).all(|(&a, &b)| {
            let a = if a == 0.0 { 0.0 } else { a };
            let b = if b == 0.0 { 0.0 } else { b };
            a.to_bits() == b.to_bits()
        })
    }
}
impl<const N: usize> Eq for Vector<N> {}

impl<const N: usize> std::hash::Hash for Vector<N> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        for &c in &self.0 {
            (if c == 0.0 { 0.0f32 } else { c }).to_bits().hash(state);
        }
    }
}

impl<const N: usize> AsRef<[f32]> for Vector<N> {
    fn as_ref(&self) -> &[f32] {
        &self.0
    }
}

impl<const N: usize> TryFrom<[f32; N]> for Vector<N> {
    type Error = crate::entity::EncodeError;
    fn try_from(coords: [f32; N]) -> Result<Self, Self::Error> {
        Self::try_new(coords)
    }
}

impl<const N: usize> TryFrom<&[f32]> for Vector<N> {
    type Error = crate::entity::EncodeError;
    fn try_from(slice: &[f32]) -> Result<Self, Self::Error> {
        Self::from_slice(slice)
    }
}

impl<const N: usize> fmt::Display for Vector<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[")?;
        for (i, c) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{c}")?;
        }
        f.write_str("]")
    }
}

impl<const N: usize> ColumnType for Vector<N> {
    const VALIDATES: bool = true;
    const COL: ColType = ColType::Vector(Self::dim());
    const DOMAIN: ScalarDomain = ScalarDomain::Vector(Self::dim());

    fn to_scalar(&self) -> Scalar {
        Scalar::Vector(crate::ir::VectorData::from_slice(&self.0))
    }

    fn dup(&self) -> Self {
        *self
    }

    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        match s {
            Scalar::Vector(v) => Self::from_slice(&v).map_err(|e| DecodeError(e.0)),
            other => Err(DecodeError(format!(
                "expected a Vector<{N}> scalar, got {:?}",
                other.kind()
            ))),
        }
    }
}

impl<const N: usize> crate::entity::Field for Vector<N> {
    type Proxy = crate::capture::Val<Vector<N>>;
    fn direct_field(path: &[&str]) -> Option<crate::ir::FieldId> {
        path.is_empty().then_some(crate::ir::FieldId(0))
    }
    type Fields = crate::entity::NotNested;
    type Leaf = crate::explicit::Ex<Vector<N>>;
    type NullableProxy = crate::capture::Val<Option<Self>>;
    type NullableFields = crate::entity::NotNested;
    type NullableLeaf = crate::explicit::Ex<Option<Self>>;
    const LEAVES: usize = 1;
    fn push_columns(
        prefix: &[&'static str],
        name: &'static str,
        out: &mut Vec<crate::entity::ColumnDef>,
    ) {
        out.push(crate::entity::leaf_column::<Self>(prefix, name));
    }
    fn make_proxy_at(_: crate::capture::Probe, field_base: u16) -> crate::capture::Val<Vector<N>> {
        crate::capture::Val::field(crate::ir::FieldId(field_base))
    }
    fn fields_at(_: u16) -> crate::entity::NotNested {
        crate::entity::NotNested
    }
    fn leaf_at(a: &mut crate::ir::PlanArena, base: u16) -> crate::explicit::Ex<Vector<N>> {
        crate::explicit::Ex::new(a.intern(crate::ir::ExprNode::Field(crate::ir::FieldId(base))))
    }
    fn make_nullable_proxy_at(_: crate::capture::Probe, field_base: u16) -> Self::NullableProxy {
        crate::capture::Val::field(crate::ir::FieldId(field_base))
    }
    fn nullable_fields_at(_: u16) -> Self::NullableFields {
        crate::entity::NotNested
    }
    fn nullable_leaf_at(a: &mut crate::ir::PlanArena, base: u16) -> Self::NullableLeaf {
        crate::explicit::Ex::new(a.intern(crate::ir::ExprNode::Field(crate::ir::FieldId(base))))
    }
    #[inline]
    fn scalar_at(&self, _: usize) -> crate::ir::Scalar {
        crate::entity::ColumnType::to_scalar(self)
    }
    fn duplicate(&self) -> Self {
        *self
    }
    fn try_field_from_row(
        it: &mut dyn Iterator<Item = crate::ir::Scalar>,
    ) -> Result<Self, crate::entity::DecodeError> {
        <Self as crate::entity::FromRow>::try_from_row(it)
    }
    #[inline]
    fn scan_leaf<Root: crate::entity::Queryable, const BASE: u16>(
        _offset: usize,
    ) -> Option<crate::collections::prepared::Field<Root>> {
        None
    }
    #[inline]
    fn visit_leaf<
        Root: crate::entity::Queryable,
        V: crate::collections::prepared::ColumnVisitor<Root>,
    >(
        offset: usize,
        base: u16,
        visitor: V,
        read: impl Fn(&Root) -> &Self,
    ) -> V::Out {
        if offset == 0 {
            visitor.column(read)
        } else {
            visitor.indirect(crate::ir::FieldId(base + offset as u16))
        }
    }
}

impl<const N: usize> crate::capture::RuleOutput for Vector<N> {
    type Proxy = crate::capture::Val<Vector<N>>;
    fn from_expr(id: crate::ir::ExprId) -> crate::capture::Val<Vector<N>> {
        crate::capture::Val::new(id)
    }
}

impl<const N: usize> crate::capture::IntoScalar for Vector<N> {
    fn into_scalar(self) -> crate::ir::Scalar {
        crate::entity::ColumnType::to_scalar(&self)
    }
}

impl<const N: usize> crate::expression::Argument for Vector<N> {
    fn placeholder() -> crate::ir::Scalar {
        Scalar::Vector(crate::ir::VectorData::from_slice(&[0.0f32; N]))
    }
}

crate::entity::leaf_optional_field!(@body [<const N: usize>] Vector<N>);

impl<const N: usize> crate::collections::VecElement for Vector<N> {
    type Row = Self;
    type Borrowed<'a> = &'a Self;
    fn row(&self) -> &Self {
        self
    }
    fn as_rows(items: &[Self]) -> Option<crate::collections::prepared::Rows<'_, Self>> {
        Some(crate::collections::prepared::Rows::Values(items))
    }
}
