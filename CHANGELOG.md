# Changelog

This project's version tracks the rules_rust release it is built against
(`0.69.x` targets `rules_rust 0.69.0`), so the version number cannot carry
semver signalling. Breaking changes are announced here instead.

## Unreleased

### Changed — mutation scores will go down

`rust_mutation_test` now uses cargo-mutants' outcome taxonomy. Previously a
mutant that **failed to compile** was scored `CAUGHT`; upstream calls that
`unviable` and excludes it from the score entirely, on the grounds that failing
to build says nothing about whether the tests would have noticed the behaviour
change. Every score this rule reported before this release was inflated by the
number of unviable mutants.

The reported outcomes are now:

| Outcome    | Meaning                                                  |
| ---------- | -------------------------------------------------------- |
| `CAUGHT`   | The mutant compiled and the tests failed.                 |
| `MISSED`   | The mutant compiled and the tests passed — a test gap.    |
| `UNVIABLE` | The mutant did not compile. Excluded from the score.      |
| `TIMEOUT`  | The build or the tests exceeded their timeout.            |
| `SUCCESS`  | A non-mutant scenario succeeded.                          |
| `FAILURE`  | An outcome that fit none of the above; should be rare.    |

The score is now reported over **viable** mutants, with the denominator
printed:

```text
4 mutants tested: 3 caught, 1 unviable
Caught 3 of 3 viable mutants (100%); 1 unviable excluded
```

`SURVIVED` is now spelled `MISSED`, matching cargo-mutants. Anything grepping
the output for `SURVIVED` needs updating.

### Changed — mutants are enumerated once, at build time

Working out which mutants a crate has is one `cargo-mutants --list` process per
source file. It used to run inside every test action, so a four-shard campaign
did the whole crate four times on every run and Bazel cached none of it.

It is now an ordinary build action — `--list` parses sources and nothing else,
which is what makes that legal — and every shard reads its output. The saving is
the enumeration cost times shards minus one on every run, plus full caching and
remoting of enumeration across runs: it is redone only when a source changes.

Visible effects: `Generating mutants with cargo-mutants...` now appears in the
build log rather than in each shard's test log, and a mutation target has one
more action (`RustMutantList`) and one more output
(`<name>.mutants.json`). Verdicts are unchanged, and
`//test:build_time_enumeration_test` is the regression test for that.

Set `RUST_MUTATION_TEST_ENUMERATE_AT_RUNTIME=1` in the test environment to make
a campaign enumerate for itself and ignore the list. It is a diagnostic rather
than a supported configuration; nothing in the rule turns it on.

The baseline compile and test run still happens per shard. Sharing that would
mean modelling the execution of a test binary as a build action, whose sandbox
and environment semantics differ from `bazel test` in ways that would change
what a baseline means; it is noted as future work in the docs.

### Added — `incremental`, on by default

Each worker now keeps a rustc incremental cache across the mutants it
evaluates, so only the first mutant a worker builds is a cold compile. Every
mutant recompiles the same crate with one source file changed and everything
else byte-identical, which is the case incremental compilation exists for; on a
synthetic 400-function crate the warm compile is roughly twice as fast as the
cold one, and the gap grows with how much codegen a crate does. A crate small
enough that its compile is mostly process startup and linking — this repository's
own fixtures, for instance — sees no difference either way.

The cache lives in the worker's scratch directory and goes away with it. The
cost is disk while the campaign runs.

It turns itself off when the crate — or anything a plan rebuilds alongside it —
builds with LTO, and says so on stdout. LTO re-optimizes the whole graph when
the test binary is linked, which is most of what the cache was going to save,
and older rustc versions reject the two options together outright. Set
`incremental = False` to turn it off anywhere else.

`sharding = "slice"`'s rationale ("successive builds within a shard differ
less") is now load-bearing rather than aspirational.

### Changed — `mutants.out` is now `mutants.out.zip`

A run leaves exactly one file in `$TEST_UNDECLARED_OUTPUTS_DIR`:
`mutants.out.zip`, which unzips to the `mutants.out` tree that used to be
written there directly. Inside Bazel's own `test.outputs/outputs.zip` there is
now one more archive to open.

