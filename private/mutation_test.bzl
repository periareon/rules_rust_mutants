"""Mutation testing rule for Rust crates.

Generates mutations of a Rust library's source code, compiles each mutant
using the same rustc argument construction pipeline as `rust_test`, and
reports which mutations are caught by the test suite.

The compile-model construction lives in `mutation_compile.bzl`, shared with the
aspect that walks the dependency graph.

Nothing here names a ruleset. The rule, the aspect it applies and the macro
wrapping it are all built by factories that take an API adapter, and the two
adapters are instantiated in `mutation_test_rules_rust.bzl` and
`mutation_test_rules_rs.bzl`. That is what keeps `@rules_rs_rules_rust` out of a
stock-`rules_rust` consumer's dependency graph: loading one leaf never loads the
other's adapter.
"""

load(
    ":mutation_compile.bzl",
    "compile_model",
    "rlocation_path",
    "source_map_args",
    "stripped_path",
)
load(
    ":mutation_plan_aspect.bzl",
    "MUTATED_CRATE_BUCKETS",
    "MutationCompilePlanInfo",
    "MutationCrateAttrsInfo",
    "compute_rebuild_set",
    "crate_attrs_aspect",
    "mutated_crate_bucket",
)

# Values accepted by the `fail_on` attribute. The first six match
# cargo-mutants' `SummaryOutcome` variants; `not_run` is ours, since a mutant
# the Bazel deadline cut off was never evaluated and so has no outcome. Keep in
# sync with `FAIL_ON_KEYS` in runner.rs.
_FAIL_ON_VALUES = [
    "missed",
    "timeout",
    "unviable",
    "failure",
    "caught",
    "success",
    "not_run",
]

# How the runner finds its argument file. Reserved: `env` may not set it.
_ARGS_FILE_ENV = "RUST_MUTATION_TEST_ARGS_FILE"

def _plan_nodes(ctx):
    """All compile nodes reachable from `crate` and `test_targets`, postorder."""
    transitive = []
    for target in [ctx.attr.crate] + ctx.attr.test_targets:
        if MutationCompilePlanInfo in target:
            transitive.append(target[MutationCompilePlanInfo].nodes)
    return depset(transitive = transitive, order = "postorder").to_list()

def _test_target_label(target):
    """The label spelling Bazel would put in `TEST_TARGET`.

    `str(label)` yields the canonical `@@//pkg:name` in the main repository;
    Bazel's own `TEST_TARGET` is `//pkg:name`. rules_itest's `svcinit` only
    checks that the variable is non-empty, but a wrapper that parses it would
    be confused by the extra sigil.

    Only the main repository is handled. A target in an external repository
    keeps its canonical `@@repo+//pkg:name`, where Bazel would write the
    apparent `@repo//pkg:name`; there is no mapping from one to the other in
    Starlark. A wrapper that both lives in another repository and parses this
    variable would see a spelling it does not expect. Nothing in reach does, and
    the alternative -- guessing at the apparent name -- would be wrong in a way
    that is harder to notice.

    Args:
        target (Target): A `test_targets` entry.

    Returns:
        str: The label as `TEST_TARGET` should spell it.
    """
    label = str(target.label)
    if label.startswith("@@//"):
        return label[len("@@"):]
    return label

def _run_entry(ctx, target):
    """One `test_targets` entry, with everything needed to execute it."""
    executable = target[DefaultInfo].files_to_run.executable
    if not executable:
        fail("`test_targets` entry {} on {} has no executable.".format(
            target.label,
            ctx.label,
        ))

    environment = {}
    inherited_environment = []
    if RunEnvironmentInfo in target:
        run_env = target[RunEnvironmentInfo]
        environment = dict(run_env.environment)
        inherited_environment = list(run_env.inherited_environment)

    return struct(
        label = str(target.label),
        test_target = _test_target_label(target),
        # Cwd-relative, matching every other path in the plan, so the runner
        # can tell whether this executable is itself one of the rebuilt nodes.
        executable_path = stripped_path(executable),
        # Where the staged runfiles tree holds it, which is what actually gets
        # executed: the tree is where rebuilt artifacts are substituted in.
        executable_rlocation_path = rlocation_path(executable, ctx.workspace_name),
        env = environment,
        inherited_env = inherited_environment,
    )

# Crate types the runner cannot rebuild correctly.
#
# A dependent names these through `-Lnative=<dir>` and `-lstatic=<name>` rather
# than `--extern=<name>=<path>`, and the runner substitutes only the latter. The
# rebuilt artifact would therefore never be linked, the mutation would never
# reach the test, and every mutant would be reported MISSED -- a false negative
# that looks exactly like a genuine test gap.
_UNSUPPORTED_REBUILD_CRATE_TYPES = [
    "cdylib",
    "staticlib",
]

def _check_rebuild_set_is_supported(ctx, rebuild_order):
    """Refuse plans the runner would execute incorrectly.

    Every failure here would otherwise show up as mutants scored MISSED, which
    is indistinguishable from a real result.
    """
    for node in rebuild_order:
        if node.crate_type in _UNSUPPORTED_REBUILD_CRATE_TYPES:
            fail(
                ("{} has to rebuild {}, which is a `{}`. Dependents name those " +
                 "through `-Lnative=`/`-lstatic=` rather than `--extern=`, which " +
                 "this rule does not substitute, so the rebuilt artifact would " +
                 "never be linked and every mutant would be reported MISSED. " +
                 "Point `test_targets` at something that does not link {} " +
                 "statically.").format(
                    ctx.label,
                    node.label,
                    node.crate_type,
                    node.label,
                ),
            )
        if node.uses_cc_common_link:
            fail(
                ("{} has to rebuild {}, which rules_rust links with " +
                 "`cc_common.link` (`experimental_use_cc_common_link`). That mode " +
                 "compiles with `--emit=obj` and links through the C++ toolchain; " +
                 "this rule links with rustc, so the rebuild would not reproduce " +
                 "the original artifact.").format(ctx.label, node.label),
            )

