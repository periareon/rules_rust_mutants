//! `mutants.out` artifacts.
//!
//! cargo-mutants writes a `mutants.out` directory next to the tree. Under
//! Bazel the equivalent is `$TEST_UNDECLARED_OUTPUTS_DIR`, which Bazel zips
//! into `test.outputs/outputs.zip` for the target — so no attribute is needed
//! to opt in, and the artifacts survive on CI.
//!
//! The tree itself is built in scratch space and handed to Bazel as one
//! `mutants.out.zip` at the end of the run. Bazel runs `file(1)` over every
//! undeclared output to build its manifest, and a campaign leaves two files per
//! mutant, so a remote executor without `file` in its image logged hundreds of
//! `file: command not found` lines per shard. One archive is one line, and one
//! thing to download. See [`crate::ziparchive`].
//!
//! We ship upstream's `outcomes.json`, `mutants.json`, the four `.txt` lists,
//! `log/` and `diff/`, plus two extensions: `not_run.txt` (mutants skipped
//! because the Bazel test deadline was approaching) and `annotations.txt`.
//!
//! `lock.json` is deliberately not written: every Bazel test gets a private
//! output directory, so there is nothing to lock against.
//!
//! ## Why `annotations.txt` rather than `::warning` on stdout
//!
//! GitHub only scrapes workflow *step* stdout for `::warning` commands. Under
//! `bazel test` the runner's stdout goes into a test log, so emitting the
//! commands directly would silently do nothing. Writing them to a file lets a
//! workflow step `cat` it afterwards. Note also that the annotation decision
//! is made here, in the runner's own environment — `PASSTHROUGH_ENV_VARS`
//! governs the compile/test subprocesses and must not gain `GITHUB_*`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::outcome::{ExitCode, LabOutcome, Mutant, ScenarioOutcome, SummaryOutcome};

/// The archive Bazel collects, and the directory it unzips to.
pub const ARCHIVE_NAME: &str = "mutants.out.zip";
const TREE_NAME: &str = "mutants.out";

pub struct Output {
    /// The `mutants.out` directory, live on disk while the campaign runs.
    pub root: PathBuf,
    log_dir: PathBuf,
    diff_dir: PathBuf,
    start_time: SystemTime,
    /// `$TEST_UNDECLARED_OUTPUTS_DIR`, when there is one: where
    /// [`ARCHIVE_NAME`] goes for Bazel to collect.
    undeclared_outputs: Option<PathBuf>,
}

/// A `SystemTime` as RFC 3339 in UTC, e.g. `2026-08-09T12:34:56.789Z`.
///
/// Hand-rolled rather than pulled from a date-time crate. This is the only
/// place the runner formats a time, and the crate that used to do it brought
/// the whole IANA time-zone machinery with it.
///
/// The output matches what that crate produced, which is what
/// `mutants.out/outcomes.json` has always contained: a fractional part only
/// when there is one, with trailing zeros trimmed.
fn rfc3339_utc(time: SystemTime) -> String {
    // Before the epoch is not a time this can be asked about -- it is `now()`
    // at two points in one process -- and a clock that far wrong has bigger
    // problems than a misformatted field.
    let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since_epoch.as_secs() as i64;
    let nanos = since_epoch.subsec_nanos();

    let days = secs.div_euclid(86_400);
    let seconds_of_day = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);

    let mut out = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        year,
        month,
        day,
        seconds_of_day / 3600,
        (seconds_of_day % 3600) / 60,
        seconds_of_day % 60,
    );
    if nanos != 0 {
        let fraction = format!("{:09}", nanos);
        out.push('.');
        out.push_str(fraction.trim_end_matches('0'));
    }
    out.push('Z');
    out
}

/// Howard Hinnant's `civil_from_days`: a day number since 1970-01-01 to a date.
///
/// The proleptic Gregorian calendar with no branches for leap years, which is
/// why it is worth copying rather than reinventing. See
/// <https://howardhinnant.github.io/date_algorithms.html#civil_from_days>.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// Make a mutant name safe to use as a filename.
fn slugify(name: &str) -> String {
    let mut slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    // Keep filenames well clear of PATH_MAX; the index already disambiguates.
    slug.truncate(120);
    slug
}

