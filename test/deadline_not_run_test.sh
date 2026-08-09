#!/usr/bin/env bash
# A run the Bazel deadline cut short must fail, not pass quietly.
#
# The runner stops claiming mutants shortly before Bazel would SIGKILL it, so
# that a target which is too big for its `size`/`timeout` still produces a
# report. That is worth having -- but for as long as such a run exited 0, a
# target whose timeout was chronically too small evaluated a handful of mutants,
# or none at all, and stayed green forever. Nothing about the output of a
# passing run distinguished it from one that tested everything.
#
# `not_run` is therefore in the default `fail_on`, and is still removable for a
# target that deliberately samples.
#
# `TEST_TIMEOUT` is what Bazel sets from `size`/`timeout`, and the runner
# subtracts a 15s margin from it. A value just above that margin leaves a
# deadline so close that the per-scenario reserve exceeds it as soon as the
# baseline is done, so no mutant is ever claimed. The baseline itself is not
# deadline-checked, so the run still gets far enough to report.

set -euo pipefail

# A `shard_count` on this target would otherwise be inherited by the mutation
# tests and silently drop mutants for a reason that has nothing to do with the
# deadline.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

readonly SQUEEZED_TIMEOUT=16

# The default `fail_on`, which includes `not_run`.
set +e
output="$(TEST_TIMEOUT="${SQUEEZED_TIMEOUT}" ./test/multifile_example_mutation_test 2>&1)"
status=$?
set -e

fail() {
  echo "$1"
  echo "${output}"
  exit 1
}

if [[ "${status}" -eq 0 ]]; then
  fail "A deadline-truncated run must not pass under the default \`fail_on\`."
fi

if ! grep -q "were not run because the Bazel test timeout was approaching" <<<"${output}"; then
  fail "Expected the run to say why mutants were skipped."
fi

# The verdict has to name `not_run`, so the failure is attributable rather than
# looking like a mutation escaped.
if ! grep -qE "Mutation testing failed: .*[0-9]+ not_run" <<<"${output}"; then
  fail "Expected the failure to be attributed to not_run."
fi

# And has to say how to get a complete run, since raising the timeout is
# almost always the right fix rather than silencing the check.
if ! grep -q "Raise \`timeout\`/\`size\`" <<<"${output}"; then
  fail "Expected the run to say how to get full coverage."
fi

# The escape hatch: a target that removes `not_run` from `fail_on` tolerates a
# partial run. `shardable_mutation_test` sets `fail_on = []`.
set +e
tolerant_output="$(TEST_TIMEOUT="${SQUEEZED_TIMEOUT}" ./test/shardable_mutation_test 2>&1)"
tolerant_status=$?
set -e

if [[ "${tolerant_status}" -ne 0 ]]; then
  echo "A target that dropped \`not_run\` from \`fail_on\` must tolerate a partial run."
  echo "${tolerant_output}"
  exit 1
fi

# Tolerated, but never silent: the skipped mutants are still reported.
if ! grep -q "were not run because the Bazel test timeout was approaching" <<<"${tolerant_output}"; then
  echo "Skipped mutants must be reported even when they do not fail the target."
  echo "${tolerant_output}"
  exit 1
fi

# The negative control. Without the squeeze the same target passes and says
# nothing about skipped mutants, so the assertions above are really about the
# deadline and not about something permanently broken in the fixture.
set +e
full_output="$(./test/multifile_example_mutation_test 2>&1)"
full_status=$?
set -e

if [[ "${full_status}" -ne 0 ]]; then
  echo "The fixture must pass when given enough time; got status ${full_status}."
  echo "${full_output}"
  exit 1
fi

if grep -q "were not run" <<<"${full_output}"; then
  echo "An unsqueezed run must not skip anything."
  echo "${full_output}"
  exit 1
fi

echo "A deadline-truncated run fails, and says why."
