# Rust Mutation Testing Extension

This extension provides `rust_mutation_test`, a rule that mutation-tests a
`rust_library` by compiling and running tests against automatically-mutated
source variants.

Primary API docs are in [`defs.bzl`](./defs.bzl) and generated site docs
(`rust_mutation.md` in the rules_rust docs book).

## Overview

`rust_mutation_test`:

1. Reads crate metadata from the target `rust_library`.
2. Builds rustc arguments via rules_rust's canonical compile wiring
   (`collect_inputs` + `construct_arguments`).
3. Enumerates mutants with `cargo-mutants` JSON output.
4. Stages crate sources and compile-time input files.
5. Runs a baseline compile+test.
6. Runs compile+test for each mutant — recompiling whatever the mutation's ABI
   change reaches, if `test_targets` is set.
7. Scores each mutant using cargo-mutants' outcome taxonomy.

## Outcomes

| Outcome    | Meaning                                                 |
| ---------- | ------------------------------------------------------- |
| `CAUGHT`   | The mutant compiled and the tests failed.                |
| `MISSED`   | The mutant compiled and the tests passed — a test gap.   |
| `UNVIABLE` | The mutant did not compile. Excluded from the score.     |
| `TIMEOUT`  | The build or the tests exceeded their timeout.           |
| `SUCCESS`  | A non-mutant scenario succeeded.                         |
| `FAILURE`  | An outcome that fit none of the above; should be rare.   |

An **unviable** mutant is deliberately not counted as caught. Failing to
compile says nothing about whether the tests would have noticed the behaviour
change, so counting it would make a crate look better the more of its mutants
fail to build. The score is reported over viable mutants only, with the
denominator printed.

Current behaviour:

- `fail_on` selects which outcomes fail the Bazel target. The default,
  `["missed", "timeout", "not_run"]`, fails on surviving mutants, on timeouts
  and on mutants the Bazel deadline never got to; it tolerates unviable ones.
- Baseline and infrastructure failures fail the Bazel test immediately; they
  are not mutation results.
- Every run prints `MUTANTS_EXIT_CODE`, the exit code cargo-mutants itself
  would have returned. Bazel only understands pass/fail, so this is how CI can
  tell "found problems" (2) from "timeout" (3) from "baseline failed" (4).
- If mutation generation produces zero mutants, the Bazel target succeeds and
  prints `No mutations generated.`.

See [`CHANGELOG.md`](./CHANGELOG.md) if you are upgrading from a release that
scored unviable mutants as caught.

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

For a crate built with `rules_rs`, load `rust_mutation_test` from
`@rules_rust_mutants//rs:defs.bzl` instead:

```python
load("@rules_rs//rs:rust_library.bzl", "rust_library")
load("@rules_rust_mutants//rs:defs.bzl", "rust_mutation_test")

rust_library(
    name = "my_lib",
    srcs = ["lib.rs"],
)

rust_mutation_test(
    name = "my_lib_mutation_test",
    crate = ":my_lib",
)
```

The entry point has to match the repository that created the crate's
`CrateInfo`: Bazel provider and toolchain identities include the repository
that defines them, so a crate built by one ruleset is invisible to the other.
Loading the wrong one fails at analysis with a message naming the right one.

This is a load path rather than an attribute because loading `//rs:defs.bzl` is
what fetches rules_rs's patched `rules_rust` repository — a consumer on stock
`rules_rust` never pays for it. It also means the rules_rs flavour effectively
requires bzlmod: under WORKSPACE, `rust_mutation_dependencies()` fetches a
hard-coded archive that has to be kept equal to the pinned rules_rs release's
own extension pin by hand.

Run:

```bash
bazel test //:my_lib_mutation_test --test_output=all
```

## cargo-mutants Compatibility

Mutation enumeration uses
`cargo mutants --list --json --diff --Zmutate-file ...`.

## Configuration

`mutants_config = "path/to/mutants.toml"` is forwarded as
`cargo mutants --config <path>`.

`fail_on` selects which outcomes fail the Bazel target:

```python
rust_mutation_test(
    name = "my_lib_mutation_test",
    crate = ":my_lib",
    # Also fail when a mutant does not compile.
    fail_on = ["missed", "timeout", "unviable"],
)
```

Accepted values are `missed`, `timeout`, `unviable`, `failure`, `caught` and
`success`, plus `not_run`. The default is `["missed", "timeout", "not_run"]`.

`allow_survivors = True` is the deprecated spelling of "remove `missed` from
`fail_on`". Starlark cannot distinguish an unset `fail_on` from one set to its
default, so when both are given `allow_survivors` wins.

