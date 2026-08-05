#!/usr/bin/env bash

set -euo pipefail

# A `shard_count` on this target would otherwise be inherited by the mutation
# test, which would silently run a fraction of the mutants and report the rest
# as untested.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

output="$(./test/mutants_config_example_mutation_test 2>&1)"
status=$?

if [[ "${status}" -ne 0 ]]; then
  echo "Expected mutants-config mutation target to succeed with zero generated mutants, got status ${status}."
  echo "${output}"
  exit 1
fi

if ! grep -q "No mutations generated." <<<"${output}"; then
  echo "Expected no-mutants message in output when mutants_config filters all mutants."
  echo "${output}"
  exit 1
fi
