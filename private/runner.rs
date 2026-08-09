//! Mutation test runner.
//!
//! Enumerates mutants with cargo-mutants, compiles each one using rustc with
//! parameters reconstructed from rules_rust's canonical argument pipeline,
//! runs the resulting test binary, and scores the result using the same
//! taxonomy cargo-mutants uses.

mod enumerate;
mod glob;
mod merge;
mod mutants_json;
mod outcome;
mod plan;
mod process;
mod report;
mod select;
mod stage;
mod ziparchive;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use glob::{build_glob_set, filter_paths};
use mutants_json::{
    apply_unified_diff, parse_mutants_json, rewrite_diff_paths, rewrite_mutant_name,
    unlocated_name, verify_mutation_confined,
};
use outcome::{
    captured_output, Exit, ExitCode, LabOutcome, Mutant, Phase, PhaseResult, Scenario,
    ScenarioOutcome, SummaryOutcome, MAX_CAPTURED_OUTPUT,
};
use plan::{Plan, Run};
use process::{run_with_timeout, TimeoutOptions, Timeouts};
use report::Output;
use select::{DiffSelection, Shard, Sharding};
use stage::{crate_root_param, RunfilesSource, SourceTree, Stage};

/// Safety margin subtracted from Bazel's `TEST_TIMEOUT`.
///
/// Being SIGKILLed by Bazel produces no report at all, so we stop starting new
/// scenarios early enough to print one and write the artifacts.
const DEADLINE_MARGIN: Duration = Duration::from_secs(15);

// This must match `_CRATE_ROOT_PLACEHOLDER` in mutation_test.bzl.
const CRATE_ROOT_PLACEHOLDER: &str = "__MUTATION_CRATE_ROOT__";

/// Environment variables forwarded to the compile and test subprocesses.
///
/// This allowlist is the hermeticity boundary and is guarded by
/// `//test:hermetic_env_support_test`. Do not add `GITHUB_*` here: GitHub
/// annotations are decided in this process, whose own environment is
/// untouched by this list.
const PASSTHROUGH_ENV_VARS: &[&str] = &[
    "RUNFILES_DIR",
    "RUNFILES_MANIFEST_FILE",
    "RUNFILES_MANIFEST_ONLY",
    "TEST_SRCDIR",
    "TEST_WORKSPACE",
    "TEST_TMPDIR",
    "TZ",
    "PATH",
    "PATHEXT",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "SYSTEMROOT",
    "SYSTEMDRIVE",
];

/// `fail_on` key for mutants the Bazel deadline cut off.
///
/// Not a `SummaryOutcome`: a mutant that was never evaluated has no outcome to
/// score, which is why it lives beside the taxonomy rather than inside it. It
/// is a `fail_on` key all the same, because a run that quietly evaluated a
/// fraction of its mutants is the one result this tool must not report as a
/// pass.
const NOT_RUN_KEY: &str = "not_run";

/// Outcomes that `fail_on` accepts.
const FAIL_ON_KEYS: &[&str] = &[
    "missed",
    "timeout",
    "unviable",
    "failure",
    "caught",
    "success",
    NOT_RUN_KEY,
];

struct Args {
    rustc: PathBuf,
    params_file: PathBuf,
    plan_file: Option<PathBuf>,
    crate_root: PathBuf,
    /// The mutated crate's `CARGO_MANIFEST_DIR`, workspace-relative: its
    /// package directory, which is not in general the crate root's directory.
    /// Empty for a crate in the root package, which is also what an absent
    /// `--manifest-dir` means -- the args file cannot carry an empty value.
    manifest_dir: PathBuf,
    sources_file: Option<PathBuf>,
    sources: Vec<PathBuf>,
    inputs_file: Option<PathBuf>,
    inputs: Vec<PathBuf>,
    rustc_env_file: Option<PathBuf>,
    rustc_env_files_list: Option<PathBuf>,
    cargo: Option<PathBuf>,
    cargo_mutants: Option<PathBuf>,
    mutants_config: Option<PathBuf>,
    exclude_re: Vec<String>,
    examine_re: Vec<String>,
    skip_calls: Vec<String>,
    skip_calls_defaults: Option<bool>,
    error_values: Vec<String>,
    file_globs: Vec<String>,
    exclude_globs: Vec<String>,
    allow_survivors: bool,
    fail_on: Vec<String>,
    infra_failure_patterns: Vec<String>,
    /// `KEY=VALUE` pairs from the rule's `env`, already location-expanded.
    ///
    /// Carried as values rather than read out of this process's environment,
    /// even though `RunEnvironmentInfo` puts them there too: that only happens
    /// when Bazel runs the target as a test, and the sh_test harnesses in
    /// `//test` invoke the binary directly.
    env: Vec<(String, String)>,
    /// Names from the rule's `env_inherit`, read from this process's
    /// environment. Unlike `env`, the values genuinely come from outside.
    env_inherit: Vec<String>,
    /// A mutant list enumerated at build time, if the rule supplied one.
    ///
    /// Absent means enumerate now, which is what a runner invoked by hand or
    /// by a unit test does. The rule always supplies it: enumeration is the
    /// same work for every shard, so it happens once as a build action.
    mutants_list: Option<PathBuf>,
    /// How much of the report goes to stdout.
    ///
    /// `Full` when the flag is absent, which is what every release before the
    /// `console_report` attribute printed; the rule always passes it.
    console_report: ConsoleReport,
    confirm_caught_runs: usize,
    jobs: usize,
    /// Whether each worker keeps a rustc incremental cache across its mutants.
    ///
    /// Every mutant recompiles the same crate with one file changed, which is
    /// the case incremental compilation exists for. See `incremental_root`.
    incremental: bool,
    test_args: Vec<String>,
    sharding: Sharding,
    in_diff: Option<PathBuf>,
    expected_survivors: Option<PathBuf>,
    expected_survivors_source: Option<String>,
    update_target: Option<String>,
    timeouts: TimeoutOptions,
}

impl Args {
    /// The set of outcomes that should fail the Bazel test.
    ///
    /// `allow_survivors` is the deprecated spelling of "drop `missed` from
    /// `fail_on`". Starlark cannot distinguish an unset `fail_on` from one
    /// explicitly set to the default, so when both are given `allow_survivors`
    /// simply wins rather than being reported as a conflict.
    fn effective_fail_on(&self) -> BTreeSet<String> {
        let mut set: BTreeSet<String> = self.fail_on.iter().cloned().collect();
        if self.allow_survivors {
            set.remove("missed");
        }
        // A checked-in baseline is a stricter gate than `missed`: it fails on a
        // survivor that is not listed *and* on a listed one that no longer
        // survives. Leaving `missed` in as well would fail every run that has
        // any survivor at all, which is the entire point of having a baseline.
        if self.expected_survivors.is_some() {
            set.remove("missed");
        }
        set
    }
}

fn next_arg_value(raw: &[String], i: &mut usize, flag: &str) -> String {
    *i += 1;
    if *i >= raw.len() {
        eprintln!("Missing value for {}", flag);
        std::process::exit(ExitCode::Usage as i32);
    }
    raw[*i].clone()
}

fn parse_args_from_vec(raw: &[String]) -> Args {
    let mut rustc = None;
    let mut params_file = None;
    let mut plan_file = None;
    let mut crate_root = None;
    let mut manifest_dir = PathBuf::new();
    let mut sources_file = None;
    let mut sources = Vec::new();
    let mut inputs_file = None;
    let mut inputs = Vec::new();
    let mut rustc_env_file = None;
    let mut rustc_env_files_list = None;
    let mut cargo = None;
    let mut cargo_mutants = None;
    let mut mutants_config = None;
    let mut exclude_re = Vec::new();
    let mut examine_re = Vec::new();
    let mut skip_calls = Vec::new();
    let mut skip_calls_defaults = None;
    let mut error_values = Vec::new();
    let mut file_globs = Vec::new();
    let mut exclude_globs = Vec::new();
    let mut allow_survivors = false;
    let mut fail_on = Vec::new();
    let mut infra_failure_patterns = Vec::new();
    let mut env = Vec::new();
    let mut env_inherit = Vec::new();
    let mut mutants_list = None;
    let mut console_report = ConsoleReport::Full;
    let mut confirm_caught_runs = 0usize;
    let mut jobs = 1usize;
    let mut incremental = true;
    let mut test_args = Vec::new();
    let mut sharding = Sharding::default();
    let mut in_diff = None;
    let mut expected_survivors = None;
    let mut expected_survivors_source = None;
    let mut update_target = None;
    let mut timeouts = TimeoutOptions::default();

    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "--rustc" => {
                rustc = Some(PathBuf::from(next_arg_value(raw, &mut i, "--rustc")));
            }
            "--params" => {
                params_file = Some(PathBuf::from(next_arg_value(raw, &mut i, "--params")));
            }
            "--plan" => {
                plan_file = Some(PathBuf::from(next_arg_value(raw, &mut i, "--plan")));
            }
            "--crate-root" => {
                crate_root = Some(PathBuf::from(next_arg_value(raw, &mut i, "--crate-root")));
            }
            "--manifest-dir" => {
                manifest_dir = PathBuf::from(next_arg_value(raw, &mut i, "--manifest-dir"));
            }
            "--source" => {
                sources.push(PathBuf::from(next_arg_value(raw, &mut i, "--source")));
            }
            "--sources-file" => {
                sources_file = Some(PathBuf::from(next_arg_value(raw, &mut i, "--sources-file")));
            }
            "--input" => {
                inputs.push(PathBuf::from(next_arg_value(raw, &mut i, "--input")));
            }
            "--inputs-file" => {
                inputs_file = Some(PathBuf::from(next_arg_value(raw, &mut i, "--inputs-file")));
            }
            "--rustc-env-file" => {
                rustc_env_file = Some(PathBuf::from(next_arg_value(
                    raw,
                    &mut i,
                    "--rustc-env-file",
                )));
            }
            "--rustc-env-files-list" => {
                rustc_env_files_list = Some(PathBuf::from(next_arg_value(
                    raw,
                    &mut i,
                    "--rustc-env-files-list",
                )));
            }
            "--cargo-mutants" => {
                cargo_mutants = Some(PathBuf::from(next_arg_value(
                    raw,
                    &mut i,
                    "--cargo-mutants",
                )));
            }
            "--cargo" => {
                cargo = Some(PathBuf::from(next_arg_value(raw, &mut i, "--cargo")));
            }
            "--mutants-config" => {
                mutants_config = Some(PathBuf::from(next_arg_value(
                    raw,
                    &mut i,
                    "--mutants-config",
                )));
            }
            "--exclude-re" => {
                exclude_re.push(next_arg_value(raw, &mut i, "--exclude-re"));
            }
            "--examine-re" => {
                examine_re.push(next_arg_value(raw, &mut i, "--examine-re"));
            }
            "--skip-calls" => {
                skip_calls.push(next_arg_value(raw, &mut i, "--skip-calls"));
            }
            "--skip-calls-defaults" => {
                let value = next_arg_value(raw, &mut i, "--skip-calls-defaults");
                skip_calls_defaults = match value.as_str() {
                    "true" => Some(true),
                    "false" => Some(false),
                    other => {
                        eprintln!(
                            "--skip-calls-defaults must be true or false, got '{}'",
                            other
                        );
                        std::process::exit(ExitCode::Usage as i32);
                    }
                };
            }
            "--error-value" => {
                error_values.push(next_arg_value(raw, &mut i, "--error-value"));
            }
            "--file-glob" => {
                file_globs.push(next_arg_value(raw, &mut i, "--file-glob"));
            }
            "--exclude-glob" => {
                exclude_globs.push(next_arg_value(raw, &mut i, "--exclude-glob"));
            }
            "--fail-on" => {
                fail_on.push(next_arg_value(raw, &mut i, "--fail-on"));
            }
            "--sharding" => {
                let value = next_arg_value(raw, &mut i, "--sharding");
                sharding = match Sharding::parse(&value) {
                    Ok(sharding) => sharding,
                    Err(e) => {
                        eprintln!("{}", e);
                        std::process::exit(ExitCode::Usage as i32);
                    }
                };
            }
            "--expected-survivors" => {
                expected_survivors = Some(PathBuf::from(next_arg_value(
                    raw,
                    &mut i,
                    "--expected-survivors",
                )));
            }
            "--expected-survivors-source" => {
                expected_survivors_source =
                    Some(next_arg_value(raw, &mut i, "--expected-survivors-source"));
            }
            "--update-target" => {
                update_target = Some(next_arg_value(raw, &mut i, "--update-target"));
            }
            "--mutants-list" => {
                mutants_list = Some(PathBuf::from(next_arg_value(raw, &mut i, "--mutants-list")));
            }
            "--in-diff" => {
                in_diff = Some(PathBuf::from(next_arg_value(raw, &mut i, "--in-diff")));
            }
            "--test-arg" => {
                test_args.push(next_arg_value(raw, &mut i, "--test-arg"));
            }
            "--jobs" => {
                let value = next_arg_value(raw, &mut i, "--jobs");
                jobs = match value.parse::<usize>() {
                    // `0` means "one worker per available core", matching how
                    // most tools spell it.
                    Ok(0) => std::thread::available_parallelism()
                        .map(|n| n.get())
                        .unwrap_or(1),
                    Ok(value) => value,
                    Err(_) => {
                        eprintln!("--jobs must be a non-negative integer, got '{}'", value);
                        std::process::exit(ExitCode::Usage as i32);
                    }
                };
            }
            "--incremental" => {
                let value = next_arg_value(raw, &mut i, "--incremental");
                incremental = match value.as_str() {
                    "true" => true,
                    "false" => false,
                    other => {
                        eprintln!("--incremental must be true or false, got '{}'", other);
                        std::process::exit(ExitCode::Usage as i32);
                    }
                };
            }
            "--infra-failure-pattern" => {
                infra_failure_patterns.push(next_arg_value(raw, &mut i, "--infra-failure-pattern"));
            }
            "--env" => {
                let entry = next_arg_value(raw, &mut i, "--env");
                match entry.split_once('=') {
                    Some((key, value)) if !key.is_empty() => {
                        env.push((key.to_string(), value.to_string()));
                    }
                    _ => {
                        eprintln!(
                            "--env must be KEY=VALUE with a non-empty key, got '{}'",
                            entry
                        );
                        std::process::exit(ExitCode::Usage as i32);
                    }
                }
            }
            "--env-inherit" => {
                env_inherit.push(next_arg_value(raw, &mut i, "--env-inherit"));
            }
            "--console-report" => {
                let value = next_arg_value(raw, &mut i, "--console-report");
                console_report = match ConsoleReport::parse(&value) {
                    Some(mode) => mode,
                    None => {
                        eprintln!(
                            "--console-report must be one of summary, missed, full; got '{}'",
                            value
                        );
                        std::process::exit(ExitCode::Usage as i32);
                    }
                };
            }
            "--confirm-caught-runs" => {
                let value = next_arg_value(raw, &mut i, "--confirm-caught-runs");
                confirm_caught_runs = match value.parse::<usize>() {
                    Ok(runs) => runs,
                    Err(_) => {
                        eprintln!(
                            "--confirm-caught-runs must be a non-negative integer, got '{}'",
                            value
                        );
                        std::process::exit(ExitCode::Usage as i32);
                    }
                };
            }
            "--test-timeout-secs" => {
                timeouts.test_timeout =
                    Some(parse_duration_arg(raw, &mut i, "--test-timeout-secs"));
            }
            "--build-timeout-secs" => {
                timeouts.build_timeout =
                    Some(parse_duration_arg(raw, &mut i, "--build-timeout-secs"));
            }
            "--minimum-test-timeout-secs" => {
                timeouts.minimum_test_timeout =
                    parse_duration_arg(raw, &mut i, "--minimum-test-timeout-secs");
            }
            "--timeout-multiplier" => {
                let raw_value = next_arg_value(raw, &mut i, "--timeout-multiplier");
                timeouts.timeout_multiplier = match raw_value.parse::<f64>() {
                    Ok(value) if value > 0.0 && value.is_finite() => value,
                    _ => {
                        eprintln!(
                            "--timeout-multiplier must be a positive number, got '{}'",
                            raw_value
                        );
                        std::process::exit(ExitCode::Usage as i32);
                    }
                };
            }
            "--allow-survivors" => {
                allow_survivors = true;
            }
            other => {
                eprintln!("Unknown argument: {}", other);
                std::process::exit(ExitCode::Usage as i32);
            }
        }
        i += 1;
    }

    for key in &fail_on {
        if !FAIL_ON_KEYS.contains(&key.as_str()) {
            eprintln!(
                "Unknown --fail-on value '{}'; expected one of: {}",
                key,
                FAIL_ON_KEYS.join(", ")
            );
            std::process::exit(ExitCode::Usage as i32);
        }
    }

    Args {
        rustc: rustc.unwrap_or_else(|| {
            eprintln!("--rustc is required");
            std::process::exit(ExitCode::Usage as i32);
        }),
        params_file: params_file.unwrap_or_else(|| {
            eprintln!("--params is required");
            std::process::exit(ExitCode::Usage as i32);
        }),
        crate_root: crate_root.unwrap_or_else(|| {
            eprintln!("--crate-root is required");
            std::process::exit(ExitCode::Usage as i32);
        }),
        manifest_dir,
        plan_file,
        sources_file,
        sources,
        inputs_file,
        inputs,
        rustc_env_file,
        rustc_env_files_list,
        cargo,
        cargo_mutants,
        mutants_config,
        exclude_re,
        examine_re,
        skip_calls,
        skip_calls_defaults,
        error_values,
        file_globs,
        exclude_globs,
        allow_survivors,
        fail_on,
        infra_failure_patterns,
        env,
        env_inherit,
        mutants_list,
        console_report,
        confirm_caught_runs,
        jobs,
        incremental,
        test_args,
        sharding,
        in_diff,
        expected_survivors,
        expected_survivors_source,
        update_target,
        timeouts,
    }
}

fn parse_duration_arg(raw: &[String], i: &mut usize, flag: &str) -> Duration {
    let value = next_arg_value(raw, i, flag);
    match value.parse::<f64>() {
        Ok(secs) if secs >= 0.0 && secs.is_finite() => Duration::from_secs_f64(secs),
        _ => {
            eprintln!(
                "{} must be a non-negative number of seconds, got '{}'",
                flag, value
            );
            std::process::exit(ExitCode::Usage as i32);
        }
    }
}

fn parse_args() -> Args {
    let raw: Vec<String> = std::env::args().collect();
    parse_args_from_vec(&raw[1..])
}

fn load_args_file(path: &Path) -> Args {
    let content = fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("Failed to read args file {}: {e}", path.display()));
    let tokens: Vec<String> = content
        .lines()
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect();
    parse_args_from_vec(&tokens)
}

