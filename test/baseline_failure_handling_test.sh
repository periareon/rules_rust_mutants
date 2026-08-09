#!/usr/bin/env bash
# The two ways a baseline can be unusable.
#
# The obvious one is failing tests: nothing after it would mean anything. The
# subtle one is a baseline that passes having run *nothing*, which the outcome
# taxonomy is happy with -- exit 0 is exit 0 -- and which then scores every
# mutant MISSED against a suite that could never have caught one. That reads
# exactly like a crate with weak tests, so it has to be rejected rather than
# reported.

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

# A crate with no tests at all. The binary exits 0 having run nothing.
set +e
empty="$(./test/no_tests_example_mutation_test 2>&1)"
empty_status=$?
set -e

if [[ "${empty_status}" -eq 0 ]]; then
  echo "A baseline that ran no tests must not pass."
  echo "${empty}"
  exit 1
fi

if ! grep -q "exited 0, but ran no tests" <<<"${empty}"; then
  echo "Expected the run to say the baseline ran nothing."
  echo "${empty}"
  exit 1
fi

# Reported as a broken baseline rather than as a mutation result, since no
# mutant was scored at all.
if ! grep -q "MUTANTS_EXIT_CODE: 4 (BaselineFailed)" <<<"${empty}"; then
  echo "Expected an empty baseline to be reported as BaselineFailed."
  echo "${empty}"
  exit 1
fi

# The negative control for the tripwire: a crate whose tests do not go through
# libtest still runs. Its harness prints nothing libtest-shaped, so a check that
# guessed from the absence of a test report would fail this working setup.
set +e
custom="$(./test/custom_harness_mutation_test 2>&1)"
custom_status=$?
set -e

if [[ "${custom_status}" -ne 0 ]]; then
  echo "A crate with its own test harness must still be mutation-testable."
  echo "${custom}"
  exit 1
fi

# And it really caught mutants, rather than passing because nothing ran.
if ! grep -qE "^  test/custom_harness/lib\.rs:.* - CAUGHT$" <<<"${custom}"; then
  echo "Expected the custom harness to catch mutants."
  echo "${custom}"
  exit 1
fi

if grep -q "MISSED" <<<"${custom}"; then
  echo "The custom harness covers every mutant; a MISSED means --test was used."
  echo "${custom}"
  exit 1
fi

echo "An unusable baseline is rejected, and a non-libtest harness still works."