def _check_rebuilt_artifacts_have_distinct_destinations(ctx, rebuild_order):
    """Every rebuilt artifact needs a runfiles path of its own.

    The runner substitutes a rebuilt node by writing a symlink at the node's
    `output_rlocation_path`. Two nodes claiming the same path would leave one
    symlink for two artifacts, so whichever the runner wrote last would be
    linked into both consumers and one crate's mutation would silently never
    reach the test.

    Scoped to the rebuild set, and deliberately not to the whole graph. Node
    identity is the *configured* output path, so a crate reachable in both the
    exec and target configurations is always two nodes sharing one runfiles
    path. That is the ordinary shape of a proc-macro whose dependencies the
    mutated crate also uses -- `serde_derive` and `serde` over the same
    `unicode-ident`, say -- and it is harmless: only the target-configuration
    copy is reverse-reachable from the mutated crate, the exec-configuration
    one is consumed exactly as Bazel built it, and its artifact is not staged
    at all, because a proc-macro reaches its consumers as a self-contained
    `.so` rather than through its own rlibs. Rejecting the whole graph turned
    every crate with a proc-macro dependency into an analysis error.

    What is left is the case where *both* copies are rebuilt. Nothing in the
    tree produces it any more: node identity is the configured output path, so
    the exec-configuration copy of the mutated crate is a different node with a
    different key, and `compute_rebuild_set` follows edges from the mutated node
    only. It used to happen, because the rebuild set also claimed any node
    sharing a source file with the mutated crate, which the exec copy always
    does. This stays as insurance rather than as a live guard: two rebuilds
    with one destination would have the second silently overwrite the first, so
    one copy would be linked against an artifact it did not ask for, which is
    not a failure any downstream check would notice.

    `output_path` -- the key the rebuild directory and `--extern=` matching use
    -- is the same file's path under a different prefix, so checking the
    runfiles destination covers it too.
    """
    seen = {}
    for node in rebuild_order:
        previous = seen.get(node.output_rlocation_path)
        if previous and previous != node.key:
            fail(
                ("{} has to rebuild two copies of the same crate -- {} and {} -- " +
                 "which are built in different configurations but share the one " +
                 "runfiles path {}. The second substitution would overwrite the " +
                 "first, so one copy would be linked against an artifact it did " +
                 "not ask for. This means the mutated crate is also compiled for " +
                 "the exec platform, usually as a dependency of a proc-macro the " +
                 "build runs. Mutate a crate the exec platform does not build, " +
                 "or split the part the proc-macro needs into a crate of its " +
                 "own.").format(
                    ctx.label,
                    previous,
                    node.key,
                    node.output_rlocation_path,
                ),
            )
        seen[node.output_rlocation_path] = node.key

def _check_every_rebuilt_node_was_modeled(ctx, rebuild_order):
    """The rebuild set must be a subset of what the aspect modelled.

    The aspect skips building a compile model for any node it judged unreachable
    from the mutated crate, following dependency edges only. `compute_rebuild_set`
    additionally claims nodes that merely *share a source file* with the mutated
    crate. Every such node reached here so far also has a dependency edge -- that
    is what `rust_test(crate = ":lib")` is -- but the two rules are not the same
    rule, and a node the aspect skipped has no params file for the runner to
    rebuild it from.

    Rather than emit a plan naming a node that cannot be rebuilt, which the
    runner would discover as a missing file mid-campaign, say so here.
    """
    for node in rebuild_order:
        if node.modeled:
            continue
        fail(
            ("{target} has to rebuild {node}, but no compile model was built " +
             "for it: the plan aspect judged it unreachable from {crate} by " +
             "dependency edges, while the rebuild set claims it. That happens " +
             "when a target recompiles the mutated crate's sources without " +
             "depending on it through `crate`, `deps` or `proc_macro_deps`, or " +
             "when the mutated crate is reached only through an attribute the " +
             "aspect does not follow. Please report this with the two targets " +
             "named above.").format(
                target = ctx.label,
                node = node.label,
                crate = ctx.attr.crate.label,
            ),
        )

def _check_test_targets_reach_the_crate(ctx, rebuild_order):
    """Every listed target must be affected by the mutation.

    A target that neither depends on the crate nor recompiles its sources
    cannot observe anything the mutation changes, so it would report every
    mutant MISSED while looking like a working configuration.
    """
    rebuild_keys = {node.key: True for node in rebuild_order}
    for target in ctx.attr.test_targets:
        if MutationCompilePlanInfo not in target:
            fail("`test_targets` entry {} on {} was not visited by the plan aspect.".format(
                target.label,
                ctx.label,
            ))
        plan = target[MutationCompilePlanInfo]
        if plan.node:
            # The rebuild set is closed upwards -- a node joins it as soon as
            # any direct dependency has -- so a Rust target is affected exactly
            # when its own node is in the set. No closure walk needed.
            reachable = plan.node.key in rebuild_keys
        else:
            # A wrapper provides no crate of its own; the test binary it drives
            # is somewhere on the other side of it.
            #
            # Deliberately not the aspect's `reaches_mutated`, which answers the
            # same question much more cheaply: that flag is a hash-bucket
            # over-approximation, and here an over-approximation would let a
            # genuinely unreachable target through -- exactly the
            # misconfiguration this check exists to catch. Only wrappers pay for
            # the flattening, and only one per listed target.
            reachable = False
            for node in plan.nodes.to_list():
                if node.key in rebuild_keys:
                    reachable = True
                    break
        if not reachable:
            fail(
                ("`test_targets` entry {} on {} does not transitively depend on {} " +
                 "and does not recompile its sources, so nothing the mutation " +
                 "changes can reach it. Every mutant would be reported MISSED.").format(
                    target.label,
                    ctx.label,
                    ctx.attr.crate.label,
                ),
            )

def _check_baseline_is_not_narrowed(ctx):
    """A checked-in baseline needs a run that evaluates every mutant.

    `expected_survivors` fails when a listed mutant no longer survives, which is
    what stops the file rotting into a list of excuses. That check reads a
    mutant's *absence* from this run's survivors -- so a run that only ever
    evaluates part of the mutant set reports every unevaluated entry as fixed.

    Sharding is the same hazard, but it arrives through the environment and is
    handled in the runner, which drops that half of the check and says so.
    `in_diff` is a rule attribute and can be rejected outright, which is better:
    the two attributes want opposite things. `in_diff` scopes a run to one
    change; a baseline is a statement about the whole crate.
    """
    if ctx.file.expected_survivors and ctx.file.in_diff:
        fail(
            ("{} sets both `expected_survivors` and `in_diff`. A diff-scoped run only " +
             "evaluates the mutants the diff touches, so every other entry in the " +
             "baseline would be reported as no longer surviving, and " +
             "`bazel run {}.update` would rewrite the file down to just those mutants. " +
             "Use `in_diff` on a pull-request target and keep the baseline on a target " +
             "that runs everything.").format(ctx.label, ctx.label),
        )

def _check_toolchain_can_run_what_it_builds(ctx, toolchain):
    """The runner executes what it compiles, so the triples have to match."""
    exec_triple = toolchain.exec_triple.str
    target_triple = toolchain.target_triple.str if toolchain.target_triple else exec_triple
    if exec_triple != target_triple:
        fail(
            ("{} builds for {} but runs on {}. Mutation testing compiles a binary " +
             "and then executes it in the same process tree, so a cross-compiled " +
             "target cannot be mutation-tested here.").format(
                ctx.label,
                target_triple,
                exec_triple,
            ),
        )