fn load_args_from_env() -> Option<Args> {
    let rlocation_path = std::env::var("RUST_MUTATION_TEST_ARGS_FILE").ok()?;
    let runfiles = runfiles::Runfiles::create().expect("Failed to create runfiles");
    let resolved = runfiles::rlocation!(runfiles, rlocation_path)
        .expect("Failed to resolve RUST_MUTATION_TEST_ARGS_FILE via rlocation");
    Some(load_args_file(&resolved))
}

/// Derive the args file path from argv[0] (e.g. `./foo` -> `./foo.mutation_args`).
/// This supports sh_test wrappers that invoke the binary directly without the
/// env var set by RunEnvironmentInfo.
fn load_args_from_argv0() -> Option<Args> {
    let exe = std::env::args().next()?;
    let args_path = PathBuf::from(format!("{}.mutation_args", exe));
    if args_path.exists() {
        Some(load_args_file(&args_path))
    } else {
        None
    }
}

/// Counter for unique temp directories
static MUTANT_COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn format_streams(stdout: &[u8], stderr: &[u8]) -> String {
    let stdout = String::from_utf8_lossy(stdout);
    let stderr = String::from_utf8_lossy(stderr);

    match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (true, true) => "no output".to_string(),
        (false, true) => format!("stdout:\n{}", stdout),
        (true, false) => format!("stderr:\n{}", stderr),
        (false, false) => format!("stdout:\n{}\nstderr:\n{}", stdout, stderr),
    }
}

fn dedupe_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut deduped = Vec::new();
    for path in paths {
        if seen.insert(path.clone()) {
            deduped.push(path);
        }
    }
    deduped
}

fn read_path_list_file(path: &Path) -> Result<Vec<PathBuf>, String> {
    let content = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read list file {}: {}", path.display(), e))?;
    let mut paths = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            paths.push(PathBuf::from(trimmed));
        }
    }
    Ok(paths)
}

fn expand_pwd_placeholders(value: &str, cwd: &Path) -> String {
    value.replace("${pwd}", &cwd.display().to_string())
}

fn read_source_paths(args: &Args) -> Result<Vec<PathBuf>, String> {
    let mut source_paths = args.sources.clone();
    if let Some(sources_file) = &args.sources_file {
        source_paths.extend(read_path_list_file(sources_file)?);
    }

    if source_paths.is_empty() {
        return Err("No sources provided; pass --source or --sources-file".to_string());
    }

    Ok(dedupe_paths(source_paths))
}

fn read_input_paths(args: &Args, source_paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut input_paths = args.inputs.clone();
    if let Some(inputs_file) = &args.inputs_file {
        input_paths.extend(read_path_list_file(inputs_file)?);
    }

    if input_paths.is_empty() {
        input_paths = source_paths.to_vec();
    }

    Ok(dedupe_paths(input_paths))
}

fn parse_env_entry(
    line: &str,
    source: &Path,
    line_num: usize,
    cwd: &Path,
) -> Result<Option<(String, String)>, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let (key, value) = trimmed.split_once('=').ok_or_else(|| {
        format!(
            "Invalid rustc env entry in {}:{}: expected KEY=VALUE",
            source.display(),
            line_num
        )
    })?;
    if key.is_empty() {
        return Err(format!(
            "Invalid rustc env entry in {}:{}: empty key",
            source.display(),
            line_num
        ));
    }
    let expanded = value.replace("${pwd}", &cwd.display().to_string());
    Ok(Some((key.to_string(), expanded)))
}

fn load_rustc_env(args: &Args) -> Result<HashMap<String, String>, String> {
    let mut env_files = Vec::new();
    if let Some(path) = &args.rustc_env_file {
        env_files.push(path.clone());
    }
    if let Some(list_file) = &args.rustc_env_files_list {
        env_files.extend(read_path_list_file(list_file)?);
    }
    load_env_files(&env_files)
}

fn load_env_files(env_files: &[PathBuf]) -> Result<HashMap<String, String>, String> {
    let cwd = std::env::current_dir()
        .map_err(|e| format!("Failed to read current directory for env expansion: {}", e))?;
    let mut env = HashMap::new();

    for env_file in env_files {
        let content = fs::read_to_string(env_file).map_err(|e| {
            format!(
                "Failed to read rustc env file {}: {}",
                env_file.display(),
                e
            )
        })?;
        for (line_num, line) in content.lines().enumerate() {
            if let Some((key, value)) = parse_env_entry(line, env_file, line_num + 1, &cwd)? {
                env.insert(key, value);
            }
        }
    }

    Ok(env)
}

fn load_rustc_params(params_file: &Path) -> Result<Vec<String>, String> {
    let cwd = std::env::current_dir().map_err(|e| {
        format!(
            "Failed to read current directory for param expansion: {}",
            e
        )
    })?;
    let params_content = fs::read_to_string(params_file).map_err(|e| {
        format!(
            "Failed to read params file {}: {}",
            params_file.display(),
            e
        )
    })?;

    let mut params = Vec::new();
    for line in params_content.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            params.push(expand_pwd_placeholders(trimmed, &cwd));
        }
    }
    Ok(params)
}

fn render_compile_params(params: &[String], mutated_root: &Path) -> Vec<String> {
    params
        .iter()
        .map(|param| crate_root_param(param, mutated_root).unwrap_or_else(|| param.clone()))
        .collect()
}

/// Whether these rustc params ask for link-time optimization.
///
/// Recognises the option however it is spelled: `-Clto`, `-Clto=thin`,
/// `-C lto=fat`, `--codegen lto`. `-Clinker-plugin-lto` is a different option
/// and deliberately does not match.
///
/// `-Clto=off` and its synonyms are LTO being switched *off*, and must not
/// match: rules_rust writes that spelling out whenever the `lto` build setting
/// is set to `off`, so treating it as LTO would turn incremental compilation
/// off for exactly the builds that asked for no LTO -- while printing that the
/// crate builds with it.
fn requests_lto(params: &[String]) -> bool {
    /// rustc's spellings of "no", from `parse_lto` in the compiler's option
    /// parsing. Anything else after `lto=` is a mode that does something.
    const DISABLED: &[&str] = &["off", "no", "n", "false", "0"];

    fn names_lto(value: &str) -> bool {
        match value.split_once('=') {
            Some(("lto", mode)) => !DISABLED.contains(&mode),
            Some(_) => false,
            None => value == "lto",
        }
    }

    let mut expecting_codegen_value = false;
    for param in params {
        if expecting_codegen_value {
            expecting_codegen_value = false;
            if names_lto(param) {
                return true;
            }
            continue;
        }
        match param.as_str() {
            "-C" | "--codegen" => expecting_codegen_value = true,
            _ => {
                for prefix in ["-C", "--codegen="] {
                    if let Some(rest) = param.strip_prefix(prefix) {
                        if names_lto(rest) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Where each worker's rustc incremental cache lives, if it gets one.
///
/// Every mutant recompiles one crate with a single source file changed and
/// everything else byte-identical, so the second mutant a worker builds can
/// reuse most of the first one's work. The cache is per worker because two
/// workers compiling into one directory would race, and it lives outside the
/// staged tree so that clearing a scenario's output and rebuilt artifacts
/// leaves it alone -- clearing it is what would make the whole thing pointless.
///
/// Turned off when the crate builds with LTO. Nothing is gained: LTO
/// re-optimizes across the whole crate graph at link time, which is most of
/// what incremental compilation was going to save. And older rustc versions --
/// which a consumer pins, not this ruleset -- reject the two options together
/// outright, so passing both would break their build rather than slow it down.
fn incremental_root(
    enabled: bool,
    all_params: &[&[String]],
    scratch_root: &Path,
) -> Option<PathBuf> {
    if !enabled {
        return None;
    }
    if all_params.iter().any(|params| requests_lto(params)) {
        println!(
            "Incremental compilation is off: this crate builds with LTO. Every mutant will be a \
cold compile."
        );
        return None;
    }
    Some(scratch_root.join("incremental"))
}

/// `params` with this worker's incremental cache appended, when it has one.
///
/// Appended last so it wins over anything in the params file, and given a
/// directory of its own per worker. rustc namespaces the cache by crate inside
/// that directory, so the several crates a plan rebuilds can share one.
fn with_incremental(
    mut params: Vec<String>,
    incremental_root: Option<&Path>,
    worker: usize,
) -> Vec<String> {
    if let Some(root) = incremental_root {
        params.push(format!(
            "-Cincremental={}",
            root.join(format!("worker{}", worker)).display()
        ));
    }
    params
}

fn preferred_temp_dir() -> PathBuf {
    std::env::var_os("TEST_TMPDIR")
        .or_else(|| std::env::var_os("TMPDIR"))
        .or_else(|| std::env::var_os("TMP"))
        .or_else(|| std::env::var_os("TEMP"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

fn create_unique_temp_dir() -> Result<PathBuf, String> {
    let pid = std::process::id();
    let base = preferred_temp_dir();
    for attempt in 0..1000usize {
        let n = MUTANT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = base.join(format!("rust_mutant_{}_{}_{}", pid, n, attempt));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "Failed to create temp dir {}: {}",
                    candidate.display(),
                    e
                ));
            }
        }
    }

    Err("Failed to allocate unique temp dir after 1000 attempts".to_string())
}

/// Removes a directory when it goes out of scope.
///
/// The campaign stage lives for the whole run and has several exit paths, one
/// per way the campaign can end. A guard removes it on all of them without
/// repeating the cleanup at each `return`.
struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        // Bazel deletes `TEST_TMPDIR` itself once the test action finishes, and
        // what is under here is several full copies of the crate plus a symlink
        // mirror of the consumer's runfiles per worker. Walking all of that to
        // unlink every entry is work Bazel is about to redo.
        if let Some(test_tmpdir) = std::env::var_os("TEST_TMPDIR") {
            if self.0.starts_with(PathBuf::from(test_tmpdir)) {
                return;
            }
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The variables a child finds its scratch space through.
const SCRATCH_ENV_VARS: &[&str] = &["TEST_TMPDIR", "HOME", "TMPDIR", "TMP", "TEMP"];

/// Point every scratch variable at `dir`, creating it.
///
/// Three kinds of child need this and none of them may share with another: the
/// campaign's own subprocesses, one per `jobs` worker, and each execution of a
/// `test_targets` entry. Two workers sharing a `HOME` share a cargo registry
/// lock; two `test_targets` executions sharing one clobber each other's XML
/// report and undeclared outputs.
///
/// `cargo_home` is `None` for a `test_targets` entry, deliberately: a wrapped
/// Bazel test is not a cargo invocation, so it keeps the isolated `CARGO_HOME`
/// its worker already set rather than getting an empty directory of its own.
/// `//test:poisoned_cargo_home_support_test` is what pins that the ambient one
/// never reaches any of them.
fn point_scratch_env_at(
    env: &mut HashMap<OsString, OsString>,
    dir: &Path,
    cargo_home: Option<&Path>,
) -> Result<(), String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("Failed to create scratch dir {}: {}", dir.display(), e))?;

    let scratch = dir.to_path_buf().into_os_string();
    for key in SCRATCH_ENV_VARS {
        env.insert(OsString::from(*key), scratch.clone());
    }
    if cfg!(windows) {
        env.insert(OsString::from("USERPROFILE"), scratch);
    }

    if let Some(cargo_home) = cargo_home {
        fs::create_dir_all(cargo_home).map_err(|e| {
            format!(
                "Failed to create isolated cargo home {}: {}",
                cargo_home.display(),
                e
            )
        })?;
        env.insert(
            OsString::from("CARGO_HOME"),
            cargo_home.to_path_buf().into_os_string(),
        );
    }
    Ok(())
}

/// The environment every subprocess of the campaign starts from.
///
/// An allowlist, not a copy of our own environment: a mutant's build and test
/// have to see the same environment wherever the campaign runs, or a result
/// depends on the machine that produced it. The rule's `env` and `env_inherit`
/// are the two ways past it, and `env` wins where they name the same variable
/// -- it is the one the build states outright.
fn subprocess_base_env(args: &Args) -> Result<HashMap<OsString, OsString>, String> {
    let mut env = HashMap::new();
    for key in PASSTHROUGH_ENV_VARS {
        if let Some(value) = std::env::var_os(key) {
            env.insert(OsString::from(key), value);
        }
    }
    for key in &args.env_inherit {
        // Absent is not an error: `env_inherit` names a variable the outside
        // environment *may* set, and a test that needs one can say so itself.
        if let Some(value) = std::env::var_os(key) {
            env.insert(OsString::from(key), value);
        }
    }
    for (key, value) in &args.env {
        env.insert(OsString::from(key), OsString::from(value));
    }

    if let Some(test_tmpdir) = std::env::var_os("TEST_TMPDIR") {
        let test_tmpdir = PathBuf::from(test_tmpdir);
        let cargo_home = test_tmpdir.join("cargo-home");
        point_scratch_env_at(&mut env, &test_tmpdir, Some(&cargo_home))?;
    }

    Ok(env)
}

/// A private scratch space for one worker, layered over the campaign's env.
///
/// `subprocess_base_env` points `HOME`, `TMPDIR` and `CARGO_HOME` at the single
/// `TEST_TMPDIR`, which is fine while scenarios run one at a time. Under
/// `jobs > 1` they would share a home directory and a cargo registry lock, so
/// the per-scenario half of that environment is rebuilt here per worker.
fn worker_env(
    base: &HashMap<OsString, OsString>,
    scratch: &Path,
) -> Result<HashMap<OsString, OsString>, String> {
    let mut env = base.clone();
    let cargo_home = scratch.join("cargo-home");
    point_scratch_env_at(&mut env, scratch, Some(&cargo_home))?;
    Ok(env)
}

fn configure_command_env<'a>(
    command: &'a mut Command,
    base_env: &HashMap<OsString, OsString>,
) -> &'a mut Command {
    command.env_clear();
    for (key, value) in base_env {
        command.env(key, value);
    }
    command
}

fn cargo_mutants_available(cargo_mutants: &Path, base_env: &HashMap<OsString, OsString>) -> bool {
    let mut command = Command::new(cargo_mutants);
    match configure_command_env(&mut command, base_env)
        .arg("mutants")
        .arg("--version")
        .output()
    {
        Ok(output) => output.status.success(),
        Err(_) => false,
    }
}

/// Workspace-relative path as a string, for names and reports.
pub fn display_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn basename(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| display_path(path))
}

/// Filters that select which mutants are generated.
///
/// The regex and AST-shaped ones are delegated to cargo-mutants, which honours
/// them under `--Zmutate-file`. The path globs are not: they are applied by
/// cargo-mutants during tree discovery, which `--Zmutate-file` bypasses, so we
/// apply them ourselves before spawning anything.
struct Filters<'a> {
    exclude_re: &'a [String],
    examine_re: &'a [String],
    skip_calls: &'a [String],
    skip_calls_defaults: Option<bool>,
    error_values: &'a [String],
    file_globs: &'a [String],
    exclude_globs: &'a [String],
}

impl Filters<'_> {
    /// Add every delegated filter to a cargo-mutants invocation.
    fn apply_to(&self, command: &mut Command) {
        for pattern in self.exclude_re {
            command.arg("--exclude-re").arg(pattern);
        }
        for pattern in self.examine_re {
            command.arg("--re").arg(pattern);
        }
        for name in self.skip_calls {
            command.arg("--skip-calls").arg(name);
        }
        if let Some(defaults) = self.skip_calls_defaults {
            command.arg(format!("--skip-calls-defaults={}", defaults));
        }
        for value in self.error_values {
            command.arg("--error").arg(value);
        }
    }

    /// Narrow the source list using the path globs.
    fn select_sources(&self, source_paths: Vec<PathBuf>) -> Result<Vec<PathBuf>, String> {
        let include = build_glob_set(self.file_globs)?;
        let exclude = build_glob_set(self.exclude_globs)?;
        if include.is_none() && exclude.is_none() {
            return Ok(source_paths);
        }
        Ok(
            filter_paths(source_paths.iter(), include.as_ref(), exclude.as_ref())
                .into_iter()
                .cloned()
                .collect(),
        )
    }
}

/// Where one enumeration worker leaves one source file's mutants, or the error
/// that stopped it.
type EnumerationSlot = Mutex<Option<Result<Vec<Arc<Mutant>>, String>>>;

/// One source file as enumeration sees it.
///
/// The two paths are the same everywhere except a build action: `--enumerate`
/// reads a generated source at its exec-root path, while the mutants of it
/// have to be named after the runfiles-relative path the campaign will know it
/// by. See `enumerate`.
pub struct EnumerationSource {
    /// The path a mutant of this file is named after.
    pub name: PathBuf,
    /// Where the bytes are, relative to this process's working directory.
    pub read_path: PathBuf,
    pub text: String,
}

/// Enumerate one source file's mutants with its own cargo-mutants process.
fn enumerate_source(
    source: &EnumerationSource,
    cargo_mutants: &Path,
    cargo: &Path,
    mutants_config: Option<&Path>,
    filters: &Filters<'_>,
    base_env: &HashMap<OsString, OsString>,
) -> Result<Vec<Arc<Mutant>>, String> {
    let mut command = Command::new(cargo_mutants);
    configure_command_env(&mut command, base_env)
        .env("CARGO", cargo)
        .arg("mutants")
        .arg("--list")
        .arg("--json")
        .arg("--diff")
        .arg("--Zmutate-file")
        .arg(&source.read_path);
    if let Some(config) = mutants_config {
        command.arg("--config").arg(config);
    }
    filters.apply_to(&mut command);

    let output = command.output().map_err(|e| {
        format!(
            "Failed to run cargo-mutants --Zmutate-file for {}: {}",
            source.read_path.display(),
            e
        )
    })?;

    if !output.status.success() {
        return Err(format!(
            "cargo-mutants --Zmutate-file failed for {}:\n{}",
            source.read_path.display(),
            format_streams(&output.stdout, &output.stderr)
        ));
    }

    let json = String::from_utf8_lossy(&output.stdout);
    let raw_mutants = parse_mutants_json(&json)?;

    // Named after `name`, rewritten from the basename cargo-mutants reported,
    // which is the basename of the file it was pointed at.
    let display = display_path(&source.name);
    let file_basename = basename(&source.read_path);
    // The same two splits of the same source text for every mutant in this
    // file, so they are taken once here rather than inside the loop.
    let diff_lines: Vec<&str> = source.text.split_inclusive('\n').collect();
    let source_lines: Vec<&str> = source.text.lines().collect();

    let mut mutants = Vec::with_capacity(raw_mutants.len());
    for raw in raw_mutants {
        // cargo-mutants reports paths relative to the mutated file's own
        // directory; recover the workspace-relative form we already know.
        let name = rewrite_mutant_name(&raw.name, &file_basename, &display);
        let unlocated = unlocated_name(&name, &display, raw.span_start_line, raw.span_start_column);
        let diff = rewrite_diff_paths(&raw.diff, &file_basename, &display);

        // Applied here to validate it and then dropped. Keeping every mutant's
        // full mutated file for the length of the campaign costs `mutants x
        // file size` in memory; `run_one_scenario` re-applies the same diff to
        // the same in-memory source when it actually needs the text.
        let mutated_source = apply_unified_diff(&diff_lines, &raw.diff).map_err(|e| {
            format!(
                "Failed to apply cargo-mutants diff for {} ({}): {}",
                source.name.display(),
                name,
                e
            )
        })?;

        // Guard against patching the wrong region: that would score a
        // mutant other than the one being reported.
        verify_mutation_confined(
            &source_lines,
            &mutated_source,
            raw.span_start_line,
            raw.span_end_line,
        )
        .map_err(|e| format!("Mutation {} was applied incorrectly: {}", name, e))?;
        drop(mutated_source);

        // The change alone, with the `path: ` prefix stripped back off.
        let description = unlocated
            .strip_prefix(&format!("{}: ", display))
            .unwrap_or(&unlocated)
            .to_string();

        mutants.push(Arc::new(Mutant {
            source_path: source.name.clone(),
            name,
            unlocated_name: unlocated,
            genre: raw.genre,
            span_start_line: raw.span_start_line,
            span_end_line: raw.span_end_line,
            span_start_column: raw.span_start_column,
            span_end_column: raw.span_end_column,
            description,
            diff,
        }));
    }

    Ok(mutants)
}

