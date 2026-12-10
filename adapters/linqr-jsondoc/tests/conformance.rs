//! Certifies the document provider with `linqr-conformance`.

use linqr::driver::*;
use linqr_conformance::*;
use linqr_jsondoc::*;

/// The adapter the conformance kit drives: a fresh collection per case.
#[derive(Clone)]
struct JsonDocTarget;

impl ConformanceTarget for JsonDocTarget {
    const NAME: &'static str = "linqr-jsondoc";

    fn execute_rows<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<T>, DriverError> {
        JsonDocStore::new(seed)?.exec_rows(&JsonDocCompiler::compile(tpl)?, params)
    }
    fn execute_count<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<usize, DriverError> {
        JsonDocStore::new(seed)?.exec_count(&JsonDocCompiler::compile(tpl)?, params)
    }
    fn execute_exists<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<bool, DriverError> {
        JsonDocStore::new(seed)?.exec_exists(&JsonDocCompiler::compile(tpl)?, params)
    }
}

#[test]
fn jsondoc_is_certified_and_every_mutant_wrapped_around_it_is_caught() {
    let report = certify(&JsonDocTarget).unwrap_or_else(|why| panic!("{why}"));
    assert_eq!(report.verified_capabilities.len(), CapabilityTag::ALL.len(), "{:#?}", report.outcomes);
}
