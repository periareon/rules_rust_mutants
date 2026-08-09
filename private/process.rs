//! Running a subprocess with a timeout, killing the whole process group.
//!
//! Port of cargo-mutants' `process.rs` + `process/unix.rs`. The important part
//! is the *process group*: a mutant that introduces an infinite loop often
//! leaves grandchildren behind, and killing only the direct child leaks them
//! and can leave the test hanging anyway. `process_group(0)` makes the child a
//! group leader so `killpg` reaches everything it spawned.
//!
//! Before this existed there was no timeout at all: a mutant that looped
//! forever hung until Bazel killed the whole target, producing no report.
//!
//! Output goes to a log file rather than pipes. Polling `try_wait` while also
//! draining two pipes needs extra threads to avoid deadlocking on a full pipe
//! buffer; writing to a file sidesteps that and gives us the per-scenario logs
//! that `mutants.out/log/` wants anyway.

use std::fs::{File, OpenOptions};
use std::path::Path;
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::outcome::Exit;

/// The two signals a timeout escalates through.
///
/// Named here so the `#[cfg(not(unix))]` build, which has no `libc`, still
/// compiles against the same `signal_group` signature.
#[cfg(unix)]
const SIGTERM: i32 = libc::SIGTERM;
#[cfg(unix)]
const SIGKILL: i32 = libc::SIGKILL;
#[cfg(not(unix))]
const SIGTERM: i32 = 15;
#[cfg(not(unix))]
const SIGKILL: i32 = 9;

/// How long to wait before the first check that a subprocess has finished.
const WAIT_POLL_MIN: Duration = Duration::from_millis(1);

/// Ceiling on the wait between checks.
///
/// The interval doubles from [`WAIT_POLL_MIN`] up to this. A flat 50ms poll
/// costs 25ms on average after every child exits, and a scenario is one child
/// per rebuilt crate plus one per test target -- so a plan with five nodes and
/// two test targets paid nearly 0.2s per mutant doing nothing. Backing off
/// keeps that cost proportional to how long the child actually ran, while
/// still not spinning on a build that takes minutes.
const WAIT_POLL_MAX: Duration = Duration::from_millis(50);

/// How long to wait for a SIGTERMed process group to exit before SIGKILLing it.
///
/// Upstream only sends SIGTERM and then blocks in `wait()`. That is enough for
/// a default signal disposition, but a test binary with a SIGTERM handler
/// would hang the runner forever, so we escalate.
const TERMINATE_GRACE: Duration = Duration::from_secs(5);

pub fn exit_from_status(status: std::process::ExitStatus) -> Exit {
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

/// Send `signal` to the child's whole process group.
///
/// `libc::killpg` directly rather than through a wrapper crate: this is the
/// only libc call the runner makes, and the wrapper's own error enum was the
/// reason the runner depended on it at all.
#[cfg(unix)]
fn signal_group(child: &std::process::Child, signal: i32) -> Result<(), String> {
    let pid =
        i32::try_from(child.id()).map_err(|e| format!("child pid does not fit in i32: {}", e))?;

    // SAFETY: `killpg` has no memory-safety preconditions. `pid` is this
    // process's own child, made a group leader by `process_group(0)`, so the
    // group being signalled is one we created.
    if unsafe { libc::killpg(pid, signal) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        // Already gone. On macOS a dead process can report EPERM instead.
        Some(libc::ESRCH) => Ok(()),
        Some(libc::EPERM) if cfg!(target_os = "macos") => Ok(()),
        _ => Err(format!("failed to signal child process group: {}", error)),
    }
}

#[cfg(unix)]
fn configure_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn configure_process_group(_command: &mut Command) {}

#[cfg(not(unix))]
fn signal_group(_child: &std::process::Child, _signal: i32) -> Result<(), String> {
    Ok(())
}

fn open_log(log_path: &Path) -> Result<File, String> {
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create log dir {}: {}", parent.display(), e))?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map_err(|e| format!("Failed to open log {}: {}", log_path.display(), e))
}

/// A child that takes its whole process group down with it.
///
/// Dropping a `std::process::Child` does not kill it, and the wait loop has
/// paths that leave without reaping: `try_wait` returning an error is the
/// obvious one. Whatever the mutant spawned would then keep running for the
/// rest of the campaign -- holding the scenario log open, burning a core, and
/// in the case a timeout is meant to catch, looping forever.
struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        // Only the paths that failed reach here with a live child; a scenario
        // that ended normally has already reaped it.
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = signal_group(&self.0, SIGKILL);
            let _ = self.0.wait();
        }
    }
}

