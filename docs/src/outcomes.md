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

## Which outcomes fail the build

`fail_on` defaults to `["missed", "timeout"]`. Accepted values are `missed`,
`timeout`, `unviable`, `failure`, `caught` and `success`.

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
