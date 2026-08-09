//! A crate with nothing to catch a mutation.
//!
//! It compiles, and the test binary built from it exits 0 having run nothing.
//! Every mutant would therefore be scored MISSED -- which reads exactly like a
//! crate whose tests are simply poor, rather than one that has none. The runner
//! rejects the baseline instead.

pub fn add(a: i32, b: i32) -> i32 {
    a + b
}
