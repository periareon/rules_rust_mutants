//! The rebuild plan emitted by `_emit_plan` in `mutation_test.bzl`.
//!
//! Mutating a crate changes its ABI, so a test target that sits two hops above
//! it only sees the mutation if every crate in between is recompiled as well.
//! The plan is that recompilation order, plus everything needed to reproduce
//! each node's rustc invocation, plus the test targets to run afterwards.
//!
//! Deserialization is hand-written because the runner does not depend on
//! `serde`'s derive macros; the same is true of `mutants_json.rs`. Every field
//! is required: a plan the runner only half understands would silently rebuild
//! the wrong thing and score mutants MISSED, so a missing field is an error
//! rather than a default.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::Value;

/// One crate to recompile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// Identity: the configured output path. A proc-macro reachable in both
    /// the exec and target configurations is two nodes with one label.
    pub key: String,
    pub label: String,
    pub crate_name: String,
    pub crate_type: String,
    pub is_test: bool,
    /// The artifact path as it appears in a dependent's `--extern=`.
    pub output_path: String,
    pub output_basename: String,
    /// Directory of `output_path`, which needs an overlay.
    pub output_dir: String,
    /// Where a runfiles lookup finds this artifact.
    pub output_rlocation_path: String,
    /// Substituted for the crate-root placeholder in this node's params.
    pub crate_root_path: String,
    /// This node's `CARGO_MANIFEST_DIR`, workspace-relative: the crate's
    /// package directory, which is not in general the crate root's own
    /// directory. Empty for a crate in the root package.
    pub manifest_dir: String,
    pub direct_dep_keys: Vec<String>,
    pub params_path: String,
    pub inputs_path: String,
    pub rustc_env_path: String,
    pub rustc_env_files_path: String,
}

/// One test target to run against each mutant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// Canonical label, for reporting.
    pub label: String,
    /// The label as Bazel's own `TEST_TARGET` spells it.
    pub test_target: String,
    /// Cwd-relative executable path, which is how it can be matched against a
    /// node's `output_path`.
    pub executable_path: String,
    /// Where the staged runfiles tree holds the executable. This is what runs:
    /// for a wrapper, the wrapper itself is untouched and the inner binary is
    /// substituted underneath it.
    pub executable_rlocation_path: String,
    /// `RunEnvironmentInfo.environment`, merged last into the child env.
    pub env: BTreeMap<String, String>,
    /// `RunEnvironmentInfo.inherited_environment`: names to copy from this
    /// process's own environment.
    pub inherited_env: Vec<String>,
}

/// The whole plan.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Plan {
    pub mutated_key: String,
    /// Topologically ordered: dependencies before dependents.
    pub rebuild_order: Vec<Node>,
    /// Directories that need a symlink overlay, because `-Ldependency=` is
    /// repointed at the overlay rather than having it prepended.
    pub overlay_dirs: Vec<String>,
    pub runs: Vec<Run>,
}

fn field<'a>(object: &'a Value, key: &str) -> Result<&'a Value, String> {
    object
        .get(key)
        .ok_or_else(|| format!("mutation plan entry is missing the `{}` field", key))
}

fn string_field(object: &Value, key: &str) -> Result<String, String> {
    field(object, key)?
        .as_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("mutation plan field `{}` is not a string", key))
}

fn bool_field(object: &Value, key: &str) -> Result<bool, String> {
    field(object, key)?
        .as_bool()
        .ok_or_else(|| format!("mutation plan field `{}` is not a bool", key))
}

fn string_list_field(object: &Value, key: &str) -> Result<Vec<String>, String> {
    let array = field(object, key)?
        .as_array()
        .ok_or_else(|| format!("mutation plan field `{}` is not an array", key))?;
    array
        .iter()
        .map(|item| {
            item.as_str()
                .map(ToOwned::to_owned)
                .ok_or_else(|| format!("mutation plan field `{}` holds a non-string", key))
        })
        .collect()
}

fn string_map_field(object: &Value, key: &str) -> Result<BTreeMap<String, String>, String> {
    let map = field(object, key)?
        .as_object()
        .ok_or_else(|| format!("mutation plan field `{}` is not an object", key))?;
    let mut out = BTreeMap::new();
    for (name, value) in map {
        let value = value
            .as_str()
            .ok_or_else(|| format!("mutation plan field `{}` holds a non-string value", key))?;
        out.insert(name.clone(), value.to_string());
    }
    Ok(out)
}

