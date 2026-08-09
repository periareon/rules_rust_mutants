//! Integration test at the top of the chain. Note it depends on `mid` only.

#[test]
fn scales_then_adds() {
    assert_eq!(chain_mid::scale_and_add(3, 1), 7);
}