fn collect_mutants_with_cargo_mutants(
    cargo_mutants: &Path,
    cargo: &Path,
    mutants_config: Option<&Path>,
    filters: &Filters<'_>,
    sources: Vec<EnumerationSource>,
    base_env: &HashMap<OsString, OsString>,
    jobs: usize,
) -> Result<Vec<Arc<Mutant>>, String> {
    // Sorted by name so the mutant list -- and therefore which mutants a shard
    // owns -- does not depend on the order the sources were handed over.
    let mut sources = sources;
    sources.sort_by(|a, b| a.name.cmp(&b.name));

    let found = sources.len();
    let selected = filters.select_sources(sources.iter().map(|s| s.name.clone()).collect())?;
    if selected.len() != found {
        println!(
            "Mutating {} of {} source files after applying `file`/`exclude` globs.",
            selected.len(),
            found
        );
        let kept: HashSet<&PathBuf> = selected.iter().collect();
        sources.retain(|source| kept.contains(&source.name));
    }

    // One blocking cargo-mutants process per source file, which on a crate with
    // any size to it is the whole of enumeration. Results go into a slot per
    // file and are flattened in source order, so the mutant list is the same
    // however the work was scheduled -- sharding slices it, and the `sh_test`s
    // grep the report it produces.
    let slots: Vec<EnumerationSlot> = sources.iter().map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let workers = jobs.max(1).min(sources.len().max(1));

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let slots = &slots;
            let next = &next;
            let sources = &sources;
            scope.spawn(move || loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(source) = sources.get(index) else {
                    break;
                };
                let result = enumerate_source(
                    source,
                    cargo_mutants,
                    cargo,
                    mutants_config,
                    filters,
                    base_env,
                );
                *slots[index]
                    .lock()
                    .expect("no enumeration worker panics while holding a result slot") =
                    Some(result);
            });
        }
    });

    let mut mutants = Vec::new();
    for slot in slots {
        match slot
            .into_inner()
            .expect("no enumeration worker panics while holding a result slot")
        {
            Some(Ok(found)) => mutants.extend(found),
            Some(Err(e)) => return Err(e),
            None => return Err("An enumeration worker left a source unvisited".to_string()),
        }
    }

    Ok(mutants)
}

fn collect_mutants(
    sources: Vec<EnumerationSource>,
    cargo_mutants: &Path,
    cargo: &Path,
    mutants_config: Option<&Path>,
    filters: &Filters<'_>,
    base_env: &HashMap<OsString, OsString>,
    jobs: usize,
) -> Result<Vec<Arc<Mutant>>, String> {
    if !cargo_mutants_available(cargo_mutants, base_env) {
        return Err(format!(
            "cargo-mutants executable was not available from '{}'.",
            cargo_mutants.display()
        ));
    }
    println!("Generating mutants with cargo-mutants...");
    collect_mutants_with_cargo_mutants(
        cargo_mutants,
        cargo,
        mutants_config,
        filters,
        sources,
        base_env,
        jobs,
    )
}

/// The escape hatch from build-time enumeration.
///
/// Set to anything non-empty, the campaign enumerates for itself and ignores
/// the list the rule built. It exists so the two can be compared -- which
/// `//test:build_time_enumeration_test` does -- and so a consumer who suspects
/// the action of producing a stale or wrong list can check without patching
/// the ruleset. Not an attribute: it is a diagnostic, not a configuration.
const ENUMERATE_AT_RUNTIME_ENV: &str = "RUST_MUTATION_TEST_ENUMERATE_AT_RUNTIME";

fn enumerate_at_runtime() -> bool {
    std::env::var_os(ENUMERATE_AT_RUNTIME_ENV).is_some_and(|value| !value.is_empty())
}

/// Load the mutant list a build action enumerated.
///
/// The sources it was enumerated from are inputs of that action, so a source
/// change reruns it; nothing here has to check that the list still matches the
/// tree. What it does check is that the file parses, because a campaign that
/// quietly ran zero mutants would report a perfect score.
fn load_mutants_list(path: &Path) -> Result<Vec<Arc<Mutant>>, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read the mutant list {}: {}", path.display(), e))?;
    mutants_json::list::from_json(&text)
        .map_err(|e| format!("{} is not a usable mutant list: {}", path.display(), e))
}

fn describe_baseline_failure(baseline: &ScenarioOutcome) -> String {
    // The first *failing* phase, not the first phase of each kind: a multi-node
    // plan has one build phase per crate and one test phase per target, and it
    // is the one that failed that explains the campaign.
    if let Some(failed) = baseline.phase_results.iter().find(|pr| !pr.is_success()) {
        let what = match failed.phase {
            Phase::Build => "Baseline compile failed",
            Phase::Test => "Baseline tests failed",
        };
        return format!("{} ({}):\n{}", what, failed.process_status, failed.output);
    }
    format!("Baseline did not succeed: {:?}", baseline.summary())
}

/// Whether a baseline that exited 0 actually ran any tests.
///
/// Exiting 0 is all the outcome taxonomy asks of a baseline, and a libtest
/// binary with no tests in it does exactly that. Every mutant then "passes" and
/// the campaign reports a full set of MISSED against a suite that could never
/// have caught anything -- the same shape as a genuinely untested crate, and
/// indistinguishable from one in the output.
///
/// The check is deliberately one-sided. It fires only on libtest positively
/// reporting zero, never on the *absence* of a report, so a custom harness that
/// prints nothing recognisable is left alone. A plan with several test targets
/// passes as soon as any one of them ran something: the invariant is that the
/// campaign can catch a mutant at all, not that every target contributes.
fn baseline_ran_no_tests(baseline: &ScenarioOutcome) -> bool {
    let mut saw_empty_run = false;
    for result in baseline
        .phase_results
        .iter()
        .filter(|pr| pr.phase == Phase::Test)
    {
        for line in result.output.lines() {
            match line.trim().strip_prefix("running ") {
                Some(rest) if rest.starts_with('0') => saw_empty_run = true,
                // `running 1 test` / `running 12 tests`: something ran.
                Some(_) => return false,
                None => {}
            }
        }
    }
    saw_empty_run
}

/// How long the baseline spent in a phase, across every run of it.
///
/// A multi-node plan runs several test targets per scenario; scaling the mutant
/// timeout from only the first of them would time out the rest.
fn total_phase_duration(outcome: &ScenarioOutcome, phase: Phase) -> Option<Duration> {
    outcome
        .phase_results
        .iter()
        .filter(|pr| pr.phase == phase)
        .map(|pr| pr.duration)
        .reduce(|total, duration| total + duration)
}

/// Everything the campaign produced, including mutants it never got to.
struct CampaignOutput {
    lab: LabOutcome,
    /// Mutants skipped because Bazel's test deadline was approaching. These
    /// are neither caught nor missed; reporting them as either would be a lie.
    not_run: Vec<Arc<Mutant>>,
}

/// How much time to keep in reserve before starting another scenario.
///
/// Derived from what the baseline actually cost, since that is the best
/// available estimate of one scenario.
///
/// The baseline ran alone, though, so what it measured is a scenario with the
/// whole machine to itself. Under `jobs` there is one scenario per worker in
/// flight, and once the workers outnumber the cores they slow each other down
/// roughly in proportion -- so the last scenario claimed finishes later than
/// the baseline suggests. Overshooting means Bazel SIGKILLs the run, which
/// produces no report at all: exactly what the margin exists to prevent.
fn scenario_reserve(baseline: &ScenarioOutcome, workers: usize) -> Duration {
    let baseline_total: Duration = baseline.phase_results.iter().map(|pr| pr.duration).sum();
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let contention = (workers.max(1) as f64 / cores as f64).max(1.0);
    baseline_total.mul_f64(1.5 * contention) + Duration::from_secs(5)
}

/// Where one worker leaves the outcome of one mutant, or the error that
/// stopped it. `None` means the scenario never started.
type ScenarioSlot = Mutex<Option<Result<Vec<PhaseResult>, String>>>;

/// Run the baseline and reject it if it says nothing useful.
///
/// Separate from the campaign so that it can start on worker 0 while the other
/// workers' trees are still being staged. Its error strings are the campaign's
/// user-facing diagnosis of a broken setup and are asserted verbatim by
/// `//test:baseline_failure_handling_test`.
fn run_baseline<F>(timeout_options: &TimeoutOptions, execute: F) -> Result<ScenarioOutcome, String>
where
    F: Fn(Option<&Mutant>, usize, Timeouts, usize) -> Result<Vec<PhaseResult>, String>,
{
    // The baseline runs alone, on worker 0: everything else is scaled from how
    // long it took, and it is the thing that proves the setup works at all.
    let baseline_timeouts = Timeouts::for_baseline(timeout_options);
    let baseline_phases = execute(None, 0, baseline_timeouts, 0)
        .map_err(|e| format!("Baseline infrastructure error: {}", e))?;
    let baseline = ScenarioOutcome::new(Scenario::Baseline, baseline_phases);
    if baseline.summary() != SummaryOutcome::Success {
        return Err(describe_baseline_failure(&baseline));
    }
    if baseline_ran_no_tests(&baseline) {
        return Err(
            "The baseline compiled and exited 0, but ran no tests. Every mutant would be \
reported MISSED against a suite that cannot catch anything, which reads exactly like a \
crate with no tests at all.\n\
\n\
Usual causes: the crate has no inline `#[cfg(test)]` tests and no `test_targets`; or its \
tests are not `#[test]` functions and it needs `use_libtest_harness = False`."
                .to_string(),
        );
    }
    Ok(baseline)
}

/// Evaluate every mutant against an already-run baseline.
///
/// The baseline is outcome zero and stays there: `mutants.out` and the printed
/// report both read in scenario order, and upstream's `outcomes.json` puts it
/// first.
fn run_mutation_campaign<F>(
    baseline: ScenarioOutcome,
    mutants: &[Arc<Mutant>],
    timeout_options: &TimeoutOptions,
    deadline: Option<Instant>,
    jobs: usize,
    execute: F,
) -> Result<CampaignOutput, String>
where
    F: Fn(Option<&Mutant>, usize, Timeouts, usize) -> Result<Vec<PhaseResult>, String> + Sync,
{
    // Mutant timeouts are scaled from how long the baseline tests took, so
    // this can only be computed once the baseline has run.
    let mutant_timeouts = Timeouts::from_baseline(
        total_phase_duration(&baseline, Phase::Test),
        timeout_options,
    );
    let workers = jobs.max(1).min(mutants.len().max(1));
    let reserve = scenario_reserve(&baseline, workers);

    // Results are kept in one slot per mutant rather than pushed as they
    // finish, so the report reads in mutant order however the work was
    // scheduled. Output that reordered itself under `jobs` would make the
    // `sh_test`s that grep it flake.
    let slots: Vec<ScenarioSlot> = mutants.iter().map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);

    std::thread::scope(|scope| {
        for worker in 0..workers {
            let slots = &slots;
            let next = &next;
            let stop = &stop;
            let execute = &execute;
            let mutants = &mutants;
            scope.spawn(move || loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if let Some(deadline) = deadline {
                    if Instant::now() + reserve > deadline {
                        // Stop cleanly rather than letting Bazel SIGKILL us
                        // partway through, which would produce no report at
                        // all. Whatever is left keeps its empty slot and is
                        // reported as not run.
                        stop.store(true, Ordering::Relaxed);
                        break;
                    }
                }

                // Claimed after both checks, so every claimed index is run and
                // no mutant can be silently dropped.
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= mutants.len() {
                    break;
                }

                let result = execute(
                    Some(mutants[index].as_ref()),
                    index + 1,
                    mutant_timeouts,
                    worker,
                );
                if result.is_err() {
                    stop.store(true, Ordering::Relaxed);
                }
                *slots[index]
                    .lock()
                    .expect("no worker panics while holding a result slot") = Some(result);
            });
        }
    });

    let mut lab = LabOutcome::new();
    lab.add(baseline);

    let mut not_run = Vec::new();
    let mut failure = None;
    for (index, slot) in slots.iter().enumerate() {
        let result = slot
            .lock()
            .expect("no worker panics while holding a result slot")
            .take();
        match result {
            Some(Ok(phases)) => lab.add(ScenarioOutcome::new(
                Scenario::Mutant(Arc::clone(&mutants[index])),
                phases,
            )),
            Some(Err(e)) if failure.is_none() => {
                failure = Some(format!(
                    "Infrastructure error while evaluating {}: {}",
                    mutants[index].name, e
                ));
            }
            Some(Err(_)) => {}
            None => not_run.push(Arc::clone(&mutants[index])),
        }
    }
    if let Some(failure) = failure {
        return Err(failure);
    }

    Ok(CampaignOutput { lab, not_run })
}

/// Read whatever was appended to `path` after `offset` bytes.
///
/// The scenario log accumulates both phases, so each phase reports only its
/// own slice of it.
fn read_log_from(path: &Path, offset: u64) -> String {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) => return format!("(could not read log {}: {})", path.display(), e),
    };
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return String::new();
    }
    let mut buffer = Vec::new();
    if let Err(e) = file.read_to_end(&mut buffer) {
        return format!("(could not read log {}: {})", path.display(), e);
    }
    let text = String::from_utf8_lossy(&buffer).into_owned();
    if text.trim().is_empty() {
        "no output".to_string()
    } else {
        text
    }
}

/// The last [`MAX_CAPTURED_OUTPUT`] bytes of what was appended after `offset`.
///
/// Byte-for-byte what `captured_output(read_log_from(path, offset))` produces
/// for a valid-UTF-8 log, without holding the whole log in memory on the way.
/// A build that emits a megabyte of rustc diagnostics used to have that
/// megabyte read, decoded and then discarded down to eight kilobytes.
///
/// Only for output that is reported and never classified. Anything matched
/// against the infrastructure-failure patterns has to see the whole text, or a
/// `panic:` line early in a long log would be missed and the mutant scored
/// CAUGHT on a harness that never ran.
fn read_log_tail(path: &Path, offset: u64) -> String {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) => return format!("(could not read log {}: {})", path.display(), e),
    };
    let end = match file.metadata() {
        Ok(metadata) => metadata.len(),
        Err(e) => return format!("(could not read log {}: {})", path.display(), e),
    };
    if end <= offset {
        return "no output".to_string();
    }

    let available = end - offset;
    let keep = (MAX_CAPTURED_OUTPUT as u64).min(available);
    let start = end - keep;
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buffer = Vec::new();
    if let Err(e) = file.read_to_end(&mut buffer) {
        return format!("(could not read log {}: {})", path.display(), e);
    }

    if available <= MAX_CAPTURED_OUTPUT as u64 {
        let text = String::from_utf8_lossy(&buffer).into_owned();
        return if text.trim().is_empty() {
            "no output".to_string()
        } else {
            text
        };
    }

    // Seeking to a fixed byte offset can land inside a multi-byte character.
    // `captured_output` walks forward to the next boundary; do the same, by
    // dropping the UTF-8 continuation bytes the split left at the front.
    let mut skipped = 0;
    while skipped < buffer.len() && (buffer[skipped] & 0b1100_0000) == 0b1000_0000 {
        skipped += 1;
    }
    let text = String::from_utf8_lossy(&buffer[skipped..]).into_owned();
    format!(
        "[{} earlier bytes omitted; the full log is in mutants.out.zip]\n{}",
        available as usize - (buffer.len() - skipped),
        text
    )
}

fn log_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Everything the single-crate path resolves once for the whole campaign.
///
/// The staged trees, the params and the rustc environment are the same for
/// every mutant; only the text of one source file changes.
struct CrateExecution<'a> {
    rustc: &'a Path,
    rustc_env: &'a HashMap<String, String>,
    test_args: &'a [String],
    /// One staged tree per worker, with its compile invocation resolved against
    /// it. A tree holds one mutant's sources at a time, so parallel scenarios
    /// cannot share one.
    workers: Vec<CrateWorker>,
}

/// One worker's tree and the rustc invocation against it.
///
/// Both are a function of the worker alone, and the campaign uses them once per
/// mutant.
struct CrateWorker {
    tree: SourceTree,
    /// Params with the crate root already pointed into this worker's tree.
    params: Vec<String>,
    /// `CARGO_MANIFEST_DIR` inside the staged sources: the crate's *package*
    /// directory, which is not in general the directory holding its crate root.
    manifest_dir: PathBuf,
    /// The two argv lists this worker reports, built once for the campaign.
    ///
    /// Neither varies per mutant -- the tree path is the worker's, and the
    /// mutation is a change to a file inside it -- so every scenario shares
    /// these rather than rebuilding and owning a copy of a rustc command line
    /// that can run to hundreds of arguments.
    compile_argv: Arc<Vec<String>>,
    test_argv: Arc<Vec<String>>,
}

