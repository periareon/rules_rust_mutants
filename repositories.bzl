"""Dependencies for the Rust mutation testing rules"""

load("@bazel_tools//tools/build_defs/repo:http.bzl", "http_archive")
load("//3rdparty/crates:crates.bzl", "crate_repositories")

# buildifier: disable=unnamed-macro
def rust_mutation_dependencies(_include_rules_rs = True):
    """Declare dependencies needed for mutation testing.

    Args:
        _include_rules_rs (bool): Whether to fetch the patched rules_rust API
            repository for WORKSPACE consumers. Disabled by the Bzlmod
            extension, which imports the repository created by rules_rs.

    Returns:
        list[struct(repo=str, is_dev_dep=bool)]: A list of the repositories
        defined by this macro.
    """
    http_archive(
        build_file_content = """\
package(default_visibility = ["//visibility:public"])

exports_files(["Cargo.toml"])

filegroup(
    name = "srcs",
    srcs = glob(["src/**/*.rs"]),
)
""",
        name = "cargo_mutants_src",
        sha256 = "f95934baf50627f61d41a9f0d9841662834f4968f4649e15f2e60e4c31d80220",
        strip_prefix = "cargo-mutants-8ab1dc786a1f61a4e370416cc6c68b81a704e917",
        type = "tar.gz",
        urls = ["https://codeload.github.com/sourcefrog/cargo-mutants/tar.gz/8ab1dc786a1f61a4e370416cc6c68b81a704e917"],
    )

    # Only `//rs:defs.bzl` loads the rules_rs adapter, so this archive is
    # fetched only by a consumer that loads it. WORKSPACE has no module
    # extension through which to import rules_rs's patched rules_rust
    # repository, so provide the exact archive instead. Bzlmod imports the
    # extension-generated repository; `_rust_ext_impl` disables this copy.
    #
    # This pin must equal the one the pinned rules_rs release's own
    # `rules_rust` extension resolves to. It is not a version floor: the
    # repository defines the provider and toolchain identities a rules_rs crate
    # is built with, so a different copy of the same sources is a *different*
    # ruleset as far as Starlark is concerned, and every `CrateInfo` lookup in
    # `//private:rust_api_rules_rs.bzl` would miss. Bump the two together.
    #
    # In practice the rules_rs flavour wants bzlmod: under WORKSPACE this pin
    # has to be kept correct by hand, with an analysis error naming a missing
    # `CrateInfo` as the only signal that it drifted.
    if _include_rules_rs:
        http_archive(
            name = "rules_rs_rules_rust",
            integrity = "sha256-iyEJ87x+O9+F78xJbnmK1xwMYVtVfLrvhIzuCTDRTnc=",
            strip_prefix = "rules_rust-02fe2a021fe294233af9f76176323331a3edd807",
            url = "https://github.com/hermeticbuild/rules_rust/releases/download/source-02fe2a021fe294233af9f76176323331a3edd807/rules_rust-02fe2a021fe294233af9f76176323331a3edd807.tar.gz",
        )

    direct_deps = []
    direct_deps.append(struct(repo = "cargo_mutants_src", is_dev_dep = False))
    if _include_rules_rs:
        direct_deps.append(struct(repo = "rules_rs_rules_rust", is_dev_dep = False))
    direct_deps.extend(crate_repositories())
    return direct_deps
