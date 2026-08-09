#!/usr/bin/env bash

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
output="$(TEST_UNDECLARED_OUTPUTS_DIR="${outputs_dir}" \
  ./test/mutants_config_example_mutation_test 2>&1)"
status=$?
set -e

if [[ "${status}" -ne 0 ]]; then
  echo "Expected mutants-config mutation target to succeed with zero generated mutants, got status ${status}."
  echo "${output}"
  exit 1
fi

if ! grep -q "No mutations generated." <<<"${output}"; then
  echo "Expected no-mutants message in output when mutants_config filters all mutants."
  echo "${output}"
  exit 1
fi

# A run with nothing to do returns before staging anything, so it must not
# announce work it never did.
if grep -q "Running baseline compile+test" <<<"${output}"; then
  echo "A run with no mutants should not announce a baseline."
  echo "${output}"
  exit 1
fi

# It still writes the artifacts, empty, so that a consumer merging mutants.out
# across shards does not have to special-case the shard that matched nothing.
extracted="${TEST_TMPDIR}/extracted"
rm -rf "${extracted}"
mkdir -p "${extracted}"
if ! (cd "${extracted}" && "${zipper}" x "${outputs_dir}/mutants.out.zip"); then
  echo "Expected a mutants.out.zip even with zero mutants."
  ls -R "${outputs_dir}" || true
  echo "${output}"
  exit 1
fi

if [[ ! -s "${extracted}/mutants.out/outcomes.json" ]]; then
  echo "Expected an outcomes.json even with zero mutants."
  ls -R "${extracted}" || true
  echo "${output}"
  exit 1
fi
