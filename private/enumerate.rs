//! The `--enumerate` subcommand: mutant enumeration as a build action.
//!
//! Enumerating a crate's mutants is one `cargo-mutants --list` process per
//! source file, and it is the same work for every shard of a target and for
//! every run that did not change the sources. Doing it inside the test action
//! meant a four-shard campaign paid for it four times, every time, and Bazel
//! could cache none of it.
//!
//! So the rule runs this first, as an ordinary action, and hands the result to
//! the campaign. `--list` only parses source files -- no build, no network, no
//! toolchain beyond `cargo-mutants` itself -- which is what makes it legal to
//! model as one.
//!
//! ## The two paths of a source file
//!
//! An action sees a file at its exec-root path; the campaign sees it in a
//! runfiles tree, at its short path. Mutant *names* are built from the path and
//! are matched against runtime paths, so the list has to name a source the way
//! the campaign will. The source map file carries both: the name to use and
//! the place to read the bytes from.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::mutants_json::list;
use crate::outcome::ExitCode;
use crate::{
    collect_mutants, point_scratch_env_at, EnumerationSource, Filters, TempDirGuard,
    PASSTHROUGH_ENV_VARS,
};

const USAGE: &str = "\
Usage: mutation_runner --enumerate --source-map FILE --out FILE [options]

Writes the crate's mutant list, which a campaign then loads instead of
enumerating for itself. Run by `rust_mutation_test` as a build action; not
meant to be invoked by hand.

  --source-map FILE   Lines of `<name path>\\t<path to read>`.
  --out FILE          Where to write the list.
  --cargo PATH        The cargo binary cargo-mutants shells out to.
  --cargo-mutants PATH
  --mutants-config FILE
  --jobs N            Enumeration processes at a time. 0 means one per core.
  --exclude-re RE, --examine-re RE, --skip-calls NAME,
  --skip-calls-defaults BOOL, --error-value VALUE,
  --file-glob GLOB, --exclude-glob GLOB
                      The same filters the rule's attributes set.";

/// Everything `--enumerate` takes. Deliberately its own parser: it shares no
/// required argument with a campaign, which needs a toolchain, a params file
/// and a plan it has no use for.
#[derive(Default)]
struct EnumerateArgs {
    source_map: Option<PathBuf>,
    out: Option<PathBuf>,
    cargo: Option<PathBuf>,
    cargo_mutants: Option<PathBuf>,
    mutants_config: Option<PathBuf>,
    jobs: usize,
    exclude_re: Vec<String>,
    examine_re: Vec<String>,
    skip_calls: Vec<String>,
    skip_calls_defaults: Option<bool>,
    error_values: Vec<String>,
    file_globs: Vec<String>,
    exclude_globs: Vec<String>,
}

/// Run the `--enumerate` subcommand. Returns a process exit status.
pub fn main(argv: &[String]) -> i32 {
    let args = match parse(argv) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("{}\n\n{}", e, USAGE);
            return ExitCode::Usage as i32;
        }
    };
    match run(&args) {
        Ok(count) => {
            println!("Enumerated {} mutants.", count);
            0
        }
        Err(e) => {
            eprintln!("{}", e);
            ExitCode::Software as i32
        }
    }
}

fn value(argv: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    *i += 1;
    argv.get(*i)
        .cloned()
        .ok_or_else(|| format!("Missing value for {}", flag))
}

