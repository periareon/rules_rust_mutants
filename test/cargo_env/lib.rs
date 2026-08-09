//! Package metadata rules_rust derives from the crate's *own* rule attributes.
//!
//! `CARGO_PKG_NAME` comes from the target's name, `CARGO_PKG_VERSION` from its
//! `version`, and one `CARGO_BIN_EXE_*` per binary in its `data`. A mutation
//! campaign that substitutes its own attributes here compiles a crate that
//! believes it is called something else -- and, for `CARGO_BIN_EXE_*`, does not
//! compile at all.

/// `env!` is a compile error when the variable is absent, so this constant is
/// the check that `data` reached argument construction.
pub const HELPER: &str = env!("CARGO_BIN_EXE_cargo_env_helper");

pub fn describe() -> String {
    format!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_the_crate_rather_than_the_mutation_target() {
        assert_eq!(describe(), "cargo_env_example 4.5.6");
    }

    #[test]
    fn the_helper_binary_is_named() {
        assert!(HELPER.ends_with("cargo_env_helper"), "{HELPER}");
    }
}