impl Output {
    /// Build the tree under `scratch_base`, to be archived into
    /// `$TEST_UNDECLARED_OUTPUTS_DIR` when there is one.
    ///
    /// Outside `bazel test` there is no undeclared-outputs directory, and the
    /// tree in scratch space is the whole artifact — which is what a person
    /// running the binary by hand wants anyway.
    pub fn for_bazel_test(scratch_base: &Path) -> Result<Output, String> {
        let undeclared = std::env::var_os("TEST_UNDECLARED_OUTPUTS_DIR").map(PathBuf::from);
        Output::create(scratch_base, undeclared)
    }

    /// Create the output directory under an explicit base.
    ///
    /// The environment is read by [`Output::for_bazel_test`] rather than here,
    /// so that tests get a directory of their own instead of all racing on the
    /// one Bazel handed the enclosing test.
    pub fn create(base: &Path, undeclared_outputs: Option<PathBuf>) -> Result<Output, String> {
        let root = base.join(TREE_NAME);
        let log_dir = root.join("log");
        let diff_dir = root.join("diff");
        for dir in [&root, &log_dir, &diff_dir] {
            fs::create_dir_all(dir)
                .map_err(|e| format!("Failed to create {}: {}", dir.display(), e))?;
        }
        Ok(Output {
            root,
            log_dir,
            diff_dir,
            start_time: SystemTime::now(),
            undeclared_outputs,
        })
    }

    /// Whether the artifacts end up in `test.outputs/outputs.zip`.
    pub fn collected_by_bazel(&self) -> bool {
        self.undeclared_outputs.is_some()
    }

    /// Path of the log file for one scenario. `index` keeps names unique even
    /// when two mutants slugify to the same string.
    pub fn scenario_log(&self, index: usize, name: &str) -> PathBuf {
        self.log_dir
            .join(format!("{:04}_{}.log", index, slugify(name)))
    }

    fn write(&self, relative: &str, content: &str) -> Result<(), String> {
        let path = self.root.join(relative);
        fs::write(&path, content).map_err(|e| format!("Failed to write {}: {}", path.display(), e))
    }

    fn write_diffs(&self, lab: &LabOutcome) -> Result<(), String> {
        for (index, outcome) in lab.mutant_outcomes().enumerate() {
            let Some(mutant) = outcome.scenario.mutant() else {
                continue;
            };
            let path = self
                .diff_dir
                .join(format!("{:04}_{}.diff", index, slugify(&mutant.name)));
            fs::write(&path, &mutant.diff)
                .map_err(|e| format!("Failed to write {}: {}", path.display(), e))?;
        }
        Ok(())
    }

    /// Write everything that can only be known once the campaign is over.
    pub fn finish(
        &self,
        lab: &LabOutcome,
        not_run: &[Arc<Mutant>],
        exit_code: ExitCode,
    ) -> Result<(), String> {
        let end_time = SystemTime::now();

        self.write(
            "outcomes.json",
            &outcomes_json(lab, self.start_time, end_time, exit_code),
        )?;
        self.write("mutants.json", &mutants_json(lab, not_run))?;

        for (summary, file) in [
            (SummaryOutcome::CaughtMutant, "caught.txt"),
            (SummaryOutcome::MissedMutant, "missed.txt"),
            (SummaryOutcome::Timeout, "timeout.txt"),
            (SummaryOutcome::Unviable, "unviable.txt"),
        ] {
            let names: Vec<&str> = lab
                .outcomes_with_summary(summary)
                .filter_map(|o| o.scenario.mutant())
                .map(|m| m.name.as_str())
                .collect();
            self.write(file, &join_lines(&names))?;
        }

        let not_run_names: Vec<&str> = not_run.iter().map(|m| m.name.as_str()).collect();
        self.write("not_run.txt", &join_lines(&not_run_names))?;

        self.write("annotations.txt", &annotations(lab))?;
        self.write_diffs(lab)?;
        self.archive()?;

        Ok(())
    }

