"""Shared compile-model construction for mutation testing.

Everything in here has to work identically from a rule implementation and from
an aspect implementation, because `rust_mutation_test` needs the compile model
for the crate it mutates *and* for every node it has to rebuild when a mutant
changes that crate's ABI.

The two differ only in where the rule's own attributes live: a rule sees them
on `ctx.attr`/`ctx.file`/`ctx.files`, an aspect sees them on `ctx.rule.attr`/
`ctx.rule.file`/`ctx.rule.files` while `ctx.attr` holds the *aspect's*
attributes. So the entry points here take those explicitly rather than reading
them off `ctx`. `rules_rust`'s own `clippy.bzl` calls `collect_deps` /
`collect_inputs` / `construct_arguments` from an aspect exactly this way, and
`collect_inputs`' docstring documents the aspect case.
"""

# Crate types for which rules_rust computes an output hash and therefore emits
# `-Cmetadata`/`-Cextra-filename`. See `_rust_library_common` in rust.bzl.
_HASHED_CRATE_TYPES = [
    "rlib",
    "lib",
    "dylib",
    "proc-macro",
]

# The runner replaces this token in the params file with the crate-root path
# inside the per-mutant temp directory. Must match `CRATE_ROOT_PLACEHOLDER` in
# runner.rs.
CRATE_ROOT_PLACEHOLDER = "__MUTATION_CRATE_ROOT__"

# rules_rust spells `CARGO_MANIFEST_DIR` as `${pwd}/<workspace_root>/<package>`,
# with `${pwd}` expanded to the exec root by its process wrapper. See
# `construct_arguments` in rustc.bzl.
_PWD = "${pwd}"

def manifest_dir(label, rustc_env):
    """The workspace-relative directory rules_rust uses as `CARGO_MANIFEST_DIR`.

    This is the crate's *package* directory, which is not in general the
    directory holding its crate root: a crate rooted at `src/lib.rs` in package
    `pkg` has `CARGO_MANIFEST_DIR` of `pkg`, not `pkg/src`. Macros that join a
    package-relative path onto it -- `rust_embed`'s `#[folder = "src/pages/"]`
    is the usual one -- resolve against the wrong directory otherwise, and the
    baseline never compiles.

    Taken from what `construct_arguments` itself emitted rather than recomputed
    from `label`, because the two can disagree: `rust_test(crate = "//other:lib")`
    inherits the *library's* `CARGO_MANIFEST_DIR` through `CrateInfo.rustc_env`,
    which outranks the package the test rule lives in.

    The label is the fallback for the case where the value is not in `${pwd}`
    form -- either rules_rust stopped spelling it that way, or the crate set the
    variable itself. A hand-set absolute path cannot be honoured regardless: the
    mutant compiles against a copy of the sources, so the value has to name a
    directory inside that copy to be of any use.

    Args:
        label (Label): The label owning the crate.
        rustc_env (dict): The environment `construct_arguments` returned.

    Returns:
        str: The workspace-relative package directory, `""` at the root.
    """
    configured = rustc_env.get("CARGO_MANIFEST_DIR", "")
    if configured == _PWD:
        return ""
    if configured.startswith(_PWD + "/"):
        return configured[len(_PWD) + 1:]

    components = "{}/{}".format(label.workspace_root, label.package).split("/")
    return "/".join([c for c in components if c])

def with_fields(base, overrides):
    """A copy of the struct `base` with `overrides` applied.

    `construct_arguments` reads a few crate-level attributes off the `attr` it
    is handed -- `crate_features`, `rustc_flags`, `data` -- and reads everything
    else, `RUSTC_ATTRS` included, off that same struct. Compiling a crate the
    way its own rule would therefore means handing it the mutation rule's
    attributes with those few replaced, not a struct holding only the
    replacements.

    Args:
        base (struct): The struct to copy, e.g. `ctx.attr` or `ctx.files`.
        overrides (dict): Fields to replace.

    Returns:
        struct: `base` with `overrides` applied.
    """

    # Deliberately reflective rather than an allowlist. `construct_arguments`
    # reads `RUSTC_ATTRS` plus a handful of crate-level attributes off whatever
    # struct it is handed, and which ones those are is rules_rust's business and
    # changes between versions. An allowlist that fell behind would silently
    # drop an attribute from the reconstructed command line -- mutants compiled
    # with different flags than the real build -- which is exactly the failure
    # this file exists to avoid. `dir()` cannot fall behind.
    fields = {name: getattr(base, name) for name in dir(base)}
    fields.update(overrides)
    return struct(**fields)

