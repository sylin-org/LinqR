//! Certifies the JSON document provider with `linqr-conformance` (all 34/34 capabilities + all 11 mutants)
//! and exercises `JsonDocDatabase` multi-collection joins, semi-joins, and `Decimal` rollups.

use linqr::prelude::*;
use linqr::Decimal;
use linqr_conformance::fixture::{LedgerLine, LedgerOrder, Tier};
use linqr_conformance::*;
use linqr_jsondoc::*;
use linqr_storage::*;

/// The adapter the conformance kit drives: fresh collections per case.
#[derive(Clone)]
struct JsonDocTarget;

impl ConformanceTarget for JsonDocTarget {
    const NAME: &'static str = "linqr-jsondoc";

    fn execute_rows<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<T>, StorageError> {
        JsonDocStore::new(seed)?
            .exec_rows(&JsonDocCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }

    fn execute_count<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<usize, StorageError> {
        JsonDocStore::new(seed)?
            .exec_count(&JsonDocCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }

    fn execute_exists<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<bool, StorageError> {
        JsonDocStore::new(seed)?
            .exec_exists(&JsonDocCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }

    fn execute_aggregate<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Scalar>, StorageError> {
        JsonDocStore::new(seed)?
            .exec_aggregate(&JsonDocCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }

    fn execute_projected<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        JsonDocStore::new(seed)?
            .exec_projected(&JsonDocCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }

    fn execute_multi_projected<L: TckEntity, R: TckEntity>(
        &self,
        left_seed: &[L],
        right_seed: &[R],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let art = JsonDocCompiler::compile(tpl).map_err(StorageError::unsupported)?;
        let left = JsonDocStore::new(left_seed)?;
        let right = JsonDocStore::new(right_seed)?;
        let slots = relation_slot_count(tpl);
        let mut rels = Vec::with_capacity(slots);
        rels.push(left.docs());
        for _ in 1..slots {
            rels.push(right.docs());
        }
        exec_multi_projected::<L>(&art, &rels, params)
    }
}

#[test]
fn jsondoc_is_certified_and_every_mutant_wrapped_around_it_is_caught() {
    let report = certify(&JsonDocTarget).unwrap_or_else(|why| panic!("{why}"));
    let expected: Vec<_> = CapabilityTag::ALL.to_vec();
    assert_eq!(expected.len(), 34);
    assert_eq!(
        report.verified_capabilities.into_iter().collect::<Vec<_>>(),
        expected,
        "{:#?}",
        report.outcomes
    );
}

#[test]
fn out_of_domain_documents_return_engine_error_instead_of_panicking() {
    #[derive(linqr::Queryable, Debug)]
    struct NarrowDoc {
        tiny: i8,
        grade: char,
    }

    for bad in [
        serde_json::json!({ "tiny": 300, "grade": "A" }),
        serde_json::json!({ "tiny": 12, "grade": "AB" }),
        serde_json::json!({ "grade": "A" }),
    ] {
        let err = from_document::<NarrowDoc>(&bad).unwrap_err();
        assert!(matches!(err, StorageError::Engine(_)), "{err:?}");
        assert!(err.reason::<linqr::DecodeError>().is_some(), "{err:?}");
    }
}

#[test]
fn jsondoc_database_supports_joins_semi_joins_and_refuses_cross_database_joins() -> Result<(), StorageError> {
    let dec = |s: &str| s.parse::<Decimal>().unwrap();
    let orders_seed = vec![
        LedgerOrder {
            id: 1,
            tenant_id: 7,
            region: "NA".into(),
            customer: "Acme".into(),
            tier: Tier::Vip,
            tax_rate: dec("0.08"),
            credit: None,
        },
        LedgerOrder {
            id: 2,
            tenant_id: 7,
            region: "NA".into(),
            customer: "Beta".into(),
            tier: Tier::Standard,
            tax_rate: dec("0.08"),
            credit: Some(dec("5.00")),
        },
        LedgerOrder {
            id: 3,
            tenant_id: 9,
            region: "EU".into(),
            customer: "Other".into(),
            tier: Tier::Vip,
            tax_rate: dec("0.20"),
            credit: None,
        },
    ];
    let lines_seed = vec![
        LedgerLine {
            id: 10,
            order_id: 1,
            line_no: 1,
            sku: "GPU-1".into(),
            qty: dec("2"),
            unit_price: dec("199.95"),
            rebate: None,
        },
        LedgerLine {
            id: 11,
            order_id: 1,
            line_no: 2,
            sku: "NIC-1".into(),
            qty: dec("1"),
            unit_price: dec("50.10"),
            rebate: None,
        },
        LedgerLine {
            id: 12,
            order_id: 3,
            line_no: 1,
            sku: "GPU-1".into(),
            qty: dec("10"),
            unit_price: dec("199.95"),
            rebate: None,
        },
    ];

    let db = JsonDocDatabase::new();
    let orders = db.insert("orders", &orders_seed)?;
    let lines = db.insert("lines", &lines_seed)?;
    let tenant = orders.scoped(|o| o.tenant_id == 7);

    // Semi-joins `.with` and `.without`
    let with_ids: Vec<u64> = tenant
        .with(lines.on(|o, l| o.id == l.order_id))
        .order_by(|o| o.id)
        .select(|o| o.id)
        .to_vec()?;
    assert_eq!(with_ids, [1]);

    let without_ids: Vec<u64> = tenant
        .without(lines.on(|o, l| o.id == l.order_id))
        .order_by(|o| o.id)
        .select(|o| o.id)
        .to_vec()?;
    assert_eq!(without_ids, [2]);

    // Joined `.sum`, `.count`, `.exists`, and `.select(..).group_by(..)`
    let sum: Decimal = tenant
        .join(lines.on(|o, l| o.id == l.order_id))
        .sum(|_, l| l.unit_price * l.qty)?;
    assert_eq!(sum, dec("450"));

    assert_eq!(
        tenant
            .join(lines.on(|o, l| o.id == l.order_id))
            .count()?,
        2
    );
    assert!(tenant
        .join(lines.on(|o, l| o.id == l.order_id))
        .exists()?);

    let rollup: Vec<(String, u64, Decimal)> = tenant
        .join(lines.on(|o, l| o.id == l.order_id))
        .select(|o, l| (o.region.clone(), l.unit_price * l.qty))
        .group_by(|r| r.0.clone())
        .select(|g| (g.key, g.count(), g.sum(|r| r.1)))
        .order_by(|g| g.0.clone())
        .to_vec()?;
    assert_eq!(rollup, vec![("NA".to_owned(), 2, dec("450"))]);

    // Cross-database join is refused cleanly.
    let other_db = JsonDocDatabase::new();
    let other_lines = other_db.insert("lines", &lines_seed)?;
    let err = tenant
        .join(other_lines.on(|o, l| o.id == l.order_id))
        .count()
        .unwrap_err();
    assert!(matches!(err, StorageError::Unsupported(_)), "{err:?}");
    assert_eq!(
        err.reason::<JsonDocRefusal>(),
        Some(&JsonDocRefusal::DifferentDatabase)
    );
    Ok(())
}
