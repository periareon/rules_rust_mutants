"""Analysis-time guards that need both rule sets in one workspace."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")

def _wrong_entry_point_impl(ctx):
    env = analysistest.begin(ctx)

    # The stable part of the diagnostic. The rest of it names the crate, its
    # rule kind and the entry point to load instead, all of which are derived
    # from the target and would make this assertion a copy of the format string.
    asserts.expect_failure(env, "provides no CrateInfo this entry point can see")
    return analysistest.end(env)

wrong_entry_point_test = analysistest.make(
    _wrong_entry_point_impl,
    expect_failure = True,
)
