//! A crate whose dependency runs a build script.
//!
//! `serde` does, and rules_rs emits a build script's outputs as a
//! TreeArtifact. The params-writing action deliberately does not declare the
//! compile closure as an input, so expanding one there failed at execution
//! time -- which no analysis test can see, and which is why this fixture runs
//! a real campaign rather than checking a plan.
//!
//! The dependency has to be *used*, not merely declared, or it never reaches
//! the compile closure and the reproducer disappears.

use serde::Serialize;

#[derive(Serialize)]
pub struct Reading {
    pub label: String,
    pub value: i32,
}

/// Doubling, so there is something worth mutating.
pub fn doubled(value: i32) -> i32 {
    value * 2
}

pub fn reading(label: &str, value: i32) -> Reading {
    Reading {
        label: label.to_string(),
        value: doubled(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doubling_works() {
        assert_eq!(doubled(3), 6);
    }

    #[test]
    fn the_build_script_dependency_is_really_linked() {
        let json = serde_json_line(&reading("temp", 21));
        assert_eq!(json, r#"{"label":"temp","value":42}"#);
    }

    /// Serialize without pulling in `serde_json`: the point of the fixture is
    /// the build script in the closure, not the JSON.
    fn serde_json_line(reading: &Reading) -> String {
        format!(
            r#"{{"label":"{}","value":{}}}"#,
            reading.label, reading.value
        )
    }
}
