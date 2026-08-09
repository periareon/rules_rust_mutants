"""The `@rules_rust` adapter.

Kept in a file of its own, and loaded only from
`//private:mutation_test_rules_rust.bzl`, so that a consumer using the stock
`rules_rust` never pulls `@rules_rs_rules_rust` into its dependency graph.
`//private:rust_api_rules_rs.bzl` is the mirror image; the two structs have the
same field set and nothing else may load both.
"""

# buildifier: disable=bzl-visibility
load("@rules_rust//rust/private:common.bzl", _rust_common = "rust_common")

# buildifier: disable=bzl-visibility
load("@rules_rust//rust/private:providers.bzl", _lints_info = "LintsInfo")

# buildifier: disable=bzl-visibility
load(
    "@rules_rust//rust/private:rust.bzl",
    _rustc_attrs = "RUSTC_ATTRS",
    _test_flags = "get_rust_test_flags",
)

# buildifier: disable=bzl-visibility
load(
    "@rules_rust//rust/private:rustc.bzl",
    _collect_deps = "collect_deps",
    _collect_inputs_raw = "collect_inputs",
    _construct_arguments_raw = "construct_arguments",
)

# buildifier: disable=bzl-visibility
load(
    "@rules_rust//rust/private:utils.bzl",
    _determine_output_hash = "determine_output_hash",
    _expand_dict_value_locations = "expand_dict_value_locations",
    _find_cc_toolchain = "find_cc_toolchain",
    _find_toolchain = "find_toolchain",
)

def _collect_inputs(**kwargs):
    kwargs.pop("runtime_libs")
    return _collect_inputs_raw(**kwargs)

def _construct_arguments(**kwargs):
    kwargs.pop("tool_file")
    kwargs.pop("runtime_libs")
    return _construct_arguments_raw(**kwargs)

def _runtime_libs(_ctx, _cc_toolchain, _feature_configuration, _crate_type):
    return None

RULES_RUST_API = struct(
    name = "rules_rust",
    rust_common = _rust_common,
    lints_info = _lints_info,
    rustc_attrs = _rustc_attrs,
    get_rust_test_flags = _test_flags,
    collect_deps = _collect_deps,
    collect_inputs = _collect_inputs,
    construct_arguments = _construct_arguments,
    determine_output_hash = _determine_output_hash,
    expand_dict_value_locations = _expand_dict_value_locations,
    find_cc_toolchain = _find_cc_toolchain,
    find_toolchain = _find_toolchain,
    runtime_libs = _runtime_libs,
    toolchain_type = "@rules_rust//rust:toolchain_type",
    # Named in the diagnostic a crate gets when it provides no `CrateInfo` this
    # adapter can see, which is what loading the wrong entry point looks like.
    entry_point = "@rules_rust_mutants//:defs.bzl",
    other_ruleset = "rules_rs",
    other_entry_point = "@rules_rust_mutants//rs:defs.bzl",
)
