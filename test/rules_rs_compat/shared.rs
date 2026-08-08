//! A plain library that the proc-macro and its user both depend on.
//!
//! The proc-macro pulls it into the exec configuration and the mutated crate
//! pulls it into the target configuration, so the same label reaches the plan
//! twice with two different artifacts and one runfiles path.

pub fn label() -> &'static str {
    "shared"
}
