//! Crate under mutation, reached only through a wrapped test binary.
//!
//! `service_lib <- service_inner_test <- service_fixture_test`, where the last
//! is a `service_test`: not a Rust rule at all, and not something the runner
//! can rebuild. It has to be executed as-is with the rebuilt inner binary
//! substituted underneath it.

pub fn scale(x: i32) -> i32 {
    x * 2
}
