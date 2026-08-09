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
        "kind": "str: `ctx.rule.kind` of the visited target, named in the " +
                "diagnostic for a crate that provides no `CrateInfo` the " +
                "loaded entry point can see.",
        "node": "struct: this target's node, or None if it is not a Rust crate.",
        "nodes": "depset[struct]: all reachable nodes, postorder (deps first).",
        "reaches_mutated": "bool: whether this target is the mutated crate or " +
                           "depends on something that is, and therefore may " +
                           "have to be rebuilt per mutant. Always True when " +
                           "the `mutated_crate` parameter is unset.",
    },
)

MutationCrateAttrsInfo = provider(
    doc = "A crate's own rule attributes that feed rustc argument construction.",
    fields = {
        "crate_attrs": "struct: `crate_rule_attrs` for the visited target.",
    },
)

def _crate_attrs_aspect_impl(_target, ctx):
    return [MutationCrateAttrsInfo(crate_attrs = crate_rule_attrs(ctx))]

# Deliberately no `attr_aspects`: `rust_mutation_test` reads this off exactly
# one target, the one named by `crate`, and nothing else. It used to ride along
# on `MutationCompilePlanInfo`, which meant every node in the reachable graph
# built and carried a struct that only one of them would ever be asked for.
#
# No API adapter either -- `crate_rule_attrs` reads `ctx.rule.attr` by name --
# so both entry points share this one aspect. Being api-agnostic also means
# there is exactly one of it, rather than two that would each have to be
# declared on the `crate` attribute.
crate_attrs_aspect = aspect(implementation = _crate_attrs_aspect_impl)

# How the mutated crate reaches the aspect.
#
# The aspect needs to know which crate is being mutated, so that it builds a
# compile model only for the nodes a mutation can reach. Bazel will not let it
# be told directly: every string parameter of an aspect must declare `values`,
# and the set of crate labels a consumer might name is not closed.
#
# So the label is hashed into a bucket, and the *bucket* is the parameter. The
# aspect asks "could this target be the mutated crate?" rather than "is it?",
# and answers yes for the real one plus, on a hash collision, some unrelated
# node. That is safe in the only direction that matters: the modelled set is
# always a superset of the rebuild set, never a subset, so nothing that has to
# be rebuilt goes unmodelled. `_check_every_rebuilt_node_was_modeled` is the
# assertion that this reasoning holds.
#
# 12 bits is chosen against the two costs it sits between: a smaller space
# models nodes nobody will rebuild, and a larger one is a longer `values` list
# held for the life of the server. At 4096 buckets a thousand-node graph
# collides with the mutated crate about once in four builds, and a collision
# costs only that node's reverse-reachable set.
_BUCKET_MASK = 0xfff

MUTATED_CRATE_BUCKETS = [""] + [str(i) for i in range(_BUCKET_MASK + 1)]

def mutated_crate_bucket(label):
    """The aspect-parameter bucket for a crate label.

    Args:
        label (str): The canonical label of the crate being mutated.

    Returns:
        str: The bucket, one of `MUTATED_CRATE_BUCKETS`.
    """
    return str(hash(label) & _BUCKET_MASK)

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

def _collect_transitive(ctx):
    """Gather plan info from every attribute the aspect follows.

    Args:
        ctx (ctx): The aspect context.

    Returns:
        struct: `nodes` (list[depset]) the dependencies' node sets,
        `reaches_mutated` (bool) whether any of them reaches the mutated crate,
        and `direct_keys` (list[str]) the keys of those that have a node of
        their own.
    """
    nodes = []
    direct_keys = []
    reaches_mutated = False
    for attr_name in _ASPECT_ATTRS:
        attr_value = getattr(ctx.rule.attr, attr_name, None)
        if attr_value == None:
            continue
        deps = attr_value if type(attr_value) == "list" else [attr_value]
        for dep in deps:
            if type(dep) != "Target":
                continue
            if MutationCompilePlanInfo in dep:
                plan = dep[MutationCompilePlanInfo]
                nodes.append(plan.nodes)
                reaches_mutated = reaches_mutated or plan.reaches_mutated
                if plan.node:
                    direct_keys.append(plan.node.key)
    return struct(
        nodes = nodes,
        reaches_mutated = reaches_mutated,
        direct_keys = direct_keys,
    )

