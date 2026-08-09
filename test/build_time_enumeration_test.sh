#!/usr/bin/env bash
# Enumeration happens once, in a build action, and a campaign loads the result.
#
# It used to happen inside every test action: a four-shard campaign enumerated
# the whole crate four times per run, and Bazel could cache none of it. Moving
# it is only sound if the list a build action produces is the list the campaign
# would have produced for itself, so that is what this compares -- through the
# escape hatch that makes a campaign enumerate anyway.
#
# The generated-source fixture is the interesting half: that crate's sources sit
# at one path in the exec root, where the action reads them, and at another in
# the runfiles tree, which is what its mutants have to be named after.

set -euo pipefail

# A `shard_count` on this target would otherwise be inherited by the mutation
# test, which would silently run a fraction of the mutants and report the rest
# as untested.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

verdicts() {
  grep -E "^  .*\.rs:[0-9]+:[0-9]+: .* - [A-Z]+$" <<<"$1" || true
}

run() {
  local output status
  set +e
  output="$("$@" 2>&1)"
  status=$?
  set -e
  if [[ "${status}" -ne 0 ]]; then
    echo "Expected $* to succeed, got ${status}." >&2
    echo "${output}" >&2
    exit 1
  fi
  printf '%s' "${output}"
}

compare() {
  local target="$1"

  local from_action from_campaign
  from_action="$(run "./test/${target}")"
  from_campaign="$(run env RUST_MUTATION_TEST_ENUMERATE_AT_RUNTIME=1 "./test/${target}")"

  # The line only a campaign that enumerated for itself can print. Its absence
  # in the first run is what says the work really moved.
  if grep -q "Generating mutants with cargo-mutants" <<<"${from_action}"; then
    echo "${target} enumerated inside the test action; that is the build action's job."
    echo "${from_action}"
    exit 1
  fi
  if ! grep -q "Generating mutants with cargo-mutants" <<<"${from_campaign}"; then
    echo "The escape hatch did not make ${target} enumerate for itself."
    echo "${from_campaign}"
    exit 1
  fi

  if [[ -z "$(verdicts "${from_action}")" ]]; then
    echo "${target} produced no verdicts to compare."
    echo "${from_action}"
    exit 1
  fi

  # Mutant for mutant, in order: the list decides which mutants exist, what
  # they are called, and -- under `shard_count` -- which shard owns each one.
  if [[ "$(verdicts "${from_action}")" != "$(verdicts "${from_campaign}")" ]]; then
    echo "${target}: enumerating at build time changed the mutants."
    diff <(verdicts "${from_campaign}") <(verdicts "${from_action}") || true
    exit 1
  fi
}

compare multifile_example_mutation_test
compare generated_source_mutation_test

echo "Build-time enumeration produces exactly what a campaign would have."
