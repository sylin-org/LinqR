//! Compile-fail probes: each `ui/*.rs` must be rejected with the recorded diagnostic.

#[test]
fn compile_fail() {
    trybuild::TestCases::new().compile_fail("tests/ui/*.rs");
}