def _emit_plan(ctx, model):
    """Serialize the rebuild plan the runner follows.

    Every node it names is recompiled per mutant, in the order given, and every
    `runs` entry is then executed against a runfiles tree with the rebuilt
    artifacts substituted in.

    Returns:
        tuple: the plan file, and the nodes it rebuilds. Only those nodes'
        artifacts have to reach runfiles, which is why the caller gets them
        back rather than reading a provider-wide depset.
    """
    nodes = _plan_nodes(ctx)

    # Identity is the configured output path, so a proc-macro appearing in both
    # the exec and target configurations stays two distinct nodes. This must be
    # the same expression `_node_key` uses in the aspect.
    mutated_key = model.crate.output.path

    # A membership scan rather than a `{node.key: node}` dict: nothing else
    # needs the mapping, and building one over the whole reachable graph to ask
    # a single question is the graph-sized cost this rule keeps trying to avoid.
    mutated_is_reachable = False
    for node in nodes:
        if node.key == mutated_key:
            mutated_is_reachable = True
            break

    rebuild_order = compute_rebuild_set(nodes, mutated_key) if mutated_is_reachable else []
    _check_every_rebuilt_node_was_modeled(ctx, rebuild_order)
    _check_rebuilt_artifacts_have_distinct_destinations(ctx, rebuild_order)

    # Each directory holding a replaced artifact needs an overlay: a complete
    # symlink mirror of the original with the rebuilt artifacts substituted in.
    # `-Ldependency=<dir>` is then pointed at the overlay rather than having the
    # overlay prepended, because two copies of the same crate on the search
    # path make rustc fail with "multiple candidate rlibs found".
    overlay_dirs = {}
    for node in rebuild_order:
        overlay_dirs[node.output_dir] = True

    if ctx.attr.test_targets:
        _check_rebuild_set_is_supported(ctx, rebuild_order)
        _check_test_targets_reach_the_crate(ctx, rebuild_order)

    plan = struct(
        mutated_key = mutated_key,
        rebuild_order = [
            struct(
                key = node.key,
                label = node.label,
                crate_name = node.crate_name,
                crate_type = node.crate_type,
                is_test = node.is_test,
                output_path = node.output_path,
                output_basename = node.output_basename,
                output_dir = node.output_dir,
                output_rlocation_path = node.output_rlocation_path,
                crate_root_path = node.crate_root_path,
                manifest_dir = node.manifest_dir,
                direct_dep_keys = node.direct_dep_keys,
                params_path = node.params_path,
                inputs_path = node.inputs_path,
                rustc_env_path = node.rustc_env_path,
                rustc_env_files_path = node.rustc_env_files_path,
            )
            for node in rebuild_order
        ],
        overlay_dirs = sorted(overlay_dirs.keys()),
        runs = [
            _run_entry(ctx, target)
            for target in ctx.attr.test_targets
        ],
    )

    plan_file = ctx.actions.declare_file(ctx.label.name + ".plan.json")
    ctx.actions.write(plan_file, json.encode_indent(plan, indent = "  "))
    return plan_file, rebuild_order

def _check_crate_is_visible_to_this_entry_point(ctx, crate_plan, api):
    """Reject a crate whose `CrateInfo` this adapter cannot see.

    Provider identity includes the repository that defines it, so a crate built
    by the *other* ruleset provides a `CrateInfo` this one does not recognise --
    the aspect sees no crate at all and leaves `node` unset. That is what
    loading the wrong entry point looks like, and it is the whole of the
    difference between the two, so the message says which to load instead.

    `mutation_compile.bzl`'s "does not provide CrateInfo" is the backstop for
    everything else that reaches it; this fires first and says something useful.
    """
    if crate_plan.node != None:
        return
    fail(
        ("{crate} (a `{kind}`) provides no CrateInfo this entry point can see.\n" +
         "\n" +
         "{this} builds the {ruleset} flavour of `rust_mutation_test`, and " +
         "Starlark provider identity includes the repository that defines it, " +
         "so a crate built by {other_ruleset}'s rules is invisible to it.\n" +
         "\n" +
         "If {crate} is a {other_ruleset} target, load `rust_mutation_test` " +
         "from {other} instead. If it is not a Rust crate at all, point " +
         "`crate` at one.").format(
            crate = ctx.attr.crate.label,
            kind = crate_plan.kind,
            this = api.entry_point,
            ruleset = api.name,
            other_ruleset = api.other_ruleset,
            other = api.other_entry_point,
        ),
    )

def _check_fail_on_values(ctx):
    """`fail_on` cannot use `values`: it is a list, and Bazel checks per-list."""
    for outcome in ctx.attr.fail_on:
        if outcome not in _FAIL_ON_VALUES:
            fail("Invalid `fail_on` value {} on {}; expected one of {}".format(
                repr(outcome),
                ctx.label,
                ", ".join([repr(value) for value in _FAIL_ON_VALUES]),
            ))

def _check_crate_is_not_an_alias(ctx):
    """Reject `crate = ":some_alias"`.

    `mutated_crate` is written by the macro from the label the caller spelled,
    but Bazel resolves an alias before applying an aspect, so the aspect sees --
    and the plan names -- the *resolved* target. The two never match, nothing in
    the graph is marked as reaching the mutated crate, and the plan comes out
    with no modelled nodes at all.

    This is the one thing `mutated_crate` cannot see through, so it is checked
    here rather than left to the guard in `_emit_plan`, which would name a node
    instead of the actual mistake.
    """
    if not ctx.attr.mutated_crate:
        return
    spelled = Label(ctx.attr.mutated_crate)
    if spelled == ctx.attr.crate.label:
        return
    fail(
        ("{target}'s `crate` is {spelled}, which is an alias for {actual}. " +
         "`rust_mutation_test` needs the crate itself: Bazel resolves an alias " +
         "before applying an aspect, so the plan would be built around {actual} " +
         "while the mutated crate was recorded as {spelled}, and nothing would " +
         "be rebuilt. Point `crate` at {actual}.").format(
            target = ctx.label,
            spelled = spelled,
            actual = ctx.attr.crate.label,
        ),
    )

