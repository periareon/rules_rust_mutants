//! A crate that only compiles under the features its Bazel target configures.
//!
//! `rust_library(crate_features = ["enabled"])` becomes `--cfg feature="enabled"`
//! on the real compile. A mutation campaign that drops it never gets past the
//! baseline, which is what the `compile_error!` below turns into a legible
//! failure rather than a wall of "unresolved import" noise.

#[cfg(not(feature = "enabled"))]
compile_error!("crate_features_example was compiled without the `enabled` feature");

#[cfg(feature = "enabled")]
pub fn double(value: i32) -> i32 {
    value * 2
}

#[cfg(all(test, feature = "enabled"))]
mod tests {
    use super::*;

    #[test]
    fn doubles() {
        assert_eq!(double(3), 6);
        assert_eq!(double(-4), -8);
    }
}