fn parse_node(value: &Value) -> Result<Node, String> {
    Ok(Node {
        key: string_field(value, "key")?,
        label: string_field(value, "label")?,
        crate_name: string_field(value, "crate_name")?,
        crate_type: string_field(value, "crate_type")?,
        is_test: bool_field(value, "is_test")?,
        output_path: string_field(value, "output_path")?,
        output_basename: string_field(value, "output_basename")?,
        output_dir: string_field(value, "output_dir")?,
        output_rlocation_path: string_field(value, "output_rlocation_path")?,
        crate_root_path: string_field(value, "crate_root_path")?,
        manifest_dir: string_field(value, "manifest_dir")?,
        direct_dep_keys: string_list_field(value, "direct_dep_keys")?,
        params_path: string_field(value, "params_path")?,
        inputs_path: string_field(value, "inputs_path")?,
        rustc_env_path: string_field(value, "rustc_env_path")?,
        rustc_env_files_path: string_field(value, "rustc_env_files_path")?,
    })
}

fn parse_run(value: &Value) -> Result<Run, String> {
    Ok(Run {
        label: string_field(value, "label")?,
        test_target: string_field(value, "test_target")?,
        executable_path: string_field(value, "executable_path")?,
        executable_rlocation_path: string_field(value, "executable_rlocation_path")?,
        env: string_map_field(value, "env")?,
        inherited_env: string_list_field(value, "inherited_env")?,
    })
}

impl Plan {
    pub fn parse(json: &str) -> Result<Plan, String> {
        let value: Value = serde_json::from_str(json)
            .map_err(|e| format!("Failed to parse mutation plan: {e}"))?;

        let rebuild_order = field(&value, "rebuild_order")?
            .as_array()
            .ok_or_else(|| "mutation plan `rebuild_order` is not an array".to_string())?
            .iter()
            .map(parse_node)
            .collect::<Result<Vec<_>, _>>()?;
        let runs = field(&value, "runs")?
            .as_array()
            .ok_or_else(|| "mutation plan `runs` is not an array".to_string())?
            .iter()
            .map(parse_run)
            .collect::<Result<Vec<_>, _>>()?;

        let plan = Plan {
            mutated_key: string_field(&value, "mutated_key")?,
            rebuild_order,
            overlay_dirs: string_list_field(&value, "overlay_dirs")?,
            runs,
        };
        plan.validate()?;
        Ok(plan)
    }

    pub fn load(path: &Path) -> Result<Plan, String> {
        let content = fs::read_to_string(path)
            .map_err(|e| format!("Failed to read mutation plan {}: {}", path.display(), e))?;
        Plan::parse(&content)
            .map_err(|e| format!("Invalid mutation plan {}: {}", path.display(), e))
    }

    /// Whether the runner has to rebuild a graph and run separate test targets
    /// rather than compiling the crate's own test binary.
    pub fn is_multi_node(&self) -> bool {
        !self.runs.is_empty()
    }

    /// Checks that make a misgenerated plan fail loudly rather than quietly
    /// producing survivors.
    fn validate(&self) -> Result<(), String> {
        if !self.is_multi_node() {
            return Ok(());
        }

        // A rebuild order can hold every crate between the mutated one and the
        // test binary, so each of these is a set lookup rather than a scan.
        let rebuilt: HashSet<&str> = self
            .rebuild_order
            .iter()
            .map(|node| node.key.as_str())
            .collect();
        if !rebuilt.contains(self.mutated_key.as_str()) {
            return Err(format!(
                "the mutated crate ({}) is not in the rebuild order, so nothing the mutation \
changes would be recompiled",
                self.mutated_key
            ));
        }

        // The overlay is what redirects `-Ldependency=`; a rebuilt artifact
        // whose directory has no overlay would be found in its original
        // directory, still stale.
        let overlays: HashSet<&str> = self.overlay_dirs.iter().map(String::as_str).collect();
        for node in &self.rebuild_order {
            if !overlays.contains(node.output_dir.as_str()) {
                return Err(format!(
                    "{} is rebuilt into {} but that directory has no overlay",
                    node.label, node.output_dir
                ));
            }
        }

        // Postorder from the aspect's depset. Recompiling a dependent before
        // its dependency links the stale copy.
        let mut built: HashSet<&str> = HashSet::new();
        for node in &self.rebuild_order {
            for dep in &node.direct_dep_keys {
                if rebuilt.contains(dep.as_str()) && !built.contains(dep.as_str()) {
                    return Err(format!(
                        "{} is rebuilt before its dependency {}",
                        node.label, dep
                    ));
                }
            }
            built.insert(&node.key);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node_json(name: &str, key: &str, deps: &[&str], dir: &str) -> String {
        format!(
            r#"{{
              "key": "{key}",
              "label": "@@//test:{name}",
              "crate_name": "{name}",
              "crate_type": "rlib",
              "is_test": false,
              "output_path": "{dir}/lib{name}.rlib",
              "output_basename": "lib{name}.rlib",
              "output_dir": "{dir}",
              "output_rlocation_path": "_main/{dir}/lib{name}.rlib",
              "crate_root_path": "test/{name}.rs",
              "manifest_dir": "test",
              "direct_dep_keys": [{deps}],
              "params_path": "test/{name}.rustc_params",
              "inputs_path": "test/{name}.inputs",
              "rustc_env_path": "test/{name}.rustc_env",
              "rustc_env_files_path": "test/{name}.rustc_env_files"
            }}"#,
            deps = deps
                .iter()
                .map(|d| format!("\"{d}\""))
                .collect::<Vec<_>>()
                .join(", "),
        )
    }

