//! A crate that resolves a compile-time include through `CARGO_MANIFEST_DIR`.
//!
//! rules_rust sets `CARGO_MANIFEST_DIR` to the crate's *package* directory, not
//! to the directory holding the crate root. Macros that join a package-relative
//! path onto it -- `rust_embed`'s `#[folder = "src/pages/"]` is the common one --
//! only find their files when the mutation runner reproduces that value.
//!
//! The crate root here is `manifest_dir/lib.rs` inside package `test`, so a
//! runner that guessed the crate root's own directory would look for
//! `test/manifest_dir/manifest_dir/data/` and find nothing.

const MESSAGE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/manifest_dir/data/message.txt"
));

pub fn greeting() -> &'static str {
    MESSAGE.trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greets() {
        assert_eq!(greeting(), "hello from the package directory");
    }
}
