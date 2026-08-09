"""The `@rules_rust` flavour of `rust_mutation_test`.

Loaded from `//:defs.bzl`. Its counterpart is
`//private:mutation_test_rules_rs.bzl`, loaded from `//rs:defs.bzl`. The two are
the only files that name a ruleset, and neither loads the other: that is what
keeps `@rules_rs_rules_rust` out of a stock-`rules_rust` consumer's dependency
graph.
"""

load(
    ":mutation_plan_aspect.bzl",
    "make_mutation_plan_aspect",
    "mutation_plan_aspect_impl",
)
load(
    ":mutation_test.bzl",
    "make_rust_mutation_test_rule",
    "rust_mutation_test_impl",
    "rust_mutation_test_macro",
)
load(":rust_api_rules_rust.bzl", "RULES_RUST_API")

# Bazel requires aspect and rule implementations to be top-level functions, so
# each variant needs a one-line wrapper binding its adapter.
def _plan_aspect_impl(target, ctx):
    return mutation_plan_aspect_impl(target, ctx, RULES_RUST_API)

mutation_plan_aspect = make_mutation_plan_aspect(_plan_aspect_impl, RULES_RUST_API)

def _mutation_test_impl(ctx):
    return rust_mutation_test_impl(ctx, RULES_RUST_API)

_rust_mutation_test = make_rust_mutation_test_rule(
    _mutation_test_impl,
    RULES_RUST_API,
    mutation_plan_aspect,
)

# The rule behind the `rust_mutation_test` macro, under a name stardoc can pick
# up: a macro's `**kwargs` is opaque to it, so without this the generated
# attribute reference would be empty. Consumers load the macro from
# `//:defs.bzl`; nothing should depend on this name.
rust_mutation_test_attributes = _rust_mutation_test

def rust_mutation_test(name, crate, expected_survivors = None, **kwargs):
    """Mutation testing for a Rust library crate built with `@rules_rust`.

    See the `rust_mutation_test` rule documentation for the full attribute list.

    Args:
        name (str): The target name.
        crate (Label): The crate to mutation-test.
        expected_survivors (Label): Optional checked-in list of mutants known to
            survive. Generates a `<name>.update` target that rewrites it.
        **kwargs: Passed through to the `rust_mutation_test` rule.
    """
    rust_mutation_test_macro(
        _rust_mutation_test,
        name = name,
        crate = crate,
        expected_survivors = expected_survivors,
        **kwargs
    )
