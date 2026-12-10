//! The kit checked against itself: a driver that refuses everything must not be compliant.

use linqr_conformance::*;

#[test]
fn a_driver_that_rejects_everything_is_not_compliant() {
    let report = run_conformance_suite(&RejectAllDriver);
    assert!(!report.is_compliant());
    assert_eq!(report.missing_mandatory, MANDATORY_BASELINE_CAPABILITIES);
    // Refusing a value the engine cannot store is the one honest refusal the kit accepts.
    assert_eq!(report.verified_capabilities.into_iter().collect::<Vec<_>>(), [CapabilityTag::EmbeddedNulDomainGuard]);
    assert!(certify(&RejectAllDriver).is_err());
}

#[test]
fn a_total_order_is_compared_as_a_sequence_and_anything_else_as_a_bag() {
    use linqr::driver::OrderState::*;
    assert!(rows_match_by_order_state(&[1, 2, 2], &[2, 1, 2], UnorderedBag));
    assert!(rows_match_by_order_state(&[1, 2, 2], &[2, 1, 2], PartialOrder));
    assert!(!rows_match_by_order_state(&[1, 2, 2], &[2, 1, 2], TotalOrder));
    assert!(!rows_match_by_order_state(&[1, 2, 2], &[1, 1, 2], UnorderedBag));
    assert!(!rows_match_by_order_state(&[1, 2], &[1, 2, 2], UnorderedBag));
}
