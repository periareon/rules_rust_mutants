//! Outcome taxonomy for a mutation campaign.
//!
//! This is a port of cargo-mutants' `outcome.rs`, `process.rs` (`Exit`),
//! `scenario.rs` and `exit_code.rs`, kept deliberately close to upstream so
//! that a mutant scored here gets the same verdict it would get under
//! `cargo mutants`. The classification order in [`ScenarioOutcome::summary`]
//! in particular is load-bearing and must not be rearranged; see the comment
//! there.
//!
//! Deviations from upstream, all forced by running under Bazel rather than
//! cargo:
//!
//! * There is no `Phase::Check`. Upstream runs `cargo check` only under
//!   `--check`; we always build. `check_or_build_failed` keeps upstream's
//!   `phase != Test` formulation so adding a check phase later stays correct.
//! * `Scenario::Mutant` holds our own [`Mutant`], which carries the
//!   workspace-relative paths that `--Zmutate-file` does not report.

// This is a deliberately complete port: keeping the whole upstream surface
// (including accessors and enum variants this crate does not call yet) is what
// makes it reviewable against outcome.rs side by side, and the artifact
// writers consume the rest.
#![allow(dead_code)]

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// What phase of running a scenario.
///
/// Scenarios proceed through these phases in order; a phase that fails stops
/// the scenario, so later phases have no result.
#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy)]
pub enum Phase {
    Build,
    Test,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Phase::Build => "build",
            Phase::Test => "test",
        }
    }
}

impl fmt::Display for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.name())
    }
}

/// The result of running a single child process.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    /// Exited with status 0.
    Success,
    /// Exited with status non-0.
    Failure(i32),
    /// Exceeded its timeout, and killed.
    Timeout,
    /// Killed by some signal.
    Signalled(i32),
    /// Unknown or unexpected situation.
    Other,
}

impl Exit {
    pub fn is_success(self) -> bool {
        self == Exit::Success
    }

    pub fn is_timeout(self) -> bool {
        self == Exit::Timeout
    }

    /// Note that a timeout is deliberately *not* a failure. This is what makes
    /// a build that times out summarize as `Timeout` rather than `Unviable`.
    pub fn is_failure(self) -> bool {
        matches!(self, Exit::Failure(_))
    }

    pub fn as_json(self) -> serde_json::Value {
        match self {
            Exit::Success => serde_json::json!("Success"),
            Exit::Failure(code) => serde_json::json!({ "Failure": code }),
            Exit::Timeout => serde_json::json!("Timeout"),
            Exit::Signalled(signal) => serde_json::json!({ "Signalled": signal }),
            Exit::Other => serde_json::json!("Other"),
        }
    }
}

impl fmt::Display for Exit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Exit::Success => write!(f, "success"),
            Exit::Failure(code) => write!(f, "exit code {}", code),
            Exit::Timeout => write!(f, "timeout"),
            Exit::Signalled(signal) => write!(f, "killed by signal {}", signal),
            Exit::Other => write!(f, "unknown exit"),
        }
    }
}

/// One mutation of one source file.
///
/// `--Zmutate-file` treats the mutated file's own directory as the tree root,
/// so the `file` and `name` it reports are basename-relative. Both name fields
/// here have already been rewritten to be workspace-relative; see
/// `rewrite_mutant_name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mutant {
    /// Workspace-relative path of the mutated source file.
    pub source_path: std::path::PathBuf,
    /// Upstream `name(true)`: `path:line:col: description`.
    pub name: String,
    /// Upstream `name(false)`: `path: description`, with no line/col.
    ///
    /// Line numbers churn whenever anything above the mutant is edited, so
    /// this is the form used for anything that gets checked in.
    pub unlocated_name: String,
    /// cargo-mutants' `genre`, e.g. `FnValue` or `BinaryOperator`.
    pub genre: String,
    /// First line of the mutated span, 1-based inclusive.
    pub span_start_line: usize,
    /// Last line of the mutated span, 1-based inclusive.
    pub span_end_line: usize,
    /// First column of the mutated span, 1-based.
    pub span_start_column: usize,
    /// Last column of the mutated span, 1-based.
    pub span_end_column: usize,
    /// The change alone, with no path or location prefix, e.g.
    /// `replace add -> i32 with 0`. This is what GitHub annotations show.
    pub description: String,
    /// The unified diff, with paths rewritten to be workspace-relative.
    ///
    /// The mutated text itself is deliberately not kept. Enumeration applies
    /// the diff and checks the result, then discards it: holding every mutant's
    /// full copy of its source file for the length of a campaign costs
    /// `mutants x file size`, and a scenario re-applies the diff when it needs
    /// the text, which takes microseconds against a file already in memory.
    pub diff: String,
}

