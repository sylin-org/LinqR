//! Lowering: equivalent predicates reach one template, so they share one compiled artifact.

use linqr::prelude::*;
use linqr_fixture::*;
use linqr_storage::{lower_relation_to_physical, lower_to_physical, ProjectionShape, StorageRelation, TerminalDemand};
use std::cell::Cell;

#[test]
fn canonicalizes_commuted_and_demorgan_equivalent_closures() {
    let p1 = Product::plan().query(|p| p.price >= 400 && p.category == "GPU" && p.available);
    let p2 = Product::plan().query(|p| !(!p.available || p.price <= 399 || p.category != "GPU"));
    let p3 = Product::plan().query(|p| 399 < p.price && p.available && p.category == "GPU");

    let (tpl1, binds1) = lower_to_physical(None, &p1, TerminalDemand::Rows(ProjectionShape::AllEntityColumns)).unwrap();
    let (tpl2, binds2) = lower_to_physical(None, &p2, TerminalDemand::Rows(ProjectionShape::AllEntityColumns)).unwrap();
    let (tpl3, binds3) = lower_to_physical(None, &p3, TerminalDemand::Rows(ProjectionShape::AllEntityColumns)).unwrap();

    // Equal templates share one cache entry and one compiled artifact in every provider.
    assert!(tpl1 == tpl2, "commuted conjunction lowers to the same template");
    assert!(tpl1 == tpl3, "mirrored comparison lowers to the same template");
    assert_eq!(binds1, binds2);
    assert_eq!(binds1, binds3);
}


#[test]
fn invalid_capture_cannot_be_lowered_or_imported_as_scope() {
    let tick = Cell::new(0);
    let invalid = Product::plan().query(|p| {
        tick.set(tick.get() + 1);
        p.price >= tick.get() && p.discount.is_some()
    });
    let empty = Product::plan();
    let expected = EvalError::Capture(CaptureError::ReplayDrift);

    assert_eq!(lower_to_physical(None, &invalid, TerminalDemand::Count).unwrap_err(), expected);
    assert_eq!(lower_to_physical(Some(&invalid), &empty, TerminalDemand::Count).unwrap_err(), expected);
    for relation in [
        StorageRelation::from_table::<Product>((), Some(&invalid)),
        StorageRelation::from_table::<Product>((), None).with_plan(&invalid),
    ] {
        assert_eq!(lower_relation_to_physical(&relation, &empty, TerminalDemand::Count).unwrap_err(), expected);
    }
}
