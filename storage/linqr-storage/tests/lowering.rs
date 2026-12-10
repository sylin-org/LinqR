//! Lowering: equivalent predicates reach one template, so they share one compiled artifact.

use linqr::prelude::*;
use linqr_fixture::*;
use linqr_storage::{lower_to_physical, ProjectionShape, TerminalDemand};

#[test]
fn canonicalizes_commuted_and_demorgan_equivalent_closures() {
    let p1 = Product::plan().query(|p| p.price >= 400 && p.category == "GPU" && p.available);
    let p2 = Product::plan().query(|p| !(!p.available || p.price <= 399 || p.category != "GPU"));
    let p3 = Product::plan().query(|p| 399 < p.price && p.available && p.category == "GPU");

    let (tpl1, binds1) = lower_to_physical(None, &p1, TerminalDemand::Rows(ProjectionShape::AllEntityColumns));
    let (tpl2, binds2) = lower_to_physical(None, &p2, TerminalDemand::Rows(ProjectionShape::AllEntityColumns));
    let (tpl3, binds3) = lower_to_physical(None, &p3, TerminalDemand::Rows(ProjectionShape::AllEntityColumns));

    // Equal templates share one cache entry and one compiled artifact in every provider.
    assert!(tpl1 == tpl2, "commuted conjunction lowers to the same template");
    assert!(tpl1 == tpl3, "mirrored comparison lowers to the same template");
    assert_eq!(binds1, binds2);
    assert_eq!(binds1, binds3);
}