impl std::ops::Deref for ChildGuard {
    type Target = std::process::Child;

    fn deref(&self) -> &std::process::Child {
        &self.0
    }
}

impl std::ops::DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut std::process::Child {
        &mut self.0
    }
}

/// Sleep for the current backoff interval, then lengthen it.
fn back_off(interval: &mut Duration) {
    sleep(*interval);
    *interval = (*interval * 2).min(WAIT_POLL_MAX);
}

/// Terminate a child's whole process group, escalating SIGTERM to SIGKILL.
fn terminate_group(child: &mut std::process::Child) -> Result<(), String> {
    signal_group(child, SIGTERM)?;

    let deadline = Instant::now() + TERMINATE_GRACE;
    let mut interval = WAIT_POLL_MIN;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => {}
            Err(e) => return Err(format!("Failed to wait for terminated child: {}", e)),
        }
        if Instant::now() >= deadline {
            break;
        }
        back_off(&mut interval);
    }

    signal_group(child, SIGKILL)?;
    child
        .wait()
        .map_err(|e| format!("Failed to reap killed child: {}", e))?;
    Ok(())
}

/// Run `command` to completion or until `timeout` elapses.
///
/// stdout and stderr are appended to `log_path`. Returns the classified exit,
/// which is [`Exit::Timeout`] if the deadline was hit.
pub fn run_with_timeout(
    command: &mut Command,
    timeout: Option<Duration>,
    log_path: &Path,
) -> Result<Exit, String> {
    let log = open_log(log_path)?;
    let log_err = log
        .try_clone()
        .map_err(|e| format!("Failed to duplicate log handle: {}", e))?;

    configure_process_group(command);
    command
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(log_err);

    let mut child = ChildGuard(
        command
            .spawn()
            .map_err(|e| format!("Failed to spawn subprocess: {}", e))?,
    );
    let start = Instant::now();
    // Reset per spawn: a scenario runs many short children, and each of them
    // deserves the short first wait.
    let mut interval = WAIT_POLL_MIN;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(exit_from_status(status)),
            Ok(None) => {}
            Err(e) => return Err(format!("Failed to poll subprocess: {}", e)),
        }

        if let Some(timeout) = timeout {
            if start.elapsed() > timeout {
                terminate_group(&mut child)?;
                return Ok(Exit::Timeout);
            }
        }

        back_off(&mut interval);
    }
}

/// Timeouts for the two phases of a scenario.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Timeouts {
    pub build: Option<Duration>,
    pub test: Option<Duration>,
}

/// How the timeouts are configured, from the rule's attributes.
#[derive(Debug, Copy, Clone, PartialEq)]
pub struct TimeoutOptions {
    /// Explicit test timeout; disables the baseline-derived calculation.
    pub test_timeout: Option<Duration>,
    /// Explicit build timeout. There is no auto-derived build timeout, which
    /// matches upstream: build times vary far too much to multiply safely.
    pub build_timeout: Option<Duration>,
    /// Floor for the derived test timeout.
    pub minimum_test_timeout: Duration,
    /// Multiplier applied to the baseline test duration.
    pub timeout_multiplier: f64,
}

impl Default for TimeoutOptions {
    fn default() -> Self {
        TimeoutOptions {
            test_timeout: None,
            build_timeout: None,
            // Upstream's defaults.
            minimum_test_timeout: Duration::from_secs(20),
            timeout_multiplier: 5.0,
        }
    }
}

impl Timeouts {
    /// Timeouts for the baseline run itself.
    ///
    /// The baseline has no measurement to derive from, so only explicit values
    /// apply. In particular the baseline build is never timed out: it is the
    /// thing that tells us how long a build takes.
    pub fn for_baseline(options: &TimeoutOptions) -> Timeouts {
        Timeouts {
            build: options.build_timeout,
            test: options.test_timeout,
        }
    }

    /// Timeouts for mutants, derived from how long the baseline took.
    pub fn from_baseline(
        baseline_test_duration: Option<Duration>,
        options: &TimeoutOptions,
    ) -> Timeouts {
        Timeouts {
            build: options.build_timeout,
            test: Some(test_timeout(baseline_test_duration, options)),
        }
    }
}

/// Used when the baseline gave us no test duration to scale from.
const FALLBACK_TIMEOUT_SECS: u64 = 300;

