#!/usr/bin/env bash
# A test target whose harness broke must not be scored as a caught mutant.
#
# Scoring it CAUGHT is the dangerous outcome: it inflates the result with runs
# that never tested anything, and it looks exactly like a healthy campaign. The
# runner aborts with an explicit message instead.
#
# The second half is the counterweight. Classification is a heuristic, so it
# will sometimes call a genuinely flaky start an infrastructure error;
# `confirm_caught_runs` is the escape hatch for the other direction, where a
# single spurious *failure* would otherwise be credited as a catch.

set -euo pipefail

unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

set +e
infra_output="$(./test/infra_failure_mutation_test 2>&1)"
infra_status=$?
set -e

if [[ "${infra_status}" -eq 0 ]]; then
  echo "Expected the broken-harness target to fail rather than report results."
  echo "${infra_output}"
  exit 1
fi

if ! grep -q "failed for reasons unrelated to the mutant" <<<"${infra_output}"; then
  echo "Expected the runner to say why the failure was not the mutant's doing."
  echo "${infra_output}"
  exit 1
fi

if ! grep -q "127" <<<"${infra_output}"; then
  echo "Expected the harness exit code to be reported."
  echo "${infra_output}"
  exit 1
fi

# The decisive assertion: nothing was scored. A harness that never ran the
# tests must produce no verdict at all, not a favourable one.
if grep -qE " - CAUGHT$" <<<"${infra_output}"; then
  echo "A broken harness was credited as catching a mutant."
  echo "${infra_output}"
  exit 1
fi

# `confirm_caught_runs`: the fixture fails its first execution of the campaign
# and passes afterwards. With the hatch open the baseline is re-run and
# believed; without it the campaign dies on a baseline that is not really
# broken.
set +e
confirmed_output="$(./test/flaky_confirmed_mutation_test 2>&1)"
confirmed_status=$?
set -e

if [[ "${confirmed_status}" -ne 0 ]]; then
  echo "Expected confirm_caught_runs to ride out the flake, got ${confirmed_status}."
  echo "${confirmed_output}"
  exit 1
fi

if ! grep -q "^FLAKY: " <<<"${confirmed_output}"; then
  echo "Expected the re-run to be reported as FLAKY rather than passed over silently."
  echo "${confirmed_output}"
  exit 1
fi

# A real catch still survives the re-runs: every failing re-run leaves the
# verdict alone.
if ! grep -qE "^  test/flaky/lib\.rs:.* in scale - CAUGHT$" <<<"${confirmed_output}"; then
  echo "Expected mutants of flaky_lib::scale to still be caught."
  echo "${confirmed_output}"
  exit 1
fi

set +e
unconfirmed_output="$(./test/flaky_unconfirmed_mutation_test 2>&1)"
unconfirmed_status=$?
set -e

if [[ "${unconfirmed_status}" -eq 0 ]]; then
  echo "Expected the same fixture to fail without confirm_caught_runs;"
  echo "if it now passes, the flake fixture is no longer flaky and this test"
  echo "is no longer showing what the attribute is for."
  echo "${unconfirmed_output}"
  exit 1
fi

echo "Broken harnesses abort, and flaky failures are re-run rather than credited."
