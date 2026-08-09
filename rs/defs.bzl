"""# rules_rust_mutants for rules_rs

`rust_mutation_test` for crates built with [`@rules_rs`](https://github.com/hermeticbuild/rules_rs).

Identical to the rule in `//:defs.bzl` in every respect except which Rust rule
set it reads `CrateInfo` from, reconstructs rustc arguments with, and resolves
its toolchain against. Which one a crate needs is not a choice: Starlark
provider identity includes the repository that defines it, so a crate built by
one ruleset is invisible to the other, and loading the wrong entry point fails
at analysis with a message naming the right one.

It is a separate load path rather than an attribute because loading it is what
fetches rules_rs's patched `rules_rust` repository. A consumer on stock
`rules_rust` never loads this file and never pays for that fetch.

```python
load("@rules_rust_mutants//rs:defs.bzl", "rust_mutation_test")
load("@rules_rs//rs:rust_library.bzl", "rust_library")

rust_library(
    name = "my_lib",
    srcs = ["lib.rs"],
)

rust_mutation_test(
    name = "my_lib_mutation_test",
    crate = ":my_lib",
)
```

See `//:defs.bzl` for the rule's behaviour and the attribute reference.
"""

# Aliased rather than loaded under its own name: Bazel does not re-export a
# symbol a `.bzl` file merely loaded, so `load("//rs:defs.bzl", "rust_mutation_test")`
# would not resolve without the assignment below.
load(
    "//private:mutation_test_rules_rs.bzl",
    _rust_mutation_test = "rust_mutation_test",
)

rust_mutation_test = _rust_mutation_test
