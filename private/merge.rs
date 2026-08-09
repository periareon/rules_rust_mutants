//! Merging the `mutants.out` directories a sharded campaign produces.
//!
//! `shard_count` splits a campaign across parallel Bazel invocations, each of
//! which writes its own `mutants.out` into its own `test.outputs/outputs.zip`.
//! That is the right shape for Bazel -- each shard caches independently -- and
//! the wrong shape for a person, who wants one score and one list of what
//! survived. Reassembling twelve of those by hand is what this exists to avoid.
//!
//! It reads only what a shard writes, so it needs no access to the build:
//! unzip the shards' outputs anywhere and point it at them. A shard is either a
//! `mutants.out.zip` (what a run leaves in `test.outputs/outputs.zip`) or the
//! `mutants.out` directory that comes out of one, so the inner archive does not
//! have to be unzipped by hand.
//!
//! What it does *not* merge: `log/` and `diff/`, which are per-scenario files
//! whose names collide across shards and which are large. `summary.md` says
//! which shard to look in instead.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::report;
use crate::ziparchive::Archive;

/// The per-category name lists a shard writes, in report order.
///
/// `annotations.txt` is deliberately absent: it is GitHub workflow commands
/// derived from `missed.txt`, and a merged run regenerates it from the merged
/// list rather than concatenating twelve copies.
const CATEGORY_FILES: &[&str] = &[
    "caught.txt",
    "missed.txt",
    "timeout.txt",
    "unviable.txt",
    "not_run.txt",
];

/// The counters `outcomes.json` carries, all of them summable across shards.
const COUNTERS: &[&str] = &[
    "total_mutants",
    "missed",
    "caught",
    "timeout",
    "unviable",
    "success",
    "failure",
];

/// Where the merged report goes when `--out` is not given.
const DEFAULT_OUT: &str = "merged-mutants-out";

/// One shard's report, as read off disk.
struct Shard {
    /// How the shard is named in the merged output: the directory the user
    /// pointed at, which is theirs to make meaningful.
    name: String,
    outcomes: Value,
    categories: BTreeMap<String, Vec<String>>,
}

/// Everything the merged report is written from.
pub struct Merged {
    pub outcomes_json: String,
    pub summary_md: String,
    pub categories: BTreeMap<String, Vec<String>>,
}

/// Run the `--merge-reports` subcommand. Returns a process exit status.
pub fn main(args: &[String]) -> i32 {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut out = PathBuf::from(DEFAULT_OUT);

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                i += 1;
                let Some(value) = args.get(i) else {
                    eprintln!("--out needs a directory");
                    return 1;
                };
                out = PathBuf::from(value);
            }
            "--help" | "-h" => {
                println!("{}", USAGE);
                return 0;
            }
            other if other.starts_with("--") => {
                eprintln!("Unknown flag {}\n\n{}", other, USAGE);
                return 1;
            }
            other => dirs.push(PathBuf::from(other)),
        }
        i += 1;
    }

    if dirs.is_empty() {
        eprintln!("No shard directories given.\n\n{}", USAGE);
        return 1;
    }

    match merge_dirs(&dirs).and_then(|merged| write_merged(&merged, &out)) {
        Ok(()) => {
            println!("Merged {} shard(s) into {}", dirs.len(), out.display());
            0
        }
        Err(e) => {
            eprintln!("{}", e);
            1
        }
    }
}

const USAGE: &str = "\
Usage: mutation_runner --merge-reports DIR... [--out DIR]

Each DIR is a shard's `mutants.out.zip`, its unzipped `mutants.out`, or a
directory holding either -- so an unzipped `test.outputs/` works as-is.

Writes `outcomes.json`, the per-category name lists and `summary.md` into
`--out` (default `merged-mutants-out`).";

/// One shard's report, wherever it is: an unzipped tree or an archive.
///
/// Only the top-level files are ever asked for. `log/` and `diff/` are not
/// merged, so a zipped shard never has to be extracted.
enum Source {
    Tree(PathBuf),
    Archive(Archive),
}