def _direct_dep_keys(crate_info, attr_keys):
    """Keys of the nodes this crate's compilation depends on.

    Two sources, because neither alone is the edge set `compute_rebuild_set`
    needs:

    * `CrateInfo.deps`/`proc_macro_deps` -- what the crate links against.
    * the rule attributes this aspect follows. These additionally catch
      `rust_test(crate = ":lib")`, which recompiles the library's own sources
      with `--test` rather than linking its rlib and so has no link edge to it
      at all. Without this edge the test binary would not be rebuilt when
      `:lib` is mutated, and every mutant would be reported MISSED against a
      binary compiled from un-mutated sources.

    Keeping both here is what lets `compute_rebuild_set` and this aspect's own
    `reaches_mutated` agree on which nodes a mutation can reach. They have to:
    the rule refuses to emit a plan naming a node the aspect did not model.

    Args:
        crate_info (CrateInfo): The visited crate.
        attr_keys (list[str]): `_collect_transitive`'s `direct_keys`.

    Returns:
        tuple: The keys, deduplicated. A tuple because nodes are stored in a
        depset, whose elements must be immutable, and a struct holding a list
        counts as mutable.
    """
    keys = {}
    for dep in crate_info.deps.to_list() + crate_info.proc_macro_deps.to_list():
        dep_crate = getattr(dep, "crate_info", None)
        if dep_crate:
            keys[_node_key(dep_crate)] = True
    for key in attr_keys:
        keys[key] = True
    return tuple(keys.keys())

def mutation_plan_aspect_impl(target, ctx, api):
    """The aspect body, shared by both rulesets.

    Args:
        target (Target): The visited target.
        ctx (ctx): The aspect context.
        api (struct): The rules_rust API adapter this variant is built around.

    Returns:
        list: A single `MutationCompilePlanInfo`.
    """
    transitive = _collect_transitive(ctx)
    transitive_nodes = transitive.nodes

    # Mirrors `compute_rebuild_set`'s edge rule one node at a time: a node is
    # maybe-rebuilt if it *is* the mutated crate or if any dependency is. The
    # source-sharing half of that rule is not mirrored here; see `_emit_plan`,
    # which fails loudly if it ever finds a rebuild-set node this missed.
    bucket = ctx.attr.mutated_crate_bucket
    reaches_mutated = transitive.reaches_mutated or (
        bucket != "" and mutated_crate_bucket(str(target.label)) == bucket
    )

    # An empty bucket means "no mutated crate named", which is what the rule
    # looks like when used directly rather than through the macro. Model
    # everything, as this aspect always used to.
    modeled = bucket == "" or reaches_mutated

    crate_info = None
    if api.rust_common.crate_info in target:
        crate_info = target[api.rust_common.crate_info]
    elif api.rust_common.test_crate_info in target:
        crate_info = target[api.rust_common.test_crate_info].crate

    if not crate_info:
        # A non-Rust node, e.g. a test wrapper. Pass the walk through it rather
        # than stopping: the inner test binary is on the other side.
        return [MutationCompilePlanInfo(
            kind = ctx.rule.kind,
            node = None,
            nodes = depset(transitive = transitive_nodes, order = "postorder"),
            reaches_mutated = reaches_mutated,
        )]

    # The path this artifact has in reconstructed rustc arguments. Any
    # dependent's `--extern=<name>=<path>` names exactly this string, which is
    # what lets the runner redirect it at a rebuilt artifact.
    output_path = stripped_path(crate_info.output)

    # Everything up to here is derived from providers the target already has.
    # What follows -- `node_compile_model` -- declares five actions per node and
    # is by far the expensive part of this aspect, so it runs only for nodes
    # that might actually be rebuilt.
    node_model = None
    if modeled:
        node_model = node_compile_model(
            ctx = ctx,
            rule_attr = ctx.rule.attr,
            rule_file = ctx.rule.file,
            rule_files = ctx.rule.files,
            target = target,
            crate = crate_info,
            args_writer = ctx.executable._mutation_args_writer,
            api = api,
            name_suffix = bucket,
        )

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
        direct_dep_keys = _direct_dep_keys(crate_info, transitive.direct_keys),
        # False means the fields below are all None/empty: this node was judged
        # unreachable from the mutated crate, so no compile model was built for
        # it. `_emit_plan` refuses to emit a plan that rebuilds such a node.
        modeled = modeled,
        # The node's `CARGO_MANIFEST_DIR`, workspace-relative. Its package
        # directory, which the crate root's own directory is not.
        manifest_dir = node_model.manifest_dir if node_model else None,
        # Checked at analysis time, because the runner links with rustc and
        # this mode does not.
        uses_cc_common_link = node_model.uses_cc_common_link if node_model else False,
        params_path = node_model.params_file.short_path if node_model else None,
        inputs_path = node_model.inputs_file.short_path if node_model else None,
        rustc_env_path = node_model.rustc_env_file.short_path if node_model else None,
        rustc_env_files_path = (
            node_model.rustc_env_files_list.short_path if node_model else None
        ),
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
        ) if node_model else depset(),
    )

    # `postorder` puts dependencies before dependents, which is exactly the
    # order the runner must recompile in — no topological sort needed.
    return [MutationCompilePlanInfo(
        kind = ctx.rule.kind,
        node = node,
        nodes = depset([node], transitive = transitive_nodes, order = "postorder"),
        reaches_mutated = reaches_mutated,
    )]