def crate_rule_attrs(ctx):
    """The attributes of a crate's own rule that feed argument construction.

    Read from an aspect, where `ctx.rule.attr` is the visited rule's attributes.
    `rust_mutation_test` cannot see them any other way: they belong to the
    target named by `crate`, not to the mutation target.

    Args:
        ctx (ctx): The aspect context.

    Returns:
        struct: The forwarded attributes.
    """
    return struct(
        crate_features = tuple(getattr(ctx.rule.attr, "crate_features", [])),
        rustc_flags = tuple(getattr(ctx.rule.attr, "rustc_flags", [])),
        data = tuple(getattr(ctx.rule.attr, "data", [])),
        data_files = tuple(getattr(ctx.rule.files, "data", [])),
        # Absent on `rust_library`, where `True` is also the right answer: a
        # library's inline `#[cfg(test)]` tests are libtest tests.
        use_libtest_harness = getattr(ctx.rule.attr, "use_libtest_harness", True),
    )

def stripped_path(file):
    """The path a rustc argument mentioning `file` will have in the params file.

    `construct_arguments` emits execroot-relative paths like
    `bazel-out/k8-fastbuild/bin/pkg/libfoo.rlib`. The runner executes from
    runfiles, so `mutation_args_writer.rs` strips the configuration root off
    every argument, leaving `pkg/libfoo.rlib`.

    This reproduces that transformation in Starlark. The whole substitution
    scheme rests on the two agreeing: the plan records these strings, and the
    runner matches `--extern=` and `-Ldependency=` arguments against them.
    `//test:mutation_plan_invariant_test` is the cheap guarantee that they do.

    Note this is deliberately *not* `short_path`: a file in an external
    repository has a `short_path` of `../repo/pkg/x` but appears in rustc args
    as `external/repo/pkg/x`, which is why the runner creates an `external`
    symlink next to the runfiles root.

    Args:
        file (File): The file to compute a runtime-relative path for.

    Returns:
        str: The path as it appears in the generated params file.
    """
    root = file.root.path
    if root and file.path.startswith(root + "/"):
        return file.path[len(root) + 1:]
    return file.path

def rlocation_path(file, workspace_name):
    """The runfiles-library lookup path for `file`.

    This is the key the staged runfiles tree is built around: the runner
    substitutes a rebuilt artifact by writing a symlink at this path, which is
    exactly where `runfiles.Rlocation` and `$RUNFILES_DIR/<path>` both look.

    Args:
        file (File): The file to compute a lookup path for.
        workspace_name (str): `ctx.workspace_name`.

    Returns:
        str: The rlocation path, e.g. `_main/pkg/libfoo.rlib`.
    """
    if file.short_path.startswith("../"):
        return file.short_path[len("../"):]
    return "{}/{}".format(workspace_name, file.short_path)

def root_path(file):
    """`Args.add_all(map_each = ...)` callback: the root to strip, or None.

    A source file has an empty root and contributes no prefix; returning `None`
    drops it from the expansion. Used lazily so that deriving the two or three
    distinct configuration roots out of a compile closure never flattens that
    closure at analysis time.

    Args:
        file (File): A file whose configuration root may need stripping.

    Returns:
        str: The root path, or `None` for a source file.
    """
    return file.root.path or None

def short_path(file):
    """`Args.add_all(map_each = ...)` callback: the runfiles-relative path.

    Args:
        file (File): The file to name.

    Returns:
        str: `File.short_path`.
    """
    return file.short_path