impl Source {
    /// The named top-level file, or `None` when the shard does not have it.
    fn read(&mut self, name: &str) -> Result<Option<String>, String> {
        match self {
            Source::Tree(root) => match fs::read_to_string(root.join(name)) {
                Ok(content) => Ok(Some(content)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(format!(
                    "Failed to read {}: {}",
                    root.join(name).display(),
                    e
                )),
            },
            Source::Archive(archive) => archive.read_to_string(&format!("mutants.out/{}", name)),
        }
    }
}

/// Resolve a shard argument to something the top-level files can be read from.
///
/// Four shapes are accepted, because all four are things a person ends up
/// holding: the archive itself, a directory Bazel's `outputs.zip` unzipped to
/// (which has `mutants.out.zip` in it), the `mutants.out` tree, and a directory
/// holding one.
fn shard_source(dir: &Path) -> Result<Source, String> {
    if dir.is_file() {
        return Archive::open(dir).map(Source::Archive);
    }
    let archive = dir.join(report::ARCHIVE_NAME);
    if archive.is_file() {
        return Archive::open(&archive).map(Source::Archive);
    }
    if dir.join("outcomes.json").is_file() {
        return Ok(Source::Tree(dir.to_path_buf()));
    }
    let nested = dir.join("mutants.out");
    if nested.join("outcomes.json").is_file() {
        return Ok(Source::Tree(nested));
    }
    Err(format!(
        "{} is neither a {} nor a mutants.out nor a directory holding one",
        dir.display(),
        report::ARCHIVE_NAME
    ))
}

fn read_shard(dir: &Path) -> Result<Shard, String> {
    let mut source = shard_source(dir)?;
    let text = source.read("outcomes.json")?.ok_or_else(|| {
        format!(
            "{} has no outcomes.json, so it is not a shard's report",
            dir.display()
        )
    })?;
    let outcomes: Value = serde_json::from_str(&text)
        .map_err(|e| format!("Failed to parse {}'s outcomes.json: {}", dir.display(), e))?;

    let mut categories = BTreeMap::new();
    for file in CATEGORY_FILES {
        // A shard that produced nothing in a category may not have the file at
        // all; that is not a reason to refuse to merge the rest.
        let content = source.read(file)?.unwrap_or_default();
        let names: Vec<String> = content
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
        categories.insert((*file).to_string(), names);
    }

    Ok(Shard {
        name: dir.display().to_string(),
        outcomes,
        categories,
    })
}

pub fn merge_dirs(dirs: &[PathBuf]) -> Result<Merged, String> {
    let shards: Vec<Shard> = dirs
        .iter()
        .map(|dir| read_shard(dir))
        .collect::<Result<_, _>>()?;
    Ok(merge(&shards))
}

/// The string field `key`, or `None` when it is missing or not a string.
fn string_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn u64_field(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// cargo-mutants' precedence, over the merged totals rather than one shard's.
///
/// A shard whose baseline failed keeps the whole merged run at
/// `BaselineFailed`: the mutants the other shards evaluated say nothing about a
/// tree that does not build. The rest mirrors `LabOutcome::exit_code`.
fn merged_exit_code(any_baseline_failed: bool, timeout: u64, missed: u64) -> (i32, &'static str) {
    if any_baseline_failed {
        (4, "BaselineFailed")
    } else if timeout > 0 {
        (3, "Timeout")
    } else if missed > 0 {
        (2, "FoundProblems")
    } else {
        (0, "Success")
    }
}

fn merge(shards: &[Shard]) -> Merged {
    let mut totals: BTreeMap<&str, u64> = COUNTERS.iter().map(|k| (*k, 0)).collect();
    let mut start_time: Option<String> = None;
    let mut end_time: Option<String> = None;
    let mut outcomes: Vec<Value> = Vec::new();
    let mut per_shard: Vec<Value> = Vec::new();
    let mut any_baseline_failed = false;

    for shard in shards {
        for key in COUNTERS {
            *totals.get_mut(key).expect("counters are pre-seeded") +=
                u64_field(&shard.outcomes, key);
        }

        // RFC 3339 in UTC with a fixed-width date and time, so the earliest
        // start and the latest end are the lexicographic extremes. A fraction
        // is only ever appended, which does not disturb that.
        if let Some(value) = string_field(&shard.outcomes, "start_time") {
            if start_time.as_deref().is_none_or(|current| value < current) {
                start_time = Some(value.to_string());
            }
        }
        if let Some(value) = string_field(&shard.outcomes, "end_time") {
            if end_time.as_deref().is_none_or(|current| value > current) {
                end_time = Some(value.to_string());
            }
        }

        let exit_code = shard.outcomes.get("exit_code").and_then(Value::as_i64);
        if exit_code == Some(4) {
            any_baseline_failed = true;
        }
        per_shard.push(json!({
            "shard": shard.name,
            "exit_code": exit_code,
            "exit_code_name": string_field(&shard.outcomes, "exit_code_name"),
            "total_mutants": u64_field(&shard.outcomes, "total_mutants"),
            "missed": u64_field(&shard.outcomes, "missed"),
            "caught": u64_field(&shard.outcomes, "caught"),
            "timeout": u64_field(&shard.outcomes, "timeout"),
            "unviable": u64_field(&shard.outcomes, "unviable"),
        }));

        // Tagged with their shard, because a scenario index is only unique
        // within one, and because the log and diff for it live over there.
        if let Some(shard_outcomes) = shard.outcomes.get("outcomes").and_then(Value::as_array) {
            for outcome in shard_outcomes {
                let mut tagged = outcome.clone();
                if let Some(object) = tagged.as_object_mut() {
                    object.insert("shard".to_string(), json!(shard.name));
                }
                outcomes.push(tagged);
            }
        }
    }

    let mut categories: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for file in CATEGORY_FILES {
        // Sorted and deduplicated: shards partition the mutant list, so a name
        // in two of them means the same mutant was evaluated twice -- which
        // `--runs_per_test` does -- and it is still one mutant.
        let names: BTreeSet<&str> = shards
            .iter()
            .filter_map(|shard| shard.categories.get(*file))
            .flat_map(|names| names.iter().map(String::as_str))
            .collect();
        categories.insert(
            (*file).to_string(),
            names.into_iter().map(str::to_string).collect(),
        );
    }

    let missed = totals["missed"];
    let timeout = totals["timeout"];
    let (exit_code, exit_code_name) = merged_exit_code(any_baseline_failed, timeout, missed);
    let viable = totals["total_mutants"].saturating_sub(totals["unviable"]);

    let mut object = Map::new();
    object.insert("start_time".to_string(), json!(start_time));
    object.insert("end_time".to_string(), json!(end_time));
    object.insert("exit_code".to_string(), json!(exit_code));
    object.insert("exit_code_name".to_string(), json!(exit_code_name));
    for key in COUNTERS {
        object.insert((*key).to_string(), json!(totals[key]));
    }
    object.insert("viable".to_string(), json!(viable));
    object.insert("shards".to_string(), json!(per_shard));
    object.insert("outcomes".to_string(), json!(outcomes));

    Merged {
        outcomes_json: format!(
            "{}\n",
            serde_json::to_string_pretty(&Value::Object(object)).unwrap_or_default()
        ),
        summary_md: summary_markdown(
            &totals,
            viable,
            exit_code,
            exit_code_name,
            &per_shard,
            categories
                .get("missed.txt")
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        ),
        categories,
    }
}

fn summary_markdown(
    totals: &BTreeMap<&str, u64>,
    viable: u64,
    exit_code: i32,
    exit_code_name: &str,
    per_shard: &[Value],
    missed: &[String],
) -> String {
    let mut out = String::from("# Mutation testing summary\n\n");

    out.push_str(&format!(
        "{} mutants tested across {} shard(s).\n\n",
        totals["total_mutants"],
        per_shard.len()
    ));

    if viable > 0 {
        let score = totals["caught"] as f64 / viable as f64 * 100.0;
        out.push_str(&format!(
            "**Caught {} of {} viable mutants ({:.0}%)**",
            totals["caught"], viable, score
        ));
        if totals["unviable"] > 0 {
            out.push_str(&format!("; {} unviable excluded", totals["unviable"]));
        }
        out.push_str(".\n\n");
    } else {
        out.push_str("**No viable mutants**: every mutant failed to compile.\n\n");
    }
    out.push_str(&format!(
        "Exit code {} ({}).\n\n",
        exit_code, exit_code_name
    ));

    out.push_str("| Shard | Exit | Tested | Caught | Missed | Timeout | Unviable |\n");
    out.push_str("| ----- | ---- | ------ | ------ | ------ | ------- | -------- |\n");
    for shard in per_shard {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} |\n",
            string_field(shard, "shard").unwrap_or("?"),
            string_field(shard, "exit_code_name").unwrap_or("?"),
            u64_field(shard, "total_mutants"),
            u64_field(shard, "caught"),
            u64_field(shard, "missed"),
            u64_field(shard, "timeout"),
            u64_field(shard, "unviable"),
        ));
    }
    out.push('\n');

    if missed.is_empty() {
        out.push_str("No missed mutants.\n\n");
    } else {
        out.push_str(&format!("## Missed mutants ({})\n\n", missed.len()));
        for name in missed {
            out.push_str(&format!("- `{}`\n", name));
        }
        out.push('\n');
    }

    out.push_str(
        "Diffs and per-scenario logs are not merged: they are named per scenario \
and a scenario index is only unique within its shard. Look in that shard's own \
`mutants.out.zip`, under `diff/` and `log/`.\n",
    );
    out
}

