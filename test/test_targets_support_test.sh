#!/usr/bin/env bash
# `test_targets` must recompile the whole chain and run the listed target.
#
# The fixture is leaf <- mid <- top_test. `top_test` depends on `mid` only, so
# a mutation in `leaf` is invisible unless `mid` is recompiled too; without
# that, rustc's Strict Version Hash rejects the mix with "found possibly newer
# version of crate" and every mutant is scored UNVIABLE instead of CAUGHT.
#
# `unused_offset` is the negative control. No test exercises it, so it must be
# reported MISSED. An implementation that reported everything as caught -- by
# running a stale binary, or by failing in a way that looks like a catch --
# would pass the CAUGHT half of this test and fail here.

set -euo pipefail

# A future `shard_count` on this target would otherwise be inherited by the
# mutation test and silently shard it.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

set +e
output="$(./test/chain_plan_mutation_test 2>&1)"
status=$?
set -e

if [[ "${status}" -ne 0 ]]; then
  echo "Expected the chain mutation target to succeed, got status ${status}."
  echo "${output}"
  exit 1
fi

fail() {
  echo "$1"
  echo "${output}"
  exit 1
}

# The plan path really ran, rather than the single-crate fallback.
if ! grep -q "Rebuilding 3 crate(s) per mutant" <<<"${output}"; then
  fail "Expected the runner to report rebuilding the whole chain."
fi
if ! grep -q "//test:chain_top_test" <<<"${output}"; then
  fail "Expected the runner to name the test target it runs."
fi

# The per-mutant verdict lines only; the diffs printed further down mention the
# same mutant names without an outcome.
verdicts="$(grep -E "^  test/chain/leaf\.rs:[0-9]+:[0-9]+: .* - [A-Z]+$" <<<"${output}" || true)"

# `scale` is what `top_test` exercises: every mutation of it must be caught.
scale_verdicts="$(grep -E " in scale| scale -> " <<<"${verdicts}" || true)"
if [[ -z "${scale_verdicts}" ]]; then
  fail "Expected mutants of chain_leaf::scale in the report."
fi
if grep -qv "CAUGHT$" <<<"${scale_verdicts}"; then
  echo "Every mutation of chain_leaf::scale must be caught by chain_top_test."
  echo "${scale_verdicts}"
  echo "${output}"
  exit 1
fi

# UNVIABLE here would mean the rebuild produced an inconsistent set of crates.
if grep -q "UNVIABLE" <<<"${verdicts}"; then
  fail "No mutant of this fixture should fail to compile; check the rebuild order."
fi

# The negative control.
offset_verdicts="$(grep -E " in unused_offset| unused_offset -> " <<<"${verdicts}" || true)"
if [[ -z "${offset_verdicts}" ]]; then
  fail "Expected mutants of chain_leaf::unused_offset in the report."
fi
if grep -qv "MISSED$" <<<"${offset_verdicts}"; then
  echo "chain_leaf::unused_offset is exercised by no test and must be reported MISSED."
  echo "${offset_verdicts}"
  echo "${output}"
  exit 1
fi

# `rust_test(crate = ":lib")`: the test binary recompiles the library's own
# sources instead of linking its rlib, so it has no dependency edge on the crate
# under mutation. If the rebuild set followed only edges, the test binary would
# stay un-rebuilt and `add` -- which its inline test covers -- would come back
# MISSED along with everything else.
set +e
crate_output="$(./test/crate_test_target_mutation_test 2>&1)"
crate_status=$?
set -e

if [[ "${crate_status}" -ne 0 ]]; then
  echo "Expected the rust_test(crate = ...) mutation target to succeed, got ${crate_status}."
  echo "${crate_output}"
  exit 1
fi

# The migration invariant: pointing `test_targets` at the `rust_test` that
# wraps a crate's inline tests must produce exactly the results the synthesized
# test binary did. Anything else means adopting `test_targets` silently changes
# what a consumer's numbers mean.
inline_output="$(./test/survivor_allow_survivors_example_mutation_test 2>&1)"
verdicts_of() {
  grep -E "^  .*\.rs:[0-9]+:[0-9]+: .* - [A-Z]+$" <<<"$1" || true
}
if [[ "$(verdicts_of "${inline_output}")" != "$(verdicts_of "${crate_output}")" ]]; then
  echo "Running the inline tests through test_targets changed the results."
  diff <(verdicts_of "${inline_output}") <(verdicts_of "${crate_output}") || true
  exit 1
fi

add_verdicts="$(grep -E "^  test/survivor/lib\.rs:.* in add - [A-Z]+$" <<<"${crate_output}" || true)"
if [[ -z "${add_verdicts}" ]]; then
  echo "Expected mutants of survivor_example::add in the report."
  echo "${crate_output}"
  exit 1
fi
if grep -qv "CAUGHT$" <<<"${add_verdicts}"; then
  echo "survivor_example::add is covered by the inline tests in survivor_rust_test."
  echo "${add_verdicts}"
  echo "${crate_output}"
  exit 1
fi

# A test target with its own `data`. The file is read by string-joining
# `$TEST_SRCDIR`, so it only resolves if the staged runfiles directory was
# built and pointed at -- a rewritten manifest alone would not cover it. An
# unreachable data file fails the baseline, so success here is the assertion.
set +e
data_output="$(./test/data_target_mutation_test 2>&1)"
data_status=$?
set -e

if [[ "${data_status}" -ne 0 ]]; then
  echo "Expected the data-carrying test target to succeed, got ${data_status}."
  echo "${data_output}"
  exit 1
fi

if grep -q "Baseline" <<<"${data_output}"; then
  echo "The data file was not reachable from the staged runfiles."
  echo "${data_output}"
  exit 1
fi

echo "test_targets rebuilt the chain and scored it correctly."