def _name_and_read_path(file):
    """`Args.add_all(map_each = ...)`: the name to use, and where to read it.

    The two differ for a generated source: an action reads it at its exec-root
    path, while a campaign knows it by the runfiles-relative path its mutants
    are named after. A source that is the same under both is written once, and
    `--enumerate` reads a one-path line as naming itself.

    Args:
        file (File): The source file to name.

    Returns:
        str: `<short path>` or `<short path>\t<exec path>`.
    """
    if file.short_path == file.path:
        return file.short_path
    return "{}\t{}".format(file.short_path, file.path)

def source_map_args(ctx, files):
    """One `<name>[\t<path>]` line per source, for `--enumerate`.

    Args:
        ctx (ctx): The rule or aspect context.
        files: A depset or list of source `File` objects.

    Returns:
        Args: Ready to hand to `ctx.actions.write`.
    """
    args = ctx.actions.args()
    args.set_param_file_format("multiline")
    args.add_all(files, map_each = _name_and_read_path, uniquify = True)
    return args

def path_list_args(ctx, files):
    """One runfiles-relative path per line, expanded when the file is written.

    `ctx.actions.write` accepts an `Args`, so the paths are formatted at
    execution time rather than joined into one big string during analysis.

    Args:
        ctx (ctx): The rule or aspect context.
        files: A depset or list of `File` objects to name.

    Returns:
        Args: Ready to hand to `ctx.actions.write`.
    """
    args = ctx.actions.args()
    args.set_param_file_format("multiline")
    args.add_all(files, map_each = short_path, uniquify = True)
    return args

def resolve_crate_info(target, api):
    """Resolve `CrateInfo` from a Rust target.

    `rust_test` provides `CrateInfo`; only `staticlib`/`cdylib` targets provide
    `TestCrateInfo`.

    Args:
        target (Target): The target to resolve.
        api (struct): The rules_rust API adapter that owns the provider.

    Returns:
        CrateInfo: The crate info, or None when the target is not a Rust crate.
    """
    if api.rust_common.crate_info in target:
        return target[api.rust_common.crate_info]
    if api.rust_common.test_crate_info in target:
        return target[api.rust_common.test_crate_info].crate
    return None

def lint_flags_and_files(target, api):
    """Extract rustc lint flags contributed by a crate's `lint_config`.

    `rust_library` forwards its `lint_config`'s `LintsInfo` to dependents, which
    is the only way to see it from here: `lint_config` is an attribute of the
    crate under test, not of `rust_mutation_test`.

    Without this the mutant compile would be missing the crate's own lint
    configuration, so a crate that (say) denies a lint would not deny it during
    mutation testing.

    Args:
        target (Target): The crate under test.
        api (struct): The rules_rust API adapter that owns the provider.

    Returns:
        tuple: (list[str] rustc flags, list[File] flag files)
    """
    if api.lints_info not in target:
        return [], []
    lints = target[api.lints_info]
    return list(lints.rustc_lint_flags), list(lints.rustc_lint_files)

def uses_cc_common_link(rule_attr, toolchain):
    """Whether rules_rust would link this node with `cc_common.link`.

    Reproduces the resolution in `rustc.bzl`: the attribute is tri-state, and
    `-1` defers to the toolchain.

    It matters because in that mode rules_rust compiles with `--emit=obj` and
    links separately through the C++ toolchain, while the runner links with
    rustc. Rebuilding such a node would produce something structurally
    different from the original.

    Args:
        rule_attr (struct): The underlying rule's attributes.
        toolchain (rust_toolchain): The resolved Rust toolchain.

    Returns:
        bool: True if rules_rust links this node with `cc_common.link`.
    """
    setting = getattr(rule_attr, "experimental_use_cc_common_link", -1)
    if setting == 1:
        return True
    if setting == 0:
        return False

    # The toolchain default. Deliberately not `getattr(..., False)`: this
    # question decides whether a node can be rebuilt at all, and answering
    # "no it does not use cc_common.link" because the field has been renamed
    # would let the campaign run and report every mutant MISSED. Both pinned
    # rule sets spell it `_experimental_use_cc_common_link` and neither offers
    # a public equivalent, so its absence means the field moved.
    if not hasattr(toolchain, "_experimental_use_cc_common_link"):
        fail(
            "The Rust toolchain has no `_experimental_use_cc_common_link` field, so " +
            "whether this node is linked with `cc_common.link` cannot be determined. " +
            "That mode compiles with `--emit=obj` and links through the C++ toolchain, " +
            "which this rule cannot reproduce, and guessing wrong scores every mutant " +
            "MISSED. The field has most likely been renamed upstream; " +
            "`uses_cc_common_link` in mutation_compile.bzl needs updating to match.",
        )
    return bool(toolchain._experimental_use_cc_common_link)

