#!/usr/bin/env bash
# The runner writes cargo-mutants' `mutants.out` into the Bazel test outputs.
#
# Bazel zips $TEST_UNDECLARED_OUTPUTS_DIR into test.outputs/outputs.zip, so no
# attribute is needed to opt in and the artifacts survive on CI. What it leaves
# there is one `mutants.out.zip`, and nothing else: Bazel runs `file(1)` over
# every undeclared output, and two files per mutant made that the loudest thing
# in a CI log.

set -euo pipefail

# A `shard_count` on this target would otherwise be inherited by the mutation
# test, which would silently run a fraction of the mutants and report the rest
# as untested.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

# Bazel's own zip tool, so that reading the archive back does not depend on an
# `unzip` being installed on whatever machine this runs on.
zipper_arg="$1"

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"
# `zipper x` writes relative to its own working directory, so it is run from
# the destination and needs an absolute path of its own.
zipper="$(pwd)/${zipper_arg}"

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

archive="${outputs_dir}/mutants.out.zip"
if [[ ! -f "${archive}" ]]; then
  echo "Expected ${archive} to be created."
  ls -R "${outputs_dir}" || true
  exit 1
fi

# The whole point of the archive: Bazel probes every undeclared output with
# `file(1)`, so there must be exactly one of them.
collected="$(find "${outputs_dir}" -mindepth 1 | wc -l)"
if [[ "${collected}" -ne 1 ]]; then
  echo "Expected exactly one undeclared output, found ${collected}."
  find "${outputs_dir}" -mindepth 1
  exit 1
fi

extracted="${TEST_TMPDIR}/extracted"
rm -rf "${extracted}"
mkdir -p "${extracted}"
if ! (cd "${extracted}" && "${zipper}" x "${archive}"); then
  echo "Expected ${archive} to be a readable zip."
  exit 1
fi

out="${extracted}/mutants.out"
if [[ ! -d "${out}" ]]; then
  echo "Expected the archive to unzip to a mutants.out directory."
  ls -R "${extracted}" || true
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
