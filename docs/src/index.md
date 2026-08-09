# Rust Mutation Testing Extension

`rust_mutation_test` mutation-tests a Rust crate built with rules_rust: it
changes the crate's source in small, mechanical ways and reports which of those
changes your tests noticed. A change nothing notices is a gap in the tests,
whatever the coverage number says.

Full attribute reference: [Rules](./rules.md).

## How a run works

1. Read the crate's compile model from rules_rust's canonical wiring
   (`collect_inputs` + `construct_arguments`), so mutants compile with the same
   flags, features, `rustc_env` and lints as the real build.

   The attributes that decide this belong to the target named by `crate`, not
   to the `rust_mutation_test` target, so they are collected from it: its
   `crate_features`, its `rustc_flags`, its `data`. Nothing has to be repeated
   on the mutation target — `rustc_flags` there is *additional*, appended after
   the crate's own.

   `CARGO_MANIFEST_DIR` is likewise the crate's package directory, as it is in
   the real build, so a macro that resolves a package-relative path through it
   (`rust_embed`'s `#[folder = "src/pages/"]`, `include_str!(concat!(env!(...)))`)
   finds the same files.
2. Enumerate mutants with `cargo mutants --list --json --diff --Zmutate-file`.
3. Run a baseline scenario with no mutation. If it fails, stop: nothing after it
   would mean anything.
4. For each mutant, apply it, recompile whatever the mutation's ABI change
   reaches, and run the tests.
5. Score each mutant, and fail the Bazel target if any outcome named in
   `fail_on` occurred.

## Pages

- [Outcomes](./outcomes.md) — what `CAUGHT`, `MISSED` and `UNVIABLE` mean, why
  unviable mutants are excluded from the score, and how failures are classified.
- [Running your own test targets](./test_targets.md) — `test_targets`, for
  integration tests and wrapped test binaries.
- [Rules](./rules.md) — generated attribute reference.

## Setup

### Bzlmod

```python
bazel_dep(name = "rules_rust_mutants", version = "{SEE_RELEASE_NOTES}")
```

### WORKSPACE

```python
load("@rules_rust_mutants//:repositories.bzl", "rust_mutation_dependencies")

rust_mutation_dependencies()
```

## Usage

```python
load("@rules_rust//rust:defs.bzl", "rust_library")
load("@rules_rust_mutants//:defs.bzl", "rust_mutation_test")

rust_library(
    name = "my_lib",
    srcs = ["lib.rs"],
    edition = "2021",
)

rust_mutation_test(
    name = "my_lib_mutation_test",
    crate = ":my_lib",
)
```

For `rules_rs`, load the crate rule from `@rules_rs` and `rust_mutation_test`
from `@rules_rust_mutants//rs:defs.bzl`. Which entry point a crate needs is not
a choice: Bazel providers and toolchains from the upstream and patched
`rules_rust` repositories have distinct identities, so a crate built by one is
invisible to the other, and loading the wrong one fails at analysis with a
message naming the right one. Loading `//rs:defs.bzl` is also what fetches the
patched repository, so a consumer on stock `rules_rust` never pays for it.

```bash
bazel test //:my_lib_mutation_test --test_output=all
```

With no `test_targets`, the crate's own inline `#[cfg(test)]` tests are compiled
into a synthesized test binary and run against each mutant.

## Choosing what to mutate

| Attribute | Effect |
| --------- | ------ |
| `file` / `exclude` | Path globs, matched against real workspace-relative paths and applied before cargo-mutants is spawned. |
| `examine_re` / `exclude_re` | Regular expressions, forwarded to cargo-mutants. |
| `skip_calls`, `skip_calls_defaults` | Function and method names whose calls are not mutated. |
| `error_values` | Extra error values to return from functions returning `Result`, so error paths are tested too. |
| `in_diff` | Only mutants on lines a unified diff changes. |
| `mutants_config` | Forwarded as `cargo mutants --config <path>`. |

`exclude_re` and `examine_re` are matched *inside* cargo-mutants, against a
mutant name whose path is a bare basename (`lib.rs:2:5: ...`) — `--Zmutate-file`
roots the tree at the mutated file's own directory. A pattern anchored on a
workspace-relative path can therefore never match, even though the names this
rule prints are rewritten to real paths. Use `file`/`exclude` for path
filtering.

## Keeping runs affordable

A mutation campaign is one compile-and-test cycle per mutant, so it is
inherently expensive. Several independent levers:

```python
rust_mutation_test(
    name = "my_lib_mutation_test",
    crate = ":my_lib",
    # Several mutants at a time within this invocation. Raise `size`/`timeout`
    # to match: they bound wall-clock time, not work.
    jobs = 4,
    # And/or split the campaign across parallel Bazel invocations. Each shard
    # caches independently and works on RBE.
    shard_count = 8,
)
```

- `jobs` — mutants evaluated concurrently in one invocation. Each worker gets
  its own staged tree, `HOME` and `CARGO_HOME`. Results are reported in mutant
  order however the work was scheduled.
- `shard_count` — Bazel's own sharding. `sharding` picks the strategy: `slice`
  (the default) gives each shard a consecutive run of mutants so successive
  builds within a shard differ less, which is what the incremental cache below
  feeds on; `round-robin` balances durations better at the cost of build
  time.
- `in_diff` — for pull-request checks, only test what the change touched.
- `incremental` — on by default. Each worker keeps a rustc incremental cache
  across the mutants it evaluates, so only the first one in a worker is a cold
  compile. See below for when it does nothing.
- `test_timeout_secs` and friends — bound a mutant that loops forever. Mutants
  get `max(minimum_test_timeout_secs, ceil(baseline × timeout_multiplier))` by
  default, and the whole process group is killed.

`jobs > 1` written as a literal also gets the target a `cpu:<jobs>` tag, so
Bazel schedules it for the cores it will use rather than budgeting one.
`jobs = 0` — one worker per available core — has no number to declare at load
time, so add `tags = ["cpu:N"]` yourself if the count is predictable.

If a run is about to exceed Bazel's `TEST_TIMEOUT`, the runner stops starting
new scenarios and reports what it skipped, rather than being SIGKILLed with no
report at all. Skipped mutants are listed in `not_run.txt` and are scored as
neither caught nor missed — and they fail the target, since `not_run` is in the
default `fail_on`. A target that cannot finish is not a target that passed.

### Build mutants cheaply

A mutant's compile inherits the configuration of the invocation that built it.
Under `-c opt`, or a `--config` that turns on LTO, every mutant pays for
optimized code that only has to run one test suite and then be thrown away.

The cheapest fix is to run mutation targets under a configuration of their own:

```python
# .bazelrc
build:mutants -c fastbuild
```

```bash
bazel test --config=mutants //...:all_mutation_tests
```

Per target, `rustc_flags` on the `rust_mutation_test` is applied last and
overrides both the crate's own flags and the toolchain's:

```python
rust_mutation_test(
    name = "my_lib_mutation_test",
    crate = ":my_lib",
    rustc_flags = [
        "-Copt-level=0",
        "-Cdebuginfo=0",
        "-Ccodegen-units=16",
    ],
)
```

> **Validate the cheap configuration once before adopting it.** Some crates
> only *link* under particular codegen settings — a crate with a custom
> unwinder, for instance, may need `lto=thin` to avoid duplicate `_Unwind_*`
> symbols, and fails to link without it. Run a plain `bazel test` of the
> mutation target under the new configuration first, and keep whatever linking
> requires. A configuration that does not link turns every mutant `UNVIABLE`,
> which scores as "no viable mutants" rather than as the build error it is.

One interaction to know about: `-Clto` in any form turns off the per-worker
incremental cache. LTO re-optimizes the whole graph when the test binary is
linked, which is most of what incremental compilation was going to save, and
older rustc versions reject the two options together outright. The runner says
so on stdout when it happens.

### Reading a sharded campaign's results

Each shard writes its own `mutants.out.zip` into its own
`test.outputs/outputs.zip`, which is what makes shards cache independently and
also what makes twelve of them tedious to read. The runner merges them, reading
each shard's inner archive directly:

```bash
# One directory per shard, unzipped anywhere. The inner mutants.out.zip stays
# zipped: --merge-reports reads it as it is.
for shard in bazel-testlogs/pkg/my_lib_mutation_test/shard_*_of_8; do
  unzip -oq "${shard}/test.outputs/outputs.zip" -d "${shard}/test.outputs"
done

bazel run @rules_rust_mutants//private:runner -- --merge-reports \
  "${PWD}"/bazel-testlogs/pkg/my_lib_mutation_test/shard_*_of_8/test.outputs \
  --out "${PWD}/merged-mutants-out"
```

That writes one `outcomes.json`, one set of category lists, and a `summary.md`
with the combined score, a per-shard table and every surviving mutant. Diffs
and per-scenario logs are left where they are: their names are only unique
within a shard, and `summary.md` says which shard to look in.

Absolute paths, because `bazel run` starts the binary in the runfiles tree
rather than in your working directory.

### The tradeoff this design makes

A whole campaign is one Bazel test action. Every mutant is compiled and run by
the runner inside that action, not by an action of its own.

The cost is that none of that per-mutant work is visible to Bazel: it is not
cached, not distributed to remote executors, and not incrementally invalidated.
Change one line of the crate and the entire campaign re-runs from the baseline,
even for mutants in files you did not touch. A per-mutant-action design would
get all of that for free.

What it buys is that the runner can compile and run a mutant the way the crate
is really built. It reconstructs the rustc invocation from rules_rust's own
argument pipeline, rebuilds every crate between the mutated one and the test
binary, and substitutes the rebuilt artifacts into a staged runfiles tree — all
of which needs a mutable working tree.

One piece has been taken back out of the test action: **enumeration**. Working
out which mutants exist is one `cargo-mutants --list` process per source file,
it only parses the sources, and it produces the same answer for every shard of a
target, so it runs as an ordinary build action whose output every shard reads.
That makes it cached, remotable and invalidated only by a source change. If you
ever need to check the list against what a campaign would produce for itself,
set `RUST_MUTATION_TEST_ENUMERATE_AT_RUNTIME=1` and it will enumerate anyway.

The baseline compile and test run is *not* shared that way, and stays per shard.
Sharing it would mean modelling the execution of a test binary as a build
action, where the sandbox and environment semantics differ from `bazel test` in
ways that would change what a baseline means. Future work, not a small change.

`shard_count` is the intended mitigation for the rest: each shard is a separate
Bazel test action, so it caches independently, distributes, and re-runs on its
own. Use it when a campaign is large enough that re-running all of it hurts.

**Watch out for inherited sharding.** `TEST_SHARD_INDEX`, `TEST_TOTAL_SHARDS`
and `TEST_SHARD_STATUS_FILE` reach child processes through the environment. If
you invoke a mutation test from another test target that has its own
`shard_count`, clear them first, or the mutation test will silently run a
fraction of its mutants:

```bash
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE
```

## Living with survivors

A crate that already has gaps cannot adopt `fail_on = ["missed"]` in one step.
`expected_survivors` takes a checked-in list of mutants known to survive and
uses it as the gate instead:

```python
rust_mutation_test(
    name = "my_lib_mutation_test",
    crate = ":my_lib",
    expected_survivors = "expected_survivors.txt",
)
```

The build then fails if a mutant survives that is not listed, *and* if a listed
mutant no longer survives. The second direction matters: a baseline that only
ever grows quietly stops being a guarantee, since it goes on excusing a mutant
that is now covered.

`bazel run //your:my_lib_mutation_test.update` regenerates the file. Entries are
`path: description`, with no `line:col` — line numbers churn whenever anything
above a mutant is edited, and this file exists to be stable across changes that
have nothing to do with the mutant it names.

**A baseline needs a run that evaluates every mutant.** The second direction of
the gate reads a mutant's *absence* from this run's survivors, so anything that
narrows the run breaks it:

- `in_diff` is rejected outright at analysis time. The two attributes want
  opposite things — a diff scopes a run to one change, a baseline is a statement
  about the whole crate. Put `in_diff` on a pull-request target and keep the
  baseline on one that runs everything.
- `shard_count` cannot be rejected, since it arrives through the environment.
  Each shard drops the "no longer survives" half and says so; a new survivor
  still fails the shard that found it.
- A deadline-truncated run drops that half for the same reason (and fails on
  `not_run` anyway, by default).

`bazel run …​.update` refuses outright when the run was narrowed. The file is
rewritten wholesale, so writing it from a shard — or from a run the deadline cut
short — would silently delete every survivor that run did not evaluate.

The older `allow_survivors = True` is the deprecated spelling of "remove
`missed` from `fail_on`". It still works.

## Artifacts

Every run writes one `mutants.out.zip` to `$TEST_UNDECLARED_OUTPUTS_DIR`, which
Bazel collects into `test.outputs/outputs.zip`. No attribute is needed. Unzip it
and the tree below is what you get, under `mutants.out/`.

One archive rather than the loose tree because Bazel runs `file(1)` over every
undeclared output, and a campaign leaves two files per mutant: on a remote
executor whose image has no `file`, that was hundreds of
`file: command not found` lines per shard. The cost is that a run Bazel
SIGKILLs leaves no artifacts at all, where the loose tree left whatever had
been written so far. The runner stops starting scenarios 15 seconds before the
Bazel deadline for exactly this reason.

| File | Contents |
| ---- | -------- |
| `outcomes.json` | Every scenario, its phases and its verdict. |
| `mutants.json` | Every mutant, including ones that were not run. |
| `caught.txt`, `missed.txt`, `timeout.txt`, `unviable.txt` | One name per line. |
| `not_run.txt` | Mutants skipped because the Bazel deadline was approaching. |
| `annotations.txt` | GitHub `::warning` workflow commands for missed mutants. |
| `log/` | Per-scenario compile and test output. |
| `diff/` | The unified diff of each mutant. |

`annotations.txt` is a file rather than stdout because GitHub only scrapes a
workflow *step*'s stdout, so emitting the commands from inside `bazel test`
would silently do nothing. A workflow step can `cat` the file.

## Tooling model

- A hermetic `cargo-mutants` binary is built from source by this extension.
- `cargo-mutants` internally invokes Cargo; the runner supplies Cargo from the
  active Rust toolchain, with an isolated `CARGO_HOME`.
- Rustc parameters are materialized by a dedicated writer action into a
  runfiles-relative params file, which the runtime runner replays.

## When something goes wrong that is not a mutant

**`test-setup.sh: file: command not found`** on a managed or containerized
executor. Bazel's own test wrapper calls `file(1)`, and minimal executor images
often do not ship it. It is not a defect in this rule and not specific to
mutation testing -- any Bazel test on that image hits it. Add `file` to the
executor image.

## Local development

```bash
bazel test --config=strict //...     # tests, clippy and rustfmt
bazel build --config=rustfmt //...   # formatting only
```
