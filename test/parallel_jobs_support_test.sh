#!/usr/bin/env bash
# `jobs` must change how long a campaign takes and nothing else.
#
# Both halves compare the parallel report against the sequential one line for
# line, which covers the two ways parallelism can go wrong here. Results
# appended as workers finish would come back interleaved. And workers sharing
# one staged tree would overwrite each other's mutated source, so a scenario
# would compile -- and score -- whichever mutation happened to be on disk. The
# second is the reason the chain fixture is here: it is the one that stages
# sources at all.

set -euo pipefail

unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

# The per-mutant verdict lines, which are the whole result of a campaign.
verdicts() {
  grep -E "^  .*\.rs:[0-9]+:[0-9]+: .* - [A-Z]+$" <<<"$1" || true
}

compare() {
  local name="$1" sequential_target="$2" parallel_target="$3"

  set +e
  local sequential parallel
  sequential="$(./"${sequential_target}" 2>&1)"
  parallel="$(./"${parallel_target}" 2>&1)"
  set -e

  if ! grep -q "Evaluating mutants with 4 parallel workers" <<<"${parallel}"; then
    echo "${name}: expected the parallel target to actually use four workers."
    echo "${parallel}"
    exit 1
  fi

  local sequential_verdicts parallel_verdicts
  sequential_verdicts="$(verdicts "${sequential}")"
  parallel_verdicts="$(verdicts "${parallel}")"

  if [[ -z "${sequential_verdicts}" ]]; then
    echo "${name}: the sequential run produced no verdicts to compare against."
    echo "${sequential}"
    exit 1
  fi

  if [[ "${sequential_verdicts}" != "${parallel_verdicts}" ]]; then
    echo "${name}: parallel results differ from sequential ones."
    diff <(echo "${sequential_verdicts}") <(echo "${parallel_verdicts}") || true
    exit 1
  fi
}

compare "single-crate" \
  "test/multifile_example_mutation_test" \
  "test/multifile_parallel_mutation_test"

compare "test_targets" \
  "test/chain_plan_mutation_test" \
  "test/chain_parallel_mutation_test"

# `jobs = 0` is "one worker per available core", which is a number only the
# machine running this knows -- and on a one-core executor it is legitimately
# 1, so the worker-count line may or may not appear. What must hold either way
# is that it ran the same campaign.
set +e
auto="$(./test/multifile_auto_jobs_mutation_test 2>&1)"
auto_status=$?
set -e

if [[ "${auto_status}" -ne 0 ]]; then
  echo "jobs = 0 should behave like any other campaign, got ${auto_status}."
  echo "${auto}"
  exit 1
fi

sequential="$(./test/multifile_example_mutation_test 2>&1)"
if [[ "$(verdicts "${auto}")" != "$(verdicts "${sequential}")" ]]; then
  echo "jobs = 0 produced different results from a sequential run."
  diff <(verdicts "${sequential}") <(verdicts "${auto}") || true
  exit 1
fi

echo "Parallel campaigns produce byte-identical reports."