/// A scenario is either a baseline build+test with no mutations, or one mutant.
///
/// The mutant is shared rather than owned: it is copied into a scenario, into a
/// shard selection and into a diff selection, and carries its diff through all
/// of them.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum Scenario {
    Baseline,
    Mutant(Arc<Mutant>),
}

impl fmt::Display for Scenario {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Scenario::Baseline => f.write_str("baseline"),
            Scenario::Mutant(mutant) => f.write_str(&mutant.name),
        }
    }
}

impl Scenario {
    pub fn is_mutant(&self) -> bool {
        matches!(self, Scenario::Mutant { .. })
    }

    pub fn mutant(&self) -> Option<&Mutant> {
        match self {
            Scenario::Baseline => None,
            Scenario::Mutant(mutant) => Some(mutant.as_ref()),
        }
    }
}

/// The result of running one phase of a scenario.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PhaseResult {
    pub phase: Phase,
    pub duration: Duration,
    pub process_status: Exit,
    /// The command that was run, as an argv list.
    ///
    /// Shared rather than owned: it is the same list for every scenario a
    /// worker runs -- the rustc invocation against that worker's tree, or the
    /// test binary in it -- and a campaign holds one `PhaseResult` per phase
    /// per mutant. Cloning the argv per scenario meant holding one copy of a
    /// full rustc command line, which for a real crate is hundreds of
    /// `--extern` and `-L` arguments, per mutant.
    pub argv: Arc<Vec<String>>,
    /// The tail of the combined stdout/stderr, used for failure reporting.
    ///
    /// Bounded by [`captured_output`]: the whole log is already on disk under
    /// `mutants.out/log/`, and a campaign holds one of these per phase per
    /// mutant. A build that emits a megabyte of rustc diagnostics used to keep
    /// that megabyte in memory for the rest of the run.
    pub output: String,
}

/// How much of a phase's output to keep in memory.
///
/// Public because `read_log_tail` in runner.rs reads exactly this much off the
/// end of a log rather than reading the whole thing and throwing the front
/// away; the two have to agree or the results differ.
pub const MAX_CAPTURED_OUTPUT: usize = 8 * 1024;

/// Keep the tail of a phase's output, noting anything dropped.
///
/// The tail rather than the head: it is where rustc's `error: aborting due to`
/// and libtest's `test result:` are. Anything that has to be *classified* --
/// the infrastructure-failure patterns in particular -- is matched against the
/// full text when it is read, before it reaches here.
pub fn captured_output(output: String) -> String {
    if output.len() <= MAX_CAPTURED_OUTPUT {
        return output;
    }
    // On a character boundary, so the result is still valid UTF-8.
    let mut start = output.len() - MAX_CAPTURED_OUTPUT;
    while start < output.len() && !output.is_char_boundary(start) {
        start += 1;
    }
    format!(
        "[{} earlier bytes omitted; the full log is in mutants.out/log/]\n{}",
        start,
        &output[start..]
    )
}

impl PhaseResult {
    pub fn is_success(&self) -> bool {
        self.process_status.is_success()
    }
}

/// The result of running one scenario.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ScenarioOutcome {
    pub scenario: Scenario,
    pub phase_results: Vec<PhaseResult>,
    /// Collapsed once, at construction. The report and the artifact writers
    /// between them walk the outcome list about ten times asking each entry for
    /// its summary, and the phase results do not change after this point.
    summary: SummaryOutcome,
}

