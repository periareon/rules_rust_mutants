#!/usr/bin/env bash
# Tripwire for the `cargo mutants --list --json --diff --Zmutate-file` contract.
#
# The runner does not link cargo-mutants as a library; it parses this JSON. A
# version bump that changes the shape would otherwise surface as mutants
# silently going missing rather than as a build failure, so assert the fields
# the runner actually reads.

set -euo pipefail

# A `shard_count` on this target would otherwise be inherited by the mutation
# test, which would silently run a fraction of the mutants and report the rest
# as untested.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

cargo_mutants="private/cargo_mutants"
fixture="test/lib.rs"

fail() {
  echo "$@" >&2
  echo "--- cargo-mutants JSON ---" >&2
  echo "${json:-<empty>}" >&2
  exit 1
}

json="$("./${cargo_mutants}" mutants --list --json --diff --Zmutate-file "${fixture}")"

# A JSON array of mutant objects.
[[ "${json}" == \[* ]] || fail "Expected the mutant list to be a JSON array."

# Fields the runner reads. `name` and `diff` drive mutant identity and source
# patching; `span.start.line`/`span.end.line` bound the diff post-condition;
# `file` is the path the runner rewrites from basename to workspace-relative.
for key in '"name":' '"diff":' '"file":' '"genre":' '"span":' '"line":' '"column":'; do
  grep -q -- "${key}" <<<"${json}" || fail "Expected key ${key} in the mutant JSON."
done

# `--diff` must produce a unified diff the runner can apply.
grep -q -- '@@ -' <<<"${json}" || fail "Expected a unified diff hunk header in the mutant JSON."

# `--Zmutate-file` reports paths relative to the mutated file's own directory,
# i.e. a bare basename. The runner compensates by rewriting these back to
# workspace-relative paths; if upstream ever emits a full path instead, that
# rewriting becomes a double-prefix bug and this assertion catches it.
grep -q -- '"file": "lib.rs"' <<<"${json}" ||
  fail "Expected --Zmutate-file to report 'file' as a bare basename."

echo "cargo-mutants JSON shape is intact."