    /// Hand the finished tree to Bazel as a single archive.
    ///
    /// Nothing is written until here, which is the one cost of this shape: a
    /// runner that Bazel SIGKILLs leaves no artifacts at all, where before it
    /// left whatever had been written so far. The runner stops starting
    /// scenarios `DEADLINE_MARGIN` before Bazel's deadline for exactly this
    /// reason, so the window is the time it takes to write the report.
    fn archive(&self) -> Result<(), String> {
        let Some(dir) = &self.undeclared_outputs else {
            return Ok(());
        };
        fs::create_dir_all(dir)
            .map_err(|e| format!("Failed to create {}: {}", dir.display(), e))?;
        crate::ziparchive::write_dir(&self.root, TREE_NAME, &dir.join(ARCHIVE_NAME))
    }
}

fn join_lines(items: &[&str]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut s = items.join("\n");
    s.push('\n');
    s
}

fn scenario_json(outcome: &ScenarioOutcome) -> Value {
    let scenario = match outcome.scenario.mutant() {
        Some(mutant) => json!({ "Mutant": mutant_json(mutant) }),
        None => json!("Baseline"),
    };
    json!({
        "scenario": scenario,
        "summary": outcome.summary().name(),
        "phase_results": outcome
            .phase_results
            .iter()
            .map(|pr| json!({
                "phase": pr.phase.name(),
                "duration": pr.duration.as_secs_f64(),
                "process_status": pr.process_status.as_json(),
                // `&*` so serde sees the `Vec`, not the `Arc`: the JSON shape is a
                // contract and serde_json has no `rc` feature enabled here anyway.
                "argv": &*pr.argv,
            }))
            .collect::<Vec<_>>(),
    })
}

fn mutant_json(mutant: &Mutant) -> Value {
    json!({
        "file": crate::display_path(&mutant.source_path),
        "name": mutant.name,
        "unlocated_name": mutant.unlocated_name,
        "genre": mutant.genre,
        "description": mutant.description,
        "span": {
            "start": {"line": mutant.span_start_line, "column": mutant.span_start_column},
            "end": {"line": mutant.span_end_line, "column": mutant.span_end_column},
        },
    })
}

fn outcomes_json(
    lab: &LabOutcome,
    start_time: SystemTime,
    end_time: SystemTime,
    exit_code: ExitCode,
) -> String {
    let value = json!({
        "start_time": rfc3339_utc(start_time),
        "end_time": rfc3339_utc(end_time),
        // Bazel can only report pass/fail, so the code cargo-mutants itself
        // would have returned is recorded here as well as on stdout.
        "exit_code": exit_code as i32,
        "exit_code_name": exit_code.name(),
        "total_mutants": lab.total_mutants,
        "missed": lab.missed,
        "caught": lab.caught,
        "timeout": lab.timeout,
        "unviable": lab.unviable,
        "success": lab.success,
        "failure": lab.failure,
        "viable": lab.viable(),
        "outcomes": lab.outcomes.iter().map(scenario_json).collect::<Vec<_>>(),
    });
    format!(
        "{}\n",
        serde_json::to_string_pretty(&value).unwrap_or_default()
    )
}

fn mutants_json(lab: &LabOutcome, not_run: &[Arc<Mutant>]) -> String {
    let mut items: Vec<Value> = lab
        .mutant_outcomes()
        .filter_map(|o| o.scenario.mutant())
        .map(mutant_json)
        .collect();
    items.extend(not_run.iter().map(|mutant| mutant_json(mutant)));
    format!(
        "{}\n",
        serde_json::to_string_pretty(&Value::Array(items)).unwrap_or_default()
    )
}

