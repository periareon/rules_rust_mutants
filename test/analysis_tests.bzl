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

def _enumeration_action_impl(ctx):
    env = analysistest.begin(ctx)

    # Enumeration is the same work for every shard and for every run that did
    # not touch the sources, so it belongs in an action Bazel can cache and
    # share -- not in each shard's test action, where it used to be.
    listers = [
        action
        for action in analysistest.target_actions(env)
        if action.mnemonic == "RustMutantList"
    ]
    asserts.equals(
        env,
        1,
        len(listers),
        "a mutation target should declare exactly one enumeration action",
    )
    if listers:
        outputs = [output.basename for output in listers[0].outputs.to_list()]
        asserts.equals(
            env,
            ["example_mutation_test.mutants.json"],
            outputs,
            "the enumeration action should produce the mutant list and nothing else",
        )
    return analysistest.end(env)

enumeration_action_test = analysistest.make(_enumeration_action_impl)

def _diff_scoped_baseline_impl(ctx):
    env = analysistest.begin(ctx)
    asserts.expect_failure(env, "sets both `expected_survivors` and `in_diff`")
    return analysistest.end(env)

diff_scoped_baseline_test = analysistest.make(
    _diff_scoped_baseline_impl,
    expect_failure = True,
)