**This changes the layout of `test.outputs/outputs.zip`.** Anything that reads
`test.outputs/mutants.out/...` after unzipping needs one more unzip step.
`--merge-reports` needs no change: it accepts a `mutants.out.zip`, an unzipped
`mutants.out`, or a directory holding either, and reads the archive without
extracting it.

Why: Bazel probes every undeclared output with `file(1)` to build its manifest,
and a campaign writes two files per mutant. On a remote executor whose image has
no `file` binary — BuildBuddy's default among them — that meant hundreds of
`test-setup.sh: line 331: file: command not found` lines per shard, drowning the
report they were about.

The cost, stated plainly: the archive is written when the campaign ends, so a
run that Bazel SIGKILLs on timeout now leaves no artifacts at all, where before
it left whatever had been written so far. The runner already stops starting
scenarios 15 seconds before the Bazel deadline so it can report, which is what
keeps that window small.

### Changed — a quieter default report

`console_report = "missed"`, the default, no longer prints the flat
`<mutant> - <VERDICT>` line for every mutant. It names the missed, timed-out
and unviable ones in the categorised lists below the summary, as before, and
says nothing about the caught ones. On a crate with a few hundred mutants the
flat list was mostly `CAUGHT` lines, and every interesting mutant was printed
twice: once there and once in the list a reader actually came for.

`console_report = "full"` is unchanged and still prints the flat list, so a CI
job that greps the log for `- CAUGHT` (or counts verdict lines) either moves to
`full` or reads `mutants.out/outcomes.json`, which was never abridged.

The one-release "scoring changed in 0.70.0" banner is gone. The scoring change
itself is documented above; the banner had started to print on every shard of
every run.

### Added

- **`rules_rs` compatibility.** `rust_mutation_test` loaded from
  `@rules_rust_mutants//rs:defs.bzl` reads `CrateInfo`, reconstructs rustc
  arguments and resolves the Rust toolchain from the patched `rules_rust`
  repository used by `rules_rs`. `@rules_rust_mutants//:defs.bzl` is unchanged
  and still the stock-`rules_rust` flavour.

  Which entry point a crate needs is not a choice: Bazel provider and toolchain
  identities include the repository that defines them, so a crate built by one
  ruleset is invisible to the other. Loading the wrong one now fails at
  analysis with a message naming the right one, instead of the generic "does
  not provide CrateInfo".

  A load path rather than an attribute because loading `//rs:defs.bzl` is what
  fetches rules_rs's patched `rules_rust` repository. A consumer on stock
  `rules_rust` never loads it and never pays for the fetch. (The briefly
  unreleased `ruleset` attribute, which selected between the two at analysis
  time, made every consumer pay: both adapters were loaded eagerly. It is
  removed.)

- **`test_targets`** runs arbitrary Bazel test targets against each mutant,
  instead of the synthesized test binary built from the crate's own inline
  `#[cfg(test)]` tests. Integration tests in a separate `rust_test`, and
  anything wrapping a test binary, were previously out of reach entirely.

  For each mutant the runner recompiles every crate between the mutated one and
  each listed target — the reverse-transitive closure, which is the *minimum
  correct* set, since rustc's Strict Version Hash rejects a stale intermediate
  with `found possibly newer version of crate` — and then runs the targets
  against a runfiles tree with the rebuilt artifacts substituted in.

  `rust_test(crate = ":lib")` is covered too, even though it has no *link* edge
  on the library: that shape recompiles the library's own sources with `--test`
  rather than linking its rlib, so the rebuild set follows the rule's `crate`
  attribute as well as its dependencies.

  With `test_targets` set, the crate's inline tests are no longer compiled and
  run automatically. List the `rust_test(crate = ...)` target that wraps them to
  keep them.

  Targets that merely *wrap* a Rust test binary work too — rules_itest's
  `service_test` is what this was built against. A wrapper is not a Rust rule
  and cannot be rebuilt, so it is executed exactly as Bazel would, and finds the
  rebuilt inner binary through the staged runfiles. Both of Bazel's runfiles
  modes are handled: `RUNFILES_DIR`, `TEST_SRCDIR` and `RUNFILES_MANIFEST_FILE`
  are always redirected together, since a runfiles library that consulted a
  stale manifest — or a consumer that string-joined `$RUNFILES_DIR/...` — would
  otherwise silently run the un-mutated binary and report a survivor.

  Each run gets its own `TEST_TMPDIR`, `XML_OUTPUT_FILE`,
  `TEST_UNDECLARED_OUTPUTS_DIR` and `TEST_PREMATURE_EXIT_FILE`, an explicitly
  synthesized `TEST_TARGET`, and the target's own `RunEnvironmentInfo` merged
  last. `TEST_SHARD_INDEX`/`TEST_TOTAL_SHARDS`/`TEST_SHARD_STATUS_FILE` are
  cleared, so a `shard_count` on the mutation test cannot silently shard the
  wrapped test as well.

