#!/usr/bin/env bash

set -euo pipefail

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

set +e
output="$(./test/survivor_allow_survivors_example_mutation_test 2>&1)"
status=$?
set -e

if [[ "${status}" -ne 0 ]]; then
  echo "Expected allow-survivors mutation target to succeed, got status ${status}."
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

if grep -q "Mutation testing failed:" <<<"${output}"; then
  echo "Did not expect strict survivor failure message when allow_survivors is enabled."
  echo "${output}"
  exit 1
fi
