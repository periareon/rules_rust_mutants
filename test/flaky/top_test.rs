//! Fails the first time it is executed in a campaign, and passes thereafter.
//!
//! The marker sits beside the staged runfiles root, which is created once per
//! campaign, while `TEST_TMPDIR` and friends are fresh for every run. So the
//! very first execution -- the baseline's -- fails, and `confirm_caught_runs`
//! has to re-run it and believe the second answer. Without that, the campaign
//! would die reporting a broken baseline.

use std::path::PathBuf;

fn marker() -> PathBuf {
    let runfiles = std::env::var("RUNFILES_DIR").expect("RUNFILES_DIR should be set");
    PathBuf::from(runfiles)
        .parent()
        .expect("the staged runfiles root has a parent")
        .join("flaky_marker")
}

#[test]
fn flakes_exactly_once_per_campaign() {
    let marker = marker();
    if !marker.exists() {
        std::fs::write(&marker, b"seen").expect("the marker should be writable");
        panic!("simulated flake on the first run of this campaign");
    }
}

#[test]
fn scales_by_two() {
    assert_eq!(flaky_lib::scale(3), 6);
}
