"""Mutation testing rule for Rust crates.

Generates mutations of a Rust library's source code, compiles each mutant
using the same rustc argument construction pipeline as `rust_test`, and
reports which mutations are caught by the test suite.
"""

# buildifier: disable=bzl-visibility
load("@rules_rust//rust/private:common.bzl", "rust_common")

# buildifier: disable=bzl-visibility
load("@rules_rust//rust/private:rust.bzl", "RUSTC_ATTRS")

# buildifier: disable=bzl-visibility
load(
    "@rules_rust//rust/private:rustc.bzl",
    "collect_deps",
    "collect_inputs",
    "construct_arguments",
)

# buildifier: disable=bzl-visibility
load(
    "@rules_rust//rust/private:utils.bzl",
    "determine_output_hash",
    "find_cc_toolchain",
    "find_toolchain",
)

# The runner uses this token in the params file and replaces it with the
# crate-root path inside the per-mutant temp directory.
_CRATE_ROOT_PLACEHOLDER = "__MUTATION_CRATE_ROOT__"

# Mutation outcomes accepted by the `fail_on` attribute. These match
# cargo-mutants' `SummaryOutcome` variants; keep in sync with `FAIL_ON_KEYS`
# in runner.rs.
_FAIL_ON_VALUES = [
    "missed",
    "timeout",
    "unviable",
    "failure",
    "caught",
    "success",
]

def _rlocationpath(file, workspace_name):
    if file.short_path.startswith("../"):
        return file.short_path[len("../"):]
    return "{}/{}".format(workspace_name, file.short_path)

def _dedupe_files(files):
    seen = {}
    unique_files = []
    for f in files:
        key = f.short_path
        if key in seen:
            continue
        seen[key] = True
        unique_files.append(f)
    return unique_files

def _collect_root_prefixes(files):
    """Collect root prefixes that should be stripped from generated rustc args.

    `construct_arguments` emits file paths rooted at Bazel execroot locations.
    The mutation runner executes from runfiles, so those prefixes must be
    removed to recover runfiles-relative paths (`short_path` style).
    """
    seen = {}
    prefixes = []
    for f in files:
        root = f.root.path
        if root in seen:
            continue
        seen[root] = True
        prefixes.append(root)
    return prefixes

def _resolve_crate_under_test(ctx):
    """Resolve CrateInfo from a `rust_library` or wrapped test crate target."""
    if rust_common.crate_info in ctx.attr.crate:
        return ctx.attr.crate[rust_common.crate_info]
    if rust_common.test_crate_info in ctx.attr.crate:
        return ctx.attr.crate[rust_common.test_crate_info].crate
    fail("Target {} does not provide CrateInfo".format(ctx.attr.crate.label))

def _build_mutation_test_crate(ctx, crate, toolchain):
    """Create a test-mode CrateInfo used only for canonical arg generation.

    This mirrors the crate-level `rust_test(crate = ...)` shape closely enough
    for `collect_inputs + construct_arguments` to produce the same rustc
    compilation model while still allowing the runtime runner to substitute
    the crate root and binary output per mutant.
    """
    output_hash = determine_output_hash(crate.root, ctx.label)
    placeholder_output = ctx.actions.declare_file(
        "mutation-{hash}/{name}{ext}".format(
            hash = output_hash,
            name = ctx.label.name,
            ext = toolchain.binary_ext,
        ),
    )

    # `collect_inputs` may thread this output through transitive input sets.
    # Materialize a file so Bazel never sees an unresolved declared artifact.
    ctx.actions.write(placeholder_output, "")

    return rust_common.create_crate_info(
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
        owner = ctx.label,
        cfgs = getattr(crate, "cfgs", []),
    )

