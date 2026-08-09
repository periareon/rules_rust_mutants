#!/usr/bin/env bash
# Each worker keeps a rustc incremental cache across the mutants it evaluates.
#
# Every mutant recompiles one crate with a single source file changed, which is
# the case incremental compilation exists for. What has to be true of it: the
# flag reaches rustc, it changes no verdict, and it is dropped when the crate
# builds with LTO -- where it saves nothing, and where an older rustc rejects
# the combination outright.

set -euo pipefail

# A `shard_count` on this target would otherwise be inherited by the mutation
# test, which would silently run a fraction of the mutants and report the rest
# as untested.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

# Bazel's own zip tool, so that reading the artifacts back does not depend on an
# `unzip` being installed on whatever machine this runs on.
zipper_arg="$1"

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"
# `zipper x` writes relative to its own working directory, so it is run from
# the destination and needs an absolute path of its own.
zipper="$(pwd)/${zipper_arg}"

# Run a target with its artifacts collected somewhere this test can read,
# leaving its stdout in `run_output` and its `outcomes.json` in `outcomes`. The
# recorded rustc argv is what says whether the flag was really passed; the
# console only says when it was withheld.
#
# Both are globals rather than something echoed, because a command
# substitution would run this in a subshell and take the second one with it.
run_output=""
outcomes=""
run() {
  local target="$1"
  local outputs extracted status
  outputs="$(mktemp -d "${TEST_TMPDIR}/outputs.XXXXXX")"
  extracted="$(mktemp -d "${TEST_TMPDIR}/extracted.XXXXXX")"

  set +e
  run_output="$(TEST_UNDECLARED_OUTPUTS_DIR="${outputs}" ./"test/${target}" 2>&1)"
  status=$?
  set -e
  if [[ "${status}" -ne 0 ]]; then
    echo "Expected ${target} to succeed, got ${status}."
    echo "${run_output}"
    exit 1
  fi

  (cd "${extracted}" && "${zipper}" x "${outputs}/mutants.out.zip")
  outcomes="${extracted}/mutants.out/outcomes.json"
}

verdicts() {
  grep -E "^  .*\.rs:[0-9]+:[0-9]+: .* - [A-Z]+$" <<<"$1" || true
}

# --- on by default ----------------------------------------------------------
run multifile_example_mutation_test
warm_output="${run_output}"
warm_outcomes="${outcomes}"

if ! grep -q -- "-Cincremental=" "${warm_outcomes}"; then
  echo "Expected the recorded rustc argv to carry -Cincremental."
  echo "${warm_output}"
  exit 1
fi

# One cache per worker, never a shared one: two workers compiling into the same
# directory would race over the same session files.
if ! grep -qE -- "-Cincremental=[^\"]*/worker0" "${warm_outcomes}"; then
  echo "Expected the incremental cache to be per worker."
  grep -o -- "-Cincremental=[^\"]*" "${warm_outcomes}" | sort -u
  exit 1
fi

# --- incremental = False ----------------------------------------------------
run multifile_cold_mutation_test
cold_output="${run_output}"
cold_outcomes="${outcomes}"

if grep -q -- "-Cincremental=" "${cold_outcomes}"; then
  echo "incremental = False must not pass -Cincremental."
  echo "${cold_output}"
  exit 1
fi

# The whole claim: it changes how long a campaign takes and nothing else.
if [[ "$(verdicts "${warm_output}")" != "$(verdicts "${cold_output}")" ]]; then
  echo "Incremental compilation changed the verdicts."
  diff <(verdicts "${warm_output}") <(verdicts "${cold_output}") || true
  exit 1
fi

if [[ -z "$(verdicts "${warm_output}")" ]]; then
  echo "The fixture produced no verdicts to compare."
  echo "${warm_output}"
  exit 1
fi

# --- the multi-crate path ---------------------------------------------------
# A plan rebuilds several crates per mutant through a different code path, and
# they share one cache directory: rustc namespaces it by crate inside.
run chain_plan_mutation_test
if ! grep -q -- "-Cincremental=" "${outcomes}"; then
  echo "Expected a rebuilt plan's rustc argv to carry -Cincremental too."
  echo "${run_output}"
  exit 1
fi

# --- the LTO guard ----------------------------------------------------------
run lto_example_mutation_test
lto_output="${run_output}"
lto_outcomes="${outcomes}"

if grep -q -- "-Cincremental=" "${lto_outcomes}"; then
  echo "A crate built with LTO must not also get -Cincremental."
  echo "${lto_output}"
  exit 1
fi

# Withheld silently would leave a consumer wondering why nothing got faster.
if ! grep -q "Incremental compilation is off: this crate builds with LTO" <<<"${lto_output}"; then
  echo "Expected the runner to say why incremental compilation was off."
  echo "${lto_output}"
  exit 1
fi

# And the campaign still has to produce real results, not just skip the flag.
lto_verdicts="$(verdicts "${lto_output}")"
if [[ -z "${lto_verdicts}" ]]; then
  echo "Expected the LTO fixture to produce verdicts."
  echo "${lto_output}"
  exit 1
fi
if grep -qv "CAUGHT$" <<<"${lto_verdicts}"; then
  echo "Every mutant of the LTO fixture is covered by its own tests."
  echo "${lto_verdicts}"
  exit 1
fi

echo "Incremental compilation is per worker, verdict-neutral, and off under LTO."