fn run_scenario(
    exec: &CrateExecution<'_>,
    worker: usize,
    mutation: Option<(&Path, &str)>,
    base_env: &HashMap<OsString, OsString>,
    timeouts: Timeouts,
    log_path: &Path,
) -> Result<Vec<PhaseResult>, String> {
    let CrateWorker {
        tree,
        params,
        manifest_dir,
        compile_argv,
        test_argv,
    } = exec
        .workers
        .get(worker)
        .ok_or_else(|| format!("No staged tree for worker {}", worker))?;

    if let Some((source_path, _)) = mutation {
        if !tree.contains(source_path) {
            return Err(format!(
                "Mutation source {} was not present in input map",
                source_path.display()
            ));
        }
    }

    tree.apply_mutation(mutation)?;
    tree.clear_output()?;

    let mut phases = Vec::new();
    let mut compile_cmd = Command::new(exec.rustc);
    configure_command_env(&mut compile_cmd, base_env)
        .args(params)
        .arg("-o")
        .arg(&tree.output)
        .envs(exec.rustc_env)
        // Last, deliberately: `rustc_env` carries the configured
        // `CARGO_MANIFEST_DIR`, which points into the real execroot rather
        // than into this scenario's copy of the sources.
        .env("CARGO_MANIFEST_DIR", manifest_dir);

    let build_offset = log_len(log_path);
    let build_start = Instant::now();
    let build_exit = run_with_timeout(&mut compile_cmd, timeouts.build, log_path)?;
    phases.push(PhaseResult {
        phase: Phase::Build,
        duration: build_start.elapsed(),
        process_status: build_exit,
        argv: Arc::clone(compile_argv),
        output: read_log_tail(log_path, build_offset),
    });

    if !build_exit.is_success() {
        return Ok(phases);
    }

    // The binary was removed before the build, so its absence now means rustc
    // reported success and wrote nothing. Running the previous mutant's binary
    // instead would score this one against the wrong code.
    if !tree.output.exists() {
        return Err(format!(
            "The mutant compile reported success but produced no binary at {}.",
            tree.output.display()
        ));
    }

    let mut test_cmd = Command::new(&tree.output);
    configure_command_env(&mut test_cmd, base_env).args(exec.test_args);

    let test_offset = log_len(log_path);
    let test_start = Instant::now();
    let test_exit = run_with_timeout(&mut test_cmd, timeouts.test, log_path)?;
    phases.push(PhaseResult {
        phase: Phase::Test,
        duration: test_start.elapsed(),
        process_status: test_exit,
        argv: Arc::clone(test_argv),
        output: read_log_tail(log_path, test_offset),
    });

    Ok(phases)
}

/// Everything a multi-node scenario needs, resolved once for the campaign.
///
/// The staged paths, the params and the per-node environments are all the same
/// for every mutant; only the contents of one source file and of the rebuilt
/// artifacts change. Resolving them once keeps the per-mutant loop to what
/// genuinely varies.
struct PlanExecution<'a> {
    rustc: &'a Path,
    plan: &'a Plan,
    /// One staged tree per worker.
    ///
    /// A stage holds exactly one mutant's sources and rebuilt artifacts at a
    /// time, so parallel scenarios cannot share one: two workers would
    /// overwrite each other's staged source and then score whichever mutation
    /// happened to be on disk when rustc ran.
    ///
    /// Worker 0 is staged first and the rest are appended once the baseline
    /// has run against it; see `StagedWorker`.
    stages: Vec<Stage>,
    /// Per worker, then per node in `rebuild_order`.
    node_setup: Vec<Vec<NodeSetup>>,
    /// Per node, in `rebuild_order`. Borrowed from the `PlanPreparation` that
    /// loaded them, since they do not vary by worker.
    node_envs: &'a [HashMap<String, String>],
}

/// One worker's staged tree and the per-node invocations against it.
struct StagedWorker {
    stage: Stage,
    node_setup: Vec<NodeSetup>,
}

/// Everything a plan needs that is the same for every worker.
///
/// Split out from staging so that worker 0 can be staged on its own and the
/// baseline run against it while the remaining workers are still being built.
/// Staging is a full copy of the compile inputs plus a symlink mirror of the
/// runfiles, and under `jobs` there are several of them contending for the same
/// disk; the baseline is dead time that they fit inside.
struct PlanPreparation<'a> {
    rustc: &'a Path,
    plan: &'a Plan,
    stage_root: PathBuf,
    cwd: PathBuf,
    workspace: String,
    runfiles_source: RunfilesSource,
    /// Per node, in `rebuild_order`.
    node_params: Vec<Vec<String>>,
    /// Per node, in `rebuild_order`.
    node_envs: Vec<HashMap<String, String>>,
    /// The root of the per-worker incremental caches; see `incremental_root`.
    incremental: Option<PathBuf>,
}

/// One node's rustc invocation against one worker's staged tree.
///
/// Everything here is a function of (worker, node) alone, and a campaign runs
/// that pair once per mutant. Rewriting the params in particular is a pass over
/// every rustc argument doing prefix matches and building a new string vector,
/// which was being redone for every node of every scenario to produce the same
/// answer each time.
struct NodeSetup {
    /// Params with the crate root and every rebuilt dependency already pointed
    /// into this worker's tree.
    params: Vec<String>,
    /// Where this node's rebuilt artifact goes. Its parent is created once,
    /// here, rather than per scenario.
    output: PathBuf,
    /// `CARGO_MANIFEST_DIR` inside the staged sources.
    manifest_dir: PathBuf,
    /// The argv this node reports, built once alongside its params.
    argv: Arc<Vec<String>>,
}

/// Build one staged tree per worker, concurrently.
///
/// A tree is a full copy of the compile inputs plus a symlink mirror of the
/// consumer's runfiles, and the trees are independent of each other. Building
/// them one after another leaves the campaign waiting on N trees before the
/// first mutant can start, which under `jobs` is most of the setup cost.
///
/// `run` stages worker 0 on its own and calls this for the rest, so what is
/// left of the wait happens while the baseline is running.
fn build_per_worker<T, F>(workers: usize, build: F) -> Result<Vec<T>, String>
where
    T: Send,
    F: Fn(usize) -> Result<T, String> + Sync,
{
    let build = &build;
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|worker| scope.spawn(move || build(worker)))
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .map_err(|_| "A staging worker panicked".to_string())?
            })
            .collect()
    })
}

impl<'a> PlanPreparation<'a> {
    /// Load everything that does not depend on which worker will use it.
    fn new(
        rustc: &'a Path,
        plan: &'a Plan,
        stage_root: &Path,
        incremental: bool,
        scratch_root: &Path,
    ) -> Result<Self, String> {
        let cwd = std::env::current_dir()
            .map_err(|e| format!("Failed to read current directory: {}", e))?;
        let workspace = test_workspace(&cwd);
        let runfiles_source = runfiles_source(&cwd)?;

        let mut node_params = Vec::with_capacity(plan.rebuild_order.len());
        let mut node_envs = Vec::with_capacity(plan.rebuild_order.len());
        for node in &plan.rebuild_order {
            node_params.push(
                load_rustc_params(&cwd.join(&node.params_path)).map_err(|e| {
                    format!("Failed to load rustc params for {}: {}", node.label, e)
                })?,
            );

            let mut env_files = vec![cwd.join(&node.rustc_env_path)];
            env_files.extend(read_path_list_file(&cwd.join(&node.rustc_env_files_path))?);
            node_envs.push(
                load_env_files(&env_files)
                    .map_err(|e| format!("Failed to load rustc env for {}: {}", node.label, e))?,
            );
        }

        // Every node is checked, not just the crate under mutation: a
        // dependency built with LTO is the same problem.
        let node_param_slices: Vec<&[String]> = node_params.iter().map(Vec::as_slice).collect();
        let incremental = incremental_root(incremental, &node_param_slices, scratch_root);

        Ok(PlanPreparation {
            rustc,
            plan,
            stage_root: stage_root.to_path_buf(),
            cwd,
            workspace,
            runfiles_source,
            node_params,
            node_envs,
            incremental,
        })
    }

    /// Build one worker's tree and resolve every node's invocation against it.
    fn stage_worker(&self, worker: usize) -> Result<StagedWorker, String> {
        let stage = Stage::create(
            &self.stage_root.join(format!("worker{}", worker)),
            self.plan,
            &self.cwd,
            &self.runfiles_source,
            &self.workspace,
        )?;

        let mut node_setup = Vec::with_capacity(self.plan.rebuild_order.len());
        for (index, node) in self.plan.rebuild_order.iter().enumerate() {
            let output = stage.artifact(&node.output_path);
            if let Some(parent) = output.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed to create {}: {}", parent.display(), e))?;
            }
            let params = with_incremental(
                stage.rewrite_params(
                    &self.node_params[index],
                    &stage.crate_root(&node.crate_root_path),
                ),
                self.incremental.as_deref(),
                worker,
            );

            // `-o` fully determines the artifact: `mutation_args_writer.rs`
            // strips `--emit=`, and with no `--emit` rustc produces a single
            // link output. rustc warns that it is ignoring `-Cextra-filename`
            // because of `-o`, which is expected and harmless -- the name comes
            // from `-o` and matches the original. `-Cmetadata`, which is what
            // dependents' Strict Version Hashes actually check, is untouched.
            let mut argv = vec![self.rustc.display().to_string()];
            argv.extend(params.iter().cloned());
            argv.push("-o".to_string());
            argv.push(output.display().to_string());

            node_setup.push(NodeSetup {
                params,
                output,
                manifest_dir: stage.manifest_dir(&node.manifest_dir),
                argv: Arc::new(argv),
            });
        }

        Ok(StagedWorker { stage, node_setup })
    }

    /// A `PlanExecution` over the workers staged so far.
    fn execution(&'a self, staged: Vec<StagedWorker>) -> PlanExecution<'a> {
        let mut stages = Vec::with_capacity(staged.len());
        let mut node_setup = Vec::with_capacity(staged.len());
        for worker in staged {
            stages.push(worker.stage);
            node_setup.push(worker.node_setup);
        }
        PlanExecution {
            rustc: self.rustc,
            plan: self.plan,
            stages,
            node_setup,
            node_envs: &self.node_envs,
        }
    }
}

impl PlanExecution<'_> {
    /// Take on workers staged after the baseline started.
    fn add_workers(&mut self, staged: Vec<StagedWorker>) {
        for worker in staged {
            self.stages.push(worker.stage);
            self.node_setup.push(worker.node_setup);
        }
    }
}

/// The workspace name Bazel would put in `TEST_WORKSPACE`.
///
/// The runner executes from `<runfiles>/<workspace>`, so the directory name is
/// a sound fallback when the variable is absent (running the binary directly).
fn test_workspace(cwd: &Path) -> String {
    if let Ok(workspace) = std::env::var("TEST_WORKSPACE") {
        if !workspace.is_empty() {
            return workspace;
        }
    }
    cwd.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "_main".to_string())
}

/// Which form the real runfiles take.
///
/// A directory is preferred whenever one exists, because that is what Bazel
/// materializes under `bazel test` and what a consumer that string-joins
/// `$RUNFILES_DIR/...` will read. Manifest mode is the fallback for
/// `RUNFILES_MANIFEST_ONLY=1`, where no tree exists to mirror.
fn runfiles_source(cwd: &Path) -> Result<RunfilesSource, String> {
    for key in ["RUNFILES_DIR", "TEST_SRCDIR"] {
        if let Some(value) = std::env::var_os(key) {
            let path = PathBuf::from(value);
            if path.is_dir() {
                return Ok(RunfilesSource::Directory(path));
            }
        }
    }
    if let Some(value) = std::env::var_os("RUNFILES_MANIFEST_FILE") {
        let path = PathBuf::from(value);
        if path.is_file() {
            return Ok(RunfilesSource::Manifest(path));
        }
    }
    if let Some(parent) = cwd.parent() {
        if parent.is_dir() {
            return Ok(RunfilesSource::Directory(parent.to_path_buf()));
        }
    }
    Err(
        "Could not locate the runfiles tree: none of RUNFILES_DIR, TEST_SRCDIR or \
RUNFILES_MANIFEST_FILE names something that exists"
            .to_string(),
    )
}

/// Environment variables Bazel scopes to a single test invocation.
///
/// The outer values point at this target's own scratch space; letting N mutant
/// runs inherit them would have every run clobber the same XML report and
/// undeclared-outputs directory.
const PER_TEST_ENV_VARS: &[&str] = &[
    "TEST_TMPDIR",
    "XML_OUTPUT_FILE",
    "TEST_UNDECLARED_OUTPUTS_DIR",
    "TEST_PREMATURE_EXIT_FILE",
];

/// Sharding variables, which must not reach the inner test.
///
/// An outer `shard_count` would otherwise silently shard the wrapped test as
/// well, so each mutant would run a fraction of the test cases and mutants the
/// other shards would have caught would be reported MISSED.
const SHARDING_ENV_VARS: &[&str] = &[
    "TEST_SHARD_INDEX",
    "TEST_TOTAL_SHARDS",
    "TEST_SHARD_STATUS_FILE",
];

/// Exit codes that mean the harness broke rather than the test failing.
///
/// `2` is Go's exit code for an unrecovered panic, which is how `svcinit`'s own
/// `must()` ends; `126` and `127` are the shell's "not executable" and "not
/// found". A libtest binary exits `101` when a test fails, so none of these can
/// be confused with a mutant being caught.
const INFRA_FAILURE_EXIT_CODES: &[i32] = &[2, 126, 127];

/// Output patterns that mean the harness broke.
///
/// Matched per line. `panic:` and `fatal error:` are Go runtime prefixes; a
/// Rust panic reads `thread '...' panicked at`, so a mutation that makes the
/// code under test panic is still scored as a catch.
const DEFAULT_INFRA_FAILURE_PATTERNS: &[&str] = &["^panic: ", "^fatal error: "];

/// Recognises failures that say nothing about the mutant.
///
/// Deliberately *not* infrastructure: `Service exited uncleanly` and
/// health-check timeouts. A mutation that breaks a health endpoint or crashes a
/// service on startup is a legitimate catch, and treating those as broken
/// infrastructure would throw away real results.
///
/// This will misclassify genuinely flaky startup as an infrastructure error,
/// which is why `confirm_caught_runs` exists on the other side.
struct InfraFailures {
    patterns: Vec<regex::Regex>,
}

impl InfraFailures {
    fn new(extra: &[String]) -> Result<InfraFailures, String> {
        let mut patterns = Vec::new();
        for pattern in DEFAULT_INFRA_FAILURE_PATTERNS
            .iter()
            .map(|p| (*p).to_string())
            .chain(extra.iter().cloned())
        {
            // `(?m)` so `^` anchors to each line rather than to the whole
            // captured output, which is many lines of test log.
            let anchored = format!("(?m){}", pattern);
            patterns.push(
                regex::Regex::new(&anchored)
                    .map_err(|e| format!("Invalid infra failure pattern '{}': {}", pattern, e))?,
            );
        }
        Ok(InfraFailures { patterns })
    }

    /// Why this failure is not the mutant's doing, if it is not.
    fn classify(&self, exit: Exit, output: &str, premature_exit_file: &Path) -> Option<String> {
        // A timeout is a real outcome in its own taxonomy entry, never infra.
        if exit.is_success() || exit.is_timeout() {
            return None;
        }

        if premature_exit_file.exists() {
            return Some(
                "the test left $TEST_PREMATURE_EXIT_FILE behind, meaning it exited before \
finishing"
                    .to_string(),
            );
        }
        if let Exit::Failure(code) = exit {
            if INFRA_FAILURE_EXIT_CODES.contains(&code) {
                return Some(format!("it exited with {}, which is a harness error", code));
            }
        }
        for pattern in &self.patterns {
            if let Some(matched) = pattern.find(output) {
                return Some(format!(
                    "its output matched the infrastructure pattern {:?} at {:?}",
                    pattern.as_str(),
                    matched.as_str().trim_end()
                ));
            }
        }
        None
    }
}

/// What every `test_targets` execution in a campaign shares.
struct RunOptions<'a> {
    /// One environment per worker; see `worker_env`.
    worker_envs: &'a [HashMap<OsString, OsString>],
    workspace: &'a str,
    infra: &'a InfraFailures,
    confirm_caught_runs: usize,
}

impl RunOptions<'_> {
    fn env(&self, worker: usize) -> Result<&HashMap<OsString, OsString>, String> {
        self.worker_envs
            .get(worker)
            .ok_or_else(|| format!("No worker environment for worker {}", worker))
    }
}

/// The environment for one execution of one `test_targets` entry.
fn test_target_env(
    run: &Run,
    stage: &Stage,
    base_env: &HashMap<OsString, OsString>,
    workspace: &str,
    run_dir: &Path,
) -> Result<HashMap<OsString, OsString>, String> {
    let mut env = base_env.clone();

    // Both views of the runfiles must agree. rules_rust's runfiles library
    // checks `RUNFILES_MANIFEST_FILE` first and it wins outright, so leaving
    // the outer manifest set while redirecting the directory would resolve
    // every lookup back to the un-mutated tree.
    env.insert(
        OsString::from("RUNFILES_DIR"),
        stage.runfiles.root.clone().into_os_string(),
    );
    env.insert(
        OsString::from("TEST_SRCDIR"),
        stage.runfiles.root.clone().into_os_string(),
    );
    env.insert(OsString::from("TEST_WORKSPACE"), OsString::from(workspace));
    match &stage.runfiles.manifest {
        Some(manifest) => {
            env.insert(
                OsString::from("RUNFILES_MANIFEST_FILE"),
                manifest.clone().into_os_string(),
            );
            env.insert(
                OsString::from("RUNFILES_MANIFEST_ONLY"),
                OsString::from("1"),
            );
        }
        None => {
            env.remove(OsString::from("RUNFILES_MANIFEST_FILE").as_os_str());
            env.remove(OsString::from("RUNFILES_MANIFEST_ONLY").as_os_str());
        }
    }

    for key in PER_TEST_ENV_VARS {
        env.remove(OsString::from(*key).as_os_str());
    }
    for key in SHARDING_ENV_VARS {
        env.remove(OsString::from(*key).as_os_str());
    }

    let undeclared_outputs = run_dir.join("test.outputs");
    point_scratch_env_at(&mut env, run_dir, None)?;
    fs::create_dir_all(&undeclared_outputs)
        .map_err(|e| format!("Failed to create {}: {}", undeclared_outputs.display(), e))?;
    env.insert(
        OsString::from("XML_OUTPUT_FILE"),
        run_dir.join("test.xml").into_os_string(),
    );
    env.insert(
        OsString::from("TEST_UNDECLARED_OUTPUTS_DIR"),
        undeclared_outputs.into_os_string(),
    );
    env.insert(
        OsString::from("TEST_PREMATURE_EXIT_FILE"),
        run_dir.join("test.premature_exit").into_os_string(),
    );

    // Mandatory. rules_itest's `svcinit` no-ops and exits 0 when `TEST_TARGET`
    // is empty, which looks exactly like a passing test, so every mutant would
    // be reported MISSED. It is set here rather than added to
    // `PASSTHROUGH_ENV_VARS`, which is the hermeticity boundary.
    env.insert(
        OsString::from("TEST_TARGET"),
        OsString::from(&run.test_target),
    );

    // The target declared these as inherited, so they are a deliberate
    // exception to this runner's hermetic environment.
    for name in &run.inherited_env {
        if let Some(value) = std::env::var_os(name) {
            env.insert(OsString::from(name), value);
        }
    }
    for (key, value) in &run.env {
        env.insert(OsString::from(key), OsString::from(value));
    }

    Ok(env)
}

