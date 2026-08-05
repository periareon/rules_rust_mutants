//! The same crate exercised through `test_targets`, so the multi-node rebuild
//! path has to get `CARGO_MANIFEST_DIR` right as well.

#[test]
fn greeting_comes_from_the_packaged_file() {
    assert_eq!(
        manifest_dir_lib::greeting(),
        "hello from the package directory"
    );
}
