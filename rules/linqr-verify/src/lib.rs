//! Compare LinqR filters and find rows that distinguish them without opening a source.
//!
//! Direct boolean and integer columns (including nullable columns), comparison with
//! literals, null tests and boolean combinations partition each domain into a
//! finite set of constant-truth intervals. Test representatives with LinqR's own
//! evaluator. Unsupported nodes and excessive products give an explicit Unknown.
//! Witnesses describe the referenced columns. Cross-column application invariants
//! are outside this model. Witness values can be sensitive.
use linqr::collections::prepared::ColumnVisitor;
use linqr::ir::{eval_fields, ExprId, ExprNode as N, FieldId, LogicalStage, PlanArena};
use linqr::prelude::*;
use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet};

/// Values keyed by column path, in schema order.
#[derive(Debug, PartialEq, Eq)]
pub struct Witness(pub Vec<(Vec<&'static str>, Scalar)>);

#[derive(Debug, PartialEq, Eq)]
pub enum Satisfiability {
    Satisfiable(Witness),
    Unsatisfiable,
    Unknown,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Proof {
    Proven,
    Counterexample(Witness),
    Unknown,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Comparison {
    /// Accepted by the new filter only.
    pub added: Satisfiability,
    /// Accepted by the original filter only.
    pub removed: Satisfiability,
}

pub trait Verify {
    fn is_satisfiable(&self) -> Satisfiability;
    fn is_subset_of(&self, other: &Self) -> Proof;
    fn is_disjoint(&self, other: &Self) -> Proof;
    fn compare(&self, new: &Self) -> Comparison;
}

impl Satisfiability {
    fn absence(self) -> Proof {
        match self {
            Self::Unsatisfiable => Proof::Proven,
            Self::Satisfiable(w) => Proof::Counterexample(w),
            Self::Unknown => Proof::Unknown,
        }
    }
}

impl<T: Queryable> Verify for Filter<T> {
    fn is_satisfiable(&self) -> Satisfiability {
        search(self, &Filter::empty(), |a, _| a)
    }
    fn is_subset_of(&self, other: &Self) -> Proof {
        search(self, other, |a, b| a && !b).absence()
    }
    fn is_disjoint(&self, other: &Self) -> Proof {
        search(self, other, |a, b| a && b).absence()
    }
    fn compare(&self, new: &Self) -> Comparison {
        Comparison {
            added: search(self, new, |a, b| b && !a),
            removed: search(self, new, |a, b| a && !b),
        }
    }
}

type Cuts = BTreeMap<FieldId, BTreeSet<Scalar>>;

// Fail closed on expressions whose truth can change between two representatives.
fn collect(a: &PlanArena, id: ExprId, cuts: &mut Cuts) -> Option<()> {
    match a.node(id) {
        N::ConstBool(_) | N::Param(_) => (),
        N::Field(f) => {
            cuts.entry(*f).or_default();
        }
        N::Not(e) | N::IsNull(e) | N::IsNotNull(e) => collect(a, *e, cuts)?,
        N::And(es) | N::Or(es) => {
            for e in es {
                collect(a, *e, cuts)?;
            }
        }
        N::Cmp(_, x, y) | N::EqNullable(x, y) | N::NeNullable(x, y) => {
            let (f, p) = match (a.node(*x), a.node(*y)) {
                (N::Field(f), N::Param(p)) | (N::Param(p), N::Field(f)) => (*f, *p),
                _ => return None,
            };
            cuts.entry(f)
                .or_default()
                .insert(a.params[p.0 as usize].clone());
        }
        _ => return None,
    }
    Some(())
}

struct Representatives(BTreeSet<Scalar>);
impl<T: Queryable> ColumnVisitor<T> for Representatives {
    type Out = Option<Vec<Scalar>>;
    fn indirect(self, _: FieldId) -> Self::Out {
        None
    }

    fn column<C: ColumnType>(self, _: impl Fn(&T) -> &C) -> Self::Out {
        // Narrow Rust integers share the I64 scalar. Intersect the partition
        // with the actual column type, including its two endpoints.
        fn supports<C: 'static, V: 'static>() -> bool {
            TypeId::of::<C>() == TypeId::of::<V>() || TypeId::of::<C>() == TypeId::of::<Option<V>>()
        }
        let mut values = BTreeSet::new();
        if C::NULLABLE {
            values.insert(Scalar::Null);
        }
        if supports::<C, bool>() {
            values.extend([Scalar::Bool(false), Scalar::Bool(true)]);
        } else {
            if !(supports::<C, i8>()
                || supports::<C, i16>()
                || supports::<C, i32>()
                || supports::<C, i64>()
                || supports::<C, u8>()
                || supports::<C, u16>()
                || supports::<C, u32>()
                || supports::<C, u64>())
            {
                return None;
            }
            let unsigned = supports::<C, u64>();
            values.insert(if unsigned {
                Scalar::U64(0)
            } else {
                Scalar::I64(0)
            });
            for value in self.0 {
                let n = match value {
                    Scalar::Null => continue,
                    Scalar::I64(n) if !unsigned => i128::from(n),
                    Scalar::U64(n) if unsigned => i128::from(n),
                    _ => return None,
                };
                for v in [n - 1, n, n + 1] {
                    let s = if unsigned {
                        u64::try_from(v).ok().map(Scalar::U64)
                    } else {
                        i64::try_from(v).ok().map(Scalar::I64)
                    };
                    if let Some(v) = s.filter(|s| C::try_from_scalar(s.clone()).is_ok()) {
                        values.insert(v);
                    }
                }
            }
        }
        Some(values.into_iter().collect())
    }
}

fn search<T: Queryable>(
    a: &Filter<T>,
    b: &Filter<T>,
    test: fn(bool, bool) -> bool,
) -> Satisfiability {
    use Satisfiability::*;
    let mut cuts = Cuts::new();
    for p in [a, b] {
        if p.validate().is_err() {
            return Unknown;
        }
        for stage in p.stages() {
            let LogicalStage::Filter(e) = stage else {
                return Unknown;
            };
            if collect(p.arena(), *e, &mut cuts).is_none() {
                return Unknown;
            }
        }
    }
    let mut axes = Vec::new();
    let mut size = 1;
    for (id, cuts) in cuts {
        let Some(values) = T::visit_column(id, Representatives(cuts)) else {
            return Unknown;
        };
        if values.len() > 65536 / size {
            return Unknown;
        }
        size *= values.len();
        axes.push((id, values));
    }
    let mut row = vec![Scalar::Null; T::schema().columns.len()];
    for index in 0..size {
        let mut cursor = index;
        for (id, values) in &axes {
            row[id.0 as usize] = values[cursor % values.len()].clone();
            cursor /= values.len();
        }
        let evaluate = |p: &Filter<T>| -> Option<bool> {
            let a = p.arena();
            for stage in p.stages() {
                let LogicalStage::Filter(e) = stage else {
                    return None;
                };
                match eval_fields(&a.nodes, &a.params, *e, &|f| row[f.0 as usize].clone()).ok()? {
                    Scalar::Bool(true) => (),
                    Scalar::Bool(false) | Scalar::Null => return Some(false),
                    _ => return None,
                }
            }
            Some(true)
        };
        let (Some(x), Some(y)) = (evaluate(a), evaluate(b)) else {
            return Unknown;
        };
        if test(x, y) {
            let fields = axes
                .iter()
                .map(|(f, _)| {
                    let i = f.0 as usize;
                    (T::schema().columns[i].path.clone(), row[i].clone())
                })
                .collect();
            return Satisfiable(Witness(fields));
        }
    }
    Unsatisfiable
}
