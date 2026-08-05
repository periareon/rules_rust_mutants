//! A crate whose tests do not go through libtest.
//!
//! `use_libtest_harness = False` on the wrapping `rust_test` means rules_rust
//! compiles it with `--cfg test` and the crate supplies its own `main`. A
//! mutation campaign that assumed `--test` would build a libtest binary that
//! finds no `#[test]` functions, exit 0 having run nothing, and score every
//! mutant MISSED.

pub fn scale(value: i32) -> i32 {
    value * 4
}

#[cfg(test)]
fn main() {
    // A hand-rolled harness: no `#[test]`, no libtest, and a non-zero exit on
    // failure is the whole contract.
    assert_eq!(scale(3), 12);
    assert_eq!(scale(-2), -8);
    println!("custom harness: 2 checks passed");
}