def build_mutation_test_crate(ctx, crate, toolchain, label, api, output_hash):
    """Create a test-mode `CrateInfo` used only for canonical arg generation.

    This mirrors the crate-level `rust_test(crate = ...)` shape closely enough
    for `collect_inputs` + `construct_arguments` to produce the same rustc
    compilation model, while still letting the runner substitute the crate root
    and binary output per mutant.

    Args:
        ctx (ctx): The rule or aspect context, used to declare the placeholder.
        crate (CrateInfo): The crate under test.
        toolchain (rust_toolchain): The resolved Rust toolchain.
        label (Label): The label owning the generated files.
        api (struct): The rules_rust API adapter for this crate.
        output_hash (str): `determine_output_hash(crate.root, label)`, passed in
            because `construct_arguments` needs the same value and the function
            is not cheap enough to call twice.

    Returns:
        CrateInfo: A synthetic test crate.
    """
    placeholder_output = ctx.actions.declare_file(
        "mutation-{hash}/{name}{ext}".format(
            hash = output_hash,
            name = label.name,
            ext = toolchain.binary_ext,
        ),
    )

    # `collect_inputs` may thread this output through transitive input sets.
    # Materialize a file so Bazel never sees an unresolved declared artifact.
    ctx.actions.write(placeholder_output, "")

    return api.rust_common.create_crate_info(
        name = crate.name,
        type = "bin",
        root = crate.root,
        srcs = crate.srcs,
        deps = crate.deps,
        proc_macro_deps = crate.proc_macro_deps,
        aliases = crate.aliases,
        output = placeholder_output,
        edition = crate.edition,
        rustc_env = dict(getattr(crate, "rustc_env", {})),
        rustc_env_files = getattr(crate, "rustc_env_files", []),
        is_test = True,
        data = getattr(crate, "data", depset([])),
        compile_data = crate.compile_data,
        compile_data_targets = crate.compile_data_targets,
        wrapped_crate_type = crate.type,
        owner = label,
        cfgs = getattr(crate, "cfgs", []),
    )