fn parse(argv: &[String]) -> Result<EnumerateArgs, String> {
    let mut args = EnumerateArgs {
        jobs: 1,
        ..EnumerateArgs::default()
    };
    let mut i = 0;
    while i < argv.len() {
        let flag = argv[i].as_str();
        match flag {
            "--source-map" => args.source_map = Some(PathBuf::from(value(argv, &mut i, flag)?)),
            "--out" => args.out = Some(PathBuf::from(value(argv, &mut i, flag)?)),
            "--cargo" => args.cargo = Some(PathBuf::from(value(argv, &mut i, flag)?)),
            "--cargo-mutants" => {
                args.cargo_mutants = Some(PathBuf::from(value(argv, &mut i, flag)?))
            }
            "--mutants-config" => {
                args.mutants_config = Some(PathBuf::from(value(argv, &mut i, flag)?))
            }
            "--jobs" => {
                let raw = value(argv, &mut i, flag)?;
                args.jobs = match raw.parse::<usize>() {
                    // `0` is "one per available core" here as it is on a
                    // campaign, so a target that asked for the machine gets it
                    // during enumeration too.
                    Ok(0) => std::thread::available_parallelism()
                        .map(|n| n.get())
                        .unwrap_or(1),
                    Ok(jobs) => jobs,
                    Err(_) => {
                        return Err(format!(
                            "--jobs must be a non-negative integer, got '{}'",
                            raw
                        ))
                    }
                };
            }
            "--exclude-re" => args.exclude_re.push(value(argv, &mut i, flag)?),
            "--examine-re" => args.examine_re.push(value(argv, &mut i, flag)?),
            "--skip-calls" => args.skip_calls.push(value(argv, &mut i, flag)?),
            "--skip-calls-defaults" => {
                let raw = value(argv, &mut i, flag)?;
                args.skip_calls_defaults = match raw.as_str() {
                    "true" => Some(true),
                    "false" => Some(false),
                    other => {
                        return Err(format!(
                            "--skip-calls-defaults must be true or false, got '{}'",
                            other
                        ))
                    }
                };
            }
            "--error-value" => args.error_values.push(value(argv, &mut i, flag)?),
            "--file-glob" => args.file_globs.push(value(argv, &mut i, flag)?),
            "--exclude-glob" => args.exclude_globs.push(value(argv, &mut i, flag)?),
            "--help" | "-h" => {
                println!("{}", USAGE);
                std::process::exit(0);
            }
            other => return Err(format!("Unknown argument {}", other)),
        }
        i += 1;
    }
    if args.source_map.is_none() {
        return Err("--source-map is required".to_string());
    }
    if args.out.is_none() {
        return Err("--out is required".to_string());
    }
    Ok(args)
}

/// Read the source map: what to call each source, and where to read it from.
///
/// A line is `<name path>\t<path to read>`; a line with no tab names a file
/// that is in the same place under both, which is every source that is not
/// generated.
fn read_sources(map_path: &Path) -> Result<Vec<EnumerationSource>, String> {
    let text = std::fs::read_to_string(map_path)
        .map_err(|e| format!("Failed to read {}: {}", map_path.display(), e))?;

    let mut sources = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let (name, read_path) = match line.split_once('\t') {
            Some((name, path)) => (name, path),
            None => (line, line),
        };
        sources.push(EnumerationSource {
            name: PathBuf::from(name),
            read_path: PathBuf::from(read_path),
            text: std::fs::read_to_string(read_path)
                .map_err(|e| format!("Failed to read mutation source {}: {}", read_path, e))?,
        });
    }

    if sources.is_empty() {
        return Err(format!("{} lists no sources", map_path.display()));
    }
    Ok(sources)
}

/// The environment cargo-mutants runs in.
///
/// A build action's environment is already close to empty, but `CARGO_HOME` is
/// the one that matters: cargo-mutants shells out to cargo, and cargo left
/// pointing at a real home would read -- and lock -- a registry this has no
/// business touching. It gets a scratch directory that goes away with the
/// process.
fn enumeration_env(scratch: &Path) -> Result<HashMap<OsString, OsString>, String> {
    let mut env = HashMap::new();
    for key in PASSTHROUGH_ENV_VARS {
        if let Some(value) = std::env::var_os(key) {
            env.insert(OsString::from(key), value);
        }
    }
    point_scratch_env_at(&mut env, scratch, Some(&scratch.join("cargo-home")))?;
    Ok(env)
}

