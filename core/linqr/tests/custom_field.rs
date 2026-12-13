//! Custom proxy comparisons accept dollars while the column stores cents.
use linqr::capture::Val;
use linqr::entity::{self, ColType, ColumnDef, ColumnType, Field, NotNested};
use linqr::expression::{Cap, Ex, Operand, OrdSem};
use linqr::ir::{ExprId, ExprNode, FieldId, LogicalPlan, PlanArena};
use linqr::prelude::*;
use std::rc::Rc;
struct Money(Rc<i64>);
impl ColumnType for Money {
    const COL: ColType = ColType::I64;
    fn to_scalar(&self) -> Scalar {
        if *self.0 == i64::MIN {
            Scalar::Invalid(linqr::entity::EncodeError::new("money is out of domain"))
        } else {
            Scalar::I64(*self.0)
        }
    }
    fn from_scalar(s: Scalar) -> Self {
        Self::try_from_scalar(s).unwrap()
    }
    fn try_from_scalar(s: Scalar) -> Result<Self, entity::DecodeError> {
        match s {
            Scalar::I64(n) if n >= 0 => Ok(Self(Rc::new(n))),
            _ => Err(entity::DecodeError::new("expected a nonnegative amount")),
        }
    }
    fn dup(&self) -> Self {
        Self(self.0.clone())
    }
}
#[derive(Clone, Copy)]
struct MoneyProxy(Val<i64>);
impl PartialEq<i64> for MoneyProxy {
    fn eq(&self, k: &i64) -> bool {
        self.0 == *k * 100
    }
}
impl PartialOrd<i64> for MoneyProxy {
    fn partial_cmp(&self, k: &i64) -> Option<std::cmp::Ordering> {
        self.0.partial_cmp(&(*k * 100))
    }
}
impl OrdSem for Money {}
impl Operand<Money> for Cap<'_, i64> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Money> {
        Ex::new(a.bind_param(Scalar::I64(*self.0 * 100)))
    }
}
impl Field for Money {
    type Proxy = MoneyProxy;
    type Fields = NotNested;
    type Leaf = Ex<Money>;
    const LEAVES: usize = 1;
    fn push_columns(prefix: &[&'static str], name: &'static str, out: &mut Vec<ColumnDef>) {
        out.push(entity::leaf_column::<Self>(prefix, name));
    }
    fn make_proxy_at(a: &mut PlanArena, _: linqr::capture::Probe, f: u16) -> Self::Proxy {
        MoneyProxy(Val::new(a.intern(ExprNode::Field(FieldId(f)))))
    }
    fn inert_proxy() -> Self::Proxy {
        MoneyProxy(Val::new(ExprId(0)))
    }
    fn fields_at(_: u16) -> Self::Fields {
        NotNested
    }
    fn leaf_at(a: &mut PlanArena, b: u16) -> Self::Leaf {
        Ex::new(a.intern(ExprNode::Field(FieldId(b))))
    }
    fn scalar_at(&self, _: usize) -> Scalar {
        self.to_scalar()
    }
    fn duplicate(&self) -> Self {
        self.dup()
    }
    type NullableProxy = Val<Option<Money>>;
    type NullableFields = NotNested;
    type NullableLeaf = Ex<Option<Money>>;
    fn make_nullable_proxy_at(_: &mut PlanArena, _: linqr::capture::Probe, f: u16) -> Self::NullableProxy {
        Val::field(FieldId(f))
    }
    fn inert_nullable_proxy() -> Self::NullableProxy {
        Val::new(ExprId(0))
    }
    fn nullable_fields_at(_: u16) -> Self::NullableFields {
        NotNested
    }
    fn nullable_leaf_at(a: &mut PlanArena, b: u16) -> Self::NullableLeaf {
        Ex::new(a.intern(ExprNode::Field(FieldId(b))))
    }
    fn try_field_from_row(it: &mut dyn Iterator<Item = Scalar>) -> Result<Self, entity::DecodeError> {
        <Self as linqr::entity::FromRow>::try_from_row(it)
    }
}
#[derive(Queryable)]
struct Item {
    cents: Money,
    code: i64,
}
fn assert_send_sync<T: Send + Sync>() {}

fn attributed(rows: &Vec<Item>, dollars: i64) -> usize {
    rows.query(q!(|r| r.cents >= dollars)).count().run().unwrap()
}

// A custom filter may interpret a returned value as a predicate.
impl linqr::query::IntoFilter<Item> for Val<i64> {
    fn lower<F: Fn(&ItemProxy) -> Self>(a: &mut PlanArena, f: F) -> ExprId {
        linqr::capture::capture_predicate::<Item, _>(a, |r| f(r) >= 5)
    }
}

fn custom_flag(rows: &Vec<Item>) -> usize {
    rows.query(|r| r.code).count().run().unwrap()
}

#[test]
fn attributed_comparisons_preserve_domain_units_and_custom_filters() {
    let rows = vec![
        Item {
            cents: Money(Rc::new(450)),
            code: 3,
        },
        Item {
            cents: Money(Rc::new(650)),
            code: 7,
        },
    ];
    let dollars = 5i64;
    assert_eq!(rows.query(|r| r.cents >= dollars).count().run().unwrap(), 1);
    assert_eq!(rows.query(q!(|r| r.cents >= dollars)).count().run().unwrap(), 1);
    assert_eq!(attributed(&rows, dollars), 1);
    assert_eq!(custom_flag(&rows), 1);

    // A flat tuple still exposes its ordinary primitive column as a direct comparison.
    use linqr::entity::QProxy;
    type Pair = <(Money, i64) as Queryable>::Proxy;
    assert_eq!(Pair::direct_integer_field(&["0"]), None);
    assert_eq!(Pair::direct_integer_field(&["1"]), Some(FieldId(1)));
    let pairs = vec![(Money(Rc::new(450)), 1i64), (Money(Rc::new(650)), 2)];
    assert_eq!(pairs.query(q!(|r| r.0 >= dollars)).count().run().unwrap(), 1);
}

#[test]
fn a_saved_plan_can_cross_threads_independently_of_its_entity() {
    assert_send_sync::<Plan<Item>>();
    assert_send_sync::<LogicalPlan<Item>>();
    let saved = Item::plan().query(q!(|r| r.code >= 4i64));
    let from_thread = std::thread::spawn(move || saved.stages().len())
        .join()
        .unwrap();
    assert_eq!(from_thread, 1);
}

#[test]
fn a_custom_scalar_column_reports_encoding_failures_in_predicates_and_sorts() {
    let rows = vec![Item {
        cents: Money(Rc::new(i64::MIN)),
        code: 1,
    }];
    let dollars = 5i64;
    assert!(matches!(
        rows.query(|r| r.cents >= dollars).exists().run(),
        Err(EvalError::InvalidValue(_))
    ));
    assert!(matches!(
        rows.as_slice().query(q!(|r| r.cents >= dollars)).count().run(),
        Err(EvalError::InvalidValue(_))
    ));
    assert!(matches!(
        rows.order_by(q!(|r| r.cents)).count().run(),
        Err(EvalError::InvalidValue(_))
    ));

    let projected = || rows.select(q!(|r| r.cents));
    assert!(matches!(projected().count().run(), Err(EvalError::InvalidValue(_))));
    assert!(matches!(projected().exists().run(), Err(EvalError::InvalidValue(_))));
    assert_eq!(rows.take(0).select(q!(|r| r.cents)).count().run(), Ok(0));
    let pairs = vec![(Money(Rc::new(i64::MIN)), 1i64)];
    assert!(matches!(
        pairs.query(q!(|r| r.0 >= dollars)).exists().run(),
        Err(EvalError::InvalidValue(_))
    ));
}

#[test]
fn projection_materialization_propagates_decode_errors() {
    let rows = vec![
        Item { cents: Money(Rc::new(25)), code: 1 },
        Item { cents: Money(Rc::new(-1)), code: 2 },
    ];
    let projection = Item::plan().select(q!(|r| r.cents));
    assert_eq!(*rows.apply(&projection).one().run().unwrap().unwrap().0, 25);
    assert!(matches!(
        rows.apply(&projection).all().run(),
        Err(EvalError::Decode(_))
    ));
    assert!(matches!(
        rows.apply(&projection)
            .rows()
            .try_for_each_sync(|_| Ok::<_, EvalError>(())),
        Err(linqr::PageError::Source(EvalError::Decode(_)))
    ));
}
