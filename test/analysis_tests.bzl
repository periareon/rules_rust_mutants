"""Analysis-time guards on `rust_mutation_test`.

Every guard here protects against the same shape of failure: a configuration
the runner would happily execute while producing meaningless results. A
`test_targets` entry that cannot observe the mutation reports every mutant
`MISSED`, which is indistinguishable from a genuinely untested crate, so it has
to be rejected before anything runs.
"""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")

def _unreachable_test_target_impl(ctx):
    env = analysistest.begin(ctx)
    asserts.expect_failure(env, "does not transitively depend on")
    return analysistest.end(env)

unreachable_test_target_test = analysistest.make(
    _unreachable_test_target_impl,
    expect_failure = True,
)

def _crate_split_across_configurations_impl(ctx):
    env = analysistest.begin(ctx)
    asserts.expect_failure(env, "has to rebuild two copies of the same crate")
    return analysistest.end(env)

crate_split_across_configurations_test = analysistest.make(
    _crate_split_across_configurations_impl,
    expect_failure = True,
)

def _diff_scoped_baseline_impl(ctx):
    env = analysistest.begin(ctx)
    asserts.expect_failure(env, "sets both `expected_survivors` and `in_diff`")
    return analysistest.end(env)

diff_scoped_baseline_test = analysistest.make(
    _diff_scoped_baseline_impl,
    expect_failure = True,
)
