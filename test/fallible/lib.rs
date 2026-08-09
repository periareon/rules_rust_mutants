//! Fixture with a fallible function, for `error_values`.
//!
//! Without `error_values`, cargo-mutants only generates `Ok(..)` replacements
//! here, so the error path is never mutated and never tested.

pub fn parse(s: &str) -> Result<i32, String> {
    s.parse::<i32>().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_an_integer() {
        assert_eq!(parse("7"), Ok(7));
    }
}
