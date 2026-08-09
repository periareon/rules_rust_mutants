"""Aspect that maps the compile graph reachable from a mutation test target.

Mutating a crate changes its ABI, so every crate between it and the test binary
has to be recompiled before the test can run. This aspect walks the graph once
at analysis time and emits, for each Rust node it finds, the rustc parameters
needed to rebuild that node at runtime.

Three things about this are easy to get wrong:

**No `required_providers`.** The aspect has to traverse targets that are not
Rust rules at all — a `service_test`-style wrapper provides no `CrateInfo` but
its `test` attribute leads to the inner Rust test binary. Requiring providers
would stop the walk at the wrapper and silently produce an empty plan.

**Node identity is the configured output path, not the label.** A proc-macro
appears in both the exec and target configurations, with the same label and
different artifacts. Keying by label would collapse the two and rebuild the
wrong one.

**Declare the full `RUSTC_ATTRS`.** Clippy's aspect declares a subset; using
that subset here would make `--@rules_rust//rust/settings:extra_rustc_flags`
silently vanish from the reconstructed command line, so mutants would compile
with different flags than the real build.
"""

load(
    ":mutation_compile.bzl",
    "crate_rule_attrs",
    "node_compile_model",
    "rlocation_path",
    "stripped_path",
)

MutationCompilePlanInfo = provider(
    doc = "The compile nodes reachable from a target, in dependency order.",
    fields = {
        "crate_attrs": "struct: this target's own rule attributes that feed " +
                       "rustc argument construction. `rust_mutation_test` has " +
                       "no other way to see them, since they belong to the " +
                       "target named by `crate` rather than to itself.",
        "kind": "str: `ctx.rule.kind` of the visited target, named in the " +
                "diagnostic for a crate that provides no `CrateInfo` the " +
                "loaded entry point can see.",
        "node": "struct: this target's node, or None if it is not a Rust crate.",
        "nodes": "depset[struct]: all reachable nodes, postorder (deps first).",
    },
)

# Attributes the aspect follows.
#
# `crate`/`deps`/`proc_macro_deps` cover ordinary Rust edges. `test`/`exe`/
# `services` cover test wrappers such as rules_itest's `service_test`, which
# reach the real test binary through their own attributes. `proto` covers
# generated-source rules.
#
# Deliberately *not* `actual`: Bazel resolves an alias before applying an
# aspect, so the aspect never visits an `alias` rule and following its `actual`
# would be following an edge that is not there.
# `//test:aliased_plan_mutation_test` is the fixture that says so.
_ASPECT_ATTRS = [
    "crate",
    "deps",
    "proc_macro_deps",
    "test",
    "exe",
    "services",
    "proto",
]

def _node_key(crate_info):
    """Identity for a compile node.

    The configured output path, because a proc-macro built for both the exec
    and target configurations shares a label but not an artifact.

    Args:
        crate_info (CrateInfo): The crate.

    Returns:
        str: A key unique per (label, configuration).
    """
    return crate_info.output.path

def _direct_dep_keys(crate_info):
    """Keys of this crate's direct dependencies.

    Returned as a tuple: nodes are stored in a depset, whose elements must be
    immutable, and a struct holding a list counts as mutable.
    """
    keys = []
    for dep in crate_info.deps.to_list() + crate_info.proc_macro_deps.to_list():
        dep_crate = getattr(dep, "crate_info", None)
        if dep_crate:
            keys.append(_node_key(dep_crate))
    return tuple(keys)

def _collect_transitive(ctx):
    """Gather plan info from every attribute the aspect follows."""
    nodes = []
    for attr_name in _ASPECT_ATTRS:
        attr_value = getattr(ctx.rule.attr, attr_name, None)
        if attr_value == None:
            continue
        deps = attr_value if type(attr_value) == "list" else [attr_value]
        for dep in deps:
            if type(dep) != "Target":
                continue
            if MutationCompilePlanInfo in dep:
                nodes.append(dep[MutationCompilePlanInfo].nodes)
    return nodes

