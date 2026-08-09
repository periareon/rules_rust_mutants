//! Reads what `rust_mutation_test(env = ...)` set, at test time.
//!
//! Two variables, because they arrive by different routes: one is a literal,
//! the other a `$(rootpaths)` the rule expands against `crate`. A third is
//! inherited from the invoking environment via `env_inherit`, which is the one
//! thing the campaign's otherwise scrubbed environment lets through.

fn increment(x: i32) -> i32 {
    x + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_env_is_visible() {
        assert_eq!(
            std::env::var("MUTATION_ENV_LITERAL").as_deref(),
            Ok("set-by-attr")
        );
    }

    #[test]
    fn location_is_expanded() {
        let paths =
            std::env::var("MUTATION_ENV_LOCATION").expect("MUTATION_ENV_LOCATION should be set");
        assert!(
            paths.contains("env_example"),
            "expected expanded rootpaths naming the crate, got {paths}"
        );
    }

    #[test]
    fn inherited_env_is_visible() {
        assert_eq!(
            std::env::var("MUTATION_ENV_INHERITED").as_deref(),
            Ok("from-the-outside")
        );
    }

    #[test]
    fn basic_logic_still_runs() {
        assert_eq!(increment(1), 2);
    }
}
