#!/usr/bin/env bash
# A mutant that never terminates must be reported TIMEOUT, in bounded time.
#
# Before timeouts existed there was no bound at all: the runner blocked in
# Command::output() until Bazel killed the whole target, so the campaign
# produced no report whatsoever. This is the regression test for that.

set -euo pipefail

# A `shard_count` on this target would otherwise be inherited by the mutation
# test, which would silently run a fraction of the mutants and report the rest
# as untested.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

started="${SECONDS}"

set +e
output="$(./test/infinite_loop_example_mutation_test 2>&1)"
status=$?
set -e

elapsed=$((SECONDS - started))

if [[ "${status}" -ne 0 ]]; then
  echo "Expected fail_on = [\"missed\"] to tolerate the timeout, got status ${status}."
  echo "${output}"
  exit 1
fi

if ! grep -q "TIMEOUT" <<<"${output}"; then
  echo "Expected the non-terminating mutant to be reported as TIMEOUT."
  echo "${output}"
  exit 1
fi

if ! grep -q "Timed out mutants:" <<<"${output}"; then
  echo "Expected timed out mutants to be listed."
  echo "${output}"
  exit 1
fi

# Upstream reserves exit code 3 for timeouts, and it outranks "found problems".
if ! grep -q "MUTANTS_EXIT_CODE: 3 (Timeout)" <<<"${output}"; then
  echo "Expected the upstream timeout exit code to be reported."
  echo "${output}"
  exit 1
fi

# With test_timeout_secs = 5 and two non-terminating mutants, the whole run is
# comfortably inside this. The point is that it terminates at all.
if [[ "${elapsed}" -gt 200 ]]; then
  echo "Expected the campaign to be bounded, took ${elapsed}s."
  echo "${output}"
  exit 1
fi

# A timeout is in the default fail_on, so the same fixture must fail there.
set +e
strict_output="$(./test/infinite_loop_strict_example_mutation_test 2>&1)"
strict_status=$?
set -e

if [[ "${strict_status}" -eq 0 ]]; then
  echo "Expected the default fail_on (which includes \"timeout\") to fail the target."
  echo "${strict_output}"
  exit 1
fi

if ! grep -q "Mutation testing failed:.*timeout" <<<"${strict_output}"; then
  echo "Expected the failure message to name the timeout outcome."
  echo "${strict_output}"
  exit 1
fi