def _enumerate_mutants(ctx, model, cargo_mutants_tool):
    """Enumerate the crate's mutants once, as a build action.

    `cargo-mutants --list` parses source files and nothing else -- it does not
    build, link or reach the network -- which is what makes enumeration legal
    to model as an ordinary action. Doing it here rather than inside the test
    means every shard of a sharded campaign shares one enumeration, and a run
    that changed no sources reuses the cached one.

    The action runs the same target-configuration binaries the test does.
    `_check_toolchain_can_run_what_it_builds` has already rejected any
    configuration where exec and target differ, so they run here; building
    exec-configuration copies would mean building cargo-mutants -- the largest
    thing this ruleset compiles -- a second time to no end.

    Args:
        ctx (ctx): The rule context.
        model (struct): The compile model, for its sources.
        cargo_mutants_tool (File): The cargo-mutants executable.

    Returns:
        File: The mutant list, in the format `--enumerate` writes.
    """
    toolchain = model.toolchain
    source_map = ctx.actions.declare_file(ctx.label.name + ".enumerate_sources")
    ctx.actions.write(source_map, source_map_args(ctx, model.src_files))

    mutants_list = ctx.actions.declare_file(ctx.label.name + ".mutants.json")

    args = ctx.actions.args()
    args.add("--enumerate")
    args.add("--source-map", source_map)
    args.add("--out", mutants_list)
    args.add("--cargo", toolchain.cargo)
    args.add("--cargo-mutants", cargo_mutants_tool)
    if ctx.file.mutants_config:
        args.add("--mutants-config", ctx.file.mutants_config)
    args.add("--jobs", ctx.attr.jobs)
    args.add_all(ctx.attr.exclude_re, before_each = "--exclude-re")
    args.add_all(ctx.attr.examine_re, before_each = "--examine-re")
    args.add_all(ctx.attr.skip_calls, before_each = "--skip-calls")
    if ctx.attr.skip_calls_defaults != "auto":
        args.add("--skip-calls-defaults", ctx.attr.skip_calls_defaults)
    args.add_all(ctx.attr.error_values, before_each = "--error-value")
    args.add_all(ctx.attr.file, before_each = "--file-glob")
    args.add_all(ctx.attr.exclude, before_each = "--exclude-glob")

    inputs = [source_map] + model.src_files
    if ctx.file.mutants_config:
        inputs.append(ctx.file.mutants_config)

    ctx.actions.run(
        outputs = [mutants_list],
        inputs = inputs,
        # `files_to_run`, not the bare executables: a toolchain built with
        # `experimental_link_std_dylib` leaves them needing their own runfiles,
        # and an action missing those fails to load libstd.
        tools = [
            ctx.attr._cargo_mutants[DefaultInfo].files_to_run,
            toolchain.cargo,
        ],
        executable = ctx.executable._mutation_runner,
        arguments = [args],
        mnemonic = "RustMutantList",
        progress_message = "Enumerating mutants for %{label}",
        # cargo-mutants shells out to cargo, which without a home of its own
        # would read and lock the invoking user's registry. The runner points
        # it at a scratch directory, so nothing here needs the environment.
        use_default_shell_env = False,
    )
    return mutants_list

