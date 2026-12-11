//! Certifies the document provider with `linqr-conformance`.

use linqr_storage::*;
use linqr_conformance::*;
use linqr_jsondoc::*;

/// The adapter the conformance kit drives: a fresh collection per case.
#[derive(Clone)]
struct JsonDocTarget;

impl ConformanceTarget for JsonDocTarget {
    const NAME: &'static str = "linqr-jsondoc";

    fn execute_rows<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<T>, StorageError> {
        JsonDocStore::new(seed)?.exec_rows(&JsonDocCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }
    fn execute_count<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<usize, StorageError> {
        JsonDocStore::new(seed)?.exec_count(&JsonDocCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }
    fn execute_exists<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<bool, StorageError> {
        JsonDocStore::new(seed)?.exec_exists(&JsonDocCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }
}

#[test]
fn jsondoc_is_certified_and_every_mutant_wrapped_around_it_is_caught() {
    let report = certify(&JsonDocTarget).unwrap_or_else(|why| panic!("{why}"));
    let expected: Vec<_> = CapabilityTag::ALL.iter().copied().filter(|tag| !matches!(tag, CapabilityTag::CheckedSum | CapabilityTag::CountAndCheckedSum)).collect();
    assert_eq!(report.verified_capabilities.into_iter().collect::<Vec<_>>(), expected, "{:#?}", report.outcomes);
}
