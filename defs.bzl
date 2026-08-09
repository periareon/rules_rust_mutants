"""# rules_rust_mutants

Mutation testing for Rust crates built with rules_rust.

`rust_mutation_test` enumerates source-level mutations of a crate, recompiles
each mutant with the same rustc configuration rules_rust would use, runs your
tests against it, and reports which mutations the tests noticed.

## Rules

- [rust_mutation_test](#rust_mutation_test)

## Setup

### Bzlmod

Add the following to your `MODULE.bazel` file:

```python
bazel_dep(name = "rules_rust_mutants", version = "{SEE_RELEASE_NOTES}")
```

### WORKSPACE

If you're using `WORKSPACE`, load repositories with:

```python
load("@rules_rust_mutants//:repositories.bzl", "rust_mutation_dependencies")

rust_mutation_dependencies()
```

### Usage

```python
load("@rules_rust_mutants//:defs.bzl", "rust_mutation_test")
load("@rules_rust//rust:defs.bzl", "rust_library")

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

For a crate built through `@rules_rs`, load `rust_mutation_test` from
`//rs:defs.bzl` instead, so the rule uses the same provider and toolchain
identity the crate was built with:

```python
load("@rules_rust_mutants//rs:defs.bzl", "rust_mutation_test")
load("@rules_rs//rs:rust_library.bzl", "rust_library")

rust_library(
    name = "my_lib",
    srcs = ["lib.rs"],
)

rust_mutation_test(
    name = "my_lib_mutation_test",
    crate = ":my_lib",
)
```

The two entry points define the same rule against different Rust rule sets, and
which one a crate needs is not a choice: Starlark provider identity includes the
repository that defines it, so a crate built by one ruleset is invisible to the
other. Loading the wrong one fails at analysis with a message naming the right
one. Loading `//rs:defs.bzl` is also the only thing that fetches rules_rs's
patched `rules_rust` repository, which is why this is a load path rather than an
attribute.

Run with:
```
bazel test //:my_lib_mutation_test --test_output=all
```

## Outcomes

Mutants are scored with cargo-mutants' taxonomy:

| Outcome    | Meaning                                                  |
| ---------- | -------------------------------------------------------- |
| `CAUGHT`   | The mutant compiled and the tests failed.                 |
| `MISSED`   | The mutant compiled and the tests passed — a test gap.    |
| `UNVIABLE` | The mutant did not compile. Excluded from the score.      |
| `TIMEOUT`  | The build or the tests exceeded their timeout.            |
| `SUCCESS`  | A non-mutant scenario succeeded.                          |
| `FAILURE`  | An outcome that fit none of the above; should be rare.    |

An unviable mutant is deliberately not counted as caught: failing to compile
says nothing about whether the tests would have noticed the behaviour change,
so counting it would make a crate look better the more of its mutants fail to
build. The score is reported over viable mutants only, with the denominator
printed.

`fail_on` selects which of these fail the Bazel target; it defaults to
`["missed", "timeout", "not_run"]`. Every run also prints `MUTANTS_EXIT_CODE`, the exit
code cargo-mutants itself would have returned, since Bazel can only report
pass/fail.

## Which tests run

By default the crate's own inline `#[cfg(test)]` tests are compiled into a
synthesized test binary and run against each mutant.

`test_targets` runs real Bazel test targets instead — an integration test in a
separate `rust_test`, or anything that merely wraps a test binary. For each
mutant, every crate between the mutated one and each listed target is
recompiled, and the targets then run against a runfiles tree with the rebuilt
artifacts substituted in.

```python
rust_mutation_test(
    name = "my_lib_mutation_test",
    crate = ":my_lib",
    test_targets = [
        ":my_lib_test",           # rust_test(crate = ":my_lib")
        ":my_lib_integration",    # rust_test(deps = [":my_lib"])
        ":my_lib_service_test",   # rules_itest service_test
    ],
)
```

## Selecting and gating

- `expected_survivors` gates on a checked-in list of mutants known to survive,
  instead of on `missed`. `bazel run //your:target.update` regenerates it.
- `in_diff` restricts a run to mutants on lines a unified diff changes.
- Bazel's own `shard_count` splits a campaign across parallel invocations.
- `jobs` evaluates several mutants at a time within one invocation. A literal
  `jobs > 1` also tags the target `cpu:<jobs>` so Bazel schedules it honestly.
- `incremental` (on by default) lets each worker keep a rustc incremental cache
  across its mutants, so only its first one is a cold compile. Off
  automatically when the crate builds with LTO.

## Behavior Notes

- Mutation enumeration uses
  `cargo mutants --list --json --diff --Zmutate-file ...`.
- `mutants_config` is forwarded as `cargo mutants --config <path>`.
- Baseline and infrastructure failures fail the Bazel target immediately; they
  are not mutation results.
- If mutation generation produces zero mutants, the Bazel target succeeds and
  prints `No mutations generated.`.

## Tooling

- A hermetic `cargo-mutants` binary is built from source by this extension.
- A Cargo binary from the active Rust toolchain is used for `cargo-mutants`
  internals.

---
---
"""

# Aliased rather than loaded under its own name: Bazel does not re-export a
# symbol a `.bzl` file merely loaded, so `load("//:defs.bzl", "rust_mutation_test")`
# would not resolve without the assignment below.
load(
    "//private:mutation_test_rules_rust.bzl",
    _rust_mutation_test = "rust_mutation_test",
)

rust_mutation_test = _rust_mutation_test
