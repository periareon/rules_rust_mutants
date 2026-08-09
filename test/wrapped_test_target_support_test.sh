#!/usr/bin/env bash
# A `test_targets` entry that merely *wraps* a Rust test binary.
#
# `service_test` is not a Rust rule, provides no `CrateInfo`, and cannot be
# rebuilt. It has to be executed exactly as Bazel would, with the rebuilt inner
# test binary substituted underneath it -- `svcinit` finds that binary through
# `runfiles.Rlocation(SVCINIT_TEST_RLOCATION_PATH)`, which resolves against the
# staged runfiles tree.
#
# This runs against the real `svcinit` rather than a stand-in, because a
# stand-in would encode our reading of the protocol, which is the thing under
# test.

set -euo pipefail

unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

# Bazel's own zip tool, so that reading the archive back does not depend on an
# `unzip` being installed on whatever machine this runs on.
zipper_arg="$1"

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"
# `zipper x` writes relative to its own working directory, so it is run from
# the destination and needs an absolute path of its own.
zipper="$(pwd)/${zipper_arg}"

set +e
output="$(./test/service_test_mutation_test 2>&1)"
status=$?
set -e

fail() {
  echo "$1"
  echo "${output}"
  exit 1
}

if [[ "${status}" -ne 0 ]]; then
  fail "Expected the wrapped mutation target to succeed, got status ${status}."
fi

# Two Rust nodes: the library and the inner test. The wrapper is not one of
# them -- it is Go, and rebuilding it is neither possible nor necessary.
if ! grep -q "Rebuilding 2 crate(s) per mutant" <<<"${output}"; then
  fail "Expected exactly the library and the inner test to be rebuilt."
fi
if ! grep -q "//test:service_fixture_test" <<<"${output}"; then
  fail "Expected the runner to execute the wrapper, not the inner test directly."
fi

# svcinit really ran the whole lifecycle. Its output goes to the per-scenario
# logs rather than the runner's stdout, which only reproduces them for
# failures, so this reads the artifacts.
extracted="${TEST_TMPDIR}/extracted"
rm -rf "${extracted}"
mkdir -p "${extracted}"
if ! (cd "${extracted}" && "${zipper}" x "${TEST_UNDECLARED_OUTPUTS_DIR}/mutants.out.zip"); then
  echo "Expected the run to leave a readable mutants.out.zip."
  ls -R "${TEST_UNDECLARED_OUTPUTS_DIR}" || true
  exit 1
fi

logs="${extracted}/mutants.out/log"
if ! grep -rq "healthy!" "${logs}"; then
  echo "Expected svcinit to have started and health-checked the fixture service."
  ls -R "${logs}" || true
  echo "${output}"
  exit 1
fi

# The heart of it: the binary svcinit resolved is the rebuilt one in the staged
# runfiles, not the original in Bazel's own tree. Reading the substituted path
# back out of svcinit's log is the only direct evidence of that -- everything
# else is inference from the outcome.
if ! grep -rEq "Executing test: .*/runfiles/_main/test/test-[0-9]+/service_inner_test" "${logs}"; then
  echo "svcinit did not resolve the inner test through the staged runfiles tree."
  grep -rh "Executing test:" "${logs}" || echo "  (no 'Executing test:' line at all)"
  echo "${output}"
  exit 1
fi

verdicts="$(grep -E "^  test/service/lib\.rs:[0-9]+:[0-9]+: .* - [A-Z]+$" <<<"${output}" || true)"
if [[ -z "${verdicts}" ]]; then
  fail "Expected mutants of service_lib in the report."
fi
if grep -qv "CAUGHT$" <<<"${verdicts}"; then
  echo "Every mutant of service_lib is exercised by the wrapped test."
  echo "${verdicts}"
  echo "${output}"
  exit 1
fi

# The canary. `svcinit` gates the whole test execution on `TEST_TARGET` being
# non-empty (`main.go`: `if testLabel != ""`): without it, it brings the
# services up and never runs the test at all. In rules_itest 0.0.56 it then
# blocks waiting for an interrupt, so a runner that forgot to synthesize the
# variable would see every scenario -- baseline included -- hang until its
# timeout. Neither that nor the exit-0-having-done-nothing variant says
# anything about the mutant, and both look like ordinary results.
#
# `TEST_TARGET` is deliberately not in the runner's `PASSTHROUGH_ENV_VARS`,
# which is the hermeticity boundary guarded by `hermetic_env_support_test`; it
# is set explicitly per run instead. This asserts the failure mode it guards
# against still exists.
#
# The wrapper's other variables come from its `RunEnvironmentInfo`, which the
# plan records; without them svcinit panics on an empty runfiles path long
# before reaching the gate, which would prove nothing.
plan="test/service_test_mutation_test.plan.json"
svcinit_env=()
while IFS= read -r line; do
  svcinit_env+=("$(sed -E 's/^ *"([^"]+)": "(.*)",?$/\1=\2/' <<<"${line}")")
done < <(sed -n '/"env": {/,/^      }/p' "${plan}" | grep -E '^ +"SVCINIT_[A-Z_]+": ')

if [[ "${#svcinit_env[@]}" -eq 0 ]]; then
  fail "Could not read the wrapper's RunEnvironmentInfo out of ${plan}."
fi

set +e
# The real run starts the service and executes the test inside a millisecond,
# so anything that has not run the test after ten seconds never will.
canary="$(timeout -k 2 10 env -u TEST_TARGET "${svcinit_env[@]}" \
  ./test/service_fixture_test 2>&1)"
canary_status=$?
set -e

# The assertion is that the inner test never ran, whichever way svcinit chooses
# to not run it. Exit status is deliberately not asserted: 0.0.56 blocks (so
# `timeout` reports 124), earlier versions returned 0, and both are equally
# useless as a mutation verdict.
if grep -q "Executing test:" <<<"${canary}"; then
  echo "svcinit ran the inner test with no TEST_TARGET (exit ${canary_status})."
  echo "The runner's explicit TEST_TARGET is no longer load-bearing, and this"
  echo "canary -- along with the comment on TEST_TARGET in runner.rs -- is obsolete."
  echo "${canary}"
  exit 1
fi

echo "The wrapper was executed as-is with the rebuilt inner binary substituted."
