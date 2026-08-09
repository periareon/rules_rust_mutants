# Running your own test targets

By default `rust_mutation_test` synthesizes a test binary from the crate's own
sources and runs its inline `#[cfg(test)]` tests. That covers unit tests and
nothing else: an integration test living in a separate `rust_test`, and anything
that wraps a test binary, are structurally out of reach.

`test_targets` runs real Bazel test targets instead.

```python
rust_mutation_test(
    name = "my_lib_mutation_test",
    crate = ":my_lib",
    test_targets = [
        ":my_lib_test",
        ":my_lib_integration_test",
    ],
)
```

With `test_targets` set, the inline tests are no longer compiled and run
automatically — *only* the listed targets run. To keep them, list the
`rust_test(crate = ":my_lib")` target that wraps them.

## What happens per mutant

Mutating a crate changes its ABI, so a test that sits two hops above it only
sees the mutation if everything in between is recompiled too. rustc records a
Strict Version Hash per dependency; leaving an intermediate crate stale produces
`found possibly newer version of crate 'X'` rather than a usable binary.

So for each mutant the runner:

1. Writes the mutated source into a staged source tree.
2. Recompiles every crate between the mutated one and each listed target, in
   dependency order, reproducing each node's original rustc invocation.
3. Builds a runfiles tree with the rebuilt artifacts substituted in.
4. Runs each listed target against that tree.

The reverse-transitive closure is the *minimum correct* rebuild set, not a
budget to trim.

## Shapes that work

**`rust_test(deps = [":my_lib"])`** — an ordinary integration test. The
dependency edge is followed.

**`rust_test(crate = ":my_lib")`** — the shape most consumers write. This has no
dependency edge on the library at all: it recompiles the library's own sources
with `--test` rather than linking its rlib. The rebuild set notices the shared
sources instead.

**A wrapper around a test binary**, such as rules_itest's `service_test`. The
wrapper is not a Rust rule and cannot be rebuilt, so it is executed exactly as
Bazel would, and finds the rebuilt inner binary through the staged runfiles.

```python
service_test(
    name = "my_lib_service_test",
    services = [":my_service"],
    test = ":my_lib_integration_test",
)

rust_mutation_test(
    name = "my_lib_mutation_test",
    crate = ":my_lib",
    test_targets = [":my_lib_service_test"],
)
```

## Test environment

Each run gets a Bazel-shaped environment:

- Its own `TEST_TMPDIR`, `XML_OUTPUT_FILE`, `TEST_UNDECLARED_OUTPUTS_DIR` and
  `TEST_PREMATURE_EXIT_FILE`, so N mutant runs do not clobber one set.
- `TEST_TARGET` set to the target's label. This is mandatory for wrappers:
  `svcinit`, for one, does not run the test at all when it is empty.
- `TEST_SHARD_INDEX`, `TEST_TOTAL_SHARDS` and `TEST_SHARD_STATUS_FILE` cleared,
  so a `shard_count` on the mutation test cannot also shard the inner test.
- `RUNFILES_DIR`, `TEST_SRCDIR` and `RUNFILES_MANIFEST_FILE` all pointed at the
  staged tree together. Redirecting only one leaves the other resolving to the
  original, un-mutated binary — silently, and reported as a survivor.
- The target's own `RunEnvironmentInfo` merged last, including anything it
  declared as inherited.

Arguments come from the target's own `args` attribute; the rule's `test_args`
applies only to the synthesized inline-test binary.

## Configurations this rule rejects

Each of these would otherwise run without complaint and report every mutant
`MISSED`, which is indistinguishable from a genuinely untested crate. They fail
at analysis time instead:

- A listed target that neither depends on `crate` nor recompiles its sources.
- A `cdylib` or `staticlib` in the rebuild set. Dependents name those through
  `-Lnative=`/`-lstatic=` rather than `--extern=`, which this rule does not
  substitute, so the rebuilt artifact would never be linked.
- A node built with `experimental_use_cc_common_link`. That mode compiles with
  `--emit=obj` and links through the C++ toolchain; this rule links with rustc.
- A toolchain whose exec and target triples differ. The runner executes what it
  compiles, so a cross-compiled target cannot be mutation-tested here.

## Cost

Each mutant now costs a chain of compiles plus a real test run, rather than one
compile of one binary. `jobs` and `shard_count` both apply — see
[the overview](./index.md#keeping-runs-affordable) — and each `jobs` worker gets
its own staged tree, so raising it multiplies disk use as well as CPU.