def emit_rustc_params_file(ctx, name, rustc_flags, build_flags_files, compile_inputs, root_files, args_writer, api):
    """Materialize canonical rustc flags into a runtime-ready params file.

    The writer action expands Bazel-generated parameter files and appends
    build-script rustc flag files (`--arg-file` inputs in process_wrapper mode),
    then normalizes paths to runfiles-relative form.

    Args:
        ctx (ctx): The rule or aspect context.
        name (str): Base name for the generated file.
        rustc_flags (Args): Canonical rustc flags from `construct_arguments`.
        build_flags_files (depset[File]): Build-script rustc flag files.
        compile_inputs (depset[File]): Files whose configuration roots appear in
            `rustc_flags` and therefore have to be stripped.
        root_files (list[File]): Further files contributing a root, e.g. the
            toolchain binaries.
        args_writer (FilesToRunProvider): The params writer executable.
        api (struct): The rules_rust API adapter for the action toolchain.

    Returns:
        File: The generated params file.
    """
    params_file = ctx.actions.declare_file(name + ".rustc_params")

    writer_args = ctx.actions.args()
    writer_args.add(params_file, format = "--output=%s")
    writer_args.add(CRATE_ROOT_PLACEHOLDER, format = "--crate-root-placeholder=%s")

    # `map_each` runs when the action does, so the compile closure is never
    # flattened at analysis time just to recover the two or three distinct
    # configuration roots in it. The writer sorts and dedupes what it gets, so
    # the two expansions overlapping is harmless.
    #
    # `expand_directories = False` because this action deliberately does *not*
    # declare the compile closure as an input (see `ctx.actions.run` below).
    # Bazel can only enumerate a TreeArtifact's children if the action depends
    # on it, so expanding one here fails at execution time -- which is what
    # rules_rs build-script outputs (`.../<crate>_bs.crf`) are. Nothing is lost:
    # `root_path` reads only `File.root.path`, which a directory and every file
    # under it share.
    writer_args.add_all(
        compile_inputs,
        map_each = root_path,
        uniquify = True,
        expand_directories = False,
        format_each = "--strip-prefix=%s",
    )
    writer_args.add_all(
        root_files,
        map_each = root_path,
        uniquify = True,
        format_each = "--strip-prefix=%s",
    )
    writer_args.add_all(build_flags_files, format_each = "--build-flags-file=%s")
    writer_args.add("--")

    ctx.actions.run(
        executable = args_writer,
        # The writer opens only its own `@params` file -- which Bazel adds as an
        # input for us -- and the build-flags files it is pointed at. Declaring
        # the whole compile closure here instead would serialize every params
        # action behind a full build of that closure, and invalidate every one
        # of them on any edit anywhere in it.
        inputs = build_flags_files,
        outputs = [params_file],
        arguments = [writer_args, rustc_flags],
        mnemonic = "RustMutationWriteParams",
        progress_message = "Generating mutation rustc params for %{label}",
        toolchain = api.toolchain_type,
    )

    return params_file

