//! Choosing which mutants a run is responsible for.
//!
//! Two independent narrowings, both aimed at CI: sharding splits a campaign
//! across parallel Bazel invocations, and `--in-diff` restricts it to code a
//! change actually touched. Ports of cargo-mutants' `shard.rs` and
//! `in_diff.rs`, with the diff parsing written here rather than pulled from
//! `flickzeug`, which is not vendored.
//!
//! Both are *selection*, not scoring. A mutant another shard owns, or one no
//! diff touched, is neither caught nor missed and must not appear in the score.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

use crate::display_path;
use crate::mutants_json::parse_hunk_start;
use crate::outcome::Mutant;

/// One slice of a sharded campaign: `k` of `n`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shard {
    pub k: usize,
    pub n: usize,
}

impl Shard {
    pub fn new(k: usize, n: usize) -> Result<Shard, String> {
        if n == 0 {
            return Err("shard count must be greater than zero".to_string());
        }
        if k >= n {
            return Err(format!(
                "shard index {} must be less than the count {}",
                k, n
            ));
        }
        Ok(Shard { k, n })
    }
}

/// How mutants are distributed across shards.
///
/// `Slice` is upstream's default and this one's: consecutive mutants land on
/// the same shard, so each shard's successive builds differ less and rustc has
/// more to reuse. `RoundRobin` balances shard durations better but pays for it
/// in build time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sharding {
    RoundRobin,
    #[default]
    Slice,
}

impl Sharding {
    pub fn parse(value: &str) -> Result<Sharding, String> {
        match value {
            "round-robin" => Ok(Sharding::RoundRobin),
            "slice" => Ok(Sharding::Slice),
            other => Err(format!(
                "unknown sharding strategy '{}'; expected round-robin or slice",
                other
            )),
        }
    }

    /// The mutants this shard is responsible for.
    pub fn select(self, shard: Shard, mutants: Vec<Arc<Mutant>>) -> Vec<Arc<Mutant>> {
        match self {
            Sharding::RoundRobin => mutants
                .into_iter()
                .enumerate()
                .filter(|(index, _)| index % shard.n == shard.k)
                .map(|(_, mutant)| mutant)
                .collect(),
            Sharding::Slice => {
                let total = mutants.len();
                let chunk = total.div_ceil(shard.n.max(1));
                let start = shard.k * chunk;
                if start >= total {
                    return Vec::new();
                }
                let end = ((shard.k + 1) * chunk).min(total);
                mutants[start..end].to_vec()
            }
        }
    }
}

/// The `+++ b/path` header, with the `b/` prefix diffs usually carry stripped.
fn parse_modified_path(line: &str) -> Option<String> {
    let rest = line.strip_prefix("+++ ")?;
    // Trailing tab-separated timestamps are legal in unified diffs.
    let path = rest.split('\t').next()?.trim();
    if path.is_empty() || path == "/dev/null" {
        return None;
    }
    Some(match path.strip_prefix("b/") {
        Some(stripped) => stripped.to_string(),
        None => path.to_string(),
    })
}

/// Line numbers in the *new* file that a diff actually changes.
///
/// Context lines do not count: code included only for context does not need to
/// be re-tested. A deletion marks the line *before* it, since that is where the
/// change is visible in the new file.
fn affected_lines(hunk_new_start: usize, lines: &[&str]) -> Vec<usize> {
    let mut affected: Vec<usize> = Vec::new();
    let mut lineno = hunk_new_start;
    let mut previous_removed = false;

    for line in lines {
        let kind = line.chars().next().unwrap_or(' ');
        if kind != '-' && previous_removed {
            if affected.last().is_none_or(|last| *last != lineno) {
                affected.push(lineno);
            }
            previous_removed = false;
        }
        match kind {
            '+' => {
                if affected.last().is_none_or(|last| *last != lineno) {
                    affected.push(lineno);
                }
                lineno += 1;
            }
            '-' => {
                previous_removed = true;
                if lineno > 1 && affected.last().is_none_or(|last| *last != lineno - 1) {
                    affected.push(lineno - 1);
                }
            }
            _ => lineno += 1,
        }
    }
    affected
}

