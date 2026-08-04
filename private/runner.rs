//! Mutation test runner.
//!
//! Enumerates mutants with cargo-mutants, compiles each one using rustc with
//! parameters reconstructed from rules_rust's canonical argument pipeline,
//! runs the resulting test binary, and scores the result using the same
//! taxonomy cargo-mutants uses.

mod mutants_json;
mod outcome;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use mutants_json::{
    apply_unified_diff, parse_mutants_json, rewrite_diff_paths, rewrite_mutant_name,
    unlocated_name, verify_mutation_confined,
};
use outcome::{
    Exit, ExitCode, LabOutcome, Mutant, Phase, PhaseResult, Scenario, ScenarioOutcome,
    SummaryOutcome,
};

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

/// Outcomes that `fail_on` accepts.
const FAIL_ON_KEYS: &[&str] = &[
    "missed", "timeout", "unviable", "failure", "caught", "success",
];

struct Args {
    rustc: PathBuf,
    params_file: PathBuf,
    crate_root: PathBuf,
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
    allow_survivors: bool,
    fail_on: Vec<String>,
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
    let mut crate_root = None;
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
    let mut allow_survivors = false;
    let mut fail_on = Vec::new();

    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "--rustc" => {
                rustc = Some(PathBuf::from(next_arg_value(raw, &mut i, "--rustc")));
            }
            "--params" => {
                params_file = Some(PathBuf::from(next_arg_value(raw, &mut i, "--params")));
            }
            "--crate-root" => {
                crate_root = Some(PathBuf::from(next_arg_value(raw, &mut i, "--crate-root")));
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
            "--fail-on" => {
                fail_on.push(next_arg_value(raw, &mut i, "--fail-on"));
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
        allow_survivors,
        fail_on,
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

fn exit_from_status(status: std::process::ExitStatus) -> Exit {
    if let Some(code) = status.code() {
        if code == 0 {
            return Exit::Success;
        }
        return Exit::Failure(code);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return Exit::Signalled(signal);
        }
    }
    Exit::Other
}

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
    let cwd = std::env::current_dir()
        .map_err(|e| format!("Failed to read current directory for env expansion: {}", e))?;
    let mut env = HashMap::new();

    let mut env_files = Vec::new();
    if let Some(path) = &args.rustc_env_file {
        env_files.push(path.clone());
    }
    if let Some(list_file) = &args.rustc_env_files_list {
        env_files.extend(read_path_list_file(list_file)?);
    }

    for env_file in env_files {
        let content = fs::read_to_string(&env_file).map_err(|e| {
            format!(
                "Failed to read rustc env file {}: {}",
                env_file.display(),
                e
            )
        })?;
        for (line_num, line) in content.lines().enumerate() {
            if let Some((key, value)) = parse_env_entry(line, &env_file, line_num + 1, &cwd)? {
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
    let mut rendered = Vec::with_capacity(params.len());
    for param in params {
        if param == CRATE_ROOT_PLACEHOLDER {
            rendered.push(mutated_root.display().to_string());
        } else {
            rendered.push(param.clone());
        }
    }
    rendered
}

fn read_input_files(input_paths: &[PathBuf]) -> Result<HashMap<PathBuf, Vec<u8>>, String> {
    let mut input_files = HashMap::new();
    for input_path in input_paths {
        let bytes = fs::read(input_path)
            .map_err(|e| format!("Failed to read input {}: {}", input_path.display(), e))?;
        input_files.insert(input_path.clone(), bytes);
    }
    Ok(input_files)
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

fn subprocess_base_env() -> Result<HashMap<OsString, OsString>, String> {
    let mut env = HashMap::new();
    for key in PASSTHROUGH_ENV_VARS {
        if let Some(value) = std::env::var_os(key) {
            env.insert(OsString::from(key), value);
        }
    }

    if let Some(test_tmpdir) = std::env::var_os("TEST_TMPDIR") {
        let test_tmpdir_path = PathBuf::from(&test_tmpdir);
        fs::create_dir_all(&test_tmpdir_path).map_err(|e| {
            format!(
                "Failed to create TEST_TMPDIR {}: {}",
                test_tmpdir_path.display(),
                e
            )
        })?;

        env.insert(OsString::from("HOME"), test_tmpdir.clone());
        env.insert(OsString::from("TMPDIR"), test_tmpdir.clone());
        env.insert(OsString::from("TMP"), test_tmpdir.clone());
        env.insert(OsString::from("TEMP"), test_tmpdir.clone());
        if cfg!(windows) {
            env.insert(OsString::from("USERPROFILE"), test_tmpdir.clone());
        }

        let cargo_home = test_tmpdir_path.join("cargo-home");
        fs::create_dir_all(&cargo_home).map_err(|e| {
            format!(
                "Failed to create isolated cargo home {}: {}",
                cargo_home.display(),
                e
            )
        })?;
        env.insert(OsString::from("CARGO_HOME"), cargo_home.into_os_string());
    }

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
fn display_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn basename(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| display_path(path))
}

fn collect_mutants_with_cargo_mutants(
    cargo_mutants: &Path,
    cargo: &Path,
    mutants_config: Option<&Path>,
    exclude_re: &[String],
    sources: &HashMap<PathBuf, String>,
    base_env: &HashMap<OsString, OsString>,
) -> Result<Vec<Mutant>, String> {
    let mut source_paths: Vec<PathBuf> = sources.keys().cloned().collect();
    source_paths.sort();

    let mut mutants = Vec::new();
    for source_path in source_paths {
        let source = sources
            .get(&source_path)
            .ok_or_else(|| format!("Missing source content for {}", source_path.display()))?;

        let mut command = Command::new(cargo_mutants);
        configure_command_env(&mut command, base_env)
            .env("CARGO", cargo)
            .arg("mutants")
            .arg("--list")
            .arg("--json")
            .arg("--diff")
            .arg("--Zmutate-file")
            .arg(&source_path);
        if let Some(config) = mutants_config {
            command.arg("--config").arg(config);
        }
        for pattern in exclude_re {
            command.arg("--exclude-re").arg(pattern);
        }

        let output = command.output().map_err(|e| {
            format!(
                "Failed to run cargo-mutants --Zmutate-file for {}: {}",
                source_path.display(),
                e
            )
        })?;

        if !output.status.success() {
            return Err(format!(
                "cargo-mutants --Zmutate-file failed for {}:\n{}",
                source_path.display(),
                format_streams(&output.stdout, &output.stderr)
            ));
        }

        let json = String::from_utf8_lossy(&output.stdout);
        let raw_mutants = parse_mutants_json(&json)?;

        let display = display_path(&source_path);
        let file_basename = basename(&source_path);
        for raw in raw_mutants {
            // cargo-mutants reports paths relative to the mutated file's own
            // directory; recover the workspace-relative form we already know.
            let name = rewrite_mutant_name(&raw.name, &file_basename, &display);
            let unlocated =
                unlocated_name(&name, &display, raw.span_start_line, raw.span_start_column);
            let diff = rewrite_diff_paths(&raw.diff, &file_basename, &display);

            let mutated_source = apply_unified_diff(source, &raw.diff).map_err(|e| {
                format!(
                    "Failed to apply cargo-mutants diff for {} ({}): {}",
                    source_path.display(),
                    name,
                    e
                )
            })?;

            // Guard against patching the wrong region: that would score a
            // mutant other than the one being reported.
            verify_mutation_confined(
                source,
                &mutated_source,
                raw.span_start_line,
                raw.span_end_line,
            )
            .map_err(|e| format!("Mutation {} was applied incorrectly: {}", name, e))?;

            mutants.push(Mutant {
                source_path: source_path.clone(),
                name,
                unlocated_name: unlocated,
                genre: raw.genre,
                span_start_line: raw.span_start_line,
                span_end_line: raw.span_end_line,
                mutated_source,
                diff,
            });
        }
    }

    Ok(mutants)
}

fn collect_mutants(
    sources: &HashMap<PathBuf, String>,
    cargo_mutants: &Path,
    cargo: &Path,
    mutants_config: Option<&Path>,
    exclude_re: &[String],
    base_env: &HashMap<OsString, OsString>,
) -> Result<Vec<Mutant>, String> {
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
        exclude_re,
        sources,
        base_env,
    )
}

fn describe_baseline_failure(baseline: &ScenarioOutcome) -> String {
    if let Some(build) = baseline.phase_result(Phase::Build) {
        if !build.is_success() {
            return format!(
                "Baseline compile failed ({}):\n{}",
                build.process_status, build.output
            );
        }
    }
    if let Some(test) = baseline.phase_result(Phase::Test) {
        if !test.is_success() {
            return format!(
                "Baseline tests failed ({}):\n{}",
                test.process_status, test.output
            );
        }
    }
    format!("Baseline did not succeed: {:?}", baseline.summary())
}

fn run_mutation_campaign<F>(mutants: &[Mutant], mut execute: F) -> Result<LabOutcome, String>
where
    F: FnMut(Option<&Mutant>) -> Result<Vec<PhaseResult>, String>,
{
    let baseline_phases =
        execute(None).map_err(|e| format!("Baseline infrastructure error: {}", e))?;
    let baseline = ScenarioOutcome::new(Scenario::Baseline, baseline_phases);
    if baseline.summary() != SummaryOutcome::Success {
        return Err(describe_baseline_failure(&baseline));
    }

    let mut lab = LabOutcome::new();
    lab.add(baseline);

    for mutant in mutants {
        let phases = execute(Some(mutant)).map_err(|e| {
            format!(
                "Infrastructure error while evaluating {}: {}",
                mutant.name, e
            )
        })?;
        lab.add(ScenarioOutcome::new(
            Scenario::Mutant(mutant.clone()),
            phases,
        ));
    }

    Ok(lab)
}

#[allow(clippy::too_many_arguments)]
fn run_scenario(
    rustc: &Path,
    params: &[String],
    rustc_env: &HashMap<String, String>,
    crate_root: &Path,
    input_files: &HashMap<PathBuf, Vec<u8>>,
    mutation: Option<(&Path, &str)>,
    base_env: &HashMap<OsString, OsString>,
) -> Result<Vec<PhaseResult>, String> {
    if let Some((source_path, _)) = mutation {
        if !input_files.contains_key(source_path) {
            return Err(format!(
                "Mutation source {} was not present in input map",
                source_path.display()
            ));
        }
    }

    let tmp_dir = create_unique_temp_dir()?;

    // Write all compile-time inputs, substituting the targeted source when a mutation is active.
    for (input_path, content) in input_files {
        let dest = tmp_dir.join(input_path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("Failed to create dir: {}", e))?;
        }
        if let Some((mutation_path, mutated_source)) = mutation {
            if input_path.as_path() == mutation_path {
                fs::write(&dest, mutated_source.as_bytes())
                    .map_err(|e| format!("Failed to write mutated source: {}", e))?;
                continue;
            }
        }
        fs::write(&dest, content).map_err(|e| format!("Failed to write input: {}", e))?;
    }

    let result = (|| {
        let mut phases = Vec::new();
        let output_path = tmp_dir.join("test_binary");
        let mutated_root = tmp_dir.join(crate_root);
        let manifest_dir = crate_root
            .parent()
            .map(|p| tmp_dir.join(p))
            .unwrap_or_else(|| tmp_dir.clone());
        let compile_params = render_compile_params(params, &mutated_root);

        let mut compile_argv = vec![rustc.display().to_string()];
        compile_argv.extend(compile_params.iter().cloned());
        compile_argv.push("-o".to_string());
        compile_argv.push(output_path.display().to_string());

        let mut compile_cmd = Command::new(rustc);
        configure_command_env(&mut compile_cmd, base_env)
            .args(&compile_params)
            .arg("-o")
            .arg(&output_path)
            .envs(rustc_env)
            .env("CARGO_MANIFEST_DIR", manifest_dir);

        let build_start = Instant::now();
        let compile = compile_cmd
            .output()
            .map_err(|e| format!("Failed to run rustc: {}", e))?;
        phases.push(PhaseResult {
            phase: Phase::Build,
            duration: build_start.elapsed(),
            process_status: exit_from_status(compile.status),
            argv: compile_argv,
            output: format_streams(&compile.stdout, &compile.stderr),
        });

        if !compile.status.success() {
            return Ok(phases);
        }

        let test_argv = vec![
            output_path.display().to_string(),
            "--test-threads=1".to_string(),
        ];
        let mut test_cmd = Command::new(&output_path);
        let test_start = Instant::now();
        let test = configure_command_env(&mut test_cmd, base_env)
            .arg("--test-threads=1")
            .output()
            .map_err(|e| format!("Failed to run test: {}", e))?;
        phases.push(PhaseResult {
            phase: Phase::Test,
            duration: test_start.elapsed(),
            process_status: exit_from_status(test.status),
            argv: test_argv,
            output: format_streams(&test.stdout, &test.stderr),
        });

        Ok(phases)
    })();

    let _ = fs::remove_dir_all(&tmp_dir);

    result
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

fn print_migration_banner(lab: &LabOutcome) {
    let legacy = lab.legacy_caught();
    if legacy == lab.caught {
        return;
    }
    println!();
    println!("NOTE: scoring changed in rules_rust_mutants 0.70.0.");
    println!(
        "  Mutants that fail to compile are now reported as UNVIABLE and excluded from the score,"
    );
    println!("  and timeouts are reported as TIMEOUT, matching cargo-mutants. Previously all of");
    println!("  these counted as CAUGHT.");
    println!(
        "  Under the previous scoring this run would have reported {} of {} caught.",
        legacy, lab.total_mutants
    );
    println!("  See CHANGELOG.md for how to adjust `fail_on`.");
}

fn print_report(lab: &LabOutcome) {
    println!("Generated {} mutants", lab.total_mutants);
    for outcome in lab.mutant_outcomes() {
        let mutant = outcome
            .scenario
            .mutant()
            .expect("mutant outcomes carry a mutant");
        println!("  {} - {}", mutant.name, outcome.summary().label());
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
            for line in mutant.diff.lines() {
                println!("    {}", line);
            }
            println!();
        }
    }

    // Unviable mutants are listed without diffs: they say nothing about test
    // quality, and their compile errors go to the log artifacts instead.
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

    print_migration_banner(lab);

    let exit_code = lab.exit_code();
    println!();
    println!(
        "MUTANTS_EXIT_CODE: {} ({})",
        exit_code as i32,
        exit_code.name()
    );
}

/// Which configured outcomes actually occurred, in a stable order.
fn triggered_fail_on(lab: &LabOutcome, fail_on: &BTreeSet<String>) -> Vec<String> {
    let counts = [
        (SummaryOutcome::MissedMutant, lab.missed),
        (SummaryOutcome::Timeout, lab.timeout),
        (SummaryOutcome::Unviable, lab.unviable),
        (SummaryOutcome::Failure, lab.failure),
        (SummaryOutcome::CaughtMutant, lab.caught),
        (SummaryOutcome::Success, lab.success),
    ];
    counts
        .iter()
        .filter(|(summary, count)| *count > 0 && fail_on.contains(summary.fail_on_key()))
        .map(|(summary, count)| format!("{} {}", count, summary.fail_on_key()))
        .collect()
}

fn run() -> i32 {
    ensure_external_symlink();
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
    let input_paths = bail!(read_input_paths(&args, &source_paths));

    let mut sources: HashMap<PathBuf, String> = HashMap::new();
    for src in &source_paths {
        let content = bail!(fs::read_to_string(src).map_err(|e| format!(
            "Failed to read mutation source {}: {}",
            src.display(),
            e
        )));
        sources.insert(src.clone(), content);
    }

    let input_files = bail!(read_input_files(&input_paths));
    let rustc_env = bail!(load_rustc_env(&args));
    let subprocess_env = bail!(subprocess_base_env());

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

    let mutants = match collect_mutants(
        &sources,
        &cargo_mutants,
        &cargo,
        mutants_config.as_deref(),
        &args.exclude_re,
        &subprocess_env,
    ) {
        Ok(mutants) => mutants,
        Err(e) => {
            eprintln!("Failed to generate mutants: {}", e);
            return ExitCode::Software as i32;
        }
    };

    println!("Running baseline compile+test...");
    let lab = match run_mutation_campaign(&mutants, |mutation| {
        run_scenario(
            &args.rustc,
            &params,
            &rustc_env,
            &args.crate_root,
            &input_files,
            mutation.map(|m| (m.source_path.as_path(), m.mutated_source.as_str())),
            &subprocess_env,
        )
    }) {
        Ok(lab) => lab,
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

    if lab.total_mutants == 0 {
        println!("No mutations generated.");
        return 0;
    }

    print_report(&lab);

    let fail_on = args.effective_fail_on();
    let triggered = triggered_fail_on(&lab, &fail_on);
    if triggered.is_empty() {
        return 0;
    }

    eprintln!();
    eprintln!("Mutation testing failed: {}.", triggered.join(", "));
    eprintln!(
        "This target fails on: {}. Adjust the `fail_on` attribute of `rust_mutation_test` to change that.",
        fail_on.iter().cloned().collect::<Vec<_>>().join(", ")
    );
    1
}

fn main() {
    std::process::exit(run());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn make_args() -> Args {
        Args {
            rustc: PathBuf::from("rustc"),
            params_file: PathBuf::from("params"),
            crate_root: PathBuf::from("src/lib.rs"),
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
            allow_survivors: false,
            fail_on: vec!["missed".to_string(), "timeout".to_string()],
        }
    }

    fn sample_mutant(source_path: &str) -> Mutant {
        Mutant {
            source_path: PathBuf::from(source_path),
            name: format!("{}:1:24: replace > with <=", source_path),
            unlocated_name: format!("{}: replace > with <=", source_path),
            genre: "BinaryOperator".to_string(),
            span_start_line: 1,
            span_end_line: 1,
            mutated_source: "fn f(x: i32) -> bool { x <= 0 }\n".to_string(),
            diff: "@@ -1,1 +1,1 @@\n-fn f(x: i32) -> bool { x > 0 }\n+fn f(x: i32) -> bool { x <= 0 }\n"
                .to_string(),
        }
    }

    fn phase(phase: Phase, process_status: Exit) -> PhaseResult {
        PhaseResult {
            phase,
            duration: Duration::from_millis(1),
            process_status,
            argv: vec!["rustc".to_string()],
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
    fn baseline_compile_failure_causes_campaign_failure() {
        let mutants = vec![sample_mutant("src/lib.rs")];
        let result = run_mutation_campaign(&mutants, |_| {
            Ok(vec![phase(Phase::Build, Exit::Failure(1))])
        });
        let err = result.expect_err("campaign should fail on baseline compile failure");
        assert!(err.contains("Baseline compile failed"), "{}", err);
    }

    #[test]
    fn baseline_test_failure_causes_campaign_failure() {
        let mutants = vec![sample_mutant("src/lib.rs")];
        let result = run_mutation_campaign(&mutants, |_| {
            Ok(vec![
                phase(Phase::Build, Exit::Success),
                phase(Phase::Test, Exit::Failure(101)),
            ])
        });
        let err = result.expect_err("campaign should fail on baseline test failure");
        assert!(err.contains("Baseline tests failed"), "{}", err);
    }

    #[test]
    fn mutant_compile_failure_is_counted_as_unviable_not_caught() {
        let mutants = vec![sample_mutant("src/lib.rs")];
        let mut outcomes = vec![
            Ok(passing()),
            Ok(vec![phase(Phase::Build, Exit::Failure(1))]),
        ]
        .into_iter();

        let lab = run_mutation_campaign(&mutants, |_| outcomes.next().expect("expected outcome"))
            .expect("campaign should succeed");

        assert_eq!(lab.total_mutants, 1);
        assert_eq!(lab.caught, 0);
        assert_eq!(lab.unviable, 1);
        assert_eq!(lab.viable(), 0);
    }

    #[test]
    fn mutant_test_failure_is_counted_as_caught() {
        let mutants = vec![sample_mutant("src/lib.rs")];
        let mut outcomes = vec![
            Ok(passing()),
            Ok(vec![
                phase(Phase::Build, Exit::Success),
                phase(Phase::Test, Exit::Failure(101)),
            ]),
        ]
        .into_iter();

        let lab = run_mutation_campaign(&mutants, |_| outcomes.next().expect("expected outcome"))
            .expect("campaign should succeed");

        assert_eq!(lab.caught, 1);
        assert_eq!(lab.unviable, 0);
    }

    #[test]
    fn mutant_pass_is_counted_as_missed() {
        let mutants = vec![sample_mutant("src/lib.rs")];
        let mut outcomes = vec![Ok(passing()), Ok(passing())].into_iter();

        let lab = run_mutation_campaign(&mutants, |_| outcomes.next().expect("expected outcome"))
            .expect("campaign should succeed");

        assert_eq!(lab.total_mutants, 1);
        assert_eq!(lab.caught, 0);
        assert_eq!(lab.missed, 1);
    }

    #[test]
    fn baseline_infrastructure_error_causes_campaign_failure() {
        let mutants = vec![sample_mutant("src/lib.rs")];
        let result = run_mutation_campaign(&mutants, |_| Err("spawn failure".to_string()));
        let err = result.expect_err("campaign should fail on baseline infrastructure errors");
        assert!(err.contains("Baseline infrastructure error"), "{}", err);
    }

    #[test]
    fn infrastructure_error_causes_campaign_failure() {
        let mutants = vec![sample_mutant("src/lib.rs")];
        let mut outcomes = vec![Ok(passing()), Err("io failure".to_string())].into_iter();

        let result =
            run_mutation_campaign(&mutants, |_| outcomes.next().expect("expected outcome"));
        let err = result.expect_err("campaign should fail on infrastructure errors");
        assert!(
            err.contains("Infrastructure error while evaluating"),
            "{}",
            err
        );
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
        assert!(triggered_fail_on(&lab, &default_fail_on).is_empty());

        let strict: BTreeSet<String> = ["unviable".to_string()].into_iter().collect();
        assert_eq!(triggered_fail_on(&lab, &strict), vec!["1 unviable"]);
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
            triggered_fail_on(&lab, &fail_on),
            vec!["1 missed".to_string(), "1 timeout".to_string()]
        );
    }
}