- **`expected_survivors`** gates on a checked-in list of mutants known to
  survive, instead of on `missed`. The build fails if a mutant survives that is
  not listed *and* if a listed mutant no longer survives — a baseline that only
  ever grows quietly stops being a guarantee.

  Entries are `path: description`, with no `line:col`: line numbers churn
  whenever anything above a mutant is edited, and this file's whole purpose is
  to be stable across changes that have nothing to do with the mutant it names.

  `rust_mutation_test` is now a macro so that setting this brings a
  `<name>.update` target along; `bazel run //your:target.update` rewrites the
  file from a fresh run. Without one, a baseline is a file you edit by hand from
  a failure message, which is how baselines rot.

- **Sharding** uses Bazel's own `shard_count`: no new attribute, each shard
  caches independently, it works on RBE and it composes with `--runs_per_test`.
  The `sharding` attribute picks the strategy — `slice` (the default, and
  cargo-mutants') gives each shard a consecutive run of mutants so successive
  builds within a shard differ less; `round-robin` balances durations better at
  the cost of build time.

  Note that a `shard_count` on any target that *invokes* a mutation test is
  inherited by it through the environment, which would silently run a fraction
  of the mutants. Every `sh_test` in this repo now clears the sharding
  variables; do the same in any wrapper of your own.

- **`in_diff`** restricts a run to mutants whose span falls on a line a unified
  diff changes, so a pull-request check only tests what the change touched. A
  diff that touches no mutated source succeeds having evaluated nothing.

  Both of these are *selection*: a mutant another shard owns, or one the diff
  does not touch, is neither caught nor missed and does not appear in the score.

- **`jobs`** evaluates several mutants at a time (`0` means one worker per
  core). It defaults to `1`, leaving parallelism to Bazel, which is already
  running other targets alongside this one; raise it when a single
  `rust_mutation_test` dominates the build, and raise `size`/`timeout` with it.

  Each worker gets its own staged tree, `HOME` and `CARGO_HOME` — a shared stage
  would have workers overwriting each other's mutated source, so a scenario
  would score whichever mutation happened to be on disk. Results are collected
  into per-mutant slots rather than appended as they finish, so the report reads
  in mutant order however the work was scheduled.

- **`--merge-reports`** turns a sharded campaign's outputs back into one
  report. `bazel run @rules_rust_mutants//private:runner -- --merge-reports
  DIR...` reads each shard's `mutants.out` and writes a combined
  `outcomes.json`, deduplicated category lists and a `summary.md` with the
  overall score, a per-shard table and every surviving mutant. Diffs and logs
  stay in their shards, where their names are unique.

- **`console_report`** decides how much of the report reaches stdout:
  `summary` (counts, score, exit code), `missed` (every verdict and the names
  of the missed, timed-out and unviable mutants) or `full` (their diffs too,
  which is what every earlier release printed). `mutants.out` is unchanged in
  every mode.

- **`env` and `env_inherit`**, modelled on `rust_test`'s attributes of the same
  names. The campaign otherwise runs in a scrubbed environment built from an
  allowlist, so that a result cannot depend on the machine that produced it;
  these are the two ways past it. `env` values are settled at analysis time and
  are subject to `$(location)`/`$(rootpath)`/`$(execpath)` and Make-variable
  substitution, resolved against `test_targets` and `crate`. `env_inherit`
  names variables to take from the invoking environment.

  Both apply to everything the campaign spawns, `test_targets` entries
  included, whose own `RunEnvironmentInfo` is merged over the top.
  `RUST_MUTATION_TEST_ARGS_FILE` is reserved and setting it in `env` is an
  error: it is how the runner is told where its arguments are.

  `test_args` is location-expanded the same way. `rustc_flags` is not, because
  rules_rust's own argument construction already expands it — against this
  target's `data` rather than against `crate`.

- **`test_args`** replaces the hardcoded `--test-threads=1` on the synthesized
  test binary; that remains the default. It does not apply to `test_targets`
  entries, which take their arguments from their own `args` attribute.

- **Broken harnesses are no longer scored as catches.** A `test_targets` entry
  that exits with a harness error (2, 126, 127), leaves
  `$TEST_PREMATURE_EXIT_FILE` behind, or prints a Go-style `panic:` /
  `fatal error:` line never ran the tests, so it says nothing about the mutant.
  Crediting it as `CAUGHT` would inflate the score with empty results, so the
  campaign fails with an explicit message instead.

  Deliberately *not* treated this way: a service exiting uncleanly and
  health-check timeouts. A mutation that crashes a service or breaks a health
  endpoint is a legitimate catch.

  Two escape hatches, because the classification is a heuristic in both
  directions: `infra_failure_patterns` appends to the built-in patterns, and
  `confirm_caught_runs` re-runs a *failing* target N times and scores the
  scenario as passing (printing `FLAKY`) if any re-run succeeds, so a single
  spurious failure is not credited as a catch.

- **Analysis-time guards** reject configurations that would run happily and
  report nothing meaningful. `rust_mutation_test` now fails at analysis when a
  `test_targets` entry neither depends on `crate` nor recompiles its sources;
  when the rebuild set contains a `cdylib`/`staticlib` (named through
  `-Lnative=`/`-lstatic=`, which the runner does not substitute) or a node
  linked with `experimental_use_cc_common_link` (which links through the C++
  toolchain rather than rustc); and when the toolchain's exec and target triples
  differ, since the runner executes what it compiles.

- **`fail_on`** selects which outcomes fail the Bazel target. The default is
  `["missed", "timeout"]`, which tolerates unviable mutants. Set
  `fail_on = ["missed", "timeout", "unviable"]` to keep something close to the
  old strictness, or add `"unviable"` on its own to treat mutants that do not
  compile as a problem to fix.
- **`MUTANTS_EXIT_CODE`** is printed at the end of every run with the exit code
  cargo-mutants itself would have returned (`0` success, `2` found problems,
  `3` timeout, `4` baseline failed). Bazel only understands pass/fail, so this
  is how CI can distinguish the cases.
- Mutant names are now **workspace-relative**. `--Zmutate-file` roots the tree
  at the mutated file's own directory and therefore reports a bare basename
  (`lib.rs:2:5: ...`); the runner rewrites these back to real paths
  (`test/unviable/lib.rs:2:5: ...`).

  One consequence to be aware of: `exclude_re` is matched *inside*
  cargo-mutants, against the un-rewritten basename form, so a pattern anchored
  on a workspace-relative path can never match. Use path-based filtering
  attributes rather than `exclude_re` for that.

- **Timeouts.** There was previously no timeout of any kind: a mutant that
  introduced an infinite loop hung until Bazel killed the whole target, with no
  report produced. Mutants now get a test timeout of
  `max(minimum_test_timeout_secs, ceil(baseline × timeout_multiplier))`,
  matching upstream's formula and its defaults (20s floor, 5.0 multiplier).
  The whole process *group* is killed, so a mutant that spawns children cannot
  leak them. New attributes: `test_timeout_secs`, `build_timeout_secs`,
  `minimum_test_timeout_secs`, `timeout_multiplier`.

  There is deliberately no auto-derived *build* timeout, matching upstream:
  build times vary too much between machines to scale from one measurement.
- **Bazel deadline awareness.** The runner reads `TEST_TIMEOUT` and stops
  starting new scenarios shortly before Bazel would SIGKILL it, so a run that
  is too big for its `size`/`timeout` still produces a report. Skipped mutants
  are listed in `not_run.txt` and are scored as neither caught nor missed.
- **`mutants.out` artifacts** are written to `$TEST_UNDECLARED_OUTPUTS_DIR`,
  which Bazel collects into `test.outputs/outputs.zip`. No attribute is needed.
  Contents: `outcomes.json`, `mutants.json`, `caught.txt`, `missed.txt`,
  `timeout.txt`, `unviable.txt`, `not_run.txt`, `annotations.txt`, `log/` and
  `diff/`. `lock.json` is not written — every Bazel test already has a private
  output directory.

  `annotations.txt` holds GitHub `::warning` workflow commands for missed
  mutants. They are written to a file rather than stdout because GitHub only
  scrapes a workflow *step*'s stdout, so emitting them from inside
  `bazel test` would silently do nothing; a workflow step can `cat` the file.

- **Filter attributes.** `examine_re`, `skip_calls`, `skip_calls_defaults` and
  `error_values` are forwarded to cargo-mutants, which honours all of them
  under `--Zmutate-file`.

  `file` and `exclude` globs are *not* forwarded: upstream applies those during
  tree discovery, which `--Zmutate-file` bypasses, so passing them through
  would silently do nothing. They are implemented here instead, using a port of
  upstream's `glob.rs` matching rules (a glob containing `/` matches the whole
  path; one without matches a filename or directory anywhere; `*` never matches
  `/`). Because they are applied here they match real **workspace-relative**
  paths — unlike `exclude_re` — and they are applied before spawning
  cargo-mutants, so an excluded file costs nothing.

