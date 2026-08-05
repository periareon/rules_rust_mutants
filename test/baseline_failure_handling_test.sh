#!/usr/bin/env bash

set -euo pipefail

# A `shard_count` on this target would otherwise be inherited by the mutation
# test, which would silently run a fraction of the mutants and report the rest
# as untested.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

set +e
output="$(./test/failing_baseline_mutation_test 2>&1)"
status=$?
set -e

if [[ "${status}" -eq 0 ]]; then
  echo "Expected failing baseline mutation target to fail, but it succeeded."
  echo "${output}"
  exit 1
fi

if ! grep -q "Baseline tests failed" <<<"${output}"; then
  echo "Expected baseline test failure message in output."
  echo "${output}"
  exit 1
fi