def make_mutation_plan_aspect(implementation, api):
    """Build the plan aspect for one ruleset.

    Called from the per-ruleset leaf files rather than here, so that loading one
    ruleset's entry point never loads the other's adapter.

    `mutated_crate_bucket` is an aspect *parameter*, so it is part of this
    aspect's identity: two mutation tests whose crates land in different buckets
    apply two distinct aspects to a shared dependency, and neither reuses the
    other's analysis. That is the trade being made. Before it, one application
    per target was shared by every mutation test in the build, but each one
    modelled the entire reachable closure -- five actions per node, for every
    node, almost all of which the runner would never rebuild. Modelling only the
    maybe-rebuilt path is a much larger saving than the sharing it costs, and
    the un-parameterized behaviour is still available by leaving the attribute
    empty.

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
            # Filled from the rule attribute of the same name, which the macro
            # sets. Empty means "model the whole closure".
            "mutated_crate_bucket": attr.string(values = MUTATED_CRATE_BUCKETS),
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

def compute_rebuild_set(nodes, mutated_key):
    """Nodes that must be recompiled when `mutated_key`'s crate is mutated.

    A single forward pass over the postorder list. A node is in the set if it
    is the mutated crate, or if any of its direct dependencies already is.
    Because postorder guarantees dependencies come first, one pass is enough.

    `direct_dep_keys` is wider than "what this crate links against" precisely
    so that this rule is enough: it also carries the attribute edges the plan
    aspect follows, which is what catches `rust_test(crate = ":lib")`. That
    shape compiles the library's own sources a second time with `--test` rather
    than linking its rlib, so there is no *link* edge from the test binary to
    the crate under mutation, and following only link edges would leave it
    un-rebuilt -- every mutant reported MISSED against a binary compiled from
    un-mutated sources, in the most common way to configure this rule.

    This used to be phrased as "or it shares a source file with the mutated
    crate", which caught the same shape by its symptom. It also caught it in
    reverse: mutating the `rust_test` claimed the library *below* it, which is
    never rebuilt into anything and which the aspect no longer models.

    Nothing may be pruned from this set. rustc records a Strict Version Hash
    per dependency, so leaving an intermediate crate un-rebuilt produces
    `found possibly newer version of crate 'X'` rather than a usable binary.
    The reverse-transitive closure is the *minimum correct* set, not a budget
    to optimize against.

    Args:
        nodes (list[struct]): Reachable nodes in postorder.
        mutated_key (str): Key of the crate being mutated.

    Returns:
        list[struct]: The nodes to rebuild, in compile order.
    """
    rebuild_keys = {mutated_key: True}
    rebuild_order = []
    for node in nodes:
        if node.key == mutated_key:
            rebuild_order.append(node)
            continue

        for dep_key in node.direct_dep_keys:
            if dep_key in rebuild_keys:
                rebuild_keys[node.key] = True
                rebuild_order.append(node)
                break
    return rebuild_order