### Changed — runs that meant nothing used to pass

Three configurations produced a green target while telling you nothing. All
three now fail, and say which one it was.

- **A run the Bazel deadline cut short.** The runner stops starting scenarios
  shortly before Bazel would SIGKILL it, which is worth keeping — it turns a
  killed target into one that still reports. But it exited 0, so a target whose
  `size`/`timeout` was chronically too small evaluated a handful of mutants, or
  none, and stayed green indefinitely. `fail_on` gained a `not_run` key, in the
  default. Raise `size`/`timeout` or add `shard_count`; drop `not_run` from
  `fail_on` only for a target that deliberately samples.

- **A baseline that passed having run no tests.** Exit 0 was the whole of the
  baseline check, and a libtest binary with no tests in it exits 0. Every mutant
  was then reported `MISSED` against a suite that could never have caught one —
  which reads exactly like a crate with weak tests. The baseline now fails when
  libtest reports zero tests. It fires only on that positive signal, never on
  the absence of a report, so a harness that prints something else is untouched.

- **`expected_survivors` combined with anything that narrows a run.** The gate's
  second direction reads a mutant's *absence* from the survivors, so a run that
  evaluated a subset reported every unevaluated entry as no longer surviving.
  With `in_diff` this was worse than a spurious failure: `bazel run
  <target>.update` rewrote the checked-in file down to just the diff's mutants,
  silently eroding the one file whose purpose is not to rot.

  `expected_survivors` + `in_diff` is now rejected at analysis time. Sharding
  and deadline truncation cannot be — they arrive through the environment — so
  those runs drop the "no longer survives" half and say so, keeping the half
  that is still sound: a mutant that was evaluated and survived is a regression
  however few of its siblings ran. `.update` refuses a narrowed run outright.