def mutation_plan_aspect_impl(target, ctx, api):
    """The aspect body, shared by both rulesets.

    Args:
        target (Target): The visited target.
        ctx (ctx): The aspect context.
        api (struct): The rules_rust API adapter this variant is built around.

    Returns:
        list: A single `MutationCompilePlanInfo`.
    """
    transitive_nodes = _collect_transitive(ctx)

    crate_info = None
    if api.rust_common.crate_info in target:
        crate_info = target[api.rust_common.crate_info]
    elif api.rust_common.test_crate_info in target:
        crate_info = target[api.rust_common.test_crate_info].crate

    if not crate_info:
        # A non-Rust node, e.g. a test wrapper. Pass the walk through it rather
        # than stopping: the inner test binary is on the other side.
        return [MutationCompilePlanInfo(
            crate_attrs = crate_rule_attrs(ctx),
            kind = ctx.rule.kind,
            node = None,
            nodes = depset(transitive = transitive_nodes, order = "postorder"),
        )]

    node_model = node_compile_model(
        ctx = ctx,
        rule_attr = ctx.rule.attr,
        rule_file = ctx.rule.file,
        rule_files = ctx.rule.files,
        target = target,
        crate = crate_info,
        args_writer = ctx.executable._mutation_args_writer,
        api = api,
    )

    # The path this artifact has in reconstructed rustc arguments. Any
    # dependent's `--extern=<name>=<path>` names exactly this string, which is
    # what lets the runner redirect it at a rebuilt artifact.
    output_path = stripped_path(crate_info.output)

    node = struct(
        key = _node_key(crate_info),
        label = str(target.label),
        crate_name = crate_info.name,
        crate_type = crate_info.type,
        is_test = crate_info.is_test,
        output_path = output_path,
        output_basename = crate_info.output.basename,
        output_dir = output_path.rsplit("/", 1)[0] if "/" in output_path else "",
        # Where a consumer looks this artifact up at runtime. Substituting the
        # rebuilt artifact into the staged runfiles tree means writing a
        # symlink at exactly this path.
        output_rlocation_path = rlocation_path(crate_info.output, ctx.workspace_name),
        # `render_compile_params` substitutes this for the crate-root
        # placeholder, so each node compiles from its own staged sources rather
        # than from the mutated crate's.
        crate_root_path = crate_info.root.short_path,
        # The node's `CARGO_MANIFEST_DIR`, workspace-relative. Its package
        # directory, which the crate root's own directory is not.
        manifest_dir = node_model.manifest_dir,
        # Sources, so a node that *recompiles* the mutated crate rather than
        # linking it can be recognised. See `compute_rebuild_set`.
        src_paths = tuple([src.short_path for src in crate_info.srcs.to_list()]),
        # Checked at analysis time, because the runner links with rustc and
        # this mode does not.
        uses_cc_common_link = node_model.uses_cc_common_link,
        direct_dep_keys = _direct_dep_keys(crate_info),
        params_path = node_model.params_file.short_path,
        inputs_path = node_model.inputs_file.short_path,
        rustc_env_path = node_model.rustc_env_file.short_path,
        rustc_env_files_path = node_model.rustc_env_files_list.short_path,
        # Everything the runner needs to rebuild *this* node, carried on the
        # node rather than accumulated into one provider-wide depset. Only the
        # reverse-reachable set from the mutated crate is ever rebuilt --
        # typically a handful of nodes -- so the rule takes these from
        # `rebuild_order` and the rest of the closure never reaches runfiles.
        runtime_files = depset(
            [
                crate_info.output,
                node_model.params_file,
                node_model.inputs_file,
                node_model.rustc_env_file,
                node_model.rustc_env_files_list,
            ],
            transitive = [node_model.compile_inputs],
        ),
    )

    # `postorder` puts dependencies before dependents, which is exactly the
    # order the runner must recompile in — no topological sort needed.
    return [MutationCompilePlanInfo(
        crate_attrs = crate_rule_attrs(ctx),
        kind = ctx.rule.kind,
        node = node,
        nodes = depset([node], transitive = transitive_nodes, order = "postorder"),
    )]

def make_mutation_plan_aspect(implementation, api):
    """Build the plan aspect for one ruleset.

    Called from the per-ruleset leaf files rather than here, so that loading one
    ruleset's entry point never loads the other's adapter.

    Args:
        implementation (callable): A one-line wrapper the leaf defines around
            `mutation_plan_aspect_impl`, binding `api`. Bazel requires the
            aspect implementation to be a top-level function.
        api (struct): The rules_rust API adapter this variant is built around.

    Returns:
        Aspect: The plan aspect.
    """
    return aspect(
        implementation = implementation,
        attr_aspects = _ASPECT_ATTRS,
        # Deliberately no `required_providers`: see the module docstring.
        attrs = api.rustc_attrs | {
            "_mutation_args_writer": attr.label(
                default = Label("//private:mutation_args_writer"),
                executable = True,
                cfg = "exec",
            ),
        },
        fragments = ["cpp"],
        toolchains = [
            str(Label(api.toolchain_type)),
            config_common.toolchain_type("@bazel_tools//tools/cpp:toolchain_type", mandatory = False),
        ],
    )

def compute_rebuild_set(nodes, mutated_key, mutated_srcs):
    """Nodes that must be recompiled when `mutated_key`'s crate is mutated.

    A single forward pass over the postorder list. A node is in the set if:

    * it is the mutated crate;
    * it shares a source file with the mutated crate; or
    * any of its direct dependencies is already in the set.

    Because postorder guarantees dependencies come first, one pass is enough.

    The source-sharing rule is what makes `rust_test(crate = ":lib")` work.
    That shape compiles the library's own sources a second time with `--test`
    rather than linking its rlib, so there is no dependency edge from the test
    binary to the crate under mutation. Following only edges would leave the
    test binary un-rebuilt, and every mutant would be reported MISSED against a
    binary compiled from un-mutated sources -- the most common way to configure
    this rule, silently producing meaningless results.

    Nothing may be pruned from this set. rustc records a Strict Version Hash
    per dependency, so leaving an intermediate crate un-rebuilt produces
    `found possibly newer version of crate 'X'` rather than a usable binary.
    The reverse-transitive closure is the *minimum correct* set, not a budget
    to optimize against.

    Args:
        nodes (list[struct]): Reachable nodes in postorder.
        mutated_key (str): Key of the crate being mutated.
        mutated_srcs (dict): Set of the mutated crate's source `short_path`s.

    Returns:
        list[struct]: The nodes to rebuild, in compile order.
    """
    rebuild_keys = {mutated_key: True}
    rebuild_order = []
    for node in nodes:
        if node.key == mutated_key:
            rebuild_order.append(node)
            continue

        rebuild = False
        for src in node.src_paths:
            if src in mutated_srcs:
                rebuild = True
                break
        if not rebuild:
            for dep_key in node.direct_dep_keys:
                if dep_key in rebuild_keys:
                    rebuild = True
                    break
        if rebuild:
            rebuild_keys[node.key] = True
            rebuild_order.append(node)
    return rebuild_order
