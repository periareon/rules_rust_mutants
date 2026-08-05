#!/usr/bin/env bash

set -euo pipefail

# A `shard_count` on this target would otherwise be inherited by the mutation
# test, which would silently run a fraction of the mutants and report the rest
# as untested.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

set +e
output="$(./test/survivor_example_mutation_test 2>&1)"
status=$?
set -e

if [[ "${status}" -eq 0 ]]; then
  echo "Expected survivor example mutation target to fail when mutants survive."
  echo "${output}"
  exit 1
fi

if ! grep -q "MISSED" <<<"${output}"; then
  echo "Expected at least one missed (surviving) mutant in output."
  echo "${output}"
  exit 1
fi

if ! grep -q "Missed mutants" <<<"${output}"; then
  echo "Expected missed mutation details to be printed."
  echo "${output}"
  exit 1
fi

if ! grep -q "Mutation testing failed:" <<<"${output}"; then
  echo "Expected strict survivor failure message."
  echo "${output}"
  exit 1
fi