### Changed — smaller behaviour changes

- **Console output no longer includes mutant diffs by default.**
  `console_report` defaults to `missed`, which names every missed mutant but
  leaves its diff in `mutants.out/diff/`. A campaign over a few hundred mutants
  was burying its own summary under tens of thousands of lines of diff. Set
  `console_report = "full"` for the old output.

- **Analysis is no longer proportional to the whole dependency closure.** The
  plan aspect used to build a full rustc compile model — five actions — for
  every Rust target reachable from `crate` and `test_targets`, when only the
  handful between the mutated crate and the test binaries is ever rebuilt. It
  now models only those, which for a crate with a large dependency graph is the
  difference between hundreds of analysis-time actions per mutation target and
  a handful.

  Two consequences. The crate's own attributes now reach the rule through a
  separate, non-propagating aspect instead of riding along on every node in the
  graph. And the aspect is parameterized by the crate being mutated, so two
  mutation tests no longer share one analysis of a common dependency — a much
  smaller cost than the one it removes.

- **`crate = ":an_alias"` is rejected at analysis time.** Bazel resolves an
  alias before applying an aspect, so the mutation rule recorded the alias while
  the plan was built around the target behind it, and nothing was rebuilt. Point
  `crate` at the crate itself.

- **The rebuild set follows dependency edges only.** It used to also claim any
  node sharing a source file with the mutated crate, which was a proxy for the
  one edge it could not see: `rust_test(crate = ":lib")` recompiles the
  library's sources rather than linking its rlib. That edge is now carried
  explicitly, and the proxy is gone.

  The proxy also fired in two directions nobody wanted. Mutating a
  `rust_test(crate = ":lib")` claimed `:lib` itself, which is below it and never
  linked into anything. And mutating a crate that the build compiles for both
  the exec and the target platform claimed both copies, which share one runfiles
  path — a configuration the rule rejected outright, and which now works:
  only the target-platform copy is rebuilt, so a proc-macro keeps generating
  what it generated from un-mutated sources and a mutation that moves the
  runtime value is caught.

