"""Dependencies for the Rust mutation testing rules"""

load("@bazel_tools//tools/build_defs/repo:http.bzl", "http_archive")
load("//3rdparty/crates:crates.bzl", "crate_repositories")

# buildifier: disable=unnamed-macro
def rust_mutation_dependencies():
    """Declare dependencies needed for mutation testing.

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

    direct_deps = []
    direct_deps.append(struct(repo = "cargo_mutants_src", is_dev_dep = False))
    direct_deps.extend(crate_repositories())
    return direct_deps