impl ScenarioOutcome {
    pub fn new(scenario: Scenario, phase_results: Vec<PhaseResult>) -> ScenarioOutcome {
        assert!(
            !phase_results.is_empty(),
            "a scenario always runs at least the build phase",
        );
        let mut outcome = ScenarioOutcome {
            scenario,
            phase_results,
            summary: SummaryOutcome::Success,
        };
        outcome.summary = outcome.compute_summary();
        outcome
    }

    pub fn last_phase(&self) -> Phase {
        self.phase_results
            .last()
            .expect("phase_results is non-empty by construction")
            .phase
    }

    pub fn last_phase_result(&self) -> Exit {
        self.phase_results
            .last()
            .expect("phase_results is non-empty by construction")
            .process_status
    }

    pub fn phase_result(&self, phase: Phase) -> Option<&PhaseResult> {
        self.phase_results.iter().find(|pr| pr.phase == phase)
    }

    pub fn success(&self) -> bool {
        self.last_phase_result().is_success()
    }

    pub fn has_timeout(&self) -> bool {
        self.phase_results
            .iter()
            .any(|pr| pr.process_status.is_timeout())
    }

    pub fn check_or_build_failed(&self) -> bool {
        self.phase_results
            .iter()
            .any(|pr| pr.phase != Phase::Test && pr.process_status.is_failure())
    }

    /// True if this is a mutant whose tests failed.
    pub fn mutant_caught(&self) -> bool {
        self.scenario.is_mutant()
            && self.last_phase() == Phase::Test
            && self.last_phase_result().is_failure()
    }

    /// True if this is a mutant whose tests passed: a gap in the test suite.
    pub fn mutant_missed(&self) -> bool {
        self.scenario.is_mutant()
            && self.last_phase() == Phase::Test
            && self.last_phase_result().is_success()
    }

    /// Collapse the phase results to a single verdict.
    ///
    /// The order of these tests is significant and matches upstream exactly:
    ///
    /// * `check_or_build_failed` is tested *first*, so a mutant that does not
    ///   compile is `Unviable` rather than `CaughtMutant`. Scoring it as
    ///   caught inflates the score, because failing to compile says nothing
    ///   about whether the tests would have noticed the behaviour change.
    /// * `Exit::is_failure` is false for `Timeout`, so a *build* that times
    ///   out falls through `check_or_build_failed` to `has_timeout` and is
    ///   reported as `Timeout`, not `Unviable`.
    pub fn summary(&self) -> SummaryOutcome {
        self.summary
    }

    fn compute_summary(&self) -> SummaryOutcome {
        match self.scenario {
            Scenario::Baseline => {
                if self.has_timeout() {
                    SummaryOutcome::Timeout
                } else if self.success() {
                    SummaryOutcome::Success
                } else {
                    SummaryOutcome::Failure
                }
            }
            Scenario::Mutant(_) => {
                if self.check_or_build_failed() {
                    SummaryOutcome::Unviable
                } else if self.has_timeout() {
                    SummaryOutcome::Timeout
                } else if self.mutant_caught() {
                    SummaryOutcome::CaughtMutant
                } else if self.mutant_missed() {
                    SummaryOutcome::MissedMutant
                } else if self.success() {
                    SummaryOutcome::Success
                } else {
                    // Some unattributed failure; should be rare or impossible.
                    SummaryOutcome::Failure
                }
            }
        }
    }
}

/// Overall verdict for one scenario.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub enum SummaryOutcome {
    Success,
    CaughtMutant,
    MissedMutant,
    Unviable,
    Failure,
    Timeout,
}