- **The `ruleset` attribute is gone**, replaced by per-ruleset entry points.
  It was never released. Replace `ruleset = "rules_rs"` with loading
  `rust_mutation_test` from `@rules_rust_mutants//rs:defs.bzl`.

- **A run with no mutants no longer announces a baseline.** It used to stage a
  worker tree, prepare an execution and print `Running baseline compile+test...`
  before discovering it had nothing to evaluate. It now returns as soon as
  selection comes back empty, and still writes the (empty) `mutants.out`, so a
  consumer merging shards does not have to special-case the shard whose filters
  matched nothing.

- **Version 0.69.1 → 0.70.0.** The scoring change above is what the number
  marks; the migration banner names it as a literal and will keep saying
  `0.70.0` after the module version moves on.

- **Shard numbers in the output are 1-based.** `Shard 1 of 4` rather than
  `Shard 0 of 4`, matching how Bazel itself talks about shards. Selection is
  unchanged; only the two lines that print it moved. Anything grepping for
  `Shard 0` needs updating.

### Fixed

- **A crate whose dependencies include a build script failed to build its
  mutation params under rules_rs.** rules_rs emits build-script outputs as a
  TreeArtifact (`<crate>_bs.crf`), and the params-writing action deliberately
  does not declare the compile closure as an input — it only needs the
  configuration roots out of it. Bazel cannot enumerate a directory the action
  does not depend on, so the action failed at execution with an expansion
  error. The roots are now derived without expanding directories, which is
  equivalent: a directory and every file under it share a root.

- **Any crate with a proc-macro dependency failed analysis.** A proc-macro is
  built for the exec platform and its dependencies come along, so a library
  both it and the mutated crate use — `unicode-ident` under `serde_derive` and
  `serde`, to take the usual one — reached the plan twice: two artifacts, one
  runfiles path. The rule rejected that outright, across the whole reachable
  graph, with `contains two different artifacts with the same runfiles path`.

  The two copies are not in conflict. Only the target-platform one is ever
  rebuilt; the exec-platform one is consumed exactly as Bazel built it, and its
  artifact never reaches runfiles at all, because a proc-macro arrives at its
  consumers as a self-contained `.so` rather than through its own rlibs. The
  check now covers the nodes that are actually rebuilt, which are the only ones
  this rule assigns a runfiles destination to.

  What remains rejected — with a message that says so — is the case where the
  *mutated* crate is itself compiled for both platforms, since both copies then
  land in the rebuild set with one destination between them, and rebuilding the
  exec copy would feed the mutation into what the proc-macro generates.