def compile_model(
        ctx,
        api,
        rule_attr,
        rule_file,
        rule_files,
        crate_target,
        args_writer,
        name = None,
        label = None,
        extra_rust_flags = None,
        crate_attrs = None):
    """Build the full mutation compile model for one crate.

    Args:
        ctx (ctx): The rule or aspect context.
        api (struct): The rules_rust API adapter for this crate.
        rule_attr (struct): The underlying rule's attributes (`ctx.attr` from a
            rule, `ctx.rule.attr` from an aspect).
        rule_file (struct): The underlying rule's single-file attributes.
        rule_files (struct): The underlying rule's file-list attributes.
        crate_target (Target): The target providing the crate to mutate.
        args_writer (FilesToRunProvider): The params writer executable.
        name (str): Base name for generated files. Defaults to the label name.
        label (Label): Owner label. Defaults to `ctx.label`.
        extra_rust_flags (list[str]): Extra flags prepended to the rustc
            invocation, before lint flags.
        crate_attrs (struct): `crate_rule_attrs` for `crate_target`, collected
            by the plan aspect. Without it the crate is compiled under the
            mutation rule's attributes, which is a different configuration.

    Returns:
        struct: The generated files and the compile inputs needed at runtime.
    """
    label = label or ctx.label
    name = name or label.name
    toolchain = api.find_toolchain(ctx)

    crate = resolve_crate_info(crate_target, api)
    if not crate:
        fail("Target {} does not provide CrateInfo".format(crate_target.label))

    # Compile as the crate's own rule would: its features decide which code
    # exists at all, and its `rustc_flags` are part of how it is really built.
    # The mutation rule's own `rustc_flags` stay additive, and go last so they
    # can still override.
    compile_attr = rule_attr
    compile_files = rule_files
    if crate_attrs:
        compile_attr = with_fields(rule_attr, {
            "crate_features": list(crate_attrs.crate_features),
            "data": list(crate_attrs.data),
            "rustc_flags": list(crate_attrs.rustc_flags) +
                           list(getattr(rule_attr, "rustc_flags", [])),
            # Either side may opt out of the libtest harness; neither can force
            # it back on. `--test` given to a crate that supplies its own `main`
            # produces a binary with no entry point, and the default is `True`,
            # so a `False` anywhere is always the deliberate answer.
            "use_libtest_harness": (
                crate_attrs.use_libtest_harness and
                getattr(rule_attr, "use_libtest_harness", True)
            ),
        })
        compile_files = with_fields(rule_files, {
            "data": list(crate_attrs.data_files),
        })

    output_hash = api.determine_output_hash(crate.root, label)
    mutation_test_crate = build_mutation_test_crate(
        ctx,
        crate,
        toolchain,
        label,
        api,
        output_hash,
    )
    dep_info, build_info, linkstamps = api.collect_deps(
        deps = mutation_test_crate.deps.to_list(),
        proc_macro_deps = mutation_test_crate.proc_macro_deps.to_list(),
        aliases = mutation_test_crate.aliases,
    )
    cc_toolchain, feature_configuration = api.find_cc_toolchain(ctx)
    runtime_libs = api.runtime_libs(
        ctx,
        cc_toolchain,
        feature_configuration,
        mutation_test_crate.type,
    )

    # `--test` unless the crate opted out of the libtest harness, in which case
    # rules_rust compiles with `--cfg test` instead. Read off `compile_attr`, so
    # the answer comes from the crate under test rather than from this rule --
    # `--test` given to a crate with its own `main` produces a binary with no
    # entry point, and one compiled from a crate whose tests are not `#[test]`
    # runs nothing at all and scores every mutant MISSED.
    rust_flags = list(extra_rust_flags or []) + api.get_rust_test_flags(compile_attr)

    # The crate's own `lint_config`, which reaches us through `LintsInfo`.
    lint_rust_flags, lint_files = lint_flags_and_files(crate_target, api)
    rust_flags = rust_flags + lint_rust_flags

    compile_inputs, out_dir, build_env_files, build_flags_files, linkstamp_outs, ambiguous_libs = api.collect_inputs(
        ctx = ctx,
        file = rule_file,
        files = compile_files,
        linkstamps = linkstamps,
        toolchain = toolchain,
        cc_toolchain = cc_toolchain,
        feature_configuration = feature_configuration,
        crate_info = mutation_test_crate,
        dep_info = dep_info,
        build_info = build_info,
        lint_files = lint_files,
        runtime_libs = runtime_libs,
    )

    rustc_args, rustc_env = api.construct_arguments(
        ctx = ctx,
        attr = compile_attr,
        file = rule_file,
        toolchain = toolchain,
        tool_path = toolchain.rustc.path,
        tool_file = toolchain.rustc,
        cc_toolchain = cc_toolchain,
        feature_configuration = feature_configuration,
        crate_info = mutation_test_crate,
        dep_info = dep_info,
        linkstamp_outs = linkstamp_outs,
        ambiguous_libs = ambiguous_libs,
        # `build_mutation_test_crate` copies `crate.root`, so this is the same
        # hash it named the placeholder output with.
        output_hash = output_hash,
        rust_flags = rust_flags,
        out_dir = out_dir,
        build_env_files = build_env_files,
        build_flags_files = build_flags_files,
        emit = ["link"],
        skip_expanding_rustc_env = True,
        runtime_libs = runtime_libs,
    )

    all_src_files = mutation_test_crate.srcs.to_list()
    if mutation_test_crate.root not in all_src_files:
        all_src_files.append(mutation_test_crate.root)
    src_files = [f for f in all_src_files if f.path.endswith(".rs")]

    sources_file = ctx.actions.declare_file(name + ".sources")
    ctx.actions.write(sources_file, path_list_args(ctx, src_files))
    inputs_file = ctx.actions.declare_file(name + ".inputs")
    ctx.actions.write(
        inputs_file,
        path_list_args(
            ctx,
            depset(all_src_files, transitive = [mutation_test_crate.compile_data]),
        ),
    )

    # Persist rustc environment from canonical argument construction. This
    # includes toolchain defaults and crate-level rustc_env values.
    rustc_env_file = ctx.actions.declare_file(name + ".rustc_env")
    ctx.actions.write(
        output = rustc_env_file,
        content = "\n".join(sorted([
            "{}={}".format(key, value)
            for key, value in rustc_env.items()
        ])),
    )

    # Build-script and crate rustc env files are loaded at runtime by the
    # runner to preserve rustc env parity with standard rules_rust actions.
    rustc_env_files_list = ctx.actions.declare_file(name + ".rustc_env_files")
    ctx.actions.write(rustc_env_files_list, path_list_args(ctx, build_env_files))

    params_file = emit_rustc_params_file(
        ctx,
        name,
        rustc_args.rustc_flags,
        build_flags_files,
        compile_inputs,
        [toolchain.rustc, toolchain.cargo],
        args_writer,
        api,
    )

    return struct(
        crate = crate,
        mutation_test_crate = mutation_test_crate,
        toolchain = toolchain,
        manifest_dir = manifest_dir(crate_target.label, rustc_env),
        params_file = params_file,
        sources_file = sources_file,
        src_files = src_files,
        inputs_file = inputs_file,
        rustc_env_file = rustc_env_file,
        rustc_env_files_list = rustc_env_files_list,
        compile_inputs = compile_inputs,
    )