impl SummaryOutcome {
    /// Upstream's serde name, used in `outcomes.json`.
    pub fn name(self) -> &'static str {
        match self {
            SummaryOutcome::Success => "Success",
            SummaryOutcome::CaughtMutant => "CaughtMutant",
            SummaryOutcome::MissedMutant => "MissedMutant",
            SummaryOutcome::Unviable => "Unviable",
            SummaryOutcome::Failure => "Failure",
            SummaryOutcome::Timeout => "Timeout",
        }
    }

    /// The short label used in the per-mutant listing.
    pub fn label(self) -> &'static str {
        match self {
            SummaryOutcome::Success => "SUCCESS",
            SummaryOutcome::CaughtMutant => "CAUGHT",
            SummaryOutcome::MissedMutant => "MISSED",
            SummaryOutcome::Unviable => "UNVIABLE",
            SummaryOutcome::Failure => "FAILURE",
            SummaryOutcome::Timeout => "TIMEOUT",
        }
    }

    /// The name accepted in the `fail_on` attribute.
    pub fn fail_on_key(self) -> &'static str {
        match self {
            SummaryOutcome::Success => "success",
            SummaryOutcome::CaughtMutant => "caught",
            SummaryOutcome::MissedMutant => "missed",
            SummaryOutcome::Unviable => "unviable",
            SummaryOutcome::Failure => "failure",
            SummaryOutcome::Timeout => "timeout",
        }
    }
}

/// Exit codes, matching cargo-mutants so CI can distinguish the cases.
///
/// This is *not* the process exit status of the Bazel test; Bazel only
/// understands pass/fail. The computed code is reported on stdout as
/// `MUTANTS_EXIT_CODE` and in `outcomes.json`, and then mapped to 0/1
/// according to the `fail_on` attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum ExitCode {
    /// Everything worked and all the mutants were caught.
    Success = 0,
    /// The wrong arguments, etc.
    Usage = 1,
    /// Found one or more mutants that were not caught by tests.
    FoundProblems = 2,
    /// One or more tests timed out.
    Timeout = 3,
    /// The tests are already failing in an unmutated tree.
    BaselineFailed = 4,
    /// An internal software error.
    Software = 70,
}

impl ExitCode {
    pub fn name(self) -> &'static str {
        match self {
            ExitCode::Success => "Success",
            ExitCode::Usage => "Usage",
            ExitCode::FoundProblems => "FoundProblems",
            ExitCode::Timeout => "Timeout",
            ExitCode::BaselineFailed => "BaselineFailed",
            ExitCode::Software => "Software",
        }
    }
}

/// The outcome of a whole campaign.
#[derive(Debug, Default)]
pub struct LabOutcome {
    pub outcomes: Vec<ScenarioOutcome>,
    pub total_mutants: usize,
    pub missed: usize,
    pub caught: usize,
    pub timeout: usize,
    pub unviable: usize,
    pub success: usize,
    /// Mutants whose outcome did not fit any other bucket.
    pub failure: usize,
}

impl LabOutcome {
    pub fn new() -> LabOutcome {
        LabOutcome::default()
    }

    pub fn add(&mut self, outcome: ScenarioOutcome) {
        if outcome.scenario.is_mutant() {
            self.total_mutants += 1;
            match outcome.summary() {
                SummaryOutcome::CaughtMutant => self.caught += 1,
                SummaryOutcome::MissedMutant => self.missed += 1,
                SummaryOutcome::Timeout => self.timeout += 1,
                SummaryOutcome::Unviable => self.unviable += 1,
                SummaryOutcome::Success => self.success += 1,
                SummaryOutcome::Failure => self.failure += 1,
            }
        }
        self.outcomes.push(outcome);
    }

    /// Mutants that actually compiled, i.e. the ones the score is over.
    ///
    /// Unviable mutants say nothing about test quality, so including them in
    /// the denominator would make a crate look better the more of its mutants
    /// fail to build.
    pub fn viable(&self) -> usize {
        self.total_mutants - self.unviable
    }

    /// The score over viable mutants, or `None` when there are none.
    pub fn score(&self) -> Option<f64> {
        let viable = self.viable();
        if viable == 0 {
            None
        } else {
            Some(self.caught as f64 / viable as f64)
        }
    }

