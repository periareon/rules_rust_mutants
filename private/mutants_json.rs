//! Parsing `cargo mutants --list --json --diff --Zmutate-file` output.
//!
//! We do not link cargo-mutants as a library; we shell out to it once per
//! source file and read this JSON. `//test:cargo_mutants_json_shape_test` is
//! the tripwire that catches an upstream shape change.
//!
//! # The basename problem
//!
//! `--Zmutate-file` treats the mutated file's own directory as the tree root,
//! so every path it reports is a bare basename: mutating `test/foo/lib.rs`
//! yields `"file": "lib.rs"` and `"name": "lib.rs:2:5: ..."`. That is
//! ambiguous the moment two packages both have a `lib.rs`, and it breaks
//! every downstream consumer that wants a real path (`caught.txt`, GitHub
//! annotations, `--in-diff`, `expected_survivors`, glob filters).
//!
//! Since we invoke cargo-mutants once per file, we always know which file a
//! mutant came from, so we rewrite the paths back to workspace-relative form
//! here, as close to the parse as possible.
//!
//! Note that `--exclude-re`/`--examine-re` are matched *inside* cargo-mutants,
//! against the basename-prefixed name, before we can rewrite anything. A
//! pattern like `^test/foo/lib\.rs:` can therefore never match; use the
//! `exclude`/`file` glob attributes for path filtering instead.

use serde_json::Value;

/// One mutant exactly as cargo-mutants reported it, before path rewriting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawMutant {
    pub name: String,
    pub file: String,
    pub genre: String,
    pub diff: String,
    pub span_start_line: usize,
    pub span_start_column: usize,
    pub span_end_line: usize,
    pub span_end_column: usize,
}

fn field<'a>(object: &'a Value, key: &str) -> Result<&'a Value, String> {
    object
        .get(key)
        .ok_or_else(|| format!("cargo-mutants JSON mutant is missing the `{}` field", key))
}

fn string_field(object: &Value, key: &str) -> Result<String, String> {
    field(object, key)?
        .as_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("cargo-mutants JSON field `{}` is not a string", key))
}

fn usize_field(object: &Value, key: &str) -> Result<usize, String> {
    field(object, key)?
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| format!("cargo-mutants JSON field `{}` is not a usize", key))
}

fn parse_one(value: &Value) -> Result<RawMutant, String> {
    if !value.is_object() {
        return Err("cargo-mutants JSON mutant entry is not an object".to_string());
    }
    let span = field(value, "span")?;
    let start = field(span, "start")?;
    let end = field(span, "end")?;

    Ok(RawMutant {
        name: string_field(value, "name")?,
        file: string_field(value, "file")?,
        // `genre` is only used for reporting, so a future variant that we do
        // not recognise must not fail the run.
        genre: value
            .get("genre")
            .and_then(Value::as_str)
            .unwrap_or("Unknown")
            .to_string(),
        diff: string_field(value, "diff")?,
        span_start_line: usize_field(start, "line")?,
        span_start_column: usize_field(start, "column")?,
        span_end_line: usize_field(end, "line")?,
        span_end_column: usize_field(end, "column")?,
    })
}

/// Parse the mutant list. An empty list is valid and means "nothing to test".
pub fn parse_mutants_json(output: &str) -> Result<Vec<RawMutant>, String> {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let value: Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("Failed to parse cargo-mutants JSON output: {}", e))?;
    let items = value.as_array().ok_or_else(|| {
        "Failed to parse cargo-mutants JSON output: expected a top-level array".to_string()
    })?;

    items.iter().map(parse_one).collect()
}

/// Rewrite a basename-rooted mutant name to a workspace-relative one.
///
/// Returns the name unchanged if it does not carry the expected prefix, so an
/// upstream naming change degrades to a cosmetic problem rather than a panic.
pub fn rewrite_mutant_name(name: &str, basename: &str, source_path: &str) -> String {
    match name.strip_prefix(basename) {
        Some(rest) if rest.starts_with(':') => format!("{}{}", source_path, rest),
        _ => name.to_string(),
    }
}

/// Derive upstream's `name(false)`: the name with `:line:col` removed.
///
/// Line and column churn on every edit above the mutant, so anything that gets
/// checked in (`expected_survivors`) must key on this form instead.
pub fn unlocated_name(located_name: &str, source_path: &str, line: usize, column: usize) -> String {
    let prefix = format!("{}:{}:{}: ", source_path, line, column);
    match located_name.strip_prefix(&prefix) {
        Some(description) => format!("{}: {}", source_path, description),
        None => located_name.to_string(),
    }
}