fn write_merged(merged: &Merged, out: &Path) -> Result<(), String> {
    fs::create_dir_all(out).map_err(|e| format!("Failed to create {}: {}", out.display(), e))?;

    let write = |name: &str, content: &str| -> Result<(), String> {
        let path = out.join(name);
        fs::write(&path, content).map_err(|e| format!("Failed to write {}: {}", path.display(), e))
    };

    write("outcomes.json", &merged.outcomes_json)?;
    write("summary.md", &merged.summary_md)?;
    for (name, entries) in &merged.categories {
        let mut content = entries.join("\n");
        if !content.is_empty() {
            content.push('\n');
        }
        write(name, &content)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shard(name: &str, outcomes: Value, missed: &[&str], caught: &[&str]) -> Shard {
        let mut categories: BTreeMap<String, Vec<String>> = CATEGORY_FILES
            .iter()
            .map(|f| ((*f).to_string(), Vec::new()))
            .collect();
        categories.insert(
            "missed.txt".to_string(),
            missed.iter().map(|s| s.to_string()).collect(),
        );
        categories.insert(
            "caught.txt".to_string(),
            caught.iter().map(|s| s.to_string()).collect(),
        );
        Shard {
            name: name.to_string(),
            outcomes,
            categories,
        }
    }

    fn counts(total: u64, caught: u64, missed: u64, timeout: u64, unviable: u64) -> Value {
        json!({
            "start_time": "2026-08-09T10:00:00Z",
            "end_time": "2026-08-09T10:01:00Z",
            "exit_code": if missed > 0 { 2 } else { 0 },
            "exit_code_name": if missed > 0 { "FoundProblems" } else { "Success" },
            "total_mutants": total,
            "caught": caught,
            "missed": missed,
            "timeout": timeout,
            "unviable": unviable,
            "success": 0,
            "failure": 0,
            "outcomes": [],
        })
    }

    #[test]
    fn counters_are_summed_across_shards() {
        let merged = merge(&[
            shard("shard0", counts(10, 8, 1, 0, 1), &["a"], &[]),
            shard("shard1", counts(7, 5, 2, 0, 0), &["b", "c"], &[]),
        ]);
        let value: Value = serde_json::from_str(&merged.outcomes_json).expect("valid json");
        assert_eq!(value["total_mutants"], 17);
        assert_eq!(value["caught"], 13);
        assert_eq!(value["missed"], 3);
        assert_eq!(value["unviable"], 1);
        // Viable excludes the unviable, as the per-shard score does.
        assert_eq!(value["viable"], 16);
    }

    #[test]
    fn the_run_spans_the_earliest_start_and_the_latest_end() {
        let mut early = counts(1, 1, 0, 0, 0);
        early["start_time"] = json!("2026-08-09T09:00:00Z");
        early["end_time"] = json!("2026-08-09T09:30:00Z");
        let mut late = counts(1, 1, 0, 0, 0);
        late["start_time"] = json!("2026-08-09T09:05:00Z");
        late["end_time"] = json!("2026-08-09T09:45:00Z");

        let merged = merge(&[shard("s1", late, &[], &[]), shard("s0", early, &[], &[])]);
        let value: Value = serde_json::from_str(&merged.outcomes_json).expect("valid json");
        assert_eq!(value["start_time"], "2026-08-09T09:00:00Z");
        assert_eq!(value["end_time"], "2026-08-09T09:45:00Z");
    }

    #[test]
    fn a_failed_baseline_in_one_shard_decides_the_merged_code() {
        // Even though the other shard found nothing wrong, and even though a
        // timeout would otherwise outrank a clean run.
        let mut broken = counts(0, 0, 0, 0, 0);
        broken["exit_code"] = json!(4);
        broken["exit_code_name"] = json!("BaselineFailed");
        let merged = merge(&[
            shard("shard0", counts(5, 5, 0, 0, 0), &[], &[]),
            shard("shard1", broken, &[], &[]),
        ]);
        let value: Value = serde_json::from_str(&merged.outcomes_json).expect("valid json");
        assert_eq!(value["exit_code"], 4);
        assert_eq!(value["exit_code_name"], "BaselineFailed");
    }

    #[test]
    fn a_timeout_outranks_a_survivor() {
        let merged = merge(&[
            shard("shard0", counts(2, 1, 1, 0, 0), &["a"], &[]),
            shard("shard1", counts(2, 1, 0, 1, 0), &[], &[]),
        ]);
        let value: Value = serde_json::from_str(&merged.outcomes_json).expect("valid json");
        assert_eq!(value["exit_code"], 3);
    }

    #[test]
    fn category_lists_are_sorted_and_deduplicated() {
        // `--runs_per_test` evaluates the same mutant in more than one shard;
        // it is still one mutant.
        let merged = merge(&[
            shard("shard0", counts(2, 0, 2, 0, 0), &["z", "a"], &[]),
            shard("shard1", counts(1, 0, 1, 0, 0), &["a"], &[]),
        ]);
        assert_eq!(merged.categories["missed.txt"], vec!["a", "z"]);
    }

    #[test]
    fn every_shards_outcomes_are_kept_and_tagged() {
        let mut first = counts(1, 1, 0, 0, 0);
        first["outcomes"] = json!([{"scenario": "one"}]);
        let mut second = counts(1, 1, 0, 0, 0);
        second["outcomes"] = json!([{"scenario": "two"}]);

        let merged = merge(&[
            shard("shard0", first, &[], &[]),
            shard("shard1", second, &[], &[]),
        ]);
        let value: Value = serde_json::from_str(&merged.outcomes_json).expect("valid json");
        let outcomes = value["outcomes"].as_array().expect("outcomes array");
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0]["shard"], "shard0");
        assert_eq!(outcomes[1]["shard"], "shard1");
    }

    /// Write a shard's `mutants.out` tree under `base`, and return its path.
    fn shard_tree(base: &Path, missed: &str) -> PathBuf {
        let root = base.join("mutants.out");
        fs::create_dir_all(root.join("log")).expect("tree");
        fs::write(
            root.join("outcomes.json"),
            serde_json::to_string(&counts(2, 1, 1, 0, 0)).expect("json"),
        )
        .expect("outcomes.json");
        fs::write(root.join("missed.txt"), format!("{}\n", missed)).expect("missed.txt");
        // Not merged, and not extracted either: proof that a zipped shard is
        // read without unpacking the bulky half of it.
        fs::write(root.join("log").join("0000_x.log"), "noise").expect("log");
        root
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mutants_merge_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn a_shard_is_read_from_a_tree_or_from_its_archive() {
        let base = temp_dir("sources");
        let tree = shard_tree(&base, "lib.rs: replace a");
        let holder = base.join("outputs");
        fs::create_dir_all(&holder).expect("holder");
        let archive = holder.join(report::ARCHIVE_NAME);
        crate::ziparchive::write_dir(&tree, "mutants.out", &archive).expect("archive");

        // The tree, the directory holding it, the archive, and the directory
        // holding the archive -- every shape a person ends up pointing at.
        for shard in [tree.clone(), base.clone(), archive.clone(), holder.clone()] {
            let read = read_shard(&shard).unwrap_or_else(|e| panic!("{}: {}", shard.display(), e));
            assert_eq!(
                read.categories["missed.txt"],
                vec!["lib.rs: replace a".to_string()],
                "{}",
                shard.display()
            );
            assert_eq!(read.outcomes["total_mutants"], 2, "{}", shard.display());
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_directory_that_is_not_a_shard_is_named_in_the_error() {
        let base = temp_dir("not_a_shard");
        let error = match read_shard(&base) {
            Err(error) => error,
            Ok(_) => panic!("an empty directory is not a shard"),
        };
        assert!(error.contains(&base.display().to_string()), "{}", error);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn the_summary_names_every_shard_and_every_survivor() {
        let merged = merge(&[
            shard("shard0", counts(3, 2, 1, 0, 0), &["lib.rs: replace a"], &[]),
            shard("shard1", counts(3, 3, 0, 0, 0), &[], &[]),
        ]);
        assert!(merged.summary_md.contains("| shard0 |"));
        assert!(merged.summary_md.contains("| shard1 |"));
        assert!(merged.summary_md.contains("lib.rs: replace a"));
        assert!(merged.summary_md.contains("Caught 5 of 6 viable mutants"));
    }
}