- **`use_libtest_harness` was read from the mutation target, not the crate.**
  Same shape as the `crate_features` defect below, one attribute over: a
  `crate = rust_test(use_libtest_harness = False)` was compiled with `--test`,
  producing a libtest binary that found no `#[test]` functions, exited 0 and
  scored every mutant `MISSED`. It now comes from the target named by `crate`.

  The rule's own attribute still exists and still forces `--cfg test` for a
  `crate` whose rule has no such attribute. It cannot force the harness back
  *on*: a crate that says it has none is the authority.

- **The crate under test was compiled under the mutation target's attributes
  rather than its own.** `construct_arguments` reads `crate_features`,
  `rustc_flags` and `data` off the `attr` struct it is handed, and
  `rust_mutation_test` handed it its own — which has no `crate_features` at all.
  A crate that gates code behind a feature therefore had that code compiled out
  of the baseline, typically ending the campaign with `feature X is required`
  or a wall of unresolved imports; a crate with its own `rustc_flags` lost them
  entirely.

  These now come from the target named by `crate`, collected by the plan aspect
  — the only thing that can see them, since they belong to that target and not
  to the mutation target. The rule's own `rustc_flags` remain *additive* and are
  appended last, so they still override.

- **`CARGO_MANIFEST_DIR` pointed at the crate root's own directory.** It is the
  crate's *package* directory: a crate rooted at `src/lib.rs` in package `pkg`
  has a manifest directory of `pkg`, not `pkg/src`. Every macro that joins a
  package-relative path onto it — `rust_embed`'s `#[folder = "src/pages/"]` is
  the common one — searched one level too deep and failed the baseline with
  `folder '.../src/src/pages/' does not exist`.

  The real manifest directory is now taken from what rules_rust' own argument
  construction emitted, carried through the generated plan, and mapped into the
  staged tree. Taken rather than recomputed, because the two can differ:
  `rust_test(crate = "//other:lib")` inherits the library's manifest directory,
  not the package the test rule lives in.

- Compile inputs from an **external repository** were written outside the
  per-mutant scratch directory. A runfiles path such as `../repo/pkg/x.rs`
  joined onto the temp directory escapes it; those paths are now remapped under
  `external/` exactly as the staged tree already did, keeping every source's
  position relative to every other one.

- A `rust_test` node rebuilt as part of a `test_targets` plan was compiled
  without `--test` (or `--cfg test`), because those flags come from the rule's
  own `rust_flags` rather than from anything `construct_arguments` derives. The
  resulting binary had no libtest harness, so it exited 0 having run nothing and
  every mutant would have been reported `MISSED`.
- The runner's argument file was written in Bazel's default "shell" param-file
  format, which quotes values containing shell metacharacters. An `exclude_re`
  such as `replace \+ with` therefore reached the runner wrapped in literal
  single quotes and matched nothing. It is now written one argument per line.

### Deprecated

- **`allow_survivors`** is now defined as "remove `missed` from `fail_on`".
  It still works. Starlark cannot distinguish an unset `fail_on` from one set
  to its default, so when both are given `allow_survivors` wins rather than
  being reported as a conflict.

### Internal

- The pinned cargo-mutants source moved from the `27.0.0-pre` commit
  `f9ac4de` to **v27.1.0** (`8ab1dc7`). The `--list --json` shape is unchanged,
  but `visit.rs`/`fnvalue.rs` did change: `NonZero<T>` mutations are new and
  the scope of skip attributes changed, so the set of generated mutants can
  move for crates using those types.
- `//test:cargo_mutants_json_shape_test` locks in the JSON contract the runner
  parses, so a future bump that changes the shape fails loudly instead of
  silently dropping mutants.