fn run(args: &EnumerateArgs) -> Result<usize, String> {
    let source_map = args.source_map.as_ref().expect("checked in parse");
    let out = args.out.as_ref().expect("checked in parse");
    let sources = read_sources(source_map)?;

    let cwd = std::env::current_dir()
        .map_err(|e| format!("Failed to read the current directory: {}", e))?;
    let absolutize = |path: &Path| -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        }
    };

    let cargo = absolutize(args.cargo.as_deref().unwrap_or_else(|| Path::new("cargo")));
    let cargo_mutants = absolutize(
        args.cargo_mutants
            .as_deref()
            .unwrap_or_else(|| Path::new("cargo-mutants")),
    );
    let mutants_config = args.mutants_config.as_deref().map(absolutize);

    let scratch = TempDirGuard(crate::create_unique_temp_dir()?);
    let env = enumeration_env(&scratch.0)?;

    let filters = Filters {
        exclude_re: &args.exclude_re,
        examine_re: &args.examine_re,
        skip_calls: &args.skip_calls,
        skip_calls_defaults: args.skip_calls_defaults,
        error_values: &args.error_values,
        file_globs: &args.file_globs,
        exclude_globs: &args.exclude_globs,
    };

    let mutants = collect_mutants(
        sources,
        &cargo_mutants,
        &cargo,
        mutants_config.as_deref(),
        &filters,
        &env,
        args.jobs,
    )?;

    std::fs::write(out, list::to_json(&mutants))
        .map_err(|e| format!("Failed to write {}: {}", out.display(), e))?;
    Ok(mutants.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mutants_enumerate_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn a_source_map_line_may_name_one_path_or_two() {
        let base = temp_dir("source_map");
        std::fs::write(base.join("plain.rs"), "plain\n").expect("write");
        std::fs::write(base.join("generated.rs"), "generated\n").expect("write");
        let map = base.join("map");
        std::fs::write(
            &map,
            format!(
                "{}\nsrc/generated.rs\t{}\n\n",
                base.join("plain.rs").display(),
                base.join("generated.rs").display()
            ),
        )
        .expect("write");

        let sources = read_sources(&map).expect("map should read");
        assert_eq!(sources.len(), 2);
        let by_name = |name: &Path| {
            sources
                .iter()
                .find(|source| source.name == name)
                .unwrap_or_else(|| panic!("{} should be listed", name.display()))
        };

        // A one-path line is read from the name it is known by.
        let plain = by_name(&base.join("plain.rs"));
        assert_eq!(plain.text, "plain\n");
        assert_eq!(plain.read_path, plain.name);

        // A two-path line is named by the first and read from the second, which
        // is what lets a build action read a generated source the campaign will
        // know by a different path.
        let generated = by_name(Path::new("src/generated.rs"));
        assert_eq!(generated.text, "generated\n");
        assert_eq!(generated.read_path, base.join("generated.rs"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn an_empty_source_map_is_an_error() {
        let base = temp_dir("empty_map");
        let map = base.join("map");
        std::fs::write(&map, "\n\n").expect("write");
        let error = match read_sources(&map) {
            Err(error) => error,
            Ok(_) => panic!("an empty source map should not enumerate nothing quietly"),
        };
        assert!(error.contains("lists no sources"), "{}", error);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_two_required_arguments_are_required() {
        let flag = |flags: &[&str]| -> Result<EnumerateArgs, String> {
            parse(&flags.iter().map(|f| (*f).to_string()).collect::<Vec<_>>())
        };
        assert!(flag(&["--out", "x"]).is_err());
        assert!(flag(&["--source-map", "x"]).is_err());
        assert!(flag(&["--source-map", "x", "--out", "y"]).is_ok());
        assert!(flag(&["--source-map", "x", "--out", "y", "--jobs", "no"]).is_err());
        // `0` is one per core, never zero enumeration processes.
        let auto = flag(&["--source-map", "x", "--out", "y", "--jobs", "0"]).expect("jobs = 0");
        assert!(auto.jobs >= 1, "{}", auto.jobs);
        assert!(flag(&["--nonsense"]).is_err());
    }
}
