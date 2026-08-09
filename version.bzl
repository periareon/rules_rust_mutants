"""rules_rust_mutants version"""

# Keep in lockstep with `module(version = ...)` in MODULE.bazel. The literal
# "0.70.0" in `print_migration_banner` (private/runner.rs) is *not* part of that
# lockstep: it names the release the scoring change shipped in, so it stays put
# as this version moves on.
VERSION = "0.70.0"