    /// The number this tool reported as "caught" before the taxonomy change.
    ///
    /// Only used for the migration banner.
    pub fn legacy_caught(&self) -> usize {
        self.caught + self.unviable + self.timeout + self.failure
    }

    pub fn mutant_outcomes(&self) -> impl Iterator<Item = &ScenarioOutcome> {
        self.outcomes.iter().filter(|o| o.scenario.is_mutant())
    }

    pub fn outcomes_with_summary(
        &self,
        summary: SummaryOutcome,
    ) -> impl Iterator<Item = &ScenarioOutcome> {
        self.mutant_outcomes()
            .filter(move |o| o.summary() == summary)
    }

    /// Upstream's exit code for this campaign.
    pub fn exit_code(&self) -> ExitCode {
        if self
            .outcomes
            .iter()
            .any(|o| !o.scenario.is_mutant() && !o.success())
        {
            ExitCode::BaselineFailed
        } else if self.timeout > 0 {
            ExitCode::Timeout
        } else if self.missed > 0 {
            ExitCode::FoundProblems
        } else {
            ExitCode::Success
        }
    }

    /// A one-line summary in upstream's phrasing.
    pub fn summary_string(&self) -> String {
        let mut s = format!(
            "{} mutant{} tested: ",
            self.total_mutants,
            if self.total_mutants == 1 { "" } else { "s" }
        );
        let mut by_outcome: Vec<String> = Vec::new();
        if self.missed != 0 {
            by_outcome.push(format!("{} missed", self.missed));
        }
        if self.caught != 0 {
            by_outcome.push(format!("{} caught", self.caught));
        }
        if self.unviable != 0 {
            by_outcome.push(format!("{} unviable", self.unviable));
        }
        if self.timeout != 0 {
            by_outcome.push(format!("{} timeouts", self.timeout));
        }
        if self.success != 0 {
            by_outcome.push(format!("{} succeeded", self.success));
        }
        if self.failure != 0 {
            by_outcome.push(format!("{} failed", self.failure));
        }
        if by_outcome.is_empty() {
            by_outcome.push("no results".to_string());
        }
        s.push_str(&by_outcome.join(", "));
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mutant() -> Arc<Mutant> {
        Arc::new(Mutant {
            source_path: std::path::PathBuf::from("test/lib.rs"),
            name: "test/lib.rs:2:5: replace add -> i32 with 0".to_string(),
            unlocated_name: "test/lib.rs: replace add -> i32 with 0".to_string(),
            genre: "FnValue".to_string(),
            span_start_line: 2,
            span_end_line: 2,
            span_start_column: 5,
            span_end_column: 10,
            description: "replace add -> i32 with 0".to_string(),
            diff: String::new(),
        })
    }

    fn phase(phase: Phase, process_status: Exit) -> PhaseResult {
        PhaseResult {
            phase,
            duration: Duration::from_secs(1),
            process_status,
            argv: Arc::new(vec!["rustc".to_string()]),
            output: String::new(),
        }
    }

    fn mutant_outcome(phases: Vec<PhaseResult>) -> ScenarioOutcome {
        ScenarioOutcome::new(Scenario::Mutant(mutant()), phases)
    }

    #[test]
    fn build_failure_is_unviable_not_caught() {
        let outcome = mutant_outcome(vec![phase(Phase::Build, Exit::Failure(1))]);
        assert_eq!(outcome.summary(), SummaryOutcome::Unviable);
    }

    #[test]
    fn test_failure_is_caught() {
        let outcome = mutant_outcome(vec![
            phase(Phase::Build, Exit::Success),
            phase(Phase::Test, Exit::Failure(101)),
        ]);
        assert_eq!(outcome.summary(), SummaryOutcome::CaughtMutant);
    }

    #[test]
    fn test_success_is_missed() {
        let outcome = mutant_outcome(vec![
            phase(Phase::Build, Exit::Success),
            phase(Phase::Test, Exit::Success),
        ]);
        assert_eq!(outcome.summary(), SummaryOutcome::MissedMutant);
    }

    #[test]
    fn build_timeout_is_timeout_not_unviable() {
        // Exit::Timeout is not a failure, so check_or_build_failed() is false
        // and this falls through to has_timeout(). Getting the order wrong
        // here reports an infinite loop in a const evaluation as `unviable`.
        let outcome = mutant_outcome(vec![phase(Phase::Build, Exit::Timeout)]);
        assert_eq!(outcome.summary(), SummaryOutcome::Timeout);
    }

    #[test]
    fn test_timeout_is_timeout() {
        let outcome = mutant_outcome(vec![
            phase(Phase::Build, Exit::Success),
            phase(Phase::Test, Exit::Timeout),
        ]);
        assert_eq!(outcome.summary(), SummaryOutcome::Timeout);
    }

    #[test]
    fn signalled_test_is_unclassified_failure() {
        let outcome = mutant_outcome(vec![
            phase(Phase::Build, Exit::Success),
            phase(Phase::Test, Exit::Signalled(9)),
        ]);
        assert_eq!(outcome.summary(), SummaryOutcome::Failure);
    }

    #[test]
    fn baseline_success_and_failure() {
        let passed = ScenarioOutcome::new(
            Scenario::Baseline,
            vec![
                phase(Phase::Build, Exit::Success),
                phase(Phase::Test, Exit::Success),
            ],
        );
        assert_eq!(passed.summary(), SummaryOutcome::Success);

        let failed = ScenarioOutcome::new(
            Scenario::Baseline,
            vec![
                phase(Phase::Build, Exit::Success),
                phase(Phase::Test, Exit::Failure(101)),
            ],
        );
        assert_eq!(failed.summary(), SummaryOutcome::Failure);
    }

    #[test]
    fn unviable_mutants_are_excluded_from_the_score() {
        let mut lab = LabOutcome::new();
        lab.add(mutant_outcome(vec![
            phase(Phase::Build, Exit::Success),
            phase(Phase::Test, Exit::Failure(101)),
        ]));
        lab.add(mutant_outcome(vec![phase(Phase::Build, Exit::Failure(1))]));

        assert_eq!(lab.total_mutants, 2);
        assert_eq!(lab.caught, 1);
        assert_eq!(lab.unviable, 1);
        assert_eq!(lab.viable(), 1);
        // Not 2/2: the unviable mutant is neither caught nor part of the
        // denominator.
        assert_eq!(lab.score(), Some(1.0));
        assert_eq!(lab.legacy_caught(), 2);
    }

    #[test]
    fn exit_code_prefers_baseline_then_timeout_then_missed() {
        let mut lab = LabOutcome::new();
        assert_eq!(lab.exit_code(), ExitCode::Success);

        lab.add(mutant_outcome(vec![
            phase(Phase::Build, Exit::Success),
            phase(Phase::Test, Exit::Success),
        ]));
        assert_eq!(lab.exit_code(), ExitCode::FoundProblems);

        lab.add(mutant_outcome(vec![phase(Phase::Build, Exit::Timeout)]));
        assert_eq!(lab.exit_code(), ExitCode::Timeout);

        lab.add(ScenarioOutcome::new(
            Scenario::Baseline,
            vec![phase(Phase::Build, Exit::Failure(1))],
        ));
        assert_eq!(lab.exit_code(), ExitCode::BaselineFailed);
    }

    #[test]
    fn score_is_none_when_every_mutant_is_unviable() {
        let mut lab = LabOutcome::new();
        lab.add(mutant_outcome(vec![phase(Phase::Build, Exit::Failure(1))]));
        assert_eq!(lab.viable(), 0);
        assert_eq!(lab.score(), None);
    }

    #[test]
    fn phase_result_lookup() {
        let outcome = mutant_outcome(vec![
            phase(Phase::Build, Exit::Success),
            phase(Phase::Test, Exit::Failure(1)),
        ]);
        assert!(outcome.phase_result(Phase::Build).is_some());
        assert_eq!(outcome.last_phase(), Phase::Test);
    }
}
