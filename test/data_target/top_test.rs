//! Reads its expectation from a runfile through `$TEST_SRCDIR`.
//!
//! Deliberately string-joined rather than resolved with a runfiles library: a
//! rewritten manifest alone would not cover this path, so it is the one worth
//! testing. If the staged runfiles directory were missing or still pointed at
//! the original tree, this would read the wrong file -- or fail outright, and
//! a failing baseline is how that surfaces.

use std::path::PathBuf;

fn expected() -> i32 {
    let srcdir = std::env::var("TEST_SRCDIR").expect("TEST_SRCDIR should be set");
    let workspace = std::env::var("TEST_WORKSPACE").expect("TEST_WORKSPACE should be set");
    let path = PathBuf::from(srcdir)
        .join(workspace)
        .join("test/data_target/expected.txt");
    std::fs::read_to_string(path)
        .expect("data file should be readable")
        .trim()
        .parse()
        .expect("data file should hold an integer")
}

#[test]
fn scales_by_the_expected_factor() {
    assert_eq!(data_target_lib::scale(3), expected());
}
