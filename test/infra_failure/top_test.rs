//! Stands in for a test harness that fell over.
//!
//! `127` is the shell's "command not found" and is one of the exit codes the
//! runner treats as a broken harness. The point is that this must *not* be
//! scored as a caught mutant: the tests never ran, so they said nothing about
//! whether the mutation would have been noticed.

#[test]
fn the_harness_falls_over_before_testing_anything() {
    assert_eq!(infra_failure_lib::scale(3), 6);
    std::process::exit(127);
}
