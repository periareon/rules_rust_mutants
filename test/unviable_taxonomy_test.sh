#!/usr/bin/env bash
# A mutant that does not compile is UNVIABLE, not CAUGHT.
#
# Scoring an unviable mutant as caught inflates the score: failing to build
# says nothing about whether the tests would have noticed the behaviour
# change. This is the regression test for that.

set -euo pipefail

# A `shard_count` on this target would otherwise be inherited by the mutation
# test, which would silently run a fraction of the mutants and report the rest
# as untested.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

set +e
output="$(./test/unviable_example_mutation_test 2>&1)"
status=$?
set -e

if [[ "${status}" -ne 0 ]]; then
  echo "Expected an unviable mutant not to fail the target under the default fail_on."
  echo "${output}"
  exit 1
fi

if ! grep -q "Unviable mutants (did not compile" <<<"${output}"; then
  echo "Expected the mutant that cannot compile to be reported as UNVIABLE."
  echo "${output}"
  exit 1
fi

# The fixture has 4 mutants: 3 that compile and are caught, 1 that does not.
# The score must be over the 3 viable ones, not all 4.
if ! grep -q "Caught 3 of 3 viable mutants (100%); 1 unviable excluded" <<<"${output}"; then
  echo "Expected the score to be reported over viable mutants only."
  echo "${output}"
  exit 1
fi

if ! grep -q "1 unviable" <<<"${output}"; then
  echo "Expected the summary line to count the unviable mutant."
  echo "${output}"
  exit 1
fi

if ! grep -q "MUTANTS_EXIT_CODE: 0 (Success)" <<<"${output}"; then
  echo "Expected an unviable-only run to compute upstream exit code 0."
  echo "${output}"
  exit 1
fi

# Opting in must make the same mutant fail the target.
set +e
strict_output="$(./test/unviable_strict_example_mutation_test 2>&1)"
strict_status=$?
set -e

if [[ "${strict_status}" -eq 0 ]]; then
  echo "Expected fail_on = [..., \"unviable\"] to fail the target."
  echo "${strict_output}"
  exit 1
fi

if ! grep -q "Mutation testing failed: 1 unviable" <<<"${strict_output}"; then
  echo "Expected the failure message to name the unviable outcome."
  echo "${strict_output}"
  exit 1
fi
