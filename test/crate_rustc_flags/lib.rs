//! A crate whose own `rustc_flags` are load-bearing.
//!
//! `rust_mutation_test` has a `rustc_flags` attribute of its own, which is
//! additive. It must not *replace* the flags the crate under test configures,
//! or the baseline compiles under a different configuration than the real
//! build does.

#[cfg(not(mutation_crate_flag))]
compile_error!("crate_rustc_flags_example was compiled without the crate's own `rustc_flags`");

pub fn triple(value: i32) -> i32 {
    value * 3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triples() {
        assert_eq!(triple(3), 9);
        assert_eq!(triple(-4), -12);
    }
}
