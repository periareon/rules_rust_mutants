"""Bzlmod module extensions for rules_rust_mutants"""

load("//:repositories.bzl", "rust_mutation_dependencies")

def _rust_ext_impl(module_ctx):
    direct_deps = []
    direct_deps.extend(rust_mutation_dependencies(_include_rules_rs = False))

    # `reproducible` unconditionally: every repository this extension creates
    # is a pinned `http_archive`, so a lockfile entry for it would record
    # nothing that is not already in the source. It has been accepted since
    # Bazel 7.1, well below this module's floor, so there is nothing to probe
    # for -- which is what `bazel_features` was here to do.
    return module_ctx.extension_metadata(
        root_module_direct_deps = [repo.repo for repo in direct_deps],
        root_module_direct_dev_deps = [],
        reproducible = True,
    )

rust_ext = module_extension(
    doc = "Dependencies for the rules_rust_mutants extension.",
    implementation = _rust_ext_impl,
)
