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

if ! grep -q "Missed mutants" <<<"${matching}"; then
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

# A sharded run evaluates a slice of the mutants. The "no longer survives"
# half of the gate reads a mutant's *absence* from the survivors, so under
# sharding it would report every entry another shard owns as fixed -- turning
# the one combination that ought to scale a slow baseline into a guaranteed
# failure. That half is dropped, and the run says so; the "new survivor" half
# is still sound per shard and stays.
shard_dir="$(mktemp -d)"
trap 'rm -rf "${shard_dir}"' EXIT

for shard in 0 1; do
  set +e
  sharded="$(TEST_SHARD_INDEX="${shard}" \
    TEST_TOTAL_SHARDS=2 \
    TEST_SHARD_STATUS_FILE="${shard_dir}/status_${shard}" \
    ./test/expected_survivors_mutation_test 2>&1)"
  sharded_status=$?
  set -e

  if [[ "${sharded_status}" -ne 0 ]]; then
    echo "Shard ${shard} of 2 must not fail against a correct baseline; got ${sharded_status}."
    echo "${sharded}"
    exit 1
  fi

  if ! grep -q "Not checking the baseline for mutants that no longer survive" <<<"${sharded}"; then
    echo "Shard ${shard} of 2 must say that it dropped half the gate."
    echo "${sharded}"
    exit 1
  fi

  if ! grep -q "A new survivor still fails this target" <<<"${sharded}"; then
    echo "Shard ${shard} of 2 must say which half of the gate still holds."
    echo "${sharded}"
    exit 1
  fi
done

# The update flow must refuse a partial run outright. The file is rewritten
# wholesale, so writing it from one shard would delete every survivor the other
# shard owns -- silently shrinking the baseline to a fraction of itself.
update_out="${shard_dir}/rewritten.txt"
set +e
refusal="$(RUST_MUTATION_UPDATE_EXPECTED_SURVIVORS="${update_out}" \
  TEST_SHARD_INDEX=0 \
  TEST_TOTAL_SHARDS=2 \
  TEST_SHARD_STATUS_FILE="${shard_dir}/status_update" \
  ./test/expected_survivors_mutation_test 2>&1)"
refusal_status=$?
set -e

if [[ "${refusal_status}" -eq 0 ]]; then
  echo "Updating a baseline from a single shard must fail."
  echo "${refusal}"
  exit 1
fi

if ! grep -q "Refusing to rewrite the baseline from a partial run" <<<"${refusal}"; then
  echo "Expected the update refusal to say why."
  echo "${refusal}"
  exit 1
fi

if [[ -e "${update_out}" ]]; then
  echo "The baseline must not be written at all when the run was partial."
  cat "${update_out}"
  exit 1
fi

# `expected_survivors` can be spelled with a package. The `.update` target it
# generates has to resolve that as a label: the old spelling trimmed a leading
# colon and joined the package onto whatever was left, so `//test:x.txt` became
# `test///test:x.txt` and the update wrote a file nobody asked for.
qualified_update="test/qualified_expected_survivors_mutation_test.update.sh"
if [[ ! -f "${qualified_update}" ]]; then
  echo "Expected the generated update script at ${qualified_update}."
  exit 1
fi
if ! grep -q 'BUILD_WORKSPACE_DIRECTORY}/test/expected_survivors.txt' "${qualified_update}"; then
  echo "A package-qualified expected_survivors must resolve to its real path."
  grep 'BUILD_WORKSPACE_DIRECTORY' "${qualified_update}"
  exit 1
fi

echo "The baseline gates in both directions and points at its update target."
