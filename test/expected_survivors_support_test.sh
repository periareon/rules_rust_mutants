#!/usr/bin/env bash
# A checked-in baseline of known survivors, and the `.update` target that
# rewrites it.
#
# The baseline replaces `missed` as the gate, so it has to fail in *both*
# directions. A new survivor is an obvious regression. A listed mutant that no
# longer survives is the subtler one: leaving it in the file means the file has
# rotted, and a rotted baseline goes on excusing a mutant that is now covered
# while looking exactly like a healthy one.

set -euo pipefail

# A `shard_count` on this target would otherwise be inherited by the mutation
# test, which would silently run a fraction of the mutants and report the rest
# as untested.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

# The crate has real survivors, so `fail_on = ["missed"]` would fail it. With a
# matching baseline it passes, which is the point of having one.
set +e
matching="$(./test/expected_survivors_mutation_test 2>&1)"
matching_status=$?
set -e

if [[ "${matching_status}" -ne 0 ]]; then
  echo "Expected a matching baseline to pass despite the survivors, got ${matching_status}."
  echo "${matching}"
  exit 1
fi

if ! grep -q "MISSED" <<<"${matching}"; then
  echo "The fixture is supposed to have surviving mutants; without them this"
  echo "test would pass whether or not the baseline works."
  echo "${matching}"
  exit 1
fi

set +e
stale="$(./test/stale_expected_survivors_mutation_test 2>&1)"
stale_status=$?
set -e

if [[ "${stale_status}" -eq 0 ]]; then
  echo "Expected a wrong baseline to fail."
  echo "${stale}"
  exit 1
fi

# Unlisted survivors.
if ! grep -q "survived that the baseline does not list" <<<"${stale}"; then
  echo "Expected the unlisted survivors to be reported."
  echo "${stale}"
  exit 1
fi
if ! grep -qE "^  \+ test/survivor/untested\.rs: " <<<"${stale}"; then
  echo "Expected the unlisted survivors to be named."
  echo "${stale}"
  exit 1
fi

# Entries that no longer survive.
if ! grep -q "no longer survive" <<<"${stale}"; then
  echo "Expected the stale entry to be reported; a baseline that only grows"
  echo "stops being a guarantee."
  echo "${stale}"
  exit 1
fi
if ! grep -qE "^  - test/survivor/lib\.rs: replace add " <<<"${stale}"; then
  echo "Expected the stale entry to be named."
  echo "${stale}"
  exit 1
fi

if ! grep -q "bazel run .*\.update" <<<"${stale}"; then
  echo "Expected the failure to name the target that fixes it."
  echo "${stale}"
  exit 1
fi

# Entries are unlocated: `path: description`, never `path:line:col:`. Line
# numbers churn on every edit above a mutant, and this file exists to be stable
# across changes that have nothing to do with the mutant it names.
if grep -vE "^(#|$)" test/expected_survivors.txt | grep -qE "\.rs:[0-9]+:"; then
  echo "Baseline entries must not carry line:col."
  grep -vE "^(#|$)" test/expected_survivors.txt
  exit 1
fi

echo "The baseline gates in both directions and points at its update target."