/// Rewrite the `--- <path>` header of a unified diff to a real path.
///
/// The `+++` line holds the mutant description rather than a path, so it is
/// left alone.
pub fn rewrite_diff_paths(diff: &str, basename: &str, source_path: &str) -> String {
    let mut out = String::with_capacity(diff.len());
    let mut rewritten_header = false;
    for (index, line) in diff.split_inclusive('\n').enumerate() {
        let newline = line.ends_with('\n');
        let content = line.strip_suffix('\n').unwrap_or(line);
        if index == 0 && !rewritten_header && content == format!("--- {}", basename) {
            out.push_str(&format!("--- {}", source_path));
            rewritten_header = true;
        } else {
            out.push_str(content);
        }
        if newline {
            out.push('\n');
        }
    }
    out
}

/// The line number one side of a hunk header starts at.
///
/// `@@ -old,count +new,count @@ optional context`: `marker` picks the side,
/// `'-'` for the original file and `'+'` for the new one.
pub fn parse_hunk_start(line: &str, marker: char) -> Option<usize> {
    let at = line.find("@@")?;
    let rest = &line[at + 2..];
    let sign = rest.find(marker)?;
    let digits: String = rest[sign + marker.len_utf8()..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<usize>().ok()
}

fn strip_trailing_newline(line: &str) -> &str {
    line.strip_suffix('\n').unwrap_or(line)
}

/// Apply a unified diff to a source file.
///
/// This is our own reimplementation because cargo-mutants only hands us the
/// diff, not the mutated text (upstream issue: expose `mutated_code` in the
/// JSON). Applying a diff to the wrong place would silently test something
/// other than the reported mutant, so callers should pair this with
/// [`verify_mutation_confined`].
///
/// `original_lines` is `split_inclusive('\n')` over the source, taken as an
/// argument rather than computed here: one source file yields many mutants and
/// the split is the same for all of them.
pub fn apply_unified_diff(original_lines: &[&str], diff: &str) -> Result<String, String> {
    let mut output = String::new();
    let mut original_index = 0usize;

    let mut lines = diff.lines().peekable();
    let mut saw_hunk = false;

    while let Some(line) = lines.next() {
        if line.starts_with("--- ") || line.starts_with("+++ ") {
            continue;
        }
        if !line.starts_with("@@") {
            continue;
        }

        saw_hunk = true;
        let old_start = parse_hunk_start(line, '-')
            .ok_or_else(|| format!("Invalid unified diff hunk header: {}", line))?;
        let target_index = old_start.saturating_sub(1);

        while original_index < target_index && original_index < original_lines.len() {
            output.push_str(original_lines[original_index]);
            original_index += 1;
        }

        while let Some(next) = lines.peek().copied() {
            if next.starts_with("@@") {
                break;
            }
            let patch_line = lines.next().expect("peeked item should be available");
            if patch_line == "\\ No newline at end of file" {
                continue;
            }
            let (prefix, content) = patch_line.split_at(1);
            let no_newline = matches!(lines.peek(), Some(&"\\ No newline at end of file"));
            if no_newline {
                lines.next();
            }

            match prefix {
                " " => {
                    let original_line = original_lines.get(original_index).ok_or_else(|| {
                        "Unified diff context line exceeded source length".to_string()
                    })?;
                    if strip_trailing_newline(original_line) != content {
                        return Err("Unified diff context line does not match source".to_string());
                    }
                    output.push_str(original_line);
                    original_index += 1;
                }
                "-" => {
                    let original_line = original_lines.get(original_index).ok_or_else(|| {
                        "Unified diff deletion line exceeded source length".to_string()
                    })?;
                    if strip_trailing_newline(original_line) != content {
                        return Err("Unified diff deletion line does not match source".to_string());
                    }
                    original_index += 1;
                }
                "+" => {
                    output.push_str(content);
                    if !no_newline {
                        output.push('\n');
                    }
                }
                _ => {
                    return Err(format!("Unsupported unified diff line prefix '{}'", prefix));
                }
            }
        }
    }

    if !saw_hunk {
        return Err("No unified diff hunks were found".to_string());
    }

    while original_index < original_lines.len() {
        output.push_str(original_lines[original_index]);
        original_index += 1;
    }

    Ok(output)
}

/// Post-condition on [`apply_unified_diff`]: the mutation must be confined to
/// the span cargo-mutants reported.
///
/// Everything before `start_line` must be untouched, and everything after
/// `end_line` must be untouched modulo the line-count change inside the span.
/// A violation means we patched the wrong region — which would score a mutant
/// that is not the one being reported — so it is an infrastructure error, not
/// a survivor.
///
/// `original_lines` is `lines()` over the source, hoisted out for the same
/// reason as in [`apply_unified_diff`].
pub fn verify_mutation_confined(
    original_lines: &[&str],
    mutated: &str,
    start_line: usize,
    end_line: usize,
) -> Result<(), String> {
    if start_line == 0 || end_line < start_line {
        return Err(format!(
            "Invalid mutation span {}..={}",
            start_line, end_line
        ));
    }

    let mutated_lines: Vec<&str> = mutated.lines().collect();

    if end_line > original_lines.len() {
        return Err(format!(
            "Mutation span ends at line {} but the source has {} lines",
            end_line,
            original_lines.len()
        ));
    }

    let head = start_line - 1;
    if mutated_lines.len() < head {
        return Err(format!(
            "Mutated source is shorter ({} lines) than the {} lines preceding the span",
            mutated_lines.len(),
            head
        ));
    }
    if original_lines[..head] != mutated_lines[..head] {
        let first = (0..head)
            .find(|&i| original_lines[i] != mutated_lines[i])
            .map(|i| i + 1)
            .unwrap_or(0);
        return Err(format!(
            "Mutation changed line {}, which is before the reported span {}..={}",
            first, start_line, end_line
        ));
    }

    // The span may grow or shrink, so line `end_line + 1` in the original
    // corresponds to `end_line + 1 + delta` in the mutant.
    let delta = mutated_lines.len() as isize - original_lines.len() as isize;
    let mutated_tail_start = end_line as isize + delta;
    if mutated_tail_start < 0 || mutated_tail_start as usize > mutated_lines.len() {
        return Err(format!(
            "Mutation changed the line count by {} which does not fit the span {}..={}",
            delta, start_line, end_line
        ));
    }
    if original_lines[end_line..] != mutated_lines[mutated_tail_start as usize..] {
        return Err(format!(
            "Mutation changed content after the reported span {}..={}",
            start_line, end_line
        ));
    }

    Ok(())
}

/// The mutant list `--enumerate` writes and a campaign reads back.
///
/// Enumeration is the same work for every shard of a target and depends only
/// on the sources, so it happens once, in a build action, and the campaign
/// loads the result. This is that file's format.
///
/// Deliberately *not* `mutants.out/mutants.json`, which it resembles: that one
/// is a report artifact whose shape is a promise to whoever reads a campaign's
/// output, and it carries no diffs. This one is an internal handover between
/// two halves of the same tool, and a mutant is nothing without its diff --
/// applying it is how the mutated source is produced.
pub mod list {
    use std::path::PathBuf;
    use std::sync::Arc;

    use serde_json::{json, Value};

    use crate::outcome::Mutant;

    use super::{string_field, usize_field};

    /// Serialize a mutant list, in the order enumeration produced it.
    ///
    /// The order is not sorted here because it is already deterministic:
    /// sources are enumerated in sorted path order, and cargo-mutants' own
    /// order within a file is preserved. Sorting again would only change which
    /// mutants land in which shard.
    pub fn to_json(mutants: &[Arc<Mutant>]) -> String {
        let items: Vec<Value> = mutants
            .iter()
            .map(|mutant| {
                json!({
                    "file": crate::display_path(&mutant.source_path),
                    "name": mutant.name,
                    "unlocated_name": mutant.unlocated_name,
                    "genre": mutant.genre,
                    "description": mutant.description,
                    "span": {
                        "start": {
                            "line": mutant.span_start_line,
                            "column": mutant.span_start_column,
                        },
                        "end": {
                            "line": mutant.span_end_line,
                            "column": mutant.span_end_column,
                        },
                    },
                    "diff": mutant.diff,
                })
            })
            .collect();
        format!(
            "{}\n",
            serde_json::to_string_pretty(&Value::Array(items)).unwrap_or_default()
        )
    }

    /// Read a list back, rejecting anything that is not one of ours.
    ///
    /// A malformed list has to fail loudly: a campaign that silently ran zero
    /// mutants would report a perfect score.
    pub fn from_json(text: &str) -> Result<Vec<Arc<Mutant>>, String> {
        let value: Value = serde_json::from_str(text)
            .map_err(|e| format!("Failed to parse the mutant list: {}", e))?;
        let items = value
            .as_array()
            .ok_or_else(|| "The mutant list is not a JSON array".to_string())?;

        let mut mutants = Vec::with_capacity(items.len());
        for item in items {
            let span = item
                .get("span")
                .ok_or_else(|| "A mutant in the list has no span".to_string())?;
            let start = span
                .get("start")
                .ok_or_else(|| "A mutant's span has no start".to_string())?;
            let end = span
                .get("end")
                .ok_or_else(|| "A mutant's span has no end".to_string())?;
            mutants.push(Arc::new(Mutant {
                source_path: PathBuf::from(string_field(item, "file")?),
                name: string_field(item, "name")?,
                unlocated_name: string_field(item, "unlocated_name")?,
                genre: string_field(item, "genre")?,
                description: string_field(item, "description")?,
                span_start_line: usize_field(start, "line")?,
                span_start_column: usize_field(start, "column")?,
                span_end_line: usize_field(end, "line")?,
                span_end_column: usize_field(end, "column")?,
                diff: string_field(item, "diff")?,
            }));
        }
        Ok(mutants)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"[
      {
        "diff": "--- lib.rs\n+++ replace add -> i32 with 0\n@@ -1,3 +1,3 @@\n fn add(a: i32, b: i32) -> i32 {\n-    a + b\n+    0 /* ~ changed by cargo-mutants ~ */\n }\n",
        "file": "lib.rs",
        "genre": "FnValue",
        "name": "lib.rs:2:5: replace add -> i32 with 0",
        "span": {
          "start": {"line": 2, "column": 5},
          "end": {"line": 2, "column": 10}
        }
      }
    ]"#;

    #[test]
    fn parses_the_documented_shape() {
        let mutants = parse_mutants_json(SAMPLE).expect("sample should parse");
        assert_eq!(mutants.len(), 1);
        assert_eq!(mutants[0].file, "lib.rs");
        assert_eq!(mutants[0].genre, "FnValue");
        assert_eq!(mutants[0].span_start_line, 2);
        assert_eq!(mutants[0].span_start_column, 5);
        assert_eq!(mutants[0].span_end_line, 2);
        assert_eq!(mutants[0].span_end_column, 10);
    }

    #[test]
    fn accepts_an_empty_mutant_list() {
        assert!(parse_mutants_json("[]")
            .expect("empty list parses")
            .is_empty());
        assert!(parse_mutants_json("  ")
            .expect("empty output parses")
            .is_empty());
    }

    #[test]
    fn rejects_non_json_output() {
        let err = parse_mutants_json("not-json").expect_err("non-json should be rejected");
        assert!(
            err.contains("Failed to parse cargo-mutants JSON output"),
            "{}",
            err
        );
    }

    #[test]
    fn rejects_a_mutant_missing_a_required_field() {
        // Everything but `diff` is present, so `diff` is the field reported.
        let json = SAMPLE.replace(
            r#""diff": "--- lib.rs\n+++ replace add -> i32 with 0\n@@ -1,3 +1,3 @@\n fn add(a: i32, b: i32) -> i32 {\n-    a + b\n+    0 /* ~ changed by cargo-mutants ~ */\n }\n","#,
            "",
        );
        let err = parse_mutants_json(&json).expect_err("missing diff should be rejected");
        assert!(err.contains("`diff`"), "{}", err);
    }

    #[test]
    fn tolerates_an_unknown_genre() {
        let json = SAMPLE.replace(r#""genre": "FnValue","#, "");
        let mutants = parse_mutants_json(&json).expect("genre is optional");
        assert_eq!(mutants[0].genre, "Unknown");
    }

    #[test]
    fn rewrites_basename_to_workspace_relative_path() {
        assert_eq!(
            rewrite_mutant_name(
                "lib.rs:2:5: replace add -> i32 with 0",
                "lib.rs",
                "test/unviable/lib.rs"
            ),
            "test/unviable/lib.rs:2:5: replace add -> i32 with 0"
        );
    }

    #[test]
    fn rewriting_leaves_an_unexpected_name_alone() {
        assert_eq!(
            rewrite_mutant_name("something else entirely", "lib.rs", "test/lib.rs"),
            "something else entirely"
        );
        // A basename that is only a prefix of the first path segment must not
        // match, or `lib.rs` would rewrite the start of `lib.rs.bak:1:1: ...`.
        assert_eq!(
            rewrite_mutant_name("lib.rs.bak:1:1: x", "lib.rs", "test/lib.rs"),
            "lib.rs.bak:1:1: x"
        );
    }

    #[test]
    fn unlocated_name_drops_line_and_column() {
        assert_eq!(
            unlocated_name(
                "test/lib.rs:2:5: replace add -> i32 with 0",
                "test/lib.rs",
                2,
                5
            ),
            "test/lib.rs: replace add -> i32 with 0"
        );
    }

    #[test]
    fn unlocated_name_keeps_descriptions_containing_colons() {
        assert_eq!(
            unlocated_name(
                "test/lib.rs:2:5: replace a::b -> i32 with 0",
                "test/lib.rs",
                2,
                5
            ),
            "test/lib.rs: replace a::b -> i32 with 0"
        );
    }

    #[test]
    fn rewrites_only_the_diff_source_header() {
        let diff = "--- lib.rs\n+++ replace add -> i32 with 0\n@@ -1,1 +1,1 @@\n-a\n+b\n";
        let rewritten = rewrite_diff_paths(diff, "lib.rs", "test/lib.rs");
        assert!(rewritten.starts_with("--- test/lib.rs\n"), "{}", rewritten);
        assert!(rewritten.contains("+++ replace add -> i32 with 0\n"));
    }

    /// The two line splits the enumeration loop hoists out, for tests that
    /// would rather write the source as one string.
    fn apply(original: &str, diff: &str) -> Result<String, String> {
        apply_unified_diff(&original.split_inclusive('\n').collect::<Vec<_>>(), diff)
    }

    fn confined(
        original: &str,
        mutated: &str,
        start_line: usize,
        end_line: usize,
    ) -> Result<(), String> {
        verify_mutation_confined(
            &original.lines().collect::<Vec<_>>(),
            mutated,
            start_line,
            end_line,
        )
    }

    #[test]
    fn applies_a_replacement_diff() {
        let original = "fn f(x: i32) -> bool { x > 0 }\n";
        let diff = "--- a\n+++ b\n@@ -1,1 +1,1 @@\n-fn f(x: i32) -> bool { x > 0 }\n+fn f(x: i32) -> bool { x <= 0 }\n";
        let mutated = apply(original, diff).expect("diff should apply");
        assert_eq!(mutated, "fn f(x: i32) -> bool { x <= 0 }\n");
    }

    #[test]
    fn confinement_accepts_a_same_size_edit() {
        let original = "a\nb\nc\n";
        let mutated = "a\nB\nc\n";
        confined(original, mutated, 2, 2).expect("edit is inside the span");
    }

    #[test]
    fn confinement_accepts_a_growing_span() {
        let original = "a\nb\nc\n";
        let mutated = "a\nB\nB2\nc\n";
        confined(original, mutated, 2, 2).expect("growth inside the span is fine");
    }

    #[test]
    fn confinement_accepts_a_shrinking_span() {
        let original = "a\nb\nb2\nc\n";
        let mutated = "a\nB\nc\n";
        confined(original, mutated, 2, 3).expect("shrink inside the span is fine");
    }

    #[test]
    fn confinement_rejects_an_edit_before_the_span() {
        let original = "a\nb\nc\n";
        let mutated = "A\nb\nc\n";
        let err =
            confined(original, mutated, 2, 2).expect_err("an edit above the span must be rejected");
        assert!(err.contains("before the reported span"), "{}", err);
    }

    #[test]
    fn confinement_rejects_an_edit_after_the_span() {
        let original = "a\nb\nc\n";
        let mutated = "a\nB\nC\n";
        let err =
            confined(original, mutated, 2, 2).expect_err("an edit below the span must be rejected");
        assert!(err.contains("after the reported span"), "{}", err);
    }

    #[test]
    fn confinement_rejects_a_span_past_the_end_of_the_file() {
        let err = confined("a\n", "a\n", 5, 6).expect_err("a span past EOF must be rejected");
        assert!(err.contains("but the source has"), "{}", err);
    }

    #[test]
    fn applied_sample_diff_is_confined_to_its_span() {
        let original = "fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n";
        let mutants = parse_mutants_json(SAMPLE).expect("sample should parse");
        let mutated = apply(original, &mutants[0].diff).expect("sample diff should apply");
        confined(
            original,
            &mutated,
            mutants[0].span_start_line,
            mutants[0].span_end_line,
        )
        .expect("the sample mutation is confined to its span");
    }
}
