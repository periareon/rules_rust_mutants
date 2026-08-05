#!/usr/bin/env bash
# The mutant compile has to reproduce how the crate under test is really built.
#
# Two things are easy to lose, and both fail the baseline rather than producing
# a wrong verdict -- which is the only reason this test can assert on exit
# status alone:
#
#   * the crate's `crate_features`, which decide which code exists at all;
#   * `CARGO_MANIFEST_DIR`, which is the crate's *package* directory and not
#     the directory holding its crate root.
#
# The rule's own compile model is covered by the non-manual targets in this
# package. These two go through `test_targets`, so the same values have to
# arrive through the plan aspect and the staged tree instead.
#
# The aspect has always read the crate's real attributes -- it visits the crate
# rule itself -- so the features half of this is a guard against that changing,
# not a reproduction. The manifest directory half is a reproduction: the staged
# tree derived it from the crate root's own directory.

set -euo pipefail

# A future `shard_count` on this target would otherwise be inherited by the
# mutation tests and silently shard them.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

expect_success() {
  local target="$1"
  local explanation="$2"
  local output status

  set +e
  output="$(./test/"${target}" 2>&1)"
  status=$?
  set -e

  if [[ "${status}" -ne 0 ]]; then
    echo "Expected //test:${target} to succeed, got status ${status}."
    echo "${explanation}"
    echo "${output}"
    exit 1
  fi

  # A baseline that never compiled is reported rather than thrown, so the
  # campaign can still exit 0 in configurations that tolerate it.
  if grep -q "Baseline" <<<"${output}"; then
    echo "//test:${target} reported a broken baseline."
    echo "${explanation}"
    echo "${output}"
    exit 1
  fi

  echo "${output}"
}

features_output="$(expect_success \
  crate_features_test_targets_mutation_test \
  "The crate's crate_features did not reach the rebuild of its own node.")"

# The rebuild really happened, rather than the single-crate fallback quietly
# standing in for it.
if ! grep -q "Rebuilding" <<<"${features_output}"; then
  echo "Expected the plan path to rebuild the crate."
  echo "${features_output}"
  exit 1
fi

manifest_output="$(expect_success \
  manifest_dir_test_targets_mutation_test \
  "CARGO_MANIFEST_DIR did not point at the crate's staged package directory.")"

if ! grep -q "Rebuilding" <<<"${manifest_output}"; then
  echo "Expected the plan path to rebuild the crate."
  echo "${manifest_output}"
  exit 1
fi

echo "Crate features and CARGO_MANIFEST_DIR survive the plan path."