/// Which lines of which files a unified diff changes.
pub fn changed_lines(diff: &str) -> BTreeMap<String, Vec<usize>> {
    let mut changed: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut path: Option<String> = None;
    let mut hunk_start: Option<usize> = None;
    let mut hunk_lines: Vec<&str> = Vec::new();

    let flush = |path: &Option<String>,
                 hunk_start: &mut Option<usize>,
                 hunk_lines: &mut Vec<&str>,
                 changed: &mut BTreeMap<String, Vec<usize>>| {
        if let (Some(path), Some(start)) = (path, *hunk_start) {
            let lines = affected_lines(start, hunk_lines);
            changed.entry(path.clone()).or_default().extend(lines);
        }
        *hunk_start = None;
        hunk_lines.clear();
    };

    for line in diff.lines() {
        if line.starts_with("+++ ") {
            flush(&path, &mut hunk_start, &mut hunk_lines, &mut changed);
            path = parse_modified_path(line);
            continue;
        }
        if line.starts_with("--- ") || line.starts_with("diff ") || line.starts_with("index ") {
            flush(&path, &mut hunk_start, &mut hunk_lines, &mut changed);
            continue;
        }
        if line.starts_with("@@") {
            flush(&path, &mut hunk_start, &mut hunk_lines, &mut changed);
            hunk_start = parse_hunk_start(line, '+');
            continue;
        }
        if hunk_start.is_some() && matches!(line.chars().next(), Some('+' | '-' | ' ') | None) {
            // `\ No newline at end of file` is a marker, not content.
            if !line.starts_with("\\") {
                hunk_lines.push(line);
            }
        }
    }
    flush(&path, &mut hunk_start, &mut hunk_lines, &mut changed);

    for lines in changed.values_mut() {
        lines.sort_unstable();
        lines.dedup();
    }
    changed
}

/// What happened when a diff was applied as a filter.
#[derive(Debug, PartialEq, Eq)]
pub enum DiffSelection {
    /// The diff selected these mutants.
    Selected(Vec<Arc<Mutant>>),
    /// The diff parsed but touched no Rust source this campaign mutates.
    ///
    /// Not an error: a change that only touches documentation legitimately has
    /// nothing to mutation-test.
    NoSourceFiles,
    /// The diff touched Rust sources, but no mutant falls on a changed line.
    NoMutants,
}

