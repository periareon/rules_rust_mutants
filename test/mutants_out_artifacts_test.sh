#!/usr/bin/env bash
# The runner writes cargo-mutants' `mutants.out` into the Bazel test outputs.
#
# Bazel zips $TEST_UNDECLARED_OUTPUTS_DIR into test.outputs/outputs.zip, so no
# attribute is needed to opt in and the artifacts survive on CI.

set -euo pipefail

# A `shard_count` on this target would otherwise be inherited by the mutation
# test, which would silently run a fraction of the mutants and report the rest
# as untested.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

outputs_dir="$(mktemp -d "${TEST_TMPDIR}/undeclared_outputs.XXXXXX")"

set +e
TEST_UNDECLARED_OUTPUTS_DIR="${outputs_dir}" \
  ./test/survivor_allow_survivors_example_mutation_test >"${TEST_TMPDIR}/run.log" 2>&1
status=$?
set -e

if [[ "${status}" -ne 0 ]]; then
  echo "Expected the survivor fixture to succeed under allow_survivors."
  cat "${TEST_TMPDIR}/run.log"
  exit 1
fi

out="${outputs_dir}/mutants.out"
if [[ ! -d "${out}" ]]; then
  echo "Expected ${out} to be created."
  ls -R "${outputs_dir}" || true
  exit 1
fi

for artifact in \
  outcomes.json \
  mutants.json \
  caught.txt \
  missed.txt \
  timeout.txt \
  unviable.txt \
  not_run.txt \
  annotations.txt
do
  if [[ ! -f "${out}/${artifact}" ]]; then
    echo "Expected ${out}/${artifact} to exist."
    ls -R "${out}" || true
    exit 1
  fi
done

for dir in log diff; do
  if [[ ! -d "${out}/${dir}" ]]; then
    echo "Expected ${out}/${dir}/ to exist."
    exit 1
  fi
  if [[ -z "$(ls -A "${out}/${dir}")" ]]; then
    echo "Expected ${out}/${dir}/ to be non-empty."
    exit 1
  fi
done

# Every Bazel test gets a private output directory, so there is nothing to
# lock against and no lock.json is written.
if [[ -e "${out}/lock.json" ]]; then
  echo "Did not expect a lock.json under Bazel."
  exit 1
fi

# This fixture has a deliberate survivor, so missed.txt must name it and
# annotations.txt must carry a GitHub warning command for it.
if [[ ! -s "${out}/missed.txt" ]]; then
  echo "Expected missed.txt to list the surviving mutant."
  cat "${TEST_TMPDIR}/run.log"
  exit 1
fi

if ! grep -q "^test/survivor/" "${out}/missed.txt"; then
  echo "Expected missed.txt to use workspace-relative paths, not bare basenames."
  cat "${out}/missed.txt"
  exit 1
fi

if ! grep -q "^::warning file=test/survivor/" "${out}/annotations.txt"; then
  echo "Expected a GitHub annotation for the surviving mutant."
  cat "${out}/annotations.txt"
  exit 1
fi

# The upstream exit code is recorded in the JSON as well as on stdout, since
# Bazel itself can only report pass/fail.
if ! grep -q '"exit_code_name": "FoundProblems"' "${out}/outcomes.json"; then
  echo "Expected outcomes.json to record the upstream exit code."
  cat "${out}/outcomes.json"
  exit 1
fi