def _emit_rustc_params_file(ctx, rustc_flags, build_flags_files, compile_inputs, strip_prefixes):
    """Materialize canonical rustc flags into a runtime-ready params file.

    The writer action expands Bazel-generated parameter files and appends
    build-script rustc flag files (`--arg-file` inputs in process_wrapper mode),
    then normalizes paths to runfiles-relative form.
    """
    params_file = ctx.actions.declare_file(ctx.label.name + ".rustc_params")

    writer_args = ctx.actions.args()
    writer_args.add("--output={}".format(params_file.path))
    writer_args.add("--crate-root-placeholder={}".format(_CRATE_ROOT_PLACEHOLDER))
    writer_args.add_all(strip_prefixes, format_each = "--strip-prefix=%s")
    writer_args.add_all(build_flags_files, format_each = "--build-flags-file=%s")
    writer_args.add("--")

    writer_inputs = depset(transitive = [compile_inputs, build_flags_files])
    ctx.actions.run(
        executable = ctx.executable._mutation_args_writer,
        inputs = writer_inputs,
        outputs = [params_file],
        arguments = [writer_args, rustc_flags],
        mnemonic = "RustMutationWriteParams",
        progress_message = "Generating mutation rustc params for %{label}",
        toolchain = "@rules_rust//rust:toolchain_type",
    )

    return params_file