def rust_mutation_test_impl(ctx, api):
    """Implementation of the `rust_mutation_test` rule, for either ruleset.

    Args:
        ctx (ctx): The rule context.
        api (struct): The rules_rust API adapter this variant is built around.

    Returns:
        list: The rule's providers.
    """

    # Everything that can be rejected from the attributes alone is rejected
    # before any analysis work happens, so a misconfigured target fails on the
    # mistake rather than on something derived from it.
    crate_plan = ctx.attr.crate[MutationCompilePlanInfo]
    _check_crate_is_visible_to_this_entry_point(ctx, crate_plan, api)
    _check_crate_is_not_an_alias(ctx)
    _check_fail_on_values(ctx)
    _check_baseline_is_not_narrowed(ctx)

    model = compile_model(
        ctx = ctx,
        api = api,
        rule_attr = ctx.attr,
        rule_file = ctx.file,
        rule_files = ctx.files,
        crate_target = ctx.attr.crate,
        args_writer = ctx.executable._mutation_args_writer,
        # The crate is compiled here under *its* configuration, not this rule's.
        # Only an aspect can see those attributes.
        crate_attrs = ctx.attr.crate[MutationCrateAttrsInfo].crate_attrs,
    )
    toolchain = model.toolchain
    _check_toolchain_can_run_what_it_builds(ctx, toolchain)

    plan_file, rebuild_order = _emit_plan(ctx, model)

    # What `$(location ...)` in `env` and `test_args` may name. The crate is in
    # there alongside `test_targets` because a mutation target usually has no
    # `data` of its own: the files a run needs belong to the crate under test.
    #
    # `rustc_flags` is deliberately absent -- `construct_arguments` expands
    # those itself, and doing it here first would leave it nothing to find.
    location_targets = ctx.attr.test_targets + [ctx.attr.crate]

    environment = api.expand_dict_value_locations(
        ctx,
        ctx.attr.env,
        location_targets,
        {},
    )
    if _ARGS_FILE_ENV in environment:
        fail(
            ("{} sets `{}` in `env`. That variable is how the runner is told " +
             "where its arguments are; overriding it would either point the " +
             "runner at something that is not an argument file or leave it with " +
             "no arguments at all.").format(ctx.label, _ARGS_FILE_ENV),
        )

    cargo_mutants_tool = ctx.executable._cargo_mutants
    mutants_list = _enumerate_mutants(ctx, model, cargo_mutants_tool)

    # Write the runner args to a param file instead of generating a shell script.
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
    args_content.add("--params", model.params_file.short_path)
    args_content.add("--plan", plan_file.short_path)
    args_content.add("--crate-root", model.mutation_test_crate.root.short_path)

    # Omitted when the crate sits in the root package, since the args file
    # cannot carry an empty value: the runner then uses the staged root, which
    # is what a root-package crate's manifest directory is.
    if model.manifest_dir:
        args_content.add("--manifest-dir", model.manifest_dir)
    args_content.add("--sources-file", model.sources_file.short_path)
    args_content.add("--mutants-list", mutants_list.short_path)
    args_content.add("--inputs-file", model.inputs_file.short_path)
    args_content.add("--rustc-env-file", model.rustc_env_file.short_path)
    args_content.add("--rustc-env-files-list", model.rustc_env_files_list.short_path)
    if ctx.file.mutants_config:
        args_content.add("--mutants-config", ctx.file.mutants_config.short_path)
    args_content.add_all(ctx.attr.exclude_re, before_each = "--exclude-re")
    args_content.add_all(ctx.attr.examine_re, before_each = "--examine-re")
    args_content.add_all(ctx.attr.skip_calls, before_each = "--skip-calls")
    if ctx.attr.skip_calls_defaults != "auto":
        args_content.add("--skip-calls-defaults", ctx.attr.skip_calls_defaults)
    args_content.add_all(ctx.attr.error_values, before_each = "--error-value")
    args_content.add_all(ctx.attr.file, before_each = "--file-glob")
    args_content.add_all(ctx.attr.exclude, before_each = "--exclude-glob")
    args_content.add_all(
        ctx.attr.infra_failure_patterns,
        before_each = "--infra-failure-pattern",
    )
    args_content.add("--confirm-caught-runs", ctx.attr.confirm_caught_runs)
    args_content.add("--jobs", ctx.attr.jobs)
    args_content.add("--incremental", "true" if ctx.attr.incremental else "false")
    args_content.add("--sharding", ctx.attr.sharding)
    if ctx.file.in_diff:
        args_content.add("--in-diff", ctx.file.in_diff.short_path)
    if ctx.file.expected_survivors:
        args_content.add("--expected-survivors", ctx.file.expected_survivors.short_path)
        args_content.add("--expected-survivors-source", ctx.file.expected_survivors.short_path)
        args_content.add("--update-target", "{}.update".format(ctx.label))
    args_content.add_all(
        [
            ctx.expand_location(arg, targets = location_targets)
            for arg in ctx.attr.test_args
        ],
        before_each = "--test-arg",
    )
    args_content.add_all(ctx.attr.fail_on, before_each = "--fail-on")
    args_content.add("--console-report", ctx.attr.console_report)

    # The runner builds every subprocess environment from an allowlist, so it
    # has to be told about these separately from `RunEnvironmentInfo` -- which
    # covers the runner's own process, and only when Bazel is the one starting
    # it. Values for `env`, since those are settled at analysis time; names for
    # `env_inherit`, whose values are by definition not.
    args_content.add_all(
        ["{}={}".format(key, environment[key]) for key in sorted(ctx.attr.env.keys())],
        before_each = "--env",
    )
    args_content.add_all(ctx.attr.env_inherit, before_each = "--env-inherit")
    if ctx.attr.allow_survivors:
        args_content.add("--allow-survivors")
    if ctx.attr.test_timeout_secs >= 0:
        args_content.add("--test-timeout-secs", ctx.attr.test_timeout_secs)
    if ctx.attr.build_timeout_secs >= 0:
        args_content.add("--build-timeout-secs", ctx.attr.build_timeout_secs)
    args_content.add("--minimum-test-timeout-secs", ctx.attr.minimum_test_timeout_secs)
    args_content.add("--timeout-multiplier", ctx.attr.timeout_multiplier)
    ctx.actions.write(args_file, args_content)

    runner = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.symlink(output = runner, target_file = ctx.executable._mutation_runner)

    # Collect all files needed at test time.
    #
    # The compile closure goes in as a depset rather than a list: it is the
    # largest thing this rule touches, and flattening it here to deduplicate
    # would cost an analysis-time traversal of the whole dependency graph for
    # every mutation test in the build.
    direct_files = [
        args_file,
        mutants_list,
        plan_file,
        model.params_file,
        model.sources_file,
        model.inputs_file,
        model.rustc_env_file,
        model.rustc_env_files_list,
        toolchain.rustc,
        toolchain.cargo,
        cargo_mutants_tool,
    ]
    for optional in [ctx.file.mutants_config, ctx.file.in_diff, ctx.file.expected_survivors]:
        if optional:
            direct_files.append(optional)

    # The staged runfiles tree the listed targets execute against is a mirror
    # of *this* target's runfiles, so everything they need at runtime -- their
    # `data`, their shared libraries, the wrapper's own helpers -- has to be
    # reachable from here or it will be missing from the mirror.
    target_runfiles = []
    for target in ctx.attr.test_targets:
        default_info = target[DefaultInfo]
        executable = default_info.files_to_run.executable
        if executable:
            direct_files.append(executable)
        if default_info.default_runfiles:
            target_runfiles.append(default_info.default_runfiles)

    # Only the nodes actually rebuilt per mutant, not the whole graph the aspect
    # walked. The aspect has to see every `CrateInfo` target to work out which
    # ones are reverse-reachable from the mutated crate, but a node outside that
    # set is never recompiled and its params, sources and compile inputs have no
    # business being staged into this target's runfiles.
    rebuild_inputs = [node.runtime_files for node in rebuild_order]
    crate_default_info = ctx.attr.crate[DefaultInfo]
    runfiles = ctx.runfiles(
        files = direct_files,
        transitive_files = depset(transitive = [model.compile_inputs] + rebuild_inputs),
    ).merge_all([
        ctx.attr._mutation_runner[DefaultInfo].default_runfiles,
        ctx.attr._cargo_mutants[DefaultInfo].default_runfiles,
    ] + [
        r
        for r in [crate_default_info.default_runfiles, crate_default_info.data_runfiles]
        if r
    ] + target_runfiles)

    environment[_ARGS_FILE_ENV] = rlocation_path(args_file, ctx.workspace_name)

    return [
        DefaultInfo(
            executable = runner,
            runfiles = runfiles,
        ),
        RunEnvironmentInfo(
            environment = environment,
            inherited_environment = ctx.attr.env_inherit,
        ),
    ]

