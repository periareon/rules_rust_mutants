//! Bottom of a two-hop dependency chain: leaf <- mid <- top_test.
//!
//! `top_test` does not depend on `leaf` directly, so a mutation here only
//! reaches the test if `mid` is recompiled too.

pub fn scale(x: i32) -> i32 {
    x * 2
}

/// Deliberately not exercised by any test: the negative control. A tool that
/// reports everything as caught would wrongly claim this one too.
pub fn unused_offset(x: i32) -> i32 {
    x + 41
}