`exclude_re` is forwarded to `cargo mutants --exclude-re`. Note that
cargo-mutants matches it against a mutant name whose path is a bare basename
(`lib.rs:2:5: ...`), because `--Zmutate-file` roots the tree at the mutated
file's own directory. A pattern anchored on a workspace-relative path can
therefore never match, even though the runner rewrites the names it prints. Use
the `file`/`exclude` globs for path filtering.

## Running your own test targets

By default only the crate's inline `#[cfg(test)]` tests run. `test_targets` runs
real Bazel test targets instead — an integration test in a separate `rust_test`,
or anything wrapping a test binary, such as rules_itest's `service_test`:

```python
rust_mutation_test(
    name = "my_lib_mutation_test",
    crate = ":my_lib",
    test_targets = [":my_lib_integration_test"],
)
```

For each mutant, every crate between the mutated one and each listed target is
recompiled — rustc's Strict Version Hash rejects a stale intermediate — and the
targets then run against a runfiles tree with the rebuilt artifacts substituted
in. With `test_targets` set the inline tests no longer run automatically; list
the `rust_test(crate = ...)` target that wraps them to keep them.

See [the docs](./docs/src/test_targets.md) for the shapes that work, the test
environment each run gets, and the configurations the rule rejects at analysis
time.

## Keeping runs affordable

A campaign is one compile-and-test cycle per mutant. Four independent levers:

- `jobs` — evaluate several mutants at a time in one invocation. Each worker
  gets its own staged tree, `HOME` and `CARGO_HOME`; results are still reported
  in mutant order.
- Bazel's own `shard_count` — split the campaign across parallel invocations.
  Each shard caches independently and works on RBE. `sharding` picks `slice`
  (the default) or `round-robin`.
- `in_diff` — for pull-request checks, test only mutants on lines a unified diff
  changes.
- `test_timeout_secs` and friends — bound a mutant that loops forever.

Each shard writes its own `mutants.out`. To read them as one campaign, unzip
each shard's `test.outputs/outputs.zip` and merge them:

```bash
bazel run @rules_rust_mutants//private:runner -- --merge-reports \
  "${PWD}"/bazel-testlogs/pkg/my_lib_mutation_test/shard_*_of_8/test.outputs \
  --out "${PWD}/merged-mutants-out"
```

That produces one `outcomes.json`, one set of category lists and a `summary.md`
with the combined score, a per-shard table and every surviving mutant.

If you invoke a mutation test from another test target that has a `shard_count`,
`unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE` first: those
reach child processes through the environment, and the mutation test would
otherwise silently run a fraction of its mutants.

## Living with existing survivors

A crate that already has gaps cannot adopt `fail_on = ["missed"]` in one step.
`expected_survivors` takes a checked-in list and uses it as the gate:

```python
rust_mutation_test(
    name = "my_lib_mutation_test",
    crate = ":my_lib",
    expected_survivors = "expected_survivors.txt",
)
```

The build fails if a mutant survives that is not listed, *and* if a listed
mutant no longer survives — a baseline that only ever grows quietly stops being
a guarantee. `bazel run //your:my_lib_mutation_test.update` regenerates it.

## Tooling Model

- This extension builds a hermetic `cargo-mutants` binary from source.
- `cargo-mutants` internally invokes Cargo; the runner provides Cargo from the
  active Rust toolchain.
- Rustc params are generated by a dedicated writer action that materializes
  canonical rustc flags into a runfiles-compatible params file consumed by the
  runtime runner.

## Output Example

```text
Generating mutants with cargo-mutants...
Running baseline compile+test...
Generated 4 mutants
  test/unviable/lib.rs:13:9: replace NotDefault::value -> i32 with 0 - CAUGHT
  test/unviable/lib.rs:13:9: replace NotDefault::value -> i32 with 1 - CAUGHT
  test/unviable/lib.rs:13:9: replace NotDefault::value -> i32 with -1 - CAUGHT
  test/unviable/lib.rs:18:5: replace make -> NotDefault with Default::default() - UNVIABLE

Mutation Testing Summary
========================
4 mutants tested: 3 caught, 1 unviable
Caught 3 of 3 viable mutants (100%); 1 unviable excluded

Unviable mutants (did not compile; excluded from the score):
  - test/unviable/lib.rs:18:5: replace make -> NotDefault with Default::default()

MUTANTS_EXIT_CODE: 0 (Success)
```

For missed mutants, a unified diff is printed for each one.

## Local Development

- Run extension-local tests from this repository root.
- Useful targets:
  - `//:clippy`
  - `//private:runner_unit_test`
  - `//test:all`