/// Keep only mutants whose span intersects a line the diff changed.
pub fn select_in_diff(mutants: Vec<Arc<Mutant>>, diff: &str) -> DiffSelection {
    let changed = changed_lines(diff);

    // Resolved once per source file rather than once per mutant: a crate has
    // far more mutants than files, and normalizing the path allocates a string
    // for every one of them.
    let mut lines_by_source: HashMap<&Path, Option<&Vec<usize>>> = HashMap::new();
    for mutant in &mutants {
        lines_by_source
            .entry(mutant.source_path.as_path())
            .or_insert_with(|| changed.get(&display_path(&mutant.source_path)));
    }

    let mut touches_a_mutated_file = false;
    let mut selected = Vec::new();

    for mutant in &mutants {
        let Some(Some(lines)) = lines_by_source.get(mutant.source_path.as_path()) else {
            continue;
        };
        touches_a_mutated_file = true;
        if (mutant.span_start_line..=mutant.span_end_line)
            .any(|line| lines.binary_search(&line).is_ok())
        {
            selected.push(Arc::clone(mutant));
        }
    }

    if !selected.is_empty() {
        DiffSelection::Selected(selected)
    } else if touches_a_mutated_file {
        DiffSelection::NoMutants
    } else {
        DiffSelection::NoSourceFiles
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn mutant(path: &str, start: usize, end: usize) -> Arc<Mutant> {
        Arc::new(Mutant {
            source_path: PathBuf::from(path),
            name: format!("{}:{}: mutation", path, start),
            unlocated_name: format!("{}: mutation", path),
            genre: "BinaryOperator".to_string(),
            span_start_line: start,
            span_end_line: end,
            span_start_column: 1,
            span_end_column: 2,
            description: "mutation".to_string(),
            mutated_source: String::new(),
            diff: String::new(),
        })
    }

    fn numbered(count: usize) -> Vec<Arc<Mutant>> {
        (0..count)
            .map(|i| mutant("src/lib.rs", i + 1, i + 1))
            .collect()
    }

    fn starts(mutants: &[Arc<Mutant>]) -> Vec<usize> {
        mutants.iter().map(|m| m.span_start_line).collect()
    }

    #[test]
    fn a_shard_index_must_be_below_the_count() {
        assert!(Shard::new(0, 1).is_ok());
        assert!(Shard::new(1, 1).is_err());
        assert!(Shard::new(0, 0).is_err());
    }

    #[test]
    fn round_robin_sharding_matches_upstream() {
        let mutants = numbered(10);
        for (k, expected) in [
            (0, vec![1, 5, 9]),
            (1, vec![2, 6, 10]),
            (2, vec![3, 7]),
            (3, vec![4, 8]),
        ] {
            let shard = Shard::new(k, 4).expect("valid shard");
            assert_eq!(
                starts(&Sharding::RoundRobin.select(shard, mutants.clone())),
                expected,
                "shard {}",
                k
            );
        }
    }

    #[test]
    fn slice_sharding_gives_each_shard_a_contiguous_run() {
        let mutants = numbered(10);
        for (k, expected) in [
            (0, vec![1, 2, 3]),
            (1, vec![4, 5, 6]),
            (2, vec![7, 8, 9]),
            (3, vec![10]),
        ] {
            let shard = Shard::new(k, 4).expect("valid shard");
            assert_eq!(
                starts(&Sharding::Slice.select(shard, mutants.clone())),
                expected,
                "shard {}",
                k
            );
        }
    }

    #[test]
    fn every_mutant_lands_on_exactly_one_shard() {
        // The property that matters: sharding partitions, it does not sample.
        // A mutant on no shard is silently never tested.
        for strategy in [Sharding::Slice, Sharding::RoundRobin] {
            let mutants = numbered(17);
            let mut seen: Vec<usize> = Vec::new();
            for k in 0..5 {
                let shard = Shard::new(k, 5).expect("valid shard");
                seen.extend(starts(&strategy.select(shard, mutants.clone())));
            }
            seen.sort_unstable();
            assert_eq!(seen, (1..=17).collect::<Vec<_>>(), "{:?}", strategy);
        }
    }

    #[test]
    fn a_shard_beyond_the_mutant_count_is_empty_rather_than_an_error() {
        let shard = Shard::new(7, 8).expect("valid shard");
        assert!(Sharding::Slice.select(shard, numbered(3)).is_empty());
    }

    #[test]
    fn added_lines_are_affected_and_context_lines_are_not() {
        let diff = "\
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@
 fn f() {
+    let x = 1;
     g();
 }
";
        let changed = changed_lines(diff);
        assert_eq!(changed.get("src/lib.rs"), Some(&vec![2]));
    }

    #[test]
    fn a_deletion_marks_the_line_before_it() {
        // The deleted line has no number in the new file, so the change is
        // visible at its neighbour.
        let diff = "\
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,4 +1,3 @@
 fn f() {
-    let x = 1;
     g();
 }
";
        let changed = changed_lines(diff);
        assert_eq!(changed.get("src/lib.rs"), Some(&vec![1, 2]));
    }

    #[test]
    fn several_files_and_hunks_are_kept_apart() {
        let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,2 +1,3 @@
 a
+b
 c
@@ -10,2 +11,3 @@
 d
+e
 f
diff --git a/src/other.rs b/src/other.rs
--- a/src/other.rs
+++ b/src/other.rs
@@ -5,2 +5,3 @@
 g
+h
 i
";
        let changed = changed_lines(diff);
        assert_eq!(changed.get("src/lib.rs"), Some(&vec![2, 12]));
        assert_eq!(changed.get("src/other.rs"), Some(&vec![6]));
    }

    #[test]
    fn only_mutants_on_changed_lines_are_selected() {
        let diff = "\
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@
 fn f() {
+    let x = 1;
     g();
 }
";
        let mutants = vec![
            mutant("src/lib.rs", 2, 2),
            mutant("src/lib.rs", 9, 9),
            mutant("src/other.rs", 2, 2),
        ];
        match select_in_diff(mutants, diff) {
            DiffSelection::Selected(selected) => {
                assert_eq!(starts(&selected), vec![2]);
            }
            other => panic!("expected a selection, got {:?}", other),
        }
    }

    #[test]
    fn a_mutant_spanning_a_changed_line_is_selected() {
        // The mutant's span need only intersect the change, not start on it.
        let diff = "\
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@
 fn f() {
+    let x = 1;
     g();
 }
";
        match select_in_diff(vec![mutant("src/lib.rs", 1, 5)], diff) {
            DiffSelection::Selected(selected) => assert_eq!(selected.len(), 1),
            other => panic!("expected a selection, got {:?}", other),
        }
    }

    #[test]
    fn a_diff_touching_no_mutated_file_is_distinguished_from_one_that_misses() {
        let diff = "\
--- a/README.md
+++ b/README.md
@@ -1,1 +1,2 @@
 title
+text
";
        assert_eq!(
            select_in_diff(vec![mutant("src/lib.rs", 2, 2)], diff),
            DiffSelection::NoSourceFiles
        );

        let source_diff = "\
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -50,1 +50,2 @@
 a
+b
";
        assert_eq!(
            select_in_diff(vec![mutant("src/lib.rs", 2, 2)], source_diff),
            DiffSelection::NoMutants
        );
    }
}
