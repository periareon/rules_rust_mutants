#!/usr/bin/env bash

set -euo pipefail

# A `shard_count` on this target would otherwise be inherited by the mutation
# test, which would silently run a fraction of the mutants and report the rest
# as untested.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

# Read back by `inherited_env_is_visible`, which only sees it because the
# mutation target lists it in `env_inherit`. The campaign scrubs everything
# else, so a variable set here and not listed there would not arrive.
export MUTATION_ENV_INHERITED="from-the-outside"
export MUTATION_ENV_NOT_INHERITED="should_not_be_visible"

set +e
output="$(./test/env_example_mutation_test 2>&1)"
status=$?
set -e

if [[ "${status}" -ne 0 ]]; then
  echo "Expected env mutation target to succeed, got status ${status}."
  echo "${output}"
  exit 1
fi

# The baseline runs every test in the crate, so a variable that failed to
# arrive fails the baseline rather than showing up as a mutation result.
if ! grep -q "Mutation Testing Summary" <<<"${output}"; then
  echo "Expected mutation summary output; the baseline probably failed."
  echo "${output}"
  exit 1
fi