def make_rust_mutation_test_rule(implementation, api, plan_aspect):
    """Build the `rust_mutation_test` rule for one ruleset.

    Called from the per-ruleset leaf files rather than here, so that loading one
    ruleset's entry point never loads the other's adapter.

    Args:
        implementation (callable): A one-line wrapper the leaf defines around
            `rust_mutation_test_impl`, binding `api`. Bazel requires the rule
            implementation to be a top-level function.
        api (struct): The rules_rust API adapter this variant is built around.
        plan_aspect (Aspect): The matching plan aspect.

    Returns:
        rule: The mutation test rule.
    """
    return rule(
        implementation = implementation,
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
            "build_timeout_secs": attr.int(
                default = -1,
                doc = "Seconds before a mutant's compile is killed. `-1` (the default) means " +
                      "no build timeout, matching cargo-mutants: build times vary too much " +
                      "between machines to scale safely from a single measurement.",
            ),
            "confirm_caught_runs": attr.int(
                default = 0,
                doc = "How many times to re-run a *failing* `test_targets` entry before crediting " +
                      "it as a catch. If any re-run passes, the scenario is scored as though the " +
                      "tests passed and a `FLAKY` line is printed." +
                      "\n\n" +
                      "`0` (the default) trusts the first result. Raise it when a wrapped test " +
                      "has flaky startup: a single spurious failure otherwise scores the mutant " +
                      "`CAUGHT`, silently overstating the test suite.",
            ),
            "console_report": attr.string(
                default = "missed",
                values = [
                    "summary",
                    "missed",
                    "full",
                ],
                doc = "How much of the report goes to stdout. Everything is written to " +
                      "`mutants.out` regardless, which Bazel collects into " +
                      "`test.outputs/outputs.zip`; this only decides what you see without " +
                      "unzipping it." +
                      "\n\n" +
                      "`missed` (the default) names the missed, timed-out and unviable " +
                      "mutants, but leaves their diffs in `mutants.out/diff/` and says " +
                      "nothing about the caught ones. A campaign over a few hundred mutants " +
                      "otherwise buries its own summary under tens of thousands of lines of " +
                      "diff, most of them for mutants the tests already handle." +
                      "\n\n" +
                      "`full` prints every mutant's verdict and the diffs too, which is what " +
                      "this rule used to do. " +
                      "`summary` prints only the counts, the score and `MUTANTS_EXIT_CODE`." +
                      "\n\n" +
                      "Baseline and infrastructure failures print their diagnosis in every " +
                      "mode: those are not results to be summarized.",
            ),
            "crate": attr.label(
                mandatory = True,
                aspects = [plan_aspect, crate_attrs_aspect],
                doc = "The `rust_library` crate to mutation-test. " +
                      "The crate's inline `#[cfg(test)]` tests are compiled " +
                      "and run against each mutation." +
                      "\n\n" +
                      "Mutants are compiled the way this target is: its `crate_features`, " +
                      "its `rustc_flags` and its `data` are read from here, so none of them " +
                      "have to be repeated on the mutation target." +
                      "\n\n" +
                      "This must be the crate itself, not an `alias` for it. Bazel resolves " +
                      "an alias before applying an aspect, so the plan would be built around " +
                      "a target the mutation rule never recorded as mutated and nothing " +
                      "would be rebuilt. An alias here is rejected at analysis time.",
            ),
            "env": attr.string_dict(
                doc = "Environment variables to set when the campaign runs. Applies to the " +
                      "runner and to everything it spawns, including `test_targets` entries, " +
                      "whose own `RunEnvironmentInfo` is merged over the top." +
                      "\n\n" +
                      "Values are subject to `$(location)`/`$(rootpath)`/`$(execpath)` and " +
                      "Make-variable substitution, resolved against `test_targets` and " +
                      "`crate`." +
                      "\n\n" +
                      "`RUST_MUTATION_TEST_ARGS_FILE` is reserved: it is how the runner is " +
                      "told where its arguments are, and setting it here is an error.",
            ),
            "env_inherit": attr.string_list(
                doc = "Environment variables to inherit from the external environment." +
                      "\n\n" +
                      "The campaign is otherwise hermetic on purpose -- a mutant's build and " +
                      "test see a scrubbed environment, so a result does not depend on who " +
                      "ran it -- so reach for this only for something the machine genuinely " +
                      "owns, such as a credential or a proxy setting.",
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
            "expected_survivors": attr.label(
                allow_single_file = True,
                doc = "A checked-in list of mutants that are known to survive, one per line; " +
                      "blank lines and `#` comments are ignored. The run fails if a mutant " +
                      "survives that is not listed, *and* if a listed mutant no longer survives -- " +
                      "a stale baseline quietly stops being a guarantee." +
                      "\n\n" +
                      "Entries are `path: description`, with no `line:col`. Line numbers churn " +
                      "whenever anything above a mutant is edited, and this file's whole purpose " +
                      "is to be stable across unrelated changes." +
                      "\n\n" +
                      "Setting this removes `missed` from `fail_on`: the list is the gate " +
                      "instead. `bazel run //your:target.update` rewrites it from a fresh run.",
            ),
            "fail_on": attr.string_list(
                default = ["missed", "timeout", "not_run"],
                doc = "Outcomes that make this target fail. Accepted values are " +
                      "`missed`, `timeout`, `unviable`, `failure`, `caught` and `success`, " +
                      "matching cargo-mutants' outcome taxonomy, plus `not_run`. The default " +
                      "fails on surviving mutants and on timeouts, and tolerates mutants that " +
                      "do not compile (`unviable`), since those say nothing about test quality." +
                      "\n\n" +
                      "`not_run` is not an outcome: it counts mutants the runner never got to " +
                      "because Bazel's test deadline was approaching. It fails by default " +
                      "because the alternative is a target whose `size`/`timeout` is too small " +
                      "evaluating a handful of mutants, or none, and passing anyway -- which " +
                      "is indistinguishable from a healthy run. Raise `size`/`timeout` or add " +
                      "`shard_count` rather than removing it; remove it only for a target that " +
                      "deliberately samples.",
            ),
            "file": attr.string_list(
                doc = "Globs for source files to mutate; with none, every source is mutated. " +
                      "A glob containing `/` matches the whole workspace-relative path; one " +
                      "without matches a filename, or a directory and its contents, anywhere. " +
                      "Matched before `exclude`.",
            ),
            "in_diff": attr.label(
                allow_single_file = True,
                doc = "A unified diff. Only mutants whose span falls on a line the diff changes " +
                      "are evaluated; everything else is neither caught nor missed and does not " +
                      "appear in the score." +
                      "\n\n" +
                      "The diff must describe the tree being built, since its line numbers are " +
                      "read against the sources on disk. In CI, write `git diff` to a file in the " +
                      "workspace before invoking Bazel and point this at it." +
                      "\n\n" +
                      "A diff that touches no mutated source succeeds having evaluated nothing: a " +
                      "change to documentation has nothing to mutation-test.",
            ),
            "infra_failure_patterns": attr.string_list(
                doc = "Extra regular expressions that mark a failing `test_targets` entry as a " +
                      "broken harness rather than a caught mutant. Matched per line of the run's " +
                      "output, and *appended* to the built-in patterns (`^panic: `, " +
                      "`^fatal error: `)." +
                      "\n\n" +
                      "A run classified this way fails the whole campaign with an explicit " +
                      "message, because a harness that broke says nothing about the mutant and " +
                      "scoring it `CAUGHT` would inflate the result. Exit codes 2, 126 and 127 " +
                      "are treated the same way." +
                      "\n\n" +
                      "Deliberately not classified as infrastructure: a service exiting uncleanly " +
                      "and health-check timeouts. A mutation that crashes a service or breaks a " +
                      "health endpoint is a legitimate catch.",
            ),
            "incremental": attr.bool(
                default = True,
                doc = "Let each worker keep a rustc incremental cache across the mutants it " +
                      "evaluates." +
                      "\n\n" +
                      "Every mutant recompiles the same crate with one source file changed and " +
                      "everything else identical, so after the first one most of the work is " +
                      "already done. The cache lives in the worker's scratch directory and goes " +
                      "away with it; the cost is disk while the campaign runs." +
                      "\n\n" +
                      "Automatically off when the crate builds with LTO, which re-optimizes the " +
                      "whole graph at link time and leaves incremental compilation nothing to " +
                      "save; the runner says so when it happens. Set `False` to turn it off " +
                      "everywhere else -- worth trying if a mutant's verdict ever looks like a " +
                      "compiler bug rather than a test gap.",
            ),
            "jobs": attr.int(
                default = 1,
                doc = "How many mutants to evaluate at a time. `0` means one per available core, " +
                      "as the machine reports it -- which on a container-based executor is what " +
                      "the cgroup allows, not what the host has." +
                      "\n\n" +
                      "The default of `1` leaves parallelism to Bazel, which is already running " +
                      "other targets alongside this one; raise it when a single " +
                      "`rust_mutation_test` dominates the build. Each worker gets its own staged " +
                      "tree, `HOME` and `CARGO_HOME`, and results are reported in mutant order " +
                      "however the work was scheduled." +
                      "\n\n" +
                      "A literal `jobs > 1` also gets a `cpu:<jobs>` tag, so Bazel schedules the " +
                      "target for the cores it will actually use. `jobs = 0` has no number to " +
                      "declare at load time: add `tags = [\"cpu:N\"]` yourself, or accept that " +
                      "Bazel budgets one core for a target that wants the machine." +
                      "\n\n" +
                      "Remember to raise `size`/`timeout` accordingly: they bound wall-clock " +
                      "time, not work.",
            ),
            "minimum_test_timeout_secs": attr.int(
                default = 20,
                doc = "Floor for the derived test timeout, in seconds. Without it, a fast test " +
                      "suite would produce a timeout so short that every mutant flakes.",
            ),
            "mutants_config": attr.label(
                allow_single_file = [".toml"],
                doc = "Optional cargo-mutants configuration file. " +
                      "It is forwarded as `cargo mutants --config <path>`. " +
                      "If all mutants are filtered out, the target succeeds and reports no mutants.",
            ),
            "mutated_crate": attr.string(
                doc = "Set by the `rust_mutation_test` macro to `crate`'s canonical label; " +
                      "do not set it by hand. Used to reject an `alias` in `crate`, which " +
                      "the plan aspect cannot see through.",
            ),
            "mutated_crate_bucket": attr.string(
                values = MUTATED_CRATE_BUCKETS,
                doc = "Set by the `rust_mutation_test` macro; do not set it by hand." +
                      "\n\n" +
                      "A hash of `crate`'s label, which reaches the plan aspect as a " +
                      "parameter and prunes the compile models built at analysis time down " +
                      "to the nodes a mutation can reach. Empty -- which is what using the " +
                      "rule directly rather than through the macro gives -- models the " +
                      "whole reachable closure instead, which is correct but much more " +
                      "expensive.",
            ),
            "rustc_flags": attr.string_list(
                doc = "Additional flags passed through to rustc when compiling the baseline and " +
                      "mutant test binaries." +
                      "\n\n" +
                      "Additional, not replacing: the crate's own `crate_features` and " +
                      "`rustc_flags` are taken from the target named by `crate` and applied " +
                      "first, so nothing has to be repeated here. These come last and can " +
                      "therefore still override them." +
                      "\n\n" +
                      "`$(location)` and friends work here too, expanded by rules_rust's own " +
                      "argument construction against this target's `data` rather than by this " +
                      "rule -- so unlike `env` and `test_args`, they do not resolve against " +
                      "`crate` or `test_targets`.",
            ),
            "sharding": attr.string(
                default = "slice",
                values = [
                    "slice",
                    "round-robin",
                ],
                doc = "How mutants are distributed when Bazel's own `shard_count` is set on this " +
                      "target. `slice` (the default, and cargo-mutants') gives each shard a " +
                      "consecutive run of mutants, so successive builds within a shard differ " +
                      "less and each worker's incremental cache has more to reuse. " +
                      "`round-robin` balances shard durations better at the cost of build time." +
                      "\n\n" +
                      "Sharding uses `shard_count` rather than an attribute of this rule: each " +
                      "shard then caches independently, works on RBE, and composes with " +
                      "`--runs_per_test`.",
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
            "test_args": attr.string_list(
                default = ["--test-threads=1"],
                doc = "Arguments passed to the synthesized test binary built from the crate's own " +
                      "inline `#[cfg(test)]` tests. The default keeps libtest single-threaded, " +
                      "which is what this rule has always done." +
                      "\n\n" +
                      "Subject to `$(location)`/`$(rootpath)`/`$(execpath)` and Make-variable " +
                      "substitution, resolved against `test_targets` and `crate`." +
                      "\n\n" +
                      "This does *not* apply to `test_targets` entries: those are real Bazel test " +
                      "targets and take their arguments from their own `args` attribute.",
            ),
            "test_targets": attr.label_list(
                aspects = [plan_aspect],
                cfg = "target",
                doc = "Test targets to run against each mutant. Any Bazel test target is " +
                      "accepted, including ones that merely wrap a Rust test binary." +
                      "\n\n" +
                      "With this set, the crate's own inline `#[cfg(test)]` tests are no " +
                      "longer compiled into a synthesized test binary; *only* the listed " +
                      "targets run. To keep running the inline tests as well, list the " +
                      "`rust_test(crate = ...)` target that wraps them." +
                      "\n\n" +
                      "For each mutant, every crate between the mutated one and each listed " +
                      "target is recompiled -- rustc's Strict Version Hash rejects a stale " +
                      "intermediate -- and the targets then run against a runfiles tree with " +
                      "the rebuilt artifacts substituted in." +
                      "\n\n" +
                      "A target listed here must transitively depend on `crate`, or recompile " +
                      "its sources itself as `rust_test(crate = ...)` does. Otherwise nothing " +
                      "the mutation changes can reach the code under test and every mutant is " +
                      "reported `MISSED`." +
                      "\n\n" +
                      "Named `test_targets` rather than `tests` to stay clear of the " +
                      "attribute name Bazel reserves on `test_suite`.",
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
            "use_libtest_harness": attr.bool(
                default = True,
                doc = "Whether the synthesized mutant test binary uses the libtest harness. " +
                      "`True` compiles with `--test`; `False` compiles with `--cfg test`, " +
                      "matching `rust_test`'s attribute of the same name. Hardcoding `--test` " +
                      "for a crate that supplies its own `main` produces a binary with no " +
                      "entry point." +
                      "\n\n" +
                      "Rarely needed: the setting is read from the target named by `crate`, " +
                      "so a `rust_test(use_libtest_harness = False)` is already honoured. " +
                      "Setting `False` here as well forces the issue for a `crate` whose own " +
                      "rule has no such attribute. It cannot force the harness back *on*, " +
                      "since a crate that says it has no libtest harness is the authority.",
            ),
            # These two run at test time, as and inside the test binary, so they
            # belong in the target configuration -- their flags should be the ones
            # the test was configured with, not the ones build tools get.
            # `_check_toolchain_can_run_what_it_builds` already rejects any
            # configuration where exec and target differ, so nothing this rule
            # supports changes shape; what changes is where the flags come from.
            "_cargo_mutants": attr.label(
                default = Label("//private:cargo_mutants"),
                executable = True,
                cfg = "target",
            ),
            # This one really is a build tool: it runs during analysis-time actions
            # to produce the params files.
            "_mutation_args_writer": attr.label(
                default = Label("//private:mutation_args_writer"),
                executable = True,
                cfg = "exec",
            ),
            "_mutation_runner": attr.label(
                default = Label("//private:runner"),
                executable = True,
                cfg = "target",
            ),
        } | api.rustc_attrs,
        test = True,
        fragments = ["cpp"],
        toolchains = [
            str(Label(api.toolchain_type)),
            config_common.toolchain_type("@bazel_tools//tools/cpp:toolchain_type", mandatory = False),
        ],
    )

_UPDATE_SCRIPT = """#!/usr/bin/env bash
# Rewrite {source} from a fresh mutation run.
#
# Generated by the `rust_mutation_test` macro; not meant to be read as a
# checked-in script.

set -euo pipefail

if [[ -z "${{BUILD_WORKSPACE_DIRECTORY:-}}" ]]; then
  echo "Run this with \\`bazel run\\`, which is what sets BUILD_WORKSPACE_DIRECTORY." >&2
  exit 1
fi

runfiles="${{RUNFILES_DIR:-$0.runfiles}}"
# The runner resolves every path in its plan relative to the runfiles workspace
# directory, which is where Bazel would run it as a test.
cd "${{runfiles}}/{workspace}"

scratch="$(mktemp -d)"
trap 'rm -rf "${{scratch}}"' EXIT
mkdir -p "${{scratch}}/tmp"

# The runner writes the baseline and reports nothing about whether the run
# passed: an update is not a verdict.
RUST_MUTATION_UPDATE_EXPECTED_SURVIVORS="${{scratch}}/expected_survivors.txt" \\
  TEST_TMPDIR="${{scratch}}/tmp" \\
  ./{test_path}

destination="${{BUILD_WORKSPACE_DIRECTORY}}/{source}"
mkdir -p "$(dirname "${{destination}}")"
cp "${{scratch}}/expected_survivors.txt" "${{destination}}"
echo "Updated {source}."
"""

def _expected_survivors_update_impl(ctx):
    script = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.write(
        output = script,
        content = _UPDATE_SCRIPT.format(
            workspace = ctx.workspace_name,
            test_path = ctx.executable.mutation_test.short_path,
            source = ctx.attr.source,
        ),
        is_executable = True,
    )

    runfiles = ctx.runfiles(files = [ctx.executable.mutation_test])
    runfiles = runfiles.merge(ctx.attr.mutation_test[DefaultInfo].default_runfiles)
    return [DefaultInfo(executable = script, runfiles = runfiles)]

_expected_survivors_update = rule(
    implementation = _expected_survivors_update_impl,
    doc = "Rewrites a `rust_mutation_test`'s `expected_survivors` file from a fresh run.",
    attrs = {
        "mutation_test": attr.label(
            mandatory = True,
            executable = True,
            cfg = "target",
            doc = "The mutation test whose survivors are recorded.",
        ),
        "source": attr.string(
            mandatory = True,
            doc = "Workspace-relative path of the file to rewrite.",
        ),
    },
    executable = True,
)

def rust_mutation_test_macro(rule, name, crate, expected_survivors = None, **kwargs):
    """Mutation testing for a Rust library crate.

    See the `rust_mutation_test` rule documentation for the full attribute list.
    Each ruleset's entry point wraps this with its own rule bound.

    This is a macro only so that `expected_survivors` can bring its own
    `<name>.update` target along; without one, a checked-in baseline is a file
    that has to be edited by hand from a failure message, which is how baselines
    rot.

    Args:
        rule (rule): The `rust_mutation_test` rule for this ruleset.
        name (str): The target name.
        crate (Label): The crate to mutation-test. Named explicitly rather than
            left in `**kwargs` because the macro has to resolve it against the
            calling package to fill `mutated_crate`.
        expected_survivors (Label): Optional checked-in list of mutants known to
            survive. Generates a `<name>.update` target that rewrites it.
        **kwargs: Passed through to the `rust_mutation_test` rule.
    """
    caller_tags = list(kwargs.pop("tags", None) or [])

    # Bazel's local scheduler budgets one core per test action. A target with
    # `jobs` runs that many compiles and test binaries at once, so without
    # declaring them it is scheduled alongside a full complement of other
    # actions and they all contend -- which is the opposite of what raising
    # `jobs` was for.
    #
    # `jobs = 0` means one worker per available core and has no number to
    # declare here; it is already the caller saying they want the machine.
    jobs = kwargs.get("jobs", 1)
    test_tags = caller_tags
    if type(jobs) == "int" and jobs > 1:
        test_tags = caller_tags + ["cpu:{}".format(jobs)]

    # Resolved against the calling package so it is comparable with
    # `str(target.label)` inside the aspect, which is always canonical.
    mutated_label = str(native.package_relative_label(crate))

    rule(
        name = name,
        crate = crate,
        mutated_crate = mutated_label,
        mutated_crate_bucket = mutated_crate_bucket(mutated_label),
        expected_survivors = expected_survivors,
        tags = test_tags,
        **kwargs
    )

    if expected_survivors:
        # Resolved as a label rather than string-trimmed: `expected_survivors`
        # can be spelled `:x`, `x`, `//pkg:x` or `//pkg:sub/x`, and only the
        # first of those survives `lstrip(":")` -- `//pkg:x` would come out as
        # `<this package>///pkg:x` and the update would write a file nobody
        # asked for.
        source_label = native.package_relative_label(expected_survivors)
        if source_label.workspace_name:
            fail(
                ("{}'s `expected_survivors` is {}, which is in another repository. " +
                 "`{}.update` rewrites the file in your workspace, and there is no " +
                 "path in it that names a file in {}.").format(
                    name,
                    expected_survivors,
                    name,
                    source_label.workspace_name,
                ),
            )

        _expected_survivors_update(
            name = name + ".update",
            mutation_test = name,
            # The mutation test is a test rule and therefore testonly; this
            # target exists only to run it.
            testonly = True,
            source = "{}/{}".format(source_label.package, source_label.name) if source_label.package else source_label.name,
            # The caller's tags, not the test's: `cpu:N` describes what the
            # campaign needs from Bazel's scheduler, and this target only runs
            # it through `bazel run`.
            tags = caller_tags + ["manual"],
            visibility = kwargs.get("visibility"),
        )
