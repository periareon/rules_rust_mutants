#!/usr/bin/env bash
# The staged runfiles must work in both of Bazel's two runfiles modes.
#
# Under `bazel test` a runfiles *directory* exists -- `--nobuild_runfile_links`
# is build-time only and `test-setup.sh` hard-requires the directory -- so that
# is the common path, and a consumer that string-joins `$RUNFILES_DIR/...`
# reads it directly. Under `RUNFILES_MANIFEST_ONLY=1` there is no tree at all
# and only the manifest exists.
#
# Getting either wrong is silent: the lookup resolves to the *original* tree,
# the un-mutated binary runs, and the mutant is reported MISSED.

set -euo pipefail

unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

runfiles_root="${TEST_SRCDIR}"
cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

# Directory mode: no manifest variables at all, which is what Bazel itself
# leaves behind.
set +e
dir_output="$(env -u RUNFILES_MANIFEST_FILE -u RUNFILES_MANIFEST_ONLY \
  ./test/chain_plan_mutation_test 2>&1)"
dir_status=$?
set -e

if [[ "${dir_status}" -ne 0 ]]; then
  echo "Expected the chain mutation target to succeed in directory mode, got ${dir_status}."
  echo "${dir_output}"
  exit 1
fi
if ! grep -q "in scale - CAUGHT" <<<"${dir_output}"; then
  echo "Directory mode did not catch the mutants; the staged tree was not used."
  echo "${dir_output}"
  exit 1
fi

# Manifest mode. Bazel only produces a manifest under RUNFILES_MANIFEST_ONLY,
# which this test does not get, so one is synthesized from the real tree. Both
# directory variables are pointed at a path that does not exist, so a runner
# that quietly fell back to them would fail rather than pass against stale
# artifacts.
manifest="${TEST_TMPDIR}/synthetic.MANIFEST"
: >"${manifest}"
while IFS= read -r entry; do
  printf '%s %s\n' "${entry}" "${runfiles_root}/${entry}" >>"${manifest}"
done < <(cd "${runfiles_root}" && find -L . -type f -printf '%P\n')

if [[ ! -s "${manifest}" ]]; then
  echo "Failed to synthesize a runfiles manifest from ${runfiles_root}."
  exit 1
fi

nowhere="${TEST_TMPDIR}/no-such-runfiles-directory"

set +e
manifest_output="$(env RUNFILES_MANIFEST_FILE="${manifest}" \
  RUNFILES_MANIFEST_ONLY=1 \
  RUNFILES_DIR="${nowhere}" \
  TEST_SRCDIR="${nowhere}" \
  ./test/chain_plan_mutation_test 2>&1)"
manifest_status=$?
set -e

if [[ "${manifest_status}" -ne 0 ]]; then
  echo "Expected the chain mutation target to succeed in manifest mode, got ${manifest_status}."
  echo "${manifest_output}"
  exit 1
fi
if ! grep -q "in scale - CAUGHT" <<<"${manifest_output}"; then
  echo "Manifest mode did not catch the mutants; the rewritten manifest was not used."
  echo "${manifest_output}"
  exit 1
fi

echo "Both runfiles modes resolve to the staged tree."