    fn plan_json(nodes: &[String], overlay_dirs: &[&str], runs: &str) -> String {
        format!(
            r#"{{
              "mutated_key": "k_leaf",
              "rebuild_order": [{}],
              "overlay_dirs": [{}],
              "runs": [{runs}]
            }}"#,
            nodes.join(", "),
            overlay_dirs
                .iter()
                .map(|d| format!("\"{d}\""))
                .collect::<Vec<_>>()
                .join(", "),
        )
    }

    const RUN: &str = r#"{
      "label": "@@//test:top",
      "test_target": "//test:top",
      "executable_path": "test/top",
      "executable_rlocation_path": "_main/test/top",
      "env": {"A": "b"},
      "inherited_env": ["HOME"]
    }"#;

    #[test]
    fn a_plan_with_no_runs_is_single_crate() {
        let plan = Plan::parse(&plan_json(&[], &[], "")).expect("plan should parse");
        assert!(!plan.is_multi_node());
    }

    #[test]
    fn a_valid_plan_round_trips() {
        let nodes = vec![
            node_json("leaf", "k_leaf", &[], "test"),
            node_json("mid", "k_mid", &["k_leaf"], "test"),
        ];
        let plan = Plan::parse(&plan_json(&nodes, &["test"], RUN)).expect("plan should parse");
        assert!(plan.is_multi_node());
        assert_eq!(plan.rebuild_order.len(), 2);
        assert_eq!(plan.runs[0].test_target, "//test:top");
        assert_eq!(plan.runs[0].env.get("A"), Some(&"b".to_string()));
        assert_eq!(plan.runs[0].inherited_env, vec!["HOME".to_string()]);
    }

    #[test]
    fn a_plan_that_does_not_rebuild_the_mutated_crate_is_rejected() {
        let nodes = vec![node_json("mid", "k_mid", &[], "test")];
        let err = Plan::parse(&plan_json(&nodes, &["test"], RUN))
            .expect_err("a plan that rebuilds nothing relevant must be rejected");
        assert!(err.contains("not in the rebuild order"), "{err}");
    }

    #[test]
    fn a_rebuilt_artifact_without_an_overlay_is_rejected() {
        let nodes = vec![node_json("leaf", "k_leaf", &[], "test")];
        let err = Plan::parse(&plan_json(&nodes, &["other"], RUN))
            .expect_err("a missing overlay must be rejected");
        assert!(err.contains("no overlay"), "{err}");
    }

    #[test]
    fn a_dependent_rebuilt_before_its_dependency_is_rejected() {
        let nodes = vec![
            node_json("mid", "k_mid", &["k_leaf"], "test"),
            node_json("leaf", "k_leaf", &[], "test"),
        ];
        let err = Plan::parse(&plan_json(&nodes, &["test"], RUN))
            .expect_err("an out-of-order rebuild must be rejected");
        assert!(err.contains("before its dependency"), "{err}");
    }

    #[test]
    fn a_missing_field_is_an_error_rather_than_a_default() {
        let err = Plan::parse(r#"{"mutated_key": "k", "rebuild_order": [], "runs": []}"#)
            .expect_err("a truncated plan must be rejected");
        assert!(err.contains("overlay_dirs"), "{err}");
    }
}