/// Recompile every node in the plan, in order, against the staged sources.
fn rebuild_nodes(
    exec: &PlanExecution<'_>,
    worker: usize,
    base_env: &HashMap<OsString, OsString>,
    timeouts: Timeouts,
    log_path: &Path,
    phases: &mut Vec<PhaseResult>,
) -> Result<bool, String> {
    let setup = exec
        .node_setup
        .get(worker)
        .ok_or_else(|| format!("No node setup for worker {}", worker))?;

    for (index, node) in exec.plan.rebuild_order.iter().enumerate() {
        let NodeSetup {
            params,
            output,
            manifest_dir,
            argv,
        } = &setup[index];

        let mut command = Command::new(exec.rustc);
        configure_command_env(&mut command, base_env)
            .args(params)
            .arg("-o")
            .arg(output)
            .envs(&exec.node_envs[index])
            .env("CARGO_MANIFEST_DIR", manifest_dir);

        let offset = log_len(log_path);
        let start = Instant::now();
        let exit = run_with_timeout(&mut command, timeouts.build, log_path)?;
        phases.push(PhaseResult {
            phase: Phase::Build,
            duration: start.elapsed(),
            process_status: exit,
            argv: Arc::clone(argv),
            output: read_log_tail(log_path, offset),
        });

        if !exit.is_success() {
            return Ok(false);
        }

        // The artifact was removed before this loop, so its absence now means
        // rustc wrote somewhere else. That is a naming drift in the rebuild
        // plan, and it has to surface as an infrastructure error: silently
        // continuing would test the *original* artifact and call the mutant
        // MISSED.
        if !output.exists() {
            return Err(format!(
                "Rebuilding {} reported success but produced no artifact at {}. The plan's \
recorded output path no longer matches what rustc emits.",
                node.label,
                output.display()
            ));
        }
    }
    Ok(true)
}

/// One execution of one test target.
struct RunResult {
    exit: Exit,
    duration: Duration,
    output: String,
    /// Whether `output` is already the bounded tail rather than the whole log.
    ///
    /// The two cases read the log differently, and the caller must not shorten
    /// it a second time: `captured_output` applied to an already-truncated
    /// string would count the omission banner's own bytes as log content.
    bounded: bool,
    argv: Arc<Vec<String>>,
}

/// Spawn one `test_targets` entry once, in its own scratch directory.
fn execute_run(
    stage: &Stage,
    run: &Run,
    options: &RunOptions<'_>,
    base_env: &HashMap<OsString, OsString>,
    run_dir: &Path,
    timeouts: Timeouts,
    log_path: &Path,
) -> Result<RunResult, String> {
    let executable = stage.runfiles.root.join(&run.executable_rlocation_path);
    if !executable.exists() {
        return Err(format!(
            "{} is not present in the staged runfiles at {}",
            run.label,
            executable.display()
        ));
    }

    let env = test_target_env(run, stage, base_env, options.workspace, run_dir)?;

    let mut command = Command::new(&executable);
    command.env_clear();
    for (key, value) in &env {
        command.env(key, value);
    }
    command.current_dir(&stage.runfiles.workspace_dir);

    let offset = log_len(log_path);
    let start = Instant::now();
    let exit = run_with_timeout(&mut command, timeouts.test, log_path)?;

    // A run that succeeded or timed out is never classified -- an infra
    // failure is a *failing* run that failed for the wrong reason -- so its log
    // is only ever reported, and the tail is all that survives anyway. Every
    // other exit has to be matched against the infrastructure-failure patterns
    // line by line, and a `panic:` early in a long log would be missed if only
    // the tail were read.
    let bounded = matches!(exit, Exit::Success | Exit::Timeout);
    let output = if bounded {
        read_log_tail(log_path, offset)
    } else {
        read_log_from(log_path, offset)
    };
    Ok(RunResult {
        exit,
        duration: start.elapsed(),
        output,
        bounded,
        argv: Arc::new(vec![executable.display().to_string()]),
    })
}

/// Run each `test_targets` entry against the staged runfiles.
///
/// Stops at the first failure: a later run that passes would make the scenario
/// look successful, and a mutant that one test catches is caught.
#[allow(clippy::too_many_arguments)]
fn run_test_targets(
    exec: &PlanExecution<'_>,
    stage: &Stage,
    options: &RunOptions<'_>,
    base_env: &HashMap<OsString, OsString>,
    scenario_dir: &Path,
    timeouts: Timeouts,
    log_path: &Path,
    phases: &mut Vec<PhaseResult>,
) -> Result<(), String> {
    for (index, run) in exec.plan.runs.iter().enumerate() {
        let run_dir = scenario_dir.join(format!("run{}", index));
        let result = execute_run(stage, run, options, base_env, &run_dir, timeouts, log_path)?;
        let mut exit = result.exit;

        // A harness that broke is not a verdict on the mutant, and calling it
        // CAUGHT would quietly inflate the score with results that say nothing
        // about the tests.
        if let Some(reason) =
            options
                .infra
                .classify(exit, &result.output, &run_dir.join("test.premature_exit"))
        {
            return Err(format!(
                "{} failed for reasons unrelated to the mutant: {}.\n{}",
                run.label, reason, result.output
            ));
        }

        // Re-run a failure to confirm it is the mutant's doing rather than
        // flakiness. A single flaky failure would otherwise score the mutant
        // CAUGHT, which is a silent overstatement of the test suite.
        if exit.is_failure() && options.confirm_caught_runs > 0 {
            exit = confirm_failure(
                stage,
                run,
                options,
                base_env,
                scenario_dir,
                index,
                timeouts,
                log_path,
                exit,
            )?;
        }

        phases.push(PhaseResult {
            phase: Phase::Test,
            duration: result.duration,
            process_status: exit,
            argv: result.argv,
            // Bounded here only if it was not bounded on the way in; `classify`
            // above needs the whole text for anything it might reject.
            output: if result.bounded {
                result.output
            } else {
                captured_output(result.output)
            },
        });

        if exit != Exit::Success {
            return Ok(());
        }
    }
    Ok(())
}

/// Re-run a failing test target; a single pass makes it flaky, not a catch.
#[allow(clippy::too_many_arguments)]
fn confirm_failure(
    stage: &Stage,
    run: &Run,
    options: &RunOptions<'_>,
    base_env: &HashMap<OsString, OsString>,
    scenario_dir: &Path,
    index: usize,
    timeouts: Timeouts,
    log_path: &Path,
    original: Exit,
) -> Result<Exit, String> {
    for attempt in 1..=options.confirm_caught_runs {
        let run_dir = scenario_dir.join(format!("run{}_confirm{}", index, attempt));
        let result = execute_run(stage, run, options, base_env, &run_dir, timeouts, log_path)?;
        if result.exit == Exit::Success {
            println!(
                "FLAKY: {} failed and then passed on re-run {} of {}; scoring this scenario \
as if the tests passed rather than crediting a flake as a catch.",
                run.label, attempt, options.confirm_caught_runs
            );
            return Ok(Exit::Success);
        }
    }
    Ok(original)
}

/// One scenario of a multi-node campaign: rebuild the graph, run the tests.
#[allow(clippy::too_many_arguments)]
fn run_plan_scenario(
    exec: &PlanExecution<'_>,
    worker: usize,
    sources: &HashMap<PathBuf, String>,
    mutation: Option<(&Path, &str)>,
    options: &RunOptions<'_>,
    timeouts: Timeouts,
    log_path: &Path,
) -> Result<Vec<PhaseResult>, String> {
    let stage = exec
        .stages
        .get(worker)
        .ok_or_else(|| format!("No staged tree for worker {}", worker))?;

    // Consecutive scenarios differ in one source file, so the stage is moved
    // from the previous mutant's tree to this one's rather than restaged: the
    // file the last scenario mutated goes back, and this one's is written.
    stage.apply_mutation(sources, mutation)?;
    stage.clear_artifacts()?;

    let scenario_dir = stage.root.join("scenario");
    let _ = fs::remove_dir_all(&scenario_dir);
    fs::create_dir_all(&scenario_dir)
        .map_err(|e| format!("Failed to create {}: {}", scenario_dir.display(), e))?;

    let base_env = options.env(worker)?;
    let mut phases = Vec::new();
    if !rebuild_nodes(exec, worker, base_env, timeouts, log_path, &mut phases)? {
        return Ok(phases);
    }
    run_test_targets(
        exec,
        stage,
        options,
        base_env,
        &scenario_dir,
        timeouts,
        log_path,
        &mut phases,
    )?;
    Ok(phases)
}

/// Run one scenario -- the baseline, or one mutant -- on one worker.
///
/// A free function rather than a closure so that the baseline can be started
/// on worker 0 while the other workers are still being staged.
#[allow(clippy::too_many_arguments)]
fn run_one_scenario(
    mutation: Option<&Mutant>,
    index: usize,
    timeouts: Timeouts,
    worker: usize,
    output: &Output,
    sources: &HashMap<PathBuf, String>,
    execution: Option<&PlanExecution<'_>>,
    crate_execution: Option<&CrateExecution<'_>>,
    options: &RunOptions<'_>,
) -> Result<Vec<PhaseResult>, String> {
    let label = match mutation {
        Some(mutant) => mutant.name.as_str(),
        None => "baseline",
    };
    let log_path = output.scenario_log(index, label);

    // The mutated text is reconstructed here rather than carried on the mutant
    // since enumeration: applying a diff to a string already in memory is
    // microseconds, and keeping one mutated copy of a source file per mutant
    // for the length of a campaign is not.
    //
    // It is the same diff against the same source that enumeration already
    // applied and checked, so a failure here is not a bad mutant; it means the
    // sources map and the mutant list have come apart, which is ours to fix.
    let mutated = match mutation {
        Some(mutant) => {
            let source = sources.get(&mutant.source_path).ok_or_else(|| {
                format!(
                    "Mutation source {} was not present in input map",
                    mutant.source_path.display()
                )
            })?;
            let lines: Vec<&str> = source.split_inclusive('\n').collect();
            let text = apply_unified_diff(&lines, &mutant.diff)
                .map_err(|e| format!("Failed to re-apply the diff for mutant {}: {}", label, e))?;
            Some((mutant.source_path.as_path(), text))
        }
        None => None,
    };
    let mutation = mutated.as_ref().map(|(path, text)| (*path, text.as_str()));

    match (execution, crate_execution) {
        (Some(execution), _) => run_plan_scenario(
            execution, worker, sources, mutation, options, timeouts, &log_path,
        ),
        (None, Some(crate_execution)) => run_scenario(
            crate_execution,
            worker,
            mutation,
            options.env(worker)?,
            timeouts,
            &log_path,
        ),
        (None, None) => Err("no execution was prepared".to_string()),
    }
}

fn ensure_external_symlink() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        if !Path::new("external").exists() {
            let _ = symlink("../", "external");
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::symlink_dir;
        if !Path::new("external").exists() {
            let _ = symlink_dir("..\\", "external");
        }
    }
}

/// How much of the report goes to stdout.
///
/// Everything is written to `mutants.out` in every mode; this only decides what
/// a reader sees without unzipping it. Set by the rule's `console_report`
/// attribute, which defaults to `Missed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConsoleReport {
    /// Counts, score and exit code only.
    Summary,
    /// Every verdict and the names of the interesting mutants, no diff bodies.
    Missed,
    /// Diff bodies too.
    Full,
}

impl ConsoleReport {
    fn parse(value: &str) -> Option<ConsoleReport> {
        match value {
            "summary" => Some(ConsoleReport::Summary),
            "missed" => Some(ConsoleReport::Missed),
            "full" => Some(ConsoleReport::Full),
            _ => None,
        }
    }

    /// Whether every mutant prints with its verdict, caught ones included.
    ///
    /// Only `full` does: on a large crate the flat list is mostly `CAUGHT`
    /// lines that repeat what the categorised lists below already say about
    /// the mutants a reader came for.
    fn lists_all_mutants(self) -> bool {
        self == ConsoleReport::Full
    }

    /// Whether the per-category lists of interesting mutants print.
    fn lists_problem_mutants(self) -> bool {
        self != ConsoleReport::Summary
    }

    /// Whether a named mutant is followed by its diff.
    fn prints_diffs(self) -> bool {
        self == ConsoleReport::Full
    }
}

/// Where to look for what a mode left out.
const ARTIFACT_POINTER: &str = "Full diffs are in mutants.out.zip (test.outputs/outputs.zip).";

fn print_report(lab: &LabOutcome, mode: ConsoleReport) {
    println!("Generated {} mutants", lab.total_mutants);
    if mode.lists_all_mutants() {
        for outcome in lab.mutant_outcomes() {
            let mutant = outcome
                .scenario
                .mutant()
                .expect("mutant outcomes carry a mutant");
            println!("  {} - {}", mutant.name, outcome.summary().label());
        }
    }

    println!();
    println!("Mutation Testing Summary");
    println!("========================");
    println!("{}", lab.summary_string());

    match lab.score() {
        Some(score) => println!(
            "Caught {} of {} viable mutants ({:.0}%){}",
            lab.caught,
            lab.viable(),
            score * 100.0,
            if lab.unviable > 0 {
                format!("; {} unviable excluded", lab.unviable)
            } else {
                String::new()
            }
        ),
        None => println!(
            "No viable mutants: all {} mutants failed to compile.",
            lab.total_mutants
        ),
    }

    if mode.lists_problem_mutants() {
        for (summary, heading) in [
            (
                SummaryOutcome::MissedMutant,
                "Missed mutants (surviving mutants \u{2014} test gaps):",
            ),
            (SummaryOutcome::Timeout, "Timed out mutants:"),
            (SummaryOutcome::Failure, "Unclassified failures:"),
        ] {
            let outcomes: Vec<&ScenarioOutcome> = lab.outcomes_with_summary(summary).collect();
            if outcomes.is_empty() {
                continue;
            }
            println!();
            println!("{}", heading);
            for outcome in outcomes {
                let mutant = outcome
                    .scenario
                    .mutant()
                    .expect("mutant outcomes carry a mutant");
                println!("  - {}", mutant.name);
                if mode.prints_diffs() {
                    for line in mutant.diff.lines() {
                        println!("    {}", line);
                    }
                    println!();
                }
            }
        }

        // Unviable mutants are listed without diffs in every mode: they say
        // nothing about test quality, and their compile errors go to the log
        // artifacts instead.
        let unviable: Vec<&ScenarioOutcome> = lab
            .outcomes_with_summary(SummaryOutcome::Unviable)
            .collect();
        if !unviable.is_empty() {
            println!();
            println!("Unviable mutants (did not compile; excluded from the score):");
            for outcome in unviable {
                let mutant = outcome
                    .scenario
                    .mutant()
                    .expect("mutant outcomes carry a mutant");
                println!("  - {}", mutant.name);
            }
        }
    }

    if !mode.prints_diffs() && lab.total_mutants > 0 {
        println!();
        println!("{}", ARTIFACT_POINTER);
    }

    let exit_code = lab.exit_code();
    println!();
    println!(
        "MUTANTS_EXIT_CODE: {} ({})",
        exit_code as i32,
        exit_code.name()
    );
}

/// Which configured outcomes actually occurred, in a stable order.
///
/// `not_run` is counted separately because it is not a `SummaryOutcome`; it is
/// appended last so that adding it does not reorder the existing message.
fn triggered_fail_on(lab: &LabOutcome, not_run: usize, fail_on: &BTreeSet<String>) -> Vec<String> {
    let counts = [
        (SummaryOutcome::MissedMutant, lab.missed),
        (SummaryOutcome::Timeout, lab.timeout),
        (SummaryOutcome::Unviable, lab.unviable),
        (SummaryOutcome::Failure, lab.failure),
        (SummaryOutcome::CaughtMutant, lab.caught),
        (SummaryOutcome::Success, lab.success),
    ];
    let mut triggered: Vec<String> = counts
        .iter()
        .filter(|(summary, count)| *count > 0 && fail_on.contains(summary.fail_on_key()))
        .map(|(summary, count)| format!("{} {}", count, summary.fail_on_key()))
        .collect();
    if not_run > 0 && fail_on.contains(NOT_RUN_KEY) {
        triggered.push(format!("{} {}", not_run, NOT_RUN_KEY));
    }
    triggered
}

/// Environment variable the `.update` target sets to rewrite the baseline.
///
/// An internal contract between `rust_mutation_test` and the sibling target the
/// macro generates, rather than user-facing configuration.
const UPDATE_EXPECTED_SURVIVORS_ENV: &str = "RUST_MUTATION_UPDATE_EXPECTED_SURVIVORS";

