//! The test `service_fixture_test` wraps.

#[test]
fn scales_by_two() {
    assert_eq!(service_lib::scale(3), 6);
}

/// `svcinit` gates on `TEST_TARGET`: with it empty it exits 0 having run
/// nothing at all, which is indistinguishable from a passing test and would
/// report every mutant as MISSED. Asserting it here means a runner that forgot
/// to synthesize the variable fails the baseline instead.
#[test]
fn the_wrapper_received_a_test_target() {
    let test_target = std::env::var("TEST_TARGET").unwrap_or_default();
    assert!(!test_target.is_empty(), "TEST_TARGET should be set");
}