def _rust_mutation_test_impl(ctx):
    """Implementation of the rust_mutation_test rule."""
    toolchain = find_toolchain(ctx)
    crate = _resolve_crate_under_test(ctx)

    # Build a test-mode crate model and feed it through the same argument
    # constructors used by core rules_rust compile actions.
    mutation_test_crate = _build_mutation_test_crate(ctx, crate, toolchain)
    dep_info, build_info, linkstamps = collect_deps(
        deps = mutation_test_crate.deps.to_list(),
        proc_macro_deps = mutation_test_crate.proc_macro_deps.to_list(),
        aliases = mutation_test_crate.aliases,
    )
    cc_toolchain, feature_configuration = find_cc_toolchain(ctx)

    compile_inputs, out_dir, build_env_files, build_flags_files, linkstamp_outs, ambiguous_libs = collect_inputs(
        ctx = ctx,
        file = ctx.file,
        files = ctx.files,
        linkstamps = linkstamps,
        toolchain = toolchain,
        cc_toolchain = cc_toolchain,
        feature_configuration = feature_configuration,
        crate_info = mutation_test_crate,
        dep_info = dep_info,
        build_info = build_info,
        lint_files = [],
    )

    rustc_args, rustc_env = construct_arguments(
        ctx = ctx,
        attr = ctx.attr,
        file = ctx.file,
        toolchain = toolchain,
        tool_path = toolchain.rustc.path,
        cc_toolchain = cc_toolchain,
        feature_configuration = feature_configuration,
        crate_info = mutation_test_crate,
        dep_info = dep_info,
        linkstamp_outs = linkstamp_outs,
        ambiguous_libs = ambiguous_libs,
        output_hash = determine_output_hash(mutation_test_crate.root, ctx.label),
        rust_flags = ["--test"],
        out_dir = out_dir,
        build_env_files = build_env_files,
        build_flags_files = build_flags_files,
        emit = ["link"],
        skip_expanding_rustc_env = True,
    )

    # Collect mutation source files and compile-time inputs.
    all_src_files = mutation_test_crate.srcs.to_list()
    if mutation_test_crate.root not in all_src_files:
        all_src_files.append(mutation_test_crate.root)
    src_files = [f for f in all_src_files if f.path.endswith(".rs")]
    input_files = _dedupe_files(all_src_files + mutation_test_crate.compile_data.to_list())

    sources_file = ctx.actions.declare_file(ctx.label.name + ".sources")
    ctx.actions.write(
        output = sources_file,
        content = "\n".join([f.short_path for f in src_files]),
    )
    inputs_file = ctx.actions.declare_file(ctx.label.name + ".inputs")
    ctx.actions.write(
        output = inputs_file,
        content = "\n".join([f.short_path for f in input_files]),
    )

    # Persist rustc environment from canonical argument construction. This
    # includes toolchain defaults and crate-level rustc_env values.
    rustc_env_file = ctx.actions.declare_file(ctx.label.name + ".rustc_env")
    rustc_env_entries = sorted([
        "{}={}".format(key, value)
        for key, value in rustc_env.items()
    ])
    ctx.actions.write(
        output = rustc_env_file,
        content = "\n".join(rustc_env_entries),
    )

    # Build-script and crate rustc env files are loaded at runtime by the
    # runner to preserve rustc env parity with standard rules_rust actions.
    rustc_env_files_list = ctx.actions.declare_file(ctx.label.name + ".rustc_env_files")
    ctx.actions.write(
        output = rustc_env_files_list,
        content = "\n".join([f.short_path for f in build_env_files]),
    )

    compile_inputs_list = compile_inputs.to_list()
    strip_prefixes = _collect_root_prefixes(
        compile_inputs_list + [
            toolchain.rustc,
            toolchain.cargo,
        ],
    )
    params_file = _emit_rustc_params_file(
        ctx,
        rustc_args.rustc_flags,
        build_flags_files,
        compile_inputs,
        strip_prefixes,
    )

    # Write the runner args to a param file instead of generating a shell script.
    cargo_mutants_tool = ctx.executable._cargo_mutants
    args_file = ctx.actions.declare_file(ctx.label.name + ".mutation_args")
    args_content = ctx.actions.args()

    # The runner reads this file one argument per line. The default "shell"
    # format would quote any value containing shell metacharacters, so a regex
    # like `replace \+ with` would arrive wrapped in literal single quotes and
    # silently match nothing.
    args_content.set_param_file_format("multiline")
    args_content.add("--rustc", toolchain.rustc.short_path)
    args_content.add("--cargo", toolchain.cargo.short_path)
    args_content.add("--cargo-mutants", cargo_mutants_tool.short_path)
    args_content.add("--params", params_file.short_path)
    args_content.add("--crate-root", mutation_test_crate.root.short_path)
    args_content.add("--sources-file", sources_file.short_path)
    args_content.add("--inputs-file", inputs_file.short_path)
    args_content.add("--rustc-env-file", rustc_env_file.short_path)
    args_content.add("--rustc-env-files-list", rustc_env_files_list.short_path)
    if ctx.file.mutants_config:
        args_content.add("--mutants-config", ctx.file.mutants_config.short_path)
    for pattern in ctx.attr.exclude_re:
        args_content.add("--exclude-re", pattern)
    for pattern in ctx.attr.examine_re:
        args_content.add("--examine-re", pattern)
    for name in ctx.attr.skip_calls:
        args_content.add("--skip-calls", name)
    if ctx.attr.skip_calls_defaults != "auto":
        args_content.add("--skip-calls-defaults", ctx.attr.skip_calls_defaults)
    for value in ctx.attr.error_values:
        args_content.add("--error-value", value)
    for pattern in ctx.attr.file:
        args_content.add("--file-glob", pattern)
    for pattern in ctx.attr.exclude:
        args_content.add("--exclude-glob", pattern)
    for outcome in ctx.attr.fail_on:
        if outcome not in _FAIL_ON_VALUES:
            fail("Invalid `fail_on` value {} on {}; expected one of {}".format(
                repr(outcome),
                ctx.label,
                ", ".join([repr(value) for value in _FAIL_ON_VALUES]),
            ))
        args_content.add("--fail-on", outcome)
    if ctx.attr.allow_survivors:
        args_content.add("--allow-survivors")
    if ctx.attr.test_timeout_secs >= 0:
        args_content.add("--test-timeout-secs", str(ctx.attr.test_timeout_secs))
    if ctx.attr.build_timeout_secs >= 0:
        args_content.add("--build-timeout-secs", str(ctx.attr.build_timeout_secs))
    args_content.add("--minimum-test-timeout-secs", str(ctx.attr.minimum_test_timeout_secs))
    args_content.add("--timeout-multiplier", ctx.attr.timeout_multiplier)
    ctx.actions.write(args_file, args_content)

    runner = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.symlink(output = runner, target_file = ctx.executable._mutation_runner)

    # Collect all files needed at test time.
    runfiles_files = _dedupe_files(
        [
            args_file,
            params_file,
            sources_file,
            inputs_file,
            rustc_env_file,
            rustc_env_files_list,
            toolchain.rustc,
            toolchain.cargo,
            cargo_mutants_tool,
        ] + compile_inputs_list + ([ctx.file.mutants_config] if ctx.file.mutants_config else []),
    )

    runfiles = ctx.runfiles(files = runfiles_files)
    runfiles = runfiles.merge(ctx.attr._mutation_runner[DefaultInfo].default_runfiles)
    runfiles = runfiles.merge(ctx.attr._cargo_mutants[DefaultInfo].default_runfiles)
    crate_default_info = ctx.attr.crate[DefaultInfo]
    if crate_default_info.default_runfiles:
        runfiles = runfiles.merge(crate_default_info.default_runfiles)
    if crate_default_info.data_runfiles:
        runfiles = runfiles.merge(crate_default_info.data_runfiles)

    return [
        DefaultInfo(
            executable = runner,
            runfiles = runfiles,
        ),
        RunEnvironmentInfo(environment = {
            "RUST_MUTATION_TEST_ARGS_FILE": _rlocationpath(args_file, ctx.workspace_name),
        }),
    ]

