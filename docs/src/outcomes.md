# Outcomes

Every scenario — the baseline and each mutant — is scored with cargo-mutants'
taxonomy, so a mutant scored here gets the same verdict it would get under
`cargo mutants`.

| Outcome    | Meaning                                                  |
| ---------- | -------------------------------------------------------- |
| `CAUGHT`   | The mutant compiled and the tests failed.                 |
| `MISSED`   | The mutant compiled and the tests passed — a test gap.    |
| `UNVIABLE` | The mutant did not compile. Excluded from the score.      |
| `TIMEOUT`  | The build or the tests exceeded their timeout.            |
| `SUCCESS`  | A non-mutant scenario succeeded.                          |
| `FAILURE`  | An outcome that fit none of the above; should be rare.    |

## Why unviable mutants are excluded

A mutant that does not compile is not evidence of anything. It was never run, so
the tests never had the chance to notice it, and counting it as caught would
make a crate look *better* the more of its mutants fail to build — exactly
backwards.

The score is therefore reported over viable mutants, with the denominator
printed:

```text
4 mutants tested: 3 caught, 1 unviable
Caught 3 of 3 viable mutants (100%); 1 unviable excluded
```

Unviable mutants are still listed, without diffs; their compile errors go to
`mutants.out/log/`. If you want them to fail the build — treating "cargo-mutants
generated something that does not compile" as a problem to fix rather than
noise — add `"unviable"` to `fail_on`.

## How much of this you see

`console_report` decides what reaches stdout; `mutants.out` always has
everything.

| Value | Prints |
| ----- | ------ |
| `summary` | Counts, the score, and `MUTANTS_EXIT_CODE`. |
| `missed` (default) | The missed, timed-out and unviable mutants by name. |
| `full` | Every mutant's verdict, and the diffs of the missed and timed-out ones. |

The default leaves out the diffs, and the caught mutants entirely, because a
campaign over a few hundred mutants otherwise buries its own summary under
results a reader has no action to take on. Everything is in `mutants.out`,
which Bazel collects into `test.outputs/outputs.zip`.

Baseline and infrastructure failures print their diagnosis in every mode:
those are not results to be summarized.

## Which outcomes fail the build

`fail_on` defaults to `["missed", "timeout", "not_run"]`. Accepted values are
`missed`, `timeout`, `unviable`, `failure`, `caught` and `success`, plus
`not_run` for mutants the Bazel deadline never got to.

Every run also prints the exit code cargo-mutants itself would have returned,
because Bazel can only report pass or fail:

```text
MUTANTS_EXIT_CODE: 2 (FoundProblems)
```

`0` success, `2` found problems, `3` timeout, `4` baseline failed.

## Failures that are not mutation results

Three things are deliberately kept out of the taxonomy, because scoring them
would report a number that looks like a result and is not.

**A failing baseline.** If the un-mutated code does not compile, or its tests do
not pass, the campaign stops immediately and reports `BaselineFailed`. Every
mutant would have "failed" too, and calling that a 100% score would be a lie.

**A broken harness.** A `test_targets` entry that exits with a harness error
(2, 126, 127), leaves `$TEST_PREMATURE_EXIT_FILE` behind, or prints a Go-style
`panic:` or `fatal error:` line never ran the tests at all. The campaign fails
with an explicit message rather than banking the failure as a catch. Add to
`infra_failure_patterns` if your harness has its own signature.

Deliberately *not* classified this way: a service exiting uncleanly, and
health-check timeouts. A mutation that crashes a service on startup or breaks
the endpoint a health check reads is a legitimate catch, and treating those as
broken infrastructure would throw away real results.

**A flaky failure.** Classification is a heuristic in both directions, so
`confirm_caught_runs` covers the other one: it re-runs a *failing* target N
times and, if any re-run passes, scores the scenario as though the tests passed
and prints `FLAKY`. Without it, a single spurious failure is credited as a
catch, silently overstating the test suite.

## Mutants that were not run

Two things can leave a mutant unscored, and neither is `MISSED`:

- **The Bazel deadline.** The runner reads `TEST_TIMEOUT` and stops starting new
  scenarios shortly before Bazel would SIGKILL it, so a campaign that is too big
  for its `size`/`timeout` still produces a report. What it skipped is listed in
  `not_run.txt`.
- **Selection.** A mutant that belongs to another shard, or that `in_diff` did
  not select, was never this run's responsibility.

In both cases the mutant is neither caught nor missed, and does not appear in
the score.

The two differ in whether they are your intent. Selection is: you asked for a
shard, or for a diff. The deadline is not — it means the target could not finish
the work it was given, and a target that never finishes evaluates a handful of
mutants, reports no problems, and passes. That is indistinguishable from a
healthy run, so `not_run` is in the default `fail_on`:

```text
3 mutant(s) were not run because the Bazel test timeout was approaching.
  Raise `timeout`/`size` on this target, or shard it with `shard_count`, for full coverage.
  They are listed in not_run.txt. Drop `"not_run"` from `fail_on` to accept a partial run.
```

Raising `size`/`timeout` or adding `shard_count` is almost always the right
answer. Drop `not_run` from `fail_on` only for a target that deliberately
samples.

## Baselines that cannot mean anything

Before any mutant runs, the baseline scenario compiles the crate unmutated and
runs its tests. Two ways it can fail:

- **The tests fail.** Nothing after that would mean anything, so the campaign
  stops and reports `MUTANTS_EXIT_CODE: 4 (BaselineFailed)`.
- **The tests pass, having run nothing.** A libtest binary with no tests in it
  exits 0. Every mutant would then be reported `MISSED` against a suite that
  could never have caught one — which reads exactly like a crate whose tests are
  weak, rather than one that has none. This is rejected the same way.

  The usual causes are a crate with no inline `#[cfg(test)]` tests and no
  `test_targets`, or a crate whose tests are not `#[test]` functions and which
  therefore needs `use_libtest_harness = False`. That setting is read from the
  target named by `crate`, so a `rust_test(use_libtest_harness = False)` already
  works without restating it.

  The check fires only on libtest reporting zero tests, never on the absence of
  a report, so a harness that prints something else entirely is left alone.