def node_compile_model(
        ctx,
        rule_attr,
        rule_file,
        rule_files,
        target,
        crate,
        args_writer,
        api,
        name_suffix = ""):
    """Reconstruct the rustc invocation for one dependency node.

    Unlike `compile_model`, this rebuilds the crate *as itself* — an rlib stays
    an rlib — because these nodes sit between the mutated crate and the test
    binary and have to keep their original shape.

    `-Cmetadata`/`-Cextra-filename` must come out identical to the original
    build, since dependents name the artifact by its hashed filename. Those are
    derived from `output_hash`, which rules_rust computes as
    `determine_output_hash(crate_root, label)` and deliberately leaves unset for
    `cdylib`/`staticlib`. We recompute it the same way and then assert the
    resulting basename matches the real artifact, so a naming drift in
    rules_rust surfaces here as an analysis error rather than as a mutant that
    mysteriously fails to link.

    Args:
        ctx (ctx): The aspect context.
        rule_attr (struct): `ctx.rule.attr`.
        rule_file (struct): `ctx.rule.file`.
        rule_files (struct): `ctx.rule.files`.
        target (Target): The node's target.
        crate (CrateInfo): The node's own crate info.
        args_writer (FilesToRunProvider): The params writer executable.
        api (struct): The rules_rust API adapter for this crate.
        name_suffix (str): The plan aspect's `mutated_crate_bucket` parameter,
            which is part of the aspect's identity and therefore has to be part
            of the generated filenames. See the comment on `name` below.

    Returns:
        struct: The generated params file and its compile inputs.
    """
    toolchain = api.find_toolchain(ctx)

    # Two mutation tests whose crates land in different buckets apply two
    # distinct aspects to a shared dependency, but Bazel derives an
    # aspect-declared artifact's path from the target and the aspect *class*,
    # not its parameters. Without a suffix both applications would declare
    # `<dep>.mutation_node.rustc_params` and the build would fail with two
    # actions generating one file.
    name = "{}.mutation_node".format(target.label.name)
    if name_suffix:
        name += "." + name_suffix

    dep_info, build_info, linkstamps = api.collect_deps(
        deps = crate.deps.to_list(),
        proc_macro_deps = crate.proc_macro_deps.to_list(),
        aliases = crate.aliases,
    )
    cc_toolchain, feature_configuration = api.find_cc_toolchain(ctx)
    runtime_libs = api.runtime_libs(
        ctx,
        cc_toolchain,
        feature_configuration,
        crate.type,
    )

    lint_rust_flags, lint_files = lint_flags_and_files(target, api)

    # A `rust_test` node is compiled with `--test` (or `--cfg test`) by
    # rules_rust, and those flags come from the rule's own `rust_flags`, not
    # from anything `construct_arguments` derives. Omitting them here rebuilds
    # the test binary with no libtest harness, so it exits 0 having run nothing
    # and every mutant is scored MISSED.
    rust_flags = lint_rust_flags
    if crate.is_test:
        rust_flags = api.get_rust_test_flags(rule_attr) + rust_flags

    compile_inputs, out_dir, build_env_files, build_flags_files, linkstamp_outs, ambiguous_libs = api.collect_inputs(
        ctx = ctx,
        file = rule_file,
        files = rule_files,
        linkstamps = linkstamps,
        toolchain = toolchain,
        cc_toolchain = cc_toolchain,
        feature_configuration = feature_configuration,
        crate_info = crate,
        dep_info = dep_info,
        build_info = build_info,
        lint_files = lint_files,
        runtime_libs = runtime_libs,
    )

    # rules_rust computes an output hash only for intermediate library
    # artifacts. "Final" artifacts -- `rust_binary`, `rust_test`,
    # `cdylib`, `staticlib` -- get `None`, because their names are either
    # embedded in consumers or user-facing. Passing a hash where upstream
    # passes none would add `-Cmetadata`/`-Cextra-filename` and rename the
    # artifact out from under its dependents.
    output_hash = None
    if crate.type in _HASHED_CRATE_TYPES:
        output_hash = api.determine_output_hash(crate.root, target.label)
        if output_hash not in crate.output.basename:
            fail(
                ("Recomputed output hash {} for {} does not appear in its artifact " +
                 "name {}. rules_rust's naming scheme has changed; the mutation " +
                 "rebuild would produce an artifact dependents cannot find.").format(
                    output_hash,
                    target.label,
                    crate.output.basename,
                ),
            )

    rustc_args, rustc_env = api.construct_arguments(
        ctx = ctx,
        attr = rule_attr,
        file = rule_file,
        toolchain = toolchain,
        tool_path = toolchain.rustc.path,
        tool_file = toolchain.rustc,
        cc_toolchain = cc_toolchain,
        feature_configuration = feature_configuration,
        crate_info = crate,
        dep_info = dep_info,
        linkstamp_outs = linkstamp_outs,
        ambiguous_libs = ambiguous_libs,
        output_hash = output_hash,
        rust_flags = rust_flags,
        out_dir = out_dir,
        build_env_files = build_env_files,
        build_flags_files = build_flags_files,
        emit = ["link"],
        skip_expanding_rustc_env = True,
        runtime_libs = runtime_libs,
    )

    all_src_files = crate.srcs.to_list()
    if crate.root not in all_src_files:
        all_src_files.append(crate.root)

    inputs_file = ctx.actions.declare_file(name + ".inputs")
    ctx.actions.write(
        inputs_file,
        path_list_args(ctx, depset(all_src_files, transitive = [crate.compile_data])),
    )

    rustc_env_file = ctx.actions.declare_file(name + ".rustc_env")
    ctx.actions.write(
        output = rustc_env_file,
        content = "\n".join(sorted([
            "{}={}".format(key, value)
            for key, value in rustc_env.items()
        ])),
    )

    rustc_env_files_list = ctx.actions.declare_file(name + ".rustc_env_files")
    ctx.actions.write(rustc_env_files_list, path_list_args(ctx, build_env_files))

    params_file = emit_rustc_params_file(
        ctx,
        name,
        rustc_args.rustc_flags,
        build_flags_files,
        compile_inputs,
        [toolchain.rustc, toolchain.cargo],
        args_writer,
        api,
    )

    return struct(
        manifest_dir = manifest_dir(target.label, rustc_env),
        params_file = params_file,
        inputs_file = inputs_file,
        rustc_env_file = rustc_env_file,
        rustc_env_files_list = rustc_env_files_list,
        compile_inputs = compile_inputs,
        uses_cc_common_link = uses_cc_common_link(rule_attr, toolchain),
    )