rust_mutation_test = rule(
    implementation = _rust_mutation_test_impl,
    doc = """\
Mutation testing for a Rust library crate.

`rust_mutation_test`:

1. Enumerates source-level mutants with `cargo-mutants`.
2. Builds rustc params from rules_rust's canonical argument construction
   pipeline (`collect_inputs + construct_arguments`).
3. Runs baseline and per-mutant compile+test cycles against inline `#[cfg(test)]`
   tests from the crate.
4. Scores each mutant with cargo-mutants' taxonomy: `CAUGHT`, `MISSED`,
   `UNVIABLE` (did not compile, and excluded from the score), `TIMEOUT`,
   `SUCCESS` or `FAILURE`.
5. Fails the Bazel target when any outcome named in `fail_on` occurred.
6. Succeeds and prints `No mutations generated.` when enumeration yields zero
   mutants.

Every run prints `MUTANTS_EXIT_CODE`, the exit code cargo-mutants itself would
have returned, since Bazel can only report pass/fail.

Mutation enumeration mode:

- Uses `cargo mutants --list --json --diff --Zmutate-file ...`.

Example:
```python
load("@rules_rust_mutants//:defs.bzl", "rust_mutation_test")

rust_library(
    name = "my_lib",
    srcs = ["lib.rs"],
)

rust_mutation_test(
    name = "my_lib_mutation_test",
    crate = ":my_lib",
)
```

Run with: `bazel test //:my_lib_mutation_test --test_output=all`
""",
    attrs = {
        "allow_survivors": attr.bool(
            default = False,
            doc = "Deprecated: use `fail_on` instead. If True, removes `\"missed\"` from " +
                  "`fail_on`, so surviving mutants are reported but do not fail the test. " +
                  "Starlark cannot distinguish an unset `fail_on` from one set to its " +
                  "default, so when both are given `allow_survivors` wins.",
        ),
        "crate": attr.label(
            mandatory = True,
            doc = "The `rust_library` crate to mutation-test. " +
                  "The crate's inline `#[cfg(test)]` tests are compiled " +
                  "and run against each mutation.",
        ),
        "error_values": attr.string_list(
            doc = "Extra error values to return from functions returning `Result`, e.g. " +
                  "`[\"::anyhow::anyhow!(\\\"mutated\\\")\"]`. Forwarded as " +
                  "`cargo mutants --error <value>`. Without this, cargo-mutants only " +
                  "generates `Ok(..)` replacements, so error paths go untested.",
        ),
        "examine_re": attr.string_list(
            doc = "Regular expression patterns selecting which mutants to run; anything " +
                  "not matching is skipped. Forwarded as `cargo mutants --re <pattern>`. " +
                  "The same basename caveat as `exclude_re` applies.",
        ),
        "exclude": attr.string_list(
            doc = "Globs for source files to skip. A glob containing `/` matches the whole " +
                  "workspace-relative path; one without matches a filename, or a directory " +
                  "and its contents, anywhere. Applied before `file`. " +
                  "\n\n" +
                  "Unlike `exclude_re`, this matches real workspace-relative paths, because " +
                  "it is applied here rather than inside cargo-mutants. It is also faster: " +
                  "an excluded file never gets a cargo-mutants subprocess at all.",
        ),
        "exclude_re": attr.string_list(
            doc = "Regular expression patterns to exclude mutants. " +
                  "Each pattern is forwarded as `cargo mutants --exclude-re <pattern>`. " +
                  "Note that cargo-mutants matches these against a mutant name whose path " +
                  "is a bare basename (`lib.rs:2:5: ...`), because `--Zmutate-file` roots " +
                  "the tree at the mutated file's own directory. A pattern anchored on a " +
                  "workspace-relative path can therefore never match.",
        ),
        "fail_on": attr.string_list(
            default = ["missed", "timeout"],
            doc = "Mutation outcomes that make this target fail. Accepted values are " +
                  "`missed`, `timeout`, `unviable`, `failure`, `caught` and `success`, " +
                  "matching cargo-mutants' outcome taxonomy. The default fails on " +
                  "surviving mutants and on timeouts, and tolerates mutants that do not " +
                  "compile (`unviable`), since those say nothing about test quality.",
        ),
        "build_timeout_secs": attr.int(
            default = -1,
            doc = "Seconds before a mutant's compile is killed. `-1` (the default) means " +
                  "no build timeout, matching cargo-mutants: build times vary too much " +
                  "between machines to scale safely from a single measurement.",
        ),
        "minimum_test_timeout_secs": attr.int(
            default = 20,
            doc = "Floor for the derived test timeout, in seconds. Without it, a fast test " +
                  "suite would produce a timeout so short that every mutant flakes.",
        ),
        "file": attr.string_list(
            doc = "Globs for source files to mutate; with none, every source is mutated. " +
                  "A glob containing `/` matches the whole workspace-relative path; one " +
                  "without matches a filename, or a directory and its contents, anywhere. " +
                  "Matched before `exclude`.",
        ),
        "mutants_config": attr.label(
            allow_single_file = [".toml"],
            doc = "Optional cargo-mutants configuration file. " +
                  "It is forwarded as `cargo mutants --config <path>`. " +
                  "If all mutants are filtered out, the target succeeds and reports no mutants.",
        ),
        "skip_calls": attr.string_list(
            doc = "Function and method names whose calls should not be mutated. Forwarded " +
                  "as `cargo mutants --skip-calls <name>`. Matches the final path " +
                  "component only, ignoring type parameters.",
        ),
        "skip_calls_defaults": attr.string(
            default = "auto",
            values = [
                "auto",
                "true",
                "false",
            ],
            doc = "Whether to also skip cargo-mutants' built-in `skip_calls` list " +
                  "(currently `with_capacity`). `auto` (the default) leaves the decision " +
                  "to cargo-mutants. A string rather than a bool because the flag is " +
                  "tri-state upstream and Starlark bools cannot express \"unset\".",
        ),
        "rustc_flags": attr.string_list(
            doc = "Additional flags passed through to rustc when compiling the baseline and mutant test binaries.",
        ),
        "test_timeout_secs": attr.int(
            default = -1,
            doc = "Seconds before a mutant's tests are killed. `-1` (the default) derives " +
                  "the timeout from the baseline: " +
                  "`max(minimum_test_timeout_secs, ceil(baseline * timeout_multiplier))`. " +
                  "The whole process group is killed, so a mutant that spawns children " +
                  "cannot leak them.",
        ),
        "timeout_multiplier": attr.string(
            default = "5.0",
            doc = "Multiplier applied to the baseline test duration to derive the mutant " +
                  "test timeout. A string because Starlark has no float attribute type.",
        ),
        "_cargo_mutants": attr.label(
            default = Label("//private:cargo_mutants"),
            executable = True,
            cfg = "exec",
            allow_files = True,
        ),
        "_mutation_args_writer": attr.label(
            default = Label("//private:mutation_args_writer"),
            executable = True,
            cfg = "exec",
        ),
        "_mutation_runner": attr.label(
            default = Label("//private:runner"),
            executable = True,
            cfg = "exec",
        ),
    } | RUSTC_ATTRS,
    test = True,
    executable = True,
    fragments = ["cpp"],
    toolchains = [
        str(Label("@rules_rust//rust:toolchain_type")),
        config_common.toolchain_type("@bazel_tools//tools/cpp:toolchain_type", mandatory = False),
    ],
)
