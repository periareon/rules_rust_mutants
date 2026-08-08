use proc_macro_shared_dep_macro::generate_shared_label;

generate_shared_label!();

pub fn doubled(value: i32) -> i32 {
    value * 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use proc_macro_shared_dep_shared::label;

    // The generated string was baked in by the exec-configuration copy of
    // `shared` when the proc-macro ran, and `label()` comes from the
    // target-configuration copy at runtime. Mutating the latter has to move
    // one side of this comparison and not the other.
    #[test]
    fn generated_label_matches_the_runtime_one() {
        assert_eq!(generated_shared_label(), label());
    }

    #[test]
    fn doubling_works() {
        assert_eq!(doubled(3), 6);
    }
}
