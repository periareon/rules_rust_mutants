//! The conventional crate layout, in a package of its own.
//!
//! The crate root is `src/lib.rs`, so the manifest directory is one level above
//! it. This is the shape the defect was reported against: a `CARGO_MANIFEST_DIR`
//! guessed from the crate root resolves `data/` as `src/data/`.
//!
//! It is also mutation-tested through a `rust_test` in a *different* package,
//! which is the case where the manifest directory cannot be recovered from the
//! label `rust_mutation_test` was pointed at: rules_rust gives the wrapping test
//! the library's manifest directory, not its own package.

const MESSAGE: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/data/message.txt"));

pub fn greeting() -> &'static str {
    MESSAGE.trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greets() {
        assert_eq!(greeting(), "hello from a package of its own");
    }
}