/// The names of the mutants this run reported as MISSED, in a stable order.
///
/// Keyed on `unlocated_name` -- `path: description`, with no `line:col`. Line
/// numbers churn whenever anything above a mutant is edited, and a checked-in
/// baseline whose whole purpose is to be stable cannot be keyed on something
/// that moves with unrelated edits.
fn surviving_mutant_names(lab: &LabOutcome) -> Vec<String> {
    let mut names: Vec<String> = lab
        .outcomes_with_summary(SummaryOutcome::MissedMutant)
        .filter_map(|outcome| outcome.scenario.mutant())
        .map(|mutant| mutant.unlocated_name.clone())
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The baseline as it is checked in.
///
/// Blank lines and `#` comments are ignored, so the file can explain itself.
fn read_expected_survivors(path: &Path) -> Result<BTreeSet<String>, String> {
    let content = fs::read_to_string(path).map_err(|e| {
        format!(
            "Failed to read expected_survivors {}: {}",
            path.display(),
            e
        )
    })?;
    Ok(content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(ToOwned::to_owned)
        .collect())
}

/// Survivors this run found that the baseline does not list: a test gap that
/// appeared.
///
/// Sound however narrow the run was. A mutant that was evaluated and survived
/// survived, whether or not its siblings were skipped.
fn unlisted_survivors(expected: &BTreeSet<String>, actual: &[String]) -> Option<String> {
    let new: BTreeSet<&str> = actual
        .iter()
        .map(String::as_str)
        .filter(|name| !expected.contains(*name))
        .collect();
    if new.is_empty() {
        return None;
    }
    Some(format!(
        "{} mutant(s) survived that the baseline does not list:\n{}",
        new.len(),
        new.iter()
            .map(|name| format!("  + {}", name))
            .collect::<Vec<_>>()
            .join("\n")
    ))
}

/// Baseline entries that did not survive this run: the file has rotted.
///
/// A stale baseline quietly stops being a guarantee -- it would keep excusing a
/// mutant that is now covered while nobody notices.
///
/// Only sound for a run that evaluated *every* mutant. Sharding, `in_diff` and
/// the Bazel deadline all leave listed mutants unevaluated, and an unevaluated
/// mutant is indistinguishable here from one that is now caught.
fn absent_baseline_entries(expected: &BTreeSet<String>, actual: &[String]) -> Option<String> {
    let actual_set: BTreeSet<&str> = actual.iter().map(String::as_str).collect();
    let fixed: Vec<&str> = expected
        .iter()
        .filter(|name| !actual_set.contains(name.as_str()))
        .map(String::as_str)
        .collect();
    if fixed.is_empty() {
        return None;
    }
    Some(format!(
        "{} mutant(s) in the baseline no longer survive:\n{}",
        fixed.len(),
        fixed
            .iter()
            .map(|name| format!("  - {}", name))
            .collect::<Vec<_>>()
            .join("\n")
    ))
}

/// The shard Bazel assigned this invocation, if `shard_count` is set.
///
/// Sharding is Bazel-native rather than an attribute of this rule: it needs no
/// new configuration surface, each shard caches independently, it works on RBE,
/// and it composes with `--runs_per_test`.
fn bazel_shard() -> Option<Result<Shard, String>> {
    let index: usize = std::env::var("TEST_SHARD_INDEX")
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let total: usize = std::env::var("TEST_TOTAL_SHARDS")
        .ok()?
        .trim()
        .parse()
        .ok()?;
    // Bazel sets both to sentinel values when sharding is off.
    if total <= 1 {
        return None;
    }
    Some(Shard::new(index, total))
}

/// Tell Bazel this test understands sharding.
///
/// Mandatory: without the handshake Bazel fails the test outright with "Sharding
/// requested, but the test runner did not advertise support for it", however
/// well the run itself went.
fn acknowledge_sharding() -> Result<(), String> {
    let Some(path) = std::env::var_os("TEST_SHARD_STATUS_FILE") else {
        return Ok(());
    };
    let path = PathBuf::from(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create {}: {}", parent.display(), e))?;
    }
    fs::write(&path, b"").map_err(|e| format!("Failed to touch {}: {}", path.display(), e))
}

/// Narrow the mutant list to what this invocation is responsible for.
///
/// Both narrowings are *selection*: a mutant another shard owns, or one the
/// diff does not touch, is neither caught nor missed and simply does not appear
/// in this run's score.
fn select_mutants(
    args: &Args,
    mutants: Vec<Arc<Mutant>>,
) -> Result<(Vec<Arc<Mutant>>, Vec<String>), String> {
    let mut mutants = mutants;
    // Why this invocation evaluates less than the whole mutant set. Empty means
    // it evaluates all of it, which is what a checked-in baseline needs in
    // order to conclude anything from a mutant's *absence* from the survivors.
    let mut narrowed_by: Vec<String> = Vec::new();

    if let Some(diff_path) = &args.in_diff {
        let diff = fs::read(diff_path)
            .map_err(|e| format!("Failed to read {}: {}", diff_path.display(), e))?;
        // A diff can carry non-UTF-8 in files that are not Rust sources, and
        // Rust must be UTF-8, so lossy decoding cannot lose anything relevant.
        let diff = String::from_utf8_lossy(&diff);
        let total = mutants.len();
        narrowed_by.push(format!("`in_diff` limits it to {}", diff_path.display()));
        mutants = match select::select_in_diff(mutants, &diff) {
            DiffSelection::Selected(selected) => {
                println!(
                    "Mutating {} of {} mutants that {} touches.",
                    selected.len(),
                    total,
                    diff_path.display()
                );
                selected
            }
            DiffSelection::NoSourceFiles => {
                println!(
                    "{} changes none of the sources this target mutates.",
                    diff_path.display()
                );
                Vec::new()
            }
            DiffSelection::NoMutants => {
                println!(
                    "{} changes sources this target mutates, but no mutant falls on a changed line.",
                    diff_path.display()
                );
                Vec::new()
            }
        };
    }

    if let Some(shard) = bazel_shard() {
        let shard = shard?;
        let total = mutants.len();
        // Reported 1-based, matching how Bazel itself talks about shards
        // ("shard 2 of 4"); `shard.k` stays 0-based because it indexes the
        // selection. Both lines below use the same spelling.
        narrowed_by.push(format!("this is shard {} of {}", shard.k + 1, shard.n));
        mutants = args.sharding.select(shard, mutants);
        println!(
            "Shard {} of {}: evaluating {} of {} mutants.",
            shard.k + 1,
            shard.n,
            mutants.len(),
            total
        );
    }

    Ok((mutants, narrowed_by))
}

/// When Bazel will kill this test, less a margin.
///
/// `TEST_TIMEOUT` is set by Bazel from the target's `timeout`/`size`. Being
/// SIGKILLed produces no report, so we stop short and say what was skipped.
fn bazel_deadline() -> Option<Instant> {
    let secs: f64 = std::env::var("TEST_TIMEOUT").ok()?.trim().parse().ok()?;
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    let budget = Duration::from_secs_f64(secs);
    Some(Instant::now() + budget.saturating_sub(DEADLINE_MARGIN))
}

fn run() -> i32 {
    // A subcommand, checked before anything else: `--merge-reports` reads
    // shard reports off disk and touches none of the machinery below -- no
    // runfiles, no sharding handshake, no args file. It is reached with
    // `bazel run @rules_rust_mutants//private:runner -- --merge-reports ...`,
    // which is why it is a flag on this binary rather than a target of its own.
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) == Some("--merge-reports") {
        return merge::main(&argv[2..]);
    }
    // Likewise `--enumerate`, which the rule runs as a build action so that
    // every shard of a target shares one enumeration; see `enumerate`.
    if argv.get(1).map(String::as_str) == Some("--enumerate") {
        return enumerate::main(&argv[2..]);
    }

    ensure_external_symlink();
    if let Err(e) = acknowledge_sharding() {
        // Bazel fails the test outright without this handshake, so a failure
        // here has to be reported rather than silently skipped.
        eprintln!("{}", e);
        return ExitCode::Software as i32;
    }
    let args = load_args_from_env()
        .or_else(load_args_from_argv0)
        .unwrap_or_else(parse_args);

    macro_rules! bail {
        ($result:expr) => {
            match $result {
                Ok(value) => value,
                Err(e) => {
                    eprintln!("{}", e);
                    return ExitCode::Software as i32;
                }
            }
        };
    }

    let params = bail!(load_rustc_params(&args.params_file));
    let source_paths = bail!(read_source_paths(&args));

    let mut sources: HashMap<PathBuf, String> = HashMap::new();
    for src in &source_paths {
        let content = bail!(fs::read_to_string(src).map_err(|e| format!(
            "Failed to read mutation source {}: {}",
            src.display(),
            e
        )));
        sources.insert(src.clone(), content);
    }

    let rustc_env = bail!(load_rustc_env(&args));
    let subprocess_env = bail!(subprocess_base_env(&args));

    if !sources.contains_key(&args.crate_root) {
        eprintln!("Crate root {} not in sources", args.crate_root.display());
        return ExitCode::Software as i32;
    }

    let cwd = std::env::current_dir().ok();
    let absolutize = |path: PathBuf| -> PathBuf {
        if path.is_absolute() {
            path
        } else if let Some(cwd) = &cwd {
            cwd.join(path)
        } else {
            path
        }
    };

    let cargo = absolutize(args.cargo.clone().unwrap_or_else(|| PathBuf::from("cargo")));
    let cargo_mutants = absolutize(
        args.cargo_mutants
            .clone()
            .or_else(|| args.cargo.clone())
            .unwrap_or_else(|| PathBuf::from("cargo-mutants")),
    );
    let mutants_config = args.mutants_config.clone().map(absolutize);

    let filters = Filters {
        exclude_re: &args.exclude_re,
        examine_re: &args.examine_re,
        skip_calls: &args.skip_calls,
        skip_calls_defaults: args.skip_calls_defaults,
        error_values: &args.error_values,
        file_globs: &args.file_globs,
        exclude_globs: &args.exclude_globs,
    };
    // The rule enumerates once, as a build action, and every shard of the
    // target loads that. Enumerating here is the fallback for a runner invoked
    // outside the rule -- by hand, or by a test that has no build action to
    // depend on.
    let enumerated = match args
        .mutants_list
        .as_ref()
        .filter(|_| !enumerate_at_runtime())
    {
        Some(path) => load_mutants_list(path),
        None => collect_mutants(
            // Enumerating in the same process the campaign runs in: a source
            // is read from the path it is named after.
            sources
                .iter()
                .map(|(path, text)| EnumerationSource {
                    name: path.clone(),
                    read_path: path.clone(),
                    text: text.clone(),
                })
                .collect(),
            &cargo_mutants,
            &cargo,
            mutants_config.as_deref(),
            &filters,
            &subprocess_env,
            args.jobs,
        ),
    };
    let mutants = match enumerated {
        Ok(mutants) => mutants,
        Err(e) => {
            eprintln!("Failed to generate mutants: {}", e);
            return ExitCode::Software as i32;
        }
    };

    // Sharding and `in_diff` narrow the list *before* anything is staged, so
    // work is only set up for the mutants this invocation actually owns.
    let (mutants, mut narrowed_by) = bail!(select_mutants(&args, mutants));

    // Nothing below this point does anything when there are no mutants: it
    // stages worker trees, prepares an execution and runs a baseline, all so
    // that a campaign of zero scenarios can report zero results. Bazel's
    // sharding handshake is already done, so returning here is safe.
    //
    // The artifacts are still written, empty. A consumer collecting
    // `mutants.out` across shards should not have to special-case the shard
    // whose filters matched nothing.
    if mutants.is_empty() {
        match Output::for_bazel_test(&preferred_temp_dir()) {
            Ok(output) => {
                let lab = LabOutcome::default();
                if let Err(e) = output.finish(&lab, &[], lab.exit_code()) {
                    eprintln!("WARNING: failed to write mutants.out artifacts: {}", e);
                }
            }
            Err(e) => eprintln!("WARNING: failed to write mutants.out artifacts: {}", e),
        }
        println!("No mutations generated.");
        return 0;
    }

    let plan = match &args.plan_file {
        Some(plan_file) => bail!(Plan::load(plan_file)),
        None => Plan::default(),
    };

    // The stage only exists for multi-node plans; the single-crate path
    // allocates a temp directory per scenario instead.
    // One worker per mutant at most; more staged trees than there is work for
    // would be pure setup cost.
    let workers = args.jobs.max(1).min(mutants.len().max(1));
    let scratch_root = TempDirGuard(bail!(create_unique_temp_dir()));
    let mut worker_envs = Vec::with_capacity(workers);
    for worker in 0..workers {
        worker_envs.push(bail!(worker_env(
            &subprocess_env,
            &scratch_root.0.join(format!("scratch{}", worker)),
        )));
    }

    // Exactly one of the two paths is set up: the plan path rebuilds a graph
    // and runs real test targets, the single-crate path compiles the crate's
    // own test binary. Both stage one tree per worker.
    //
    // Only worker 0 is staged here. The rest are built further down, while the
    // baseline is running against worker 0: staging is a full copy of the
    // compile inputs and under `jobs` there are several of them contending for
    // one disk, and the baseline is dead time they fit inside.
    let mut preparation = None;
    let mut crate_input_paths = Vec::new();
    if plan.is_multi_node() {
        preparation = Some(bail!(PlanPreparation::new(
            &args.rustc,
            &plan,
            &scratch_root.0.join("stage"),
            args.incremental,
            &scratch_root.0,
        )));
    } else {
        crate_input_paths = bail!(read_input_paths(&args, &source_paths));
    }

    // Only the path that is actually taken decides this, so the "off because
    // of LTO" line is printed at most once.
    let crate_incremental = if plan.is_multi_node() {
        None
    } else {
        incremental_root(args.incremental, &[&params], &scratch_root.0)
    };

    let stage_crate_worker = |worker: usize| -> Result<CrateWorker, String> {
        let tree = SourceTree::create(
            &scratch_root.0.join(format!("tree{}", worker)),
            &crate_input_paths,
        )?;
        let worker_params = with_incremental(
            render_compile_params(&params, &tree.path(&args.crate_root)),
            crate_incremental.as_deref(),
            worker,
        );

        let mut compile_argv = vec![args.rustc.display().to_string()];
        compile_argv.extend(worker_params.iter().cloned());
        compile_argv.push("-o".to_string());
        compile_argv.push(tree.output.display().to_string());

        let mut test_argv = vec![tree.output.display().to_string()];
        test_argv.extend(args.test_args.iter().cloned());

        Ok(CrateWorker {
            params: worker_params,
            manifest_dir: tree.path(&args.manifest_dir),
            compile_argv: Arc::new(compile_argv),
            test_argv: Arc::new(test_argv),
            tree,
        })
    };

    let mut execution = match &preparation {
        Some(preparation) => Some(preparation.execution(vec![bail!(preparation.stage_worker(0))])),
        None => None,
    };
    let mut crate_execution = match &preparation {
        Some(_) => None,
        None => Some(CrateExecution {
            rustc: &args.rustc,
            rustc_env: &rustc_env,
            test_args: &args.test_args,
            workers: vec![bail!(stage_crate_worker(0))],
        }),
    };
    let workspace = test_workspace(&cwd.clone().unwrap_or_default());
    let infra = bail!(InfraFailures::new(&args.infra_failure_patterns));
    let run_options = RunOptions {
        worker_envs: &worker_envs,
        workspace: &workspace,
        infra: &infra,
        confirm_caught_runs: args.confirm_caught_runs,
    };
    if workers > 1 {
        println!("Evaluating mutants with {} parallel workers.", workers);
    }

    if let Some(execution) = &execution {
        println!(
            "Rebuilding {} crate(s) per mutant and running: {}",
            execution.plan.rebuild_order.len(),
            execution
                .plan
                .runs
                .iter()
                .map(|run| run.test_target.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    let output = bail!(Output::for_bazel_test(&preferred_temp_dir()));
    let deadline = bazel_deadline();

    println!("Running baseline compile+test...");

    // The baseline runs on worker 0 while workers 1..N are staged around it.
    // Two results come out: the baseline's, and whatever staging produced. A
    // staging failure is held until the baseline has been judged, because a
    // broken setup is much more likely to show up as a baseline failure and
    // that is the diagnosis worth printing.
    let mut staged_extra_plan = Vec::new();
    let mut staged_extra_crate = Vec::new();
    let mut staging_error = None;
    let baseline = std::thread::scope(|scope| {
        let staging = scope.spawn(
            || -> Result<(Vec<StagedWorker>, Vec<CrateWorker>), String> {
                match &preparation {
                    Some(preparation) => {
                        let staged = build_per_worker(workers.saturating_sub(1), |index| {
                            preparation.stage_worker(index + 1)
                        })?;
                        Ok((staged, Vec::new()))
                    }
                    None => {
                        let staged = build_per_worker(workers.saturating_sub(1), |index| {
                            stage_crate_worker(index + 1)
                        })?;
                        Ok((Vec::new(), staged))
                    }
                }
            },
        );

        let baseline = run_baseline(&args.timeouts, |mutation, index, timeouts, worker| {
            run_one_scenario(
                mutation,
                index,
                timeouts,
                worker,
                &output,
                &sources,
                execution.as_ref(),
                crate_execution.as_ref(),
                &run_options,
            )
        });

        match staging.join() {
            Ok(Ok((plan_workers, crate_workers))) => {
                staged_extra_plan = plan_workers;
                staged_extra_crate = crate_workers;
            }
            Ok(Err(e)) => staging_error = Some(e),
            Err(_) => staging_error = Some("A staging worker panicked".to_string()),
        }
        baseline
    });

    let baseline = match baseline.and_then(|baseline| match staging_error {
        Some(e) => Err(e),
        None => Ok(baseline),
    }) {
        Ok(baseline) => baseline,
        Err(e) => {
            eprintln!("{}", e);
            // A broken baseline is not a mutation result; report upstream's
            // dedicated code rather than pretending the campaign ran.
            println!(
                "MUTANTS_EXIT_CODE: {} ({})",
                ExitCode::BaselineFailed as i32,
                ExitCode::BaselineFailed.name()
            );
            return 1;
        }
    };

    if let Some(execution) = execution.as_mut() {
        execution.add_workers(staged_extra_plan);
    }
    if let Some(crate_execution) = crate_execution.as_mut() {
        crate_execution.workers.extend(staged_extra_crate);
    }

    let campaign = match run_mutation_campaign(
        baseline,
        &mutants,
        &args.timeouts,
        deadline,
        workers,
        |mutation, index, timeouts, worker| {
            run_one_scenario(
                mutation,
                index,
                timeouts,
                worker,
                &output,
                &sources,
                execution.as_ref(),
                crate_execution.as_ref(),
                &run_options,
            )
        },
    ) {
        Ok(campaign) => campaign,
        Err(e) => {
            eprintln!("{}", e);
            // An infrastructure error partway through is not a mutation result
            // either; report the same dedicated code as a broken baseline
            // rather than pretending the campaign produced a verdict.
            println!(
                "MUTANTS_EXIT_CODE: {} ({})",
                ExitCode::BaselineFailed as i32,
                ExitCode::BaselineFailed.name()
            );
            return 1;
        }
    };
    let CampaignOutput { lab, not_run } = campaign;

    if lab.total_mutants == 0 && not_run.is_empty() {
        println!("No mutations generated.");
        return 0;
    }

    print_report(&lab, args.console_report);
    if !not_run.is_empty() {
        println!();
        println!(
            "{} mutant(s) were not run because the Bazel test timeout was approaching.",
            not_run.len()
        );
        println!(
            "  Raise `timeout`/`size` on this target, or shard it with `shard_count`, for full coverage."
        );
        println!(
            "  They are listed in not_run.txt. Drop `\"{}\"` from `fail_on` to accept a partial run.",
            NOT_RUN_KEY
        );
        narrowed_by.push(format!(
            "the Bazel test deadline cut {} mutant(s) short",
            not_run.len()
        ));
    }

    if let Err(e) = output.finish(&lab, &not_run, lab.exit_code()) {
        // Failing to write artifacts must not change the mutation verdict.
        eprintln!("WARNING: failed to write mutants.out artifacts: {}", e);
    } else if output.collected_by_bazel() {
        println!();
        println!(
            "Wrote {} to the test outputs (test.outputs/outputs.zip).",
            report::ARCHIVE_NAME
        );
    }

    let survivors = surviving_mutant_names(&lab);

    // The `.update` target's half of the contract: rewrite the baseline from
    // this run and say nothing about whether it passed.
    if let Some(destination) = std::env::var_os(UPDATE_EXPECTED_SURVIVORS_ENV) {
        // A partial run knows about a fraction of the survivors, and the file
        // is rewritten wholesale. Writing it would delete every survivor this
        // invocation did not evaluate -- silently shrinking the one file whose
        // whole purpose is to be a stable, complete record.
        if !narrowed_by.is_empty() {
            eprintln!();
            eprintln!(
                "Refusing to rewrite the baseline from a partial run: {}.",
                narrowed_by.join("; ")
            );
            eprintln!("  It records the survivors of one run, so this would drop every mutant");
            eprintln!("  the run did not evaluate.");
            return ExitCode::Usage as i32;
        }
        let destination = PathBuf::from(destination);
        // A generated header, because the file is rewritten wholesale and a
        // hand-written one would be lost on the first update.
        let mut content = format!(
            "# Mutants that are known to survive, one per line.\n\
             #\n\
             # Regenerate with:\n\
             #   bazel run {}\n\
             #\n\
             # Entries are `path: description` with no line:col, so an unrelated edit\n\
             # above a mutant does not churn this file.\n\
             #\n\
             # A survivor that is not listed here fails the build, and so does a listed\n\
             # mutant that no longer survives.\n",
            args.update_target.as_deref().unwrap_or("<target>.update")
        );
        for survivor in &survivors {
            content.push_str(survivor);
            content.push('\n');
        }
        if let Err(e) = fs::write(&destination, content) {
            eprintln!("Failed to write {}: {}", destination.display(), e);
            return ExitCode::Software as i32;
        }
        println!();
        println!("Recorded {} surviving mutant(s).", survivors.len());
        return 0;
    }

    let mut failed = false;
    if let Some(baseline_path) = &args.expected_survivors {
        let expected = match read_expected_survivors(baseline_path) {
            Ok(expected) => expected,
            Err(e) => {
                eprintln!("{}", e);
                return ExitCode::Software as i32;
            }
        };
        let mut problems = Vec::new();
        if let Some(block) = unlisted_survivors(&expected, &survivors) {
            problems.push(block);
        }
        if narrowed_by.is_empty() {
            if let Some(block) = absent_baseline_entries(&expected, &survivors) {
                problems.push(block);
            }
        } else {
            // Half the gate still holds: a mutant that was evaluated and
            // survived is a real regression whatever else was skipped. The
            // other half cannot be checked, because a listed mutant that was
            // never evaluated looks exactly like one that is now caught.
            println!();
            println!(
                "Not checking the baseline for mutants that no longer survive: {}.",
                narrowed_by.join("; ")
            );
            println!("  A new survivor still fails this target.");
        }
        if !problems.is_empty() {
            failed = true;
            eprintln!();
            eprintln!(
                "The surviving mutants do not match {}:",
                args.expected_survivors_source
                    .as_deref()
                    .unwrap_or("expected_survivors")
            );
            for problem in &problems {
                eprintln!();
                eprintln!("{}", problem);
            }
            if let Some(update_target) = &args.update_target {
                eprintln!();
                eprintln!("Run `bazel run {}` to update it.", update_target);
            }
        }
    }

    let fail_on = args.effective_fail_on();
    let triggered = triggered_fail_on(&lab, not_run.len(), &fail_on);
    if !triggered.is_empty() {
        failed = true;
        eprintln!();
        eprintln!("Mutation testing failed: {}.", triggered.join(", "));
        eprintln!(
            "This target fails on: {}. Adjust the `fail_on` attribute of `rust_mutation_test` to change that.",
            fail_on.iter().cloned().collect::<Vec<_>>().join(", ")
        );
    }

    if failed {
        1
    } else {
        0
    }
}

fn main() {
    std::process::exit(run());
}

#[cfg(test)]
mod tests {
    use super::*;
    use outcome::Exit;
    use std::time::Duration;

    /// Write `content` to a scratch file and return its path plus its guard.
    fn log_with(content: &[u8]) -> (TempDirGuard, PathBuf) {
        let dir = TempDirGuard(create_unique_temp_dir().expect("temp dir"));
        let path = dir.0.join("scenario.log");
        fs::write(&path, content).expect("write log");
        (dir, path)
    }

    /// The property that lets `read_log_tail` replace the pair it is named for.
    fn assert_tail_matches_full_read(content: &[u8], offset: u64) {
        let (_guard, path) = log_with(content);
        assert_eq!(
            read_log_tail(&path, offset),
            captured_output(read_log_from(&path, offset)),
        );
    }

    #[test]
    fn tail_matches_reading_the_whole_log_when_it_is_short() {
        assert_tail_matches_full_read(b"error: aborting due to 1 previous error\n", 0);
    }

    #[test]
    fn tail_matches_reading_the_whole_log_when_it_is_truncated() {
        let mut content = vec![b'x'; MAX_CAPTURED_OUTPUT * 3];
        content.extend_from_slice(b"\ntest result: FAILED\n");
        assert_tail_matches_full_read(&content, 0);
    }

    #[test]
    fn tail_matches_reading_the_whole_log_from_an_offset() {
        let mut content = b"build phase output\n".to_vec();
        let offset = content.len() as u64;
        content.extend(std::iter::repeat_n(b'y', MAX_CAPTURED_OUTPUT * 2));
        assert_tail_matches_full_read(&content, offset);
    }

    #[test]
    fn tail_lands_on_a_character_boundary() {
        // The cut point falls mid-character, so both paths have to walk past
        // the continuation bytes rather than emit invalid UTF-8.
        let mut content = vec![b'z'; MAX_CAPTURED_OUTPUT - 1];
        for _ in 0..16 {
            content.extend_from_slice("€".as_bytes());
        }
        assert_tail_matches_full_read(&content, 0);
        let (_guard, path) = log_with(&content);
        assert!(read_log_tail(&path, 0).ends_with('€'));
    }

    #[test]
    fn tail_of_nothing_is_no_output() {
        let (_guard, path) = log_with(b"");
        assert_eq!(read_log_tail(&path, 0), "no output");

        let (_guard, path) = log_with(b"earlier phase\n");
        assert_eq!(read_log_tail(&path, 14), "no output");
    }

    fn make_args() -> Args {
        Args {
            rustc: PathBuf::from("rustc"),
            params_file: PathBuf::from("params"),
            plan_file: None,
            crate_root: PathBuf::from("src/lib.rs"),
            manifest_dir: PathBuf::new(),
            sources_file: None,
            sources: Vec::new(),
            inputs_file: None,
            inputs: Vec::new(),
            rustc_env_file: None,
            rustc_env_files_list: None,
            cargo: None,
            cargo_mutants: None,
            mutants_config: None,
            exclude_re: Vec::new(),
            examine_re: Vec::new(),
            skip_calls: Vec::new(),
            skip_calls_defaults: None,
            error_values: Vec::new(),
            file_globs: Vec::new(),
            exclude_globs: Vec::new(),
            allow_survivors: false,
            fail_on: vec!["missed".to_string(), "timeout".to_string()],
            infra_failure_patterns: Vec::new(),
            env: Vec::new(),
            env_inherit: Vec::new(),
            mutants_list: None,
            console_report: ConsoleReport::Full,
            confirm_caught_runs: 0,
            jobs: 1,
            incremental: true,
            test_args: Vec::new(),
            sharding: Sharding::default(),
            in_diff: None,
            expected_survivors: None,
            expected_survivors_source: None,
            update_target: None,
            timeouts: TimeoutOptions::default(),
        }
    }

    fn sample_mutant(source_path: &str) -> Arc<Mutant> {
        Arc::new(Mutant {
            source_path: PathBuf::from(source_path),
            name: format!("{}:1:24: replace > with <=", source_path),
            unlocated_name: format!("{}: replace > with <=", source_path),
            genre: "BinaryOperator".to_string(),
            span_start_line: 1,
            span_end_line: 1,
            span_start_column: 24,
            span_end_column: 29,
            description: "replace > with <=".to_string(),
            diff: "@@ -1,1 +1,1 @@\n-fn f(x: i32) -> bool { x > 0 }\n+fn f(x: i32) -> bool { x <= 0 }\n"
                .to_string(),
        })
    }

    fn phase(phase: Phase, process_status: Exit) -> PhaseResult {
        PhaseResult {
            phase,
            duration: Duration::from_millis(1),
            process_status,
            argv: Arc::new(vec!["rustc".to_string()]),
            output: "details".to_string(),
        }
    }

    fn passing() -> Vec<PhaseResult> {
        vec![
            phase(Phase::Build, Exit::Success),
            phase(Phase::Test, Exit::Success),
        ]
    }

    #[test]
    fn read_input_paths_defaults_to_source_paths() {
        let mut args = make_args();
        let source_paths = vec![PathBuf::from("src/lib.rs"), PathBuf::from("src/math.rs")];
        args.sources = source_paths.clone();

        let input_paths =
            read_input_paths(&args, &source_paths).expect("input path reading should succeed");
        assert_eq!(input_paths, source_paths);
    }

    #[test]
    fn load_rustc_env_reads_files_and_expands_pwd() {
        let tmp_dir = create_unique_temp_dir().expect("temp dir should be created");
        let cwd = std::env::current_dir().expect("cwd should be available");
        let direct_env = tmp_dir.join("direct.env");
        let from_list_env = tmp_dir.join("from_list.env");
        let env_files_list = tmp_dir.join("env_files.list");

        fs::write(
            &direct_env,
            "RUSTC_DIRECT=from_direct\nPWD_VALUE=${pwd}/x\n",
        )
        .expect("direct env file should be written");
        fs::write(&from_list_env, "RUSTC_FROM_LIST=from_list\n")
            .expect("list env file should be written");
        fs::write(&env_files_list, format!("{}\n", from_list_env.display()))
            .expect("env files list should be written");

        let mut args = make_args();
        args.rustc_env_file = Some(direct_env);
        args.rustc_env_files_list = Some(env_files_list);

        let rustc_env = load_rustc_env(&args).expect("rustc env should load");
        assert_eq!(
            rustc_env.get("RUSTC_DIRECT"),
            Some(&"from_direct".to_string())
        );
        assert_eq!(
            rustc_env.get("RUSTC_FROM_LIST"),
            Some(&"from_list".to_string())
        );
        assert_eq!(
            rustc_env.get("PWD_VALUE"),
            Some(&format!("{}/x", cwd.display()))
        );

        let _ = fs::remove_dir_all(tmp_dir);
    }

    #[test]
    fn load_rustc_params_expands_pwd_placeholders() {
        let tmp_dir = create_unique_temp_dir().expect("temp dir should be created");
        let params_file = tmp_dir.join("params");
        let cwd = std::env::current_dir().expect("cwd should be available");
        fs::write(
            &params_file,
            "__MUTATION_CRATE_ROOT__\n--cfg=test\n-Ldependency=${pwd}/external/dep\n",
        )
        .expect("params file should be written");

        let params = load_rustc_params(&params_file).expect("params should load");
        assert_eq!(params[0], "__MUTATION_CRATE_ROOT__");
        assert_eq!(params[1], "--cfg=test");
        assert_eq!(
            params[2],
            format!("-Ldependency={}/external/dep", cwd.display())
        );

        let _ = fs::remove_dir_all(tmp_dir);
    }

    #[test]
    fn render_compile_params_substitutes_crate_root_placeholder() {
        let params = vec![
            "__MUTATION_CRATE_ROOT__".to_owned(),
            "--crate-name=my_crate".to_owned(),
        ];
        let rendered = render_compile_params(&params, Path::new("/tmp/mutated/src/lib.rs"));
        assert_eq!(rendered[0], "/tmp/mutated/src/lib.rs");
        assert_eq!(rendered[1], "--crate-name=my_crate");
    }

    #[test]
    fn lto_is_recognised_however_it_is_spelled() {
        for params in [
            vec!["-Clto"],
            vec!["-Clto=thin"],
            vec!["-Clto=fat"],
            vec!["-C", "lto=thin"],
            vec!["--codegen", "lto"],
            vec!["--codegen=lto=thin"],
            vec!["--crate-name=x", "-Clto=thin", "--edition=2021"],
        ] {
            let params: Vec<String> = params.iter().map(|p| (*p).to_string()).collect();
            assert!(requests_lto(&params), "{:?}", params);
        }
    }

    #[test]
    fn lto_switched_off_is_not_lto() {
        // rules_rust writes this out whenever its `lto` build setting is
        // `off`, so reading it as LTO would disable incremental compilation
        // for the builds that explicitly asked for none.
        for mode in ["off", "no", "n", "false", "0"] {
            let params = vec![format!("-Clto={}", mode)];
            assert!(!requests_lto(&params), "{:?}", params);
        }
        for mode in ["thin", "fat", "yes", "y", "true"] {
            let params = vec![format!("-Clto={}", mode)];
            assert!(requests_lto(&params), "{:?}", params);
        }
    }

    #[test]
    fn options_that_merely_look_like_lto_are_not_lto() {
        // `-Clinker-plugin-lto` is a different option, and rustc does not
        // reject it alongside incremental compilation. Nor does a crate that
        // happens to be named after it.
        for params in [
            vec!["-Clinker-plugin-lto"],
            vec!["-C", "linker-plugin-lto"],
            vec!["--crate-name=lto"],
            vec!["-Ldependency=/x/lto"],
            vec!["--extern=lto=/x/liblto.rlib"],
            vec!["-Cltoish=1"],
        ] {
            let params: Vec<String> = params.iter().map(|p| (*p).to_string()).collect();
            assert!(!requests_lto(&params), "{:?}", params);
        }
    }

    #[test]
    fn each_worker_gets_its_own_incremental_cache() {
        let params = vec!["--crate-name=x".to_string()];
        let root = incremental_root(true, &[&params], Path::new("/scratch"))
            .expect("a crate without LTO gets a cache");

        let first = with_incremental(params.clone(), Some(&root), 0);
        let second = with_incremental(params.clone(), Some(&root), 1);
        assert_eq!(
            first.last().expect("flag"),
            "-Cincremental=/scratch/incremental/worker0"
        );
        assert_eq!(
            second.last().expect("flag"),
            "-Cincremental=/scratch/incremental/worker1"
        );

        // Off, and the params are handed back untouched rather than emptied.
        assert_eq!(with_incremental(params.clone(), None, 0), params);
    }

    #[test]
    fn lto_anywhere_in_the_rebuild_set_turns_incremental_off() {
        let clean = vec!["--crate-name=x".to_string()];
        let with_lto = vec!["--crate-name=y".to_string(), "-Clto=thin".to_string()];
        assert!(incremental_root(true, &[&clean, &with_lto], Path::new("/scratch")).is_none());
        // And the attribute wins over everything.
        assert!(incremental_root(false, &[&clean], Path::new("/scratch")).is_none());
    }

    /// Run the baseline and then the campaign, as `run` does.
    ///
    /// `run` keeps the two apart so the baseline can overlap staging; these
    /// tests are about what the pair produces together.
    fn run_campaign_from_scratch<F>(
        mutants: &[Arc<Mutant>],
        timeout_options: &TimeoutOptions,
        deadline: Option<Instant>,
        jobs: usize,
        execute: F,
    ) -> Result<CampaignOutput, String>
    where
        F: Fn(Option<&Mutant>, usize, Timeouts, usize) -> Result<Vec<PhaseResult>, String> + Sync,
    {
        let baseline = run_baseline(timeout_options, &execute)?;
        run_mutation_campaign(baseline, mutants, timeout_options, deadline, jobs, execute)
    }

    /// Run a sequential campaign with no deadline and default timeouts.
    fn campaign<F>(mutants: &[Arc<Mutant>], execute: F) -> Result<CampaignOutput, String>
    where
        F: Fn(Option<&Mutant>, usize, Timeouts, usize) -> Result<Vec<PhaseResult>, String> + Sync,
    {
        run_campaign_from_scratch(mutants, &TimeoutOptions::default(), None, 1, execute)
    }

    /// Hand out prepared scenario results in order, from any worker.
    ///
    /// The campaign closure is `Fn + Sync` now that workers share it, so a
    /// plain iterator no longer works.
    struct Scripted(Mutex<std::vec::IntoIter<Result<Vec<PhaseResult>, String>>>);

    impl Scripted {
        fn new(results: Vec<Result<Vec<PhaseResult>, String>>) -> Scripted {
            Scripted(Mutex::new(results.into_iter()))
        }

        fn next(&self) -> Result<Vec<PhaseResult>, String> {
            self.0
                .lock()
                .expect("lock")
                .next()
                .expect("expected outcome")
        }
    }

    #[test]
    fn baseline_compile_failure_causes_campaign_failure() {
        let mutants = vec![sample_mutant("src/lib.rs")];
        let result = campaign(&mutants, |_, _, _, _| {
            Ok(vec![phase(Phase::Build, Exit::Failure(1))])
        });
        let err = result
            .err()
            .expect("campaign should fail on baseline compile failure");
        assert!(err.contains("Baseline compile failed"), "{}", err);
    }

    #[test]
    fn baseline_test_failure_causes_campaign_failure() {
        let mutants = vec![sample_mutant("src/lib.rs")];
        let result = campaign(&mutants, |_, _, _, _| {
            Ok(vec![
                phase(Phase::Build, Exit::Success),
                phase(Phase::Test, Exit::Failure(101)),
            ])
        });
        let err = result
            .err()
            .expect("campaign should fail on baseline test failure");
        assert!(err.contains("Baseline tests failed"), "{}", err);
    }

    #[test]
    fn mutant_compile_failure_is_counted_as_unviable_not_caught() {
        let mutants = vec![sample_mutant("src/lib.rs")];
        let outcomes = Scripted::new(vec![
            Ok(passing()),
            Ok(vec![phase(Phase::Build, Exit::Failure(1))]),
        ]);

        let lab = campaign(&mutants, |_, _, _, _| outcomes.next())
            .expect("campaign should succeed")
            .lab;

        assert_eq!(lab.total_mutants, 1);
        assert_eq!(lab.caught, 0);
        assert_eq!(lab.unviable, 1);
        assert_eq!(lab.viable(), 0);
    }

    #[test]
    fn mutant_test_failure_is_counted_as_caught() {
        let mutants = vec![sample_mutant("src/lib.rs")];
        let outcomes = Scripted::new(vec![
            Ok(passing()),
            Ok(vec![
                phase(Phase::Build, Exit::Success),
                phase(Phase::Test, Exit::Failure(101)),
            ]),
        ]);

        let lab = campaign(&mutants, |_, _, _, _| outcomes.next())
            .expect("campaign should succeed")
            .lab;

        assert_eq!(lab.caught, 1);
        assert_eq!(lab.unviable, 0);
    }

    #[test]
    fn mutant_pass_is_counted_as_missed() {
        let mutants = vec![sample_mutant("src/lib.rs")];
        let outcomes = Scripted::new(vec![Ok(passing()), Ok(passing())]);

        let lab = campaign(&mutants, |_, _, _, _| outcomes.next())
            .expect("campaign should succeed")
            .lab;

        assert_eq!(lab.total_mutants, 1);
        assert_eq!(lab.caught, 0);
        assert_eq!(lab.missed, 1);
    }

    #[test]
    fn baseline_infrastructure_error_causes_campaign_failure() {
        let mutants = vec![sample_mutant("src/lib.rs")];
        let result = campaign(&mutants, |_, _, _, _| Err("spawn failure".to_string()));
        let err = result
            .err()
            .expect("campaign should fail on baseline infrastructure errors");
        assert!(err.contains("Baseline infrastructure error"), "{}", err);
    }

    #[test]
    fn infrastructure_error_causes_campaign_failure() {
        let mutants = vec![sample_mutant("src/lib.rs")];
        let outcomes = Scripted::new(vec![Ok(passing()), Err("io failure".to_string())]);

        let result = campaign(&mutants, |_, _, _, _| outcomes.next());
        let err = result
            .err()
            .expect("campaign should fail on infrastructure errors");
        assert!(
            err.contains("Infrastructure error while evaluating"),
            "{}",
            err
        );
    }

    #[test]
    fn mutant_timeouts_are_derived_from_the_baseline_test_duration() {
        let mutants = vec![sample_mutant("src/lib.rs")];
        let seen: Mutex<Vec<Timeouts>> = Mutex::new(Vec::new());
        let outcomes = Scripted::new(vec![
            Ok(vec![
                phase(Phase::Build, Exit::Success),
                PhaseResult {
                    phase: Phase::Test,
                    duration: Duration::from_secs(10),
                    process_status: Exit::Success,
                    argv: Arc::new(vec!["test".to_string()]),
                    output: String::new(),
                },
            ]),
            Ok(passing()),
        ]);

        run_campaign_from_scratch(
            &mutants,
            &TimeoutOptions::default(),
            None,
            1,
            |_, _, timeouts, _| {
                seen.lock().expect("lock").push(timeouts);
                outcomes.next()
            },
        )
        .expect("campaign should succeed");

        // The baseline itself is not timed out; the mutant gets 10s * 5.
        let seen = seen.into_inner().expect("lock");
        assert_eq!(seen[0].test, None);
        assert_eq!(seen[1].test, Some(Duration::from_secs(50)));
    }

    #[test]
    fn scenarios_are_indexed_so_their_logs_do_not_collide() {
        let mutants = vec![sample_mutant("src/lib.rs"), sample_mutant("src/lib.rs")];
        let indices: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        campaign(&mutants, |_, index, _, _| {
            indices.lock().expect("lock").push(index);
            Ok(passing())
        })
        .expect("campaign should succeed");
        assert_eq!(indices.into_inner().expect("lock"), vec![0, 1, 2]);
    }

    #[test]
    fn an_expired_deadline_records_mutants_as_not_run() {
        let mutants = vec![sample_mutant("src/lib.rs"), sample_mutant("src/other.rs")];
        // Already in the past, so no mutant should start.
        let deadline = Instant::now() - Duration::from_secs(1);
        let campaign = run_campaign_from_scratch(
            &mutants,
            &TimeoutOptions::default(),
            Some(deadline),
            1,
            |_, _, _, _| Ok(passing()),
        )
        .expect("the baseline still runs");

        // Not scored as missed: we never ran them, and calling them either
        // caught or missed would be a lie.
        assert_eq!(campaign.lab.total_mutants, 0);
        assert_eq!(campaign.not_run.len(), 2);
    }

    #[test]
    fn a_distant_deadline_runs_every_mutant() {
        let mutants = vec![sample_mutant("src/lib.rs"), sample_mutant("src/other.rs")];
        let deadline = Instant::now() + Duration::from_secs(3600);
        let campaign = run_campaign_from_scratch(
            &mutants,
            &TimeoutOptions::default(),
            Some(deadline),
            1,
            |_, _, _, _| Ok(passing()),
        )
        .expect("campaign should succeed");

        assert_eq!(campaign.lab.total_mutants, 2);
        assert!(campaign.not_run.is_empty());
    }

    #[test]
    fn allow_survivors_removes_missed_from_fail_on() {
        let mut args = make_args();
        assert!(args.effective_fail_on().contains("missed"));

        args.allow_survivors = true;
        let fail_on = args.effective_fail_on();
        assert!(!fail_on.contains("missed"));
        // It only drops `missed`; a timeout still fails the target.
        assert!(fail_on.contains("timeout"));
    }

    #[test]
    fn allow_survivors_wins_over_an_explicit_fail_on() {
        // Starlark cannot tell an unset `fail_on` from one set to the default,
        // so this combination is resolved rather than rejected.
        let mut args = make_args();
        args.fail_on = vec!["missed".to_string()];
        args.allow_survivors = true;
        assert!(args.effective_fail_on().is_empty());
    }

    #[test]
    fn fail_on_only_triggers_for_outcomes_that_occurred() {
        let mut lab = LabOutcome::new();
        lab.add(ScenarioOutcome::new(
            Scenario::Mutant(sample_mutant("src/lib.rs")),
            vec![phase(Phase::Build, Exit::Failure(1))],
        ));

        let default_fail_on: BTreeSet<String> = ["missed".to_string(), "timeout".to_string()]
            .into_iter()
            .collect();
        // An unviable mutant does not fail the target by default.
        assert!(triggered_fail_on(&lab, 0, &default_fail_on).is_empty());

        let strict: BTreeSet<String> = ["unviable".to_string()].into_iter().collect();
        assert_eq!(triggered_fail_on(&lab, 0, &strict), vec!["1 unviable"]);
    }

    fn test_phase(output: &str) -> PhaseResult {
        PhaseResult {
            phase: Phase::Test,
            duration: Duration::from_secs(1),
            process_status: Exit::Success,
            argv: Arc::new(vec!["test_binary".to_string()]),
            output: output.to_string(),
        }
    }

    fn baseline_of(phases: Vec<PhaseResult>) -> ScenarioOutcome {
        ScenarioOutcome::new(Scenario::Baseline, phases)
    }

    #[test]
    fn a_baseline_that_ran_no_tests_is_caught() {
        // libtest's own wording for an empty binary. Without this the campaign
        // reports a full set of MISSED against a suite that never ran.
        let baseline = baseline_of(vec![test_phase(
            "\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored\n",
        )]);
        assert!(baseline_ran_no_tests(&baseline));
    }

    #[test]
    fn a_baseline_that_ran_tests_is_not_flagged() {
        let baseline = baseline_of(vec![test_phase(
            "\nrunning 2 tests\ntest tests::adds ... ok\n\ntest result: ok. 2 passed\n",
        )]);
        assert!(!baseline_ran_no_tests(&baseline));

        // Singular, which libtest uses for exactly one.
        let one = baseline_of(vec![test_phase(
            "running 1 test\ntest result: ok. 1 passed\n",
        )]);
        assert!(!baseline_ran_no_tests(&one));
    }

    #[test]
    fn a_harness_that_says_nothing_recognisable_is_left_alone() {
        // The check fires on libtest positively reporting zero, never on the
        // absence of a report: a custom harness prints whatever it likes, and
        // guessing from silence would fail working configurations.
        let baseline = baseline_of(vec![test_phase("PASS: everything is fine\n")]);
        assert!(!baseline_ran_no_tests(&baseline));
        assert!(!baseline_ran_no_tests(&baseline_of(vec![test_phase(
            "no output"
        )])));
    }

    #[test]
    fn one_test_target_running_something_is_enough() {
        // A multi-node plan runs one test phase per `test_targets` entry. The
        // invariant is that the campaign can catch a mutant at all, not that
        // every listed target contributes to catching it.
        let baseline = baseline_of(vec![
            test_phase("running 0 tests\n"),
            test_phase("running 3 tests\n"),
        ]);
        assert!(!baseline_ran_no_tests(&baseline));
    }

    #[test]
    fn build_output_is_not_mistaken_for_a_test_report() {
        // Build phases carry rustc's output, which has its own vocabulary.
        let baseline = baseline_of(vec![
            PhaseResult {
                phase: Phase::Build,
                duration: Duration::from_secs(1),
                process_status: Exit::Success,
                argv: Arc::new(vec!["rustc".to_string()]),
                output: "running 0 tests\n".to_string(),
            },
            test_phase("running 4 tests\n"),
        ]);
        assert!(!baseline_ran_no_tests(&baseline));
    }

    fn baseline(entries: &[&str]) -> BTreeSet<String> {
        entries.iter().map(|e| (*e).to_string()).collect()
    }

    fn survivors(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    #[test]
    fn a_survivor_the_baseline_does_not_list_is_a_regression() {
        let expected = baseline(&["src/lib.rs: replace add"]);
        let block = unlisted_survivors(&expected, &survivors(&["src/lib.rs: replace sub"]))
            .expect("an unlisted survivor is a problem");
        assert!(block.contains("does not list"), "{block}");
        assert!(block.contains("  + src/lib.rs: replace sub"), "{block}");

        // Listed survivors are the whole point of the file; they are not
        // problems.
        assert!(unlisted_survivors(&expected, &survivors(&["src/lib.rs: replace add"])).is_none());
        assert!(unlisted_survivors(&expected, &[]).is_none());
    }

    #[test]
    fn a_baseline_entry_that_did_not_survive_means_the_file_rotted() {
        let expected = baseline(&["src/lib.rs: replace add", "src/lib.rs: replace sub"]);
        let block = absent_baseline_entries(&expected, &survivors(&["src/lib.rs: replace add"]))
            .expect("a listed mutant that no longer survives is a problem");
        assert!(block.contains("no longer survive"), "{block}");
        assert!(block.contains("  - src/lib.rs: replace sub"), "{block}");

        assert!(absent_baseline_entries(
            &expected,
            &survivors(&["src/lib.rs: replace add", "src/lib.rs: replace sub"])
        )
        .is_none());
    }

    #[test]
    fn the_two_baseline_directions_are_independent() {
        // The split exists so that a narrowed run can keep the first check and
        // drop the second: a mutant that was evaluated and survived is a real
        // regression however few of its siblings ran, but a mutant that is
        // merely *absent* from a partial run says nothing at all.
        let expected = baseline(&["src/lib.rs: replace add"]);
        let actual = survivors(&["src/lib.rs: replace sub"]);

        assert!(unlisted_survivors(&expected, &actual).is_some());
        assert!(absent_baseline_entries(&expected, &actual).is_some());

        // The shape a shard produces: it evaluated a slice that happened to
        // contain no listed mutant. Only the second check fires, which is
        // exactly the one a narrowed run must not run.
        assert!(unlisted_survivors(&expected, &[]).is_none());
        assert!(absent_baseline_entries(&expected, &[]).is_some());
    }

    #[test]
    fn mutants_the_deadline_cut_off_fail_the_target() {
        // A run that evaluated a fraction of its mutants and reported nothing
        // wrong is the worst result this tool can produce: it looks exactly
        // like a healthy one. `not_run` is in the default `fail_on` so an
        // undersized `timeout`/`size` cannot stay green indefinitely.
        let lab = LabOutcome::new();
        let default_fail_on: BTreeSet<String> = [
            "missed".to_string(),
            "timeout".to_string(),
            NOT_RUN_KEY.to_string(),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            triggered_fail_on(&lab, 7, &default_fail_on),
            vec!["7 not_run".to_string()]
        );

        // And can be opted out of, for a target that deliberately samples.
        let lenient: BTreeSet<String> = ["missed".to_string()].into_iter().collect();
        assert!(triggered_fail_on(&lab, 7, &lenient).is_empty());

        // Nothing skipped, nothing reported.
        assert!(triggered_fail_on(&lab, 0, &default_fail_on).is_empty());
    }

    #[test]
    fn not_run_is_reported_after_the_scored_outcomes() {
        // Appended last so that adding it did not reorder the existing message.
        let mut lab = LabOutcome::new();
        lab.add(ScenarioOutcome::new(
            Scenario::Mutant(sample_mutant("src/lib.rs")),
            passing(),
        ));
        let fail_on: BTreeSet<String> = ["missed".to_string(), NOT_RUN_KEY.to_string()]
            .into_iter()
            .collect();
        assert_eq!(
            triggered_fail_on(&lab, 2, &fail_on),
            vec!["1 missed".to_string(), "2 not_run".to_string()]
        );
    }

    #[test]
    fn triggered_fail_on_reports_every_matching_outcome() {
        let mut lab = LabOutcome::new();
        lab.add(ScenarioOutcome::new(
            Scenario::Mutant(sample_mutant("src/lib.rs")),
            passing(),
        ));
        lab.add(ScenarioOutcome::new(
            Scenario::Mutant(sample_mutant("src/lib.rs")),
            vec![phase(Phase::Build, Exit::Timeout)],
        ));

        let fail_on: BTreeSet<String> = ["missed".to_string(), "timeout".to_string()]
            .into_iter()
            .collect();
        assert_eq!(
            triggered_fail_on(&lab, 0, &fail_on),
            vec!["1 missed".to_string(), "1 timeout".to_string()]
        );
    }

    #[test]
    fn parallel_workers_report_in_mutant_order_and_drop_nothing() {
        let mutants: Vec<Arc<Mutant>> = (0..12)
            .map(|i| sample_mutant(&format!("src/lib{}.rs", i)))
            .collect();
        let workers = 4;
        let seen_workers: Mutex<BTreeSet<usize>> = Mutex::new(BTreeSet::new());

        let campaign = run_campaign_from_scratch(
            &mutants,
            &TimeoutOptions::default(),
            None,
            workers,
            |_, _, _, worker| {
                seen_workers.lock().expect("lock").insert(worker);
                Ok(passing())
            },
        )
        .expect("campaign should succeed");

        assert_eq!(campaign.lab.total_mutants, 12);
        assert!(campaign.not_run.is_empty());

        // A campaign that appended results as they finished would interleave
        // them, and the `sh_test`s that grep the report would flake.
        let reported: Vec<String> = campaign
            .lab
            .mutant_outcomes()
            .map(|outcome| {
                outcome
                    .scenario
                    .mutant()
                    .expect("mutant outcomes carry a mutant")
                    .source_path
                    .display()
                    .to_string()
            })
            .collect();
        let expected: Vec<String> = mutants
            .iter()
            .map(|mutant| mutant.source_path.display().to_string())
            .collect();
        assert_eq!(reported, expected);

        let seen = seen_workers.into_inner().expect("lock");
        assert!(
            seen.iter().all(|worker| *worker < workers),
            "worker indices must stay within the pool they were sized for: {:?}",
            seen
        );
    }

    #[test]
    fn an_error_from_one_worker_fails_the_campaign() {
        let mutants: Vec<Arc<Mutant>> = (0..8)
            .map(|i| sample_mutant(&format!("src/lib{}.rs", i)))
            .collect();
        let result = run_campaign_from_scratch(
            &mutants,
            &TimeoutOptions::default(),
            None,
            4,
            |mutation, _, _, _| match mutation {
                None => Ok(passing()),
                Some(mutant) if mutant.source_path.ends_with("lib5.rs") => {
                    Err("io failure".to_string())
                }
                Some(_) => Ok(passing()),
            },
        );
        let err = result.err().expect("one worker's error fails the campaign");
        assert!(
            err.contains("Infrastructure error while evaluating"),
            "{err}"
        );
        assert!(err.contains("lib5.rs"), "{err}");
    }

    fn infra() -> InfraFailures {
        InfraFailures::new(&[]).expect("the default patterns should compile")
    }

    /// A path that does not exist, standing in for an absent premature-exit
    /// file. Most of these cases have nothing to do with premature exit.
    fn no_premature_exit() -> PathBuf {
        PathBuf::from("/nonexistent/test.premature_exit")
    }

    #[test]
    fn a_passing_run_is_never_infrastructure() {
        assert_eq!(
            infra().classify(Exit::Success, "panic: boom", &no_premature_exit()),
            None
        );
    }

    #[test]
    fn a_timeout_is_not_infrastructure() {
        // Timeout is a taxonomy entry of its own; reclassifying it would hide
        // a mutant that made the code loop forever.
        assert_eq!(
            infra().classify(Exit::Timeout, "no output", &no_premature_exit()),
            None
        );
    }

    #[test]
    fn a_harness_exit_code_is_infrastructure() {
        let reason = infra()
            .classify(Exit::Failure(127), "", &no_premature_exit())
            .expect("127 is a harness error");
        assert!(reason.contains("127"), "{reason}");
    }

    #[test]
    fn a_test_failure_exit_code_is_not_infrastructure() {
        // 101 is what libtest exits with when a test fails, which is exactly
        // what catching a mutant looks like.
        assert_eq!(
            infra().classify(
                Exit::Failure(101),
                "test result: FAILED",
                &no_premature_exit()
            ),
            None
        );
    }

    #[test]
    fn a_go_panic_is_infrastructure_but_a_rust_panic_is_not() {
        let infra = infra();
        assert!(infra
            .classify(
                Exit::Failure(1),
                "some output\npanic: runfiles: path may not be empty\n",
                &no_premature_exit()
            )
            .is_some());

        // A mutation that makes the code under test panic is a legitimate
        // catch, and Rust's panic message must not be swept up with Go's.
        assert_eq!(
            infra.classify(
                Exit::Failure(101),
                "thread 'main' panicked at src/lib.rs:3:5:\nassertion failed\n",
                &no_premature_exit()
            ),
            None
        );
    }

    #[test]
    fn a_service_exiting_uncleanly_is_not_infrastructure() {
        // Deliberate: a mutation that crashes a service on startup, or breaks
        // the endpoint its health check reads, is a real catch.
        let infra = infra();
        for output in [
            "Service @@//test:svc exited uncleanly (exit status 1)",
            "Health check for @@//test:svc timed out after 30s",
        ] {
            assert_eq!(
                infra.classify(Exit::Failure(1), output, &no_premature_exit()),
                None,
                "{output}"
            );
        }
    }

    #[test]
    fn a_leftover_premature_exit_file_is_infrastructure() {
        let dir = create_unique_temp_dir().expect("temp dir should be created");
        let marker = dir.join("test.premature_exit");
        fs::write(&marker, b"").expect("marker should be written");

        let reason = infra()
            .classify(Exit::Failure(1), "", &marker)
            .expect("a leftover premature-exit file is a harness error");
        assert!(reason.contains("TEST_PREMATURE_EXIT_FILE"), "{reason}");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn extra_patterns_are_appended_to_the_defaults() {
        let infra = InfraFailures::new(&["^could not connect to ".to_string()])
            .expect("the pattern should compile");
        assert!(infra
            .classify(
                Exit::Failure(1),
                "could not connect to the fixture database\n",
                &no_premature_exit()
            )
            .is_some());
        // The built-ins still apply.
        assert!(infra
            .classify(Exit::Failure(1), "panic: boom\n", &no_premature_exit())
            .is_some());
    }

    #[test]
    fn an_invalid_pattern_is_reported_rather_than_ignored() {
        let err = InfraFailures::new(&["(unclosed".to_string()])
            .err()
            .expect("an invalid pattern must be rejected");
        assert!(err.contains("Invalid infra failure pattern"), "{err}");
    }
}
