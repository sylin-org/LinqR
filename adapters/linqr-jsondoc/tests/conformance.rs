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
    fn execute_aggregate<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<Scalar>, StorageError> {
        JsonDocStore::new(seed)?.exec_aggregate(&JsonDocCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }
    fn execute_projected<T: TckEntity>(&self, seed: &[T], tpl: &PhysicalTemplate, params: &[Scalar]) -> Result<Vec<Vec<Scalar>>, StorageError> {
        JsonDocStore::new(seed)?.exec_projected(&JsonDocCompiler::compile(tpl).map_err(StorageError::unsupported)?, params)
    }
}

#[test]
fn jsondoc_is_certified_and_every_mutant_wrapped_around_it_is_caught() {
    let report = certify(&JsonDocTarget).unwrap_or_else(|why| panic!("{why}"));
    let expected: Vec<_> = CapabilityTag::ALL.to_vec();
    assert_eq!(report.verified_capabilities.into_iter().collect::<Vec<_>>(), expected, "{:#?}", report.outcomes);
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
