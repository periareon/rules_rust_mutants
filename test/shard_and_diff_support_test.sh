#!/usr/bin/env bash
# Narrowing a campaign must partition it, not sample it.
#
# Both sharding and `in_diff` decide which mutants a run is *responsible* for.
# A mutant that falls off the list is neither caught nor missed, so the failure
# to guard against is one that quietly drops mutants: the score still reads
# 100%, and nothing in the output says otherwise.
#
# `//test:sharded_example_mutation_test` covers the other half -- the
# `TEST_SHARD_STATUS_FILE` handshake -- by being sharded by Bazel for real.
# Without it Bazel fails the test outright.

set -euo pipefail

# This test drives the shard variables itself, so it must not inherit any.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

verdicts() {
  grep -E "^  .*\.rs:[0-9]+:[0-9]+: .* - [A-Z]+$" <<<"$1" || true
}

unsharded="$(./test/shardable_mutation_test 2>&1)"
expected="$(verdicts "${unsharded}" | sort)"
expected_count="$(wc -l <<<"${expected}")"

if [[ "${expected_count}" -lt 5 ]]; then
  echo "The fixture needs more mutants than shards for this to prove anything."
  echo "${unsharded}"
  exit 1
fi

check_sharding() {
  local target="$1" shards=3
  local collected="" k status_file

  for (( k = 0; k < shards; k++ )); do
    status_file="${TEST_TMPDIR}/shard_status_${k}"
    rm -f "${status_file}"

    local output
    output="$(env TEST_SHARD_INDEX="${k}" \
      TEST_TOTAL_SHARDS="${shards}" \
      TEST_SHARD_STATUS_FILE="${status_file}" \
      ./"${target}" 2>&1)"

    # Bazel fails a sharded test that never touches this file, regardless of
    # what the run itself did.
    if [[ ! -e "${status_file}" ]]; then
      echo "${target} shard ${k} did not touch TEST_SHARD_STATUS_FILE."
      echo "${output}"
      exit 1
    fi

    if ! grep -q "Shard $((k + 1)) of ${shards}" <<<"${output}"; then
      echo "${target} shard ${k} did not report which shard it was."
      echo "${output}"
      exit 1
    fi

    collected+="$(verdicts "${output}")"$'\n'
  done

  local got
  got="$(grep -v '^$' <<<"${collected}" | sort)"

  # Sorted-union equality catches a shard that dropped mutants; comparing the
  # line counts as well catches one that ran the same mutant twice, which would
  # otherwise cancel out in the union.
  if [[ "${got}" != "${expected}" ]]; then
    echo "${target}: the shards do not partition the mutant list."
    diff <(echo "${expected}") <(echo "${got}") || true
    exit 1
  fi
  if [[ "$(wc -l <<<"${got}")" -ne "${expected_count}" ]]; then
    echo "${target}: shards overlap; some mutant was evaluated more than once."
    exit 1
  fi
}

check_sharding "test/shardable_mutation_test"
check_sharding "test/shardable_round_robin_mutation_test"

# `in_diff`: only mutants on a changed line are evaluated.
diff_output="$(./test/in_diff_mutation_test 2>&1)"
diff_verdicts="$(verdicts "${diff_output}")"

if [[ -z "${diff_verdicts}" ]]; then
  echo "Expected the diff to select the mutants of test/multifile/math.rs."
  echo "${diff_output}"
  exit 1
fi

if grep -qv "^  test/multifile/math\.rs:" <<<"${diff_verdicts}"; then
  echo "The diff only touches math.rs, so nothing from lib.rs should be evaluated."
  echo "${diff_verdicts}"
  exit 1
fi

if [[ "$(wc -l <<<"${diff_verdicts}")" -ge "${expected_count}" ]]; then
  echo "in_diff selected everything; it is not narrowing anything."
  echo "${diff_output}"
  exit 1
fi

# A change that touches no Rust source has nothing to mutation-test, which is a
# success and not an error.
set +e
docs_output="$(./test/in_diff_docs_only_mutation_test 2>&1)"
docs_status=$?
set -e

if [[ "${docs_status}" -ne 0 ]]; then
  echo "Expected a docs-only diff to succeed having evaluated nothing, got ${docs_status}."
  echo "${docs_output}"
  exit 1
fi

if ! grep -q "changes none of the sources this target mutates" <<<"${docs_output}"; then
  echo "Expected the runner to say the diff touched nothing it mutates."
  echo "${docs_output}"
  exit 1
fi

echo "Shards partition the mutant list, and in_diff narrows it to changed lines."
