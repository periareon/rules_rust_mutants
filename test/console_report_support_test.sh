#!/usr/bin/env bash
# `console_report` decides how much of the report reaches stdout.
#
# The artifacts under `mutants.out` are the same in every mode; this is only
# about what a reader sees in the test log. The three modes are checked against
# each other over one crate, since the point of each is what it prints *less*
# of than the next.

set -euo pipefail

# A `shard_count` on this target would otherwise be inherited by the mutation
# test, which would silently run a fraction of the mutants and report the rest
# as untested.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

# Every mode fails: the crate has surviving mutants. A mode that changed the
# verdict rather than the volume would be a bug.
run_mode() {
  local mode="$1"
  set +e
  local output
  output="$(./test/survivor_console_${mode}_mutation_test 2>&1)"
  local status=$?
  set -e
  if [[ "${status}" -eq 0 ]]; then
    echo "console_report=${mode} should still fail on surviving mutants."
    echo "${output}"
    exit 1
  fi
  printf '%s' "${output}"
}

expect() {
  local mode="$1" pattern="$2" output="$3"
  if ! grep -q -- "${pattern}" <<<"${output}"; then
    echo "console_report=${mode} should print a line matching '${pattern}'."
    echo "${output}"
    exit 1
  fi
}

reject() {
  local mode="$1" pattern="$2" output="$3"
  if grep -q -- "${pattern}" <<<"${output}"; then
    echo "console_report=${mode} should not print a line matching '${pattern}'."
    echo "${output}"
    exit 1
  fi
}

summary="$(run_mode summary)"
missed="$(run_mode missed)"
full="$(run_mode full)"

# summary: the numbers and the verdict, and nothing per-mutant.
expect summary "mutants tested:" "${summary}"
expect summary "MUTANTS_EXIT_CODE:" "${summary}"
expect summary "Full diffs are in mutants.out/diff/" "${summary}"
expect summary "Mutation testing failed:" "${summary}"
reject summary " - MISSED" "${summary}"
reject summary "Missed mutants" "${summary}"
reject summary "@@" "${summary}"

# missed (the default): every missed mutant by name, but no diff bodies and no
# flat per-verdict list — that one is mostly CAUGHT lines saying what the
# categorised lists below already say.
expect missed "Missed mutants" "${missed}"
expect missed "  - test/survivor/" "${missed}"
expect missed "Full diffs are in mutants.out/diff/" "${missed}"
reject missed " - MISSED" "${missed}"
reject missed " - CAUGHT" "${missed}"
reject missed "@@" "${missed}"
reject missed "+++ " "${missed}"

# full: the flat verdict list and the diffs as well, and no pointer at the
# artifacts, because nothing was left out of the console.
expect full " - MISSED" "${full}"
expect full " - CAUGHT" "${full}"
expect full "Missed mutants" "${full}"
expect full "@@" "${full}"
expect full "+++ " "${full}"
reject full "Full diffs are in mutants.out/diff/" "${full}"