fn test_timeout(baseline_duration: Option<Duration>, options: &TimeoutOptions) -> Duration {
    if let Some(explicit) = options.test_timeout {
        explicit
    } else if let Some(baseline_duration) = baseline_duration {
        std::cmp::max(
            options.minimum_test_timeout,
            Duration::from_secs_f64(
                (baseline_duration.as_secs_f64() * options.timeout_multiplier).ceil(),
            ),
        )
    } else {
        Duration::from_secs(FALLBACK_TIMEOUT_SECS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_test_timeout_scales_the_baseline() {
        let options = TimeoutOptions {
            timeout_multiplier: 1.5,
            minimum_test_timeout: Duration::from_secs(0),
            ..TimeoutOptions::default()
        };
        assert_eq!(
            test_timeout(Some(Duration::from_secs(40)), &options),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn derived_test_timeout_respects_the_floor() {
        let options = TimeoutOptions::default();
        // 0.1s * 5 rounds up to 1s, which is below the 20s floor. Without the
        // floor, a fast test suite would make every mutant flaky.
        assert_eq!(
            test_timeout(Some(Duration::from_millis(100)), &options),
            Duration::from_secs(20)
        );
    }

    #[test]
    fn derived_test_timeout_rounds_up() {
        let options = TimeoutOptions {
            minimum_test_timeout: Duration::from_secs(0),
            ..TimeoutOptions::default()
        };
        // 4.2 * 5 = 21.0 exactly; 4.3 * 5 = 21.5 -> 22.
        assert_eq!(
            test_timeout(Some(Duration::from_millis(4300)), &options),
            Duration::from_secs(22)
        );
    }

    #[test]
    fn explicit_test_timeout_wins() {
        let options = TimeoutOptions {
            test_timeout: Some(Duration::from_secs(7)),
            ..TimeoutOptions::default()
        };
        assert_eq!(
            test_timeout(Some(Duration::from_secs(1000)), &options),
            Duration::from_secs(7)
        );
    }

    #[test]
    fn falls_back_when_there_is_no_baseline_duration() {
        let options = TimeoutOptions::default();
        assert_eq!(
            test_timeout(None, &options),
            Duration::from_secs(FALLBACK_TIMEOUT_SECS)
        );
    }

    #[test]
    fn baseline_build_is_not_timed_out_by_default() {
        let timeouts = Timeouts::for_baseline(&TimeoutOptions::default());
        assert_eq!(timeouts.build, None);
        assert_eq!(timeouts.test, None);
    }

    #[test]
    fn mutants_get_a_derived_test_timeout() {
        let timeouts =
            Timeouts::from_baseline(Some(Duration::from_secs(10)), &TimeoutOptions::default());
        assert_eq!(timeouts.test, Some(Duration::from_secs(50)));
        assert_eq!(timeouts.build, None);
    }

    #[test]
    fn a_process_that_finishes_is_not_a_timeout() {
        let dir = std::env::temp_dir().join(format!("mutants_proc_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let log = dir.join("ok.log");
        let mut command = Command::new("sh");
        command.arg("-c").arg("echo hello; exit 0");
        let exit = run_with_timeout(&mut command, Some(Duration::from_secs(30)), &log)
            .expect("process should run");
        assert_eq!(exit, Exit::Success);
        let logged = std::fs::read_to_string(&log).expect("log should exist");
        assert!(logged.contains("hello"), "{}", logged);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_nonzero_exit_is_a_failure() {
        let dir = std::env::temp_dir().join(format!("mutants_proc_fail_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let log = dir.join("fail.log");
        let mut command = Command::new("sh");
        command.arg("-c").arg("exit 3");
        let exit = run_with_timeout(&mut command, None, &log).expect("process should run");
        assert_eq!(exit, Exit::Failure(3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_infinite_loop_times_out_and_leaves_no_grandchildren() {
        let dir = std::env::temp_dir().join(format!("mutants_proc_loop_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let log = dir.join("loop.log");
        let marker = dir.join("grandchild_alive");

        // The child spawns a grandchild that outlives it unless the whole
        // process group is signalled. If we only killed the direct child, the
        // grandchild would keep touching the marker.
        let script = format!(
            "( while true; do touch {marker}; sleep 0.05; done ) & while true; do sleep 0.05; done",
            marker = marker.display()
        );
        let mut command = Command::new("sh");
        command.arg("-c").arg(&script);

        let started = Instant::now();
        let exit = run_with_timeout(&mut command, Some(Duration::from_millis(300)), &log)
            .expect("process should be killed");
        assert_eq!(exit, Exit::Timeout);
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "timeout should be bounded, took {:?}",
            started.elapsed()
        );

        let _ = std::fs::remove_file(&marker);
        sleep(Duration::from_millis(400));
        assert!(
            !marker.exists(),
            "the grandchild survived; the process group was not killed"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
