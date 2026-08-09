//! Library under mutation, exercised only by a separate `rust_test` whose
//! expected value lives in a `data` file that only that target carries.

pub fn scale(x: i32) -> i32 {
    x * 2
}