/// GitHub workflow-command annotations for every missed mutant.
fn annotations(lab: &LabOutcome) -> String {
    let mut out = String::new();
    for outcome in lab.outcomes_with_summary(SummaryOutcome::MissedMutant) {
        let Some(mutant) = outcome.scenario.mutant() else {
            continue;
        };
        out.push_str(&format!(
            "::warning file={file},line={line},col={col},endLine={endline},endCol={endcol},title=Missed mutant:: {message}\n",
            file = crate::display_path(&mutant.source_path),
            line = mutant.span_start_line,
            col = mutant.span_start_column,
            endline = mutant.span_end_line,
            endcol = mutant.span_end_column,
            message = mutant.description,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outcome::{Exit, Phase, PhaseResult, Scenario, ScenarioOutcome};
    use std::time::Duration;

    fn at(secs: u64, nanos: u32) -> SystemTime {
        UNIX_EPOCH + Duration::new(secs, nanos)
    }

    #[test]
    fn rfc3339_formats_the_epoch() {
        assert_eq!(rfc3339_utc(at(0, 0)), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn rfc3339_formats_a_leap_day() {
        // 2024-02-29T12:34:56Z, the case a hand-rolled calendar gets wrong.
        assert_eq!(rfc3339_utc(at(1_709_210_096, 0)), "2024-02-29T12:34:56Z");
    }

    #[test]
    fn rfc3339_formats_a_turn_of_century_non_leap_year() {
        // 1900 is not a leap year but 2000 is; 2100-03-01T00:00:00Z is on the
        // far side of the next century rule.
        assert_eq!(rfc3339_utc(at(4_107_542_400, 0)), "2100-03-01T00:00:00Z");
    }

    #[test]
    fn rfc3339_trims_trailing_zeros_from_the_fraction() {
        assert_eq!(rfc3339_utc(at(0, 500_000_000)), "1970-01-01T00:00:00.5Z");
    }

    #[test]
    fn rfc3339_keeps_full_nanosecond_precision() {
        assert_eq!(
            rfc3339_utc(at(0, 123_456_789)),
            "1970-01-01T00:00:00.123456789Z"
        );
    }

    #[test]
    fn rfc3339_omits_the_fraction_when_there_is_none() {
        assert!(!rfc3339_utc(at(1_709_210_096, 0)).contains('.'));
    }

    fn mutant(name: &str) -> Arc<Mutant> {
        Arc::new(Mutant {
            source_path: PathBuf::from("test/lib.rs"),
            name: format!("test/lib.rs:2:5: {}", name),
            unlocated_name: format!("test/lib.rs: {}", name),
            genre: "FnValue".to_string(),
            span_start_line: 2,
            span_end_line: 3,
            span_start_column: 5,
            span_end_column: 10,
            description: name.to_string(),
            diff: format!("--- test/lib.rs\n+++ {}\n@@ -1,1 +1,1 @@\n-a\n+b\n", name),
        })
    }

    fn phase(phase: Phase, process_status: Exit) -> PhaseResult {
        PhaseResult {
            phase,
            duration: Duration::from_millis(1500),
            process_status,
            argv: std::sync::Arc::new(vec!["rustc".to_string()]),
            output: String::new(),
        }
    }

    fn sample_lab() -> LabOutcome {
        let mut lab = LabOutcome::new();
        lab.add(ScenarioOutcome::new(
            Scenario::Baseline,
            vec![
                phase(Phase::Build, Exit::Success),
                phase(Phase::Test, Exit::Success),
            ],
        ));
        lab.add(ScenarioOutcome::new(
            Scenario::Mutant(mutant("caught one")),
            vec![
                phase(Phase::Build, Exit::Success),
                phase(Phase::Test, Exit::Failure(101)),
            ],
        ));
        lab.add(ScenarioOutcome::new(
            Scenario::Mutant(mutant("missed one")),
            vec![
                phase(Phase::Build, Exit::Success),
                phase(Phase::Test, Exit::Success),
            ],
        ));
        lab.add(ScenarioOutcome::new(
            Scenario::Mutant(mutant("unviable one")),
            vec![phase(Phase::Build, Exit::Failure(1))],
        ));
        lab
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mutants_report_{}_{}_{}",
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
    fn slugify_keeps_names_filesystem_safe() {
        assert_eq!(
            slugify("test/lib.rs:2:5: replace > with <="),
            "test_lib.rs_2_5__replace___with___"
        );
        assert_eq!(slugify(&"x".repeat(500)).len(), 120);
    }

    #[test]
    fn writes_the_upstream_artifact_set() {
        let base = temp_dir("artifacts");
        let output = Output::create(&base, None).expect("output dir");
        let lab = sample_lab();
        output
            .finish(&lab, &[mutant("not run one")], ExitCode::FoundProblems)
            .expect("artifacts should be written");

        for name in [
            "outcomes.json",
            "mutants.json",
            "caught.txt",
            "missed.txt",
            "timeout.txt",
            "unviable.txt",
            "not_run.txt",
            "annotations.txt",
        ] {
            assert!(
                output.root.join(name).exists(),
                "expected {} to be written",
                name
            );
        }
        // Every Bazel test has a private output dir, so there is nothing to
        // lock and no lock.json.
        assert!(!output.root.join("lock.json").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn txt_lists_partition_the_mutants_by_outcome() {
        let base = temp_dir("lists");
        let output = Output::create(&base, None).expect("output dir");
        output
            .finish(
                &sample_lab(),
                &[mutant("not run one")],
                ExitCode::FoundProblems,
            )
            .expect("artifacts should be written");

        let read = |name: &str| fs::read_to_string(output.root.join(name)).expect(name);
        assert!(read("caught.txt").contains("caught one"));
        assert!(!read("caught.txt").contains("missed one"));
        assert!(read("missed.txt").contains("missed one"));
        assert!(read("unviable.txt").contains("unviable one"));
        assert_eq!(read("timeout.txt"), "");
        assert!(read("not_run.txt").contains("not run one"));
        // The paths in these files are workspace-relative, not the basenames
        // cargo-mutants reports.
        assert!(read("caught.txt").starts_with("test/lib.rs:"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn annotations_cover_missed_mutants_only() {
        let annotations = annotations(&sample_lab());
        assert_eq!(annotations.lines().count(), 1);
        assert!(annotations.contains("file=test/lib.rs"));
        assert!(annotations.contains("line=2,col=5,endLine=3,endCol=10"));
        assert!(annotations.contains("title=Missed mutant:: missed one"));
        assert!(!annotations.contains("caught one"));
    }

    #[test]
    fn outcomes_json_records_the_upstream_exit_code() {
        let base = temp_dir("json");
        let output = Output::create(&base, None).expect("output dir");
        output
            .finish(&sample_lab(), &[], ExitCode::FoundProblems)
            .expect("artifacts should be written");

        let content = fs::read_to_string(output.root.join("outcomes.json")).expect("outcomes.json");
        let value: Value = serde_json::from_str(&content).expect("valid json");
        assert_eq!(value["exit_code"], 2);
        assert_eq!(value["exit_code_name"], "FoundProblems");
        assert_eq!(value["caught"], 1);
        assert_eq!(value["missed"], 1);
        assert_eq!(value["unviable"], 1);
        assert_eq!(value["viable"], 2);
        // The baseline is an outcome too, so 4 scenarios for 3 mutants.
        assert_eq!(value["outcomes"].as_array().expect("array").len(), 4);
        assert_eq!(value["total_mutants"], 3);
        // RFC3339 timestamps, matching upstream's format.
        assert!(
            value["start_time"]
                .as_str()
                .expect("start_time")
                .contains('T'),
            "{}",
            value["start_time"]
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn diffs_are_written_per_mutant() {
        let base = temp_dir("diffs");
        let output = Output::create(&base, None).expect("output dir");
        output
            .finish(&sample_lab(), &[], ExitCode::FoundProblems)
            .expect("artifacts should be written");

        let diffs: Vec<_> = fs::read_dir(output.root.join("diff"))
            .expect("diff dir")
            .filter_map(Result::ok)
            .collect();
        assert_eq!(diffs.len(), 3);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn scenario_logs_are_uniquely_named_for_identical_mutant_names() {
        let base = temp_dir("logs");
        let output = Output::create(&base, None).expect("output dir");
        let a = output.scenario_log(0, "test/lib.rs:1:1: same");
        let b = output.scenario_log(1, "test/lib.rs:1:1: same");
        assert_ne!(a, b);
        let _ = fs::remove_dir_all(&base);
    }
}
