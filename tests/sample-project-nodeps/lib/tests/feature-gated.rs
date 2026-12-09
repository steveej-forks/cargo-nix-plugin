#[test]
fn feature_gated_integration_test() {
    assert!(cfg!(feature = "gated-test"));
}
