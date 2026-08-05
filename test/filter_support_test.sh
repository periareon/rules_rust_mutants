#!/usr/bin/env bash
# Filters narrow the generated mutant set.
#
# Two mechanisms are involved and they behave differently:
#
#  * `examine_re`, `exclude_re`, `skip_calls`, `error_values` are forwarded to
#    cargo-mutants, which honours them under `--Zmutate-file`.
#  * `file`/`exclude` globs are NOT honoured under `--Zmutate-file` — upstream
#    applies them during tree discovery, which that flag bypasses — so the
#    runner applies them itself, before spawning cargo-mutants per file.

set -euo pipefail

# A `shard_count` on this target would otherwise be inherited by the mutation
# test, which would silently run a fraction of the mutants and report the rest
# as untested.
unset TEST_SHARD_INDEX TEST_TOTAL_SHARDS TEST_SHARD_STATUS_FILE

cd "${TEST_SRCDIR}/${TEST_WORKSPACE}"

# Mutant lines look like "  <name> - CAUGHT"; take the names. `grep` finding
# nothing is a legitimate result here, so do not let it trip `set -e`.
mutant_names() {
  { grep -E ' - (CAUGHT|MISSED|UNVIABLE|TIMEOUT|SUCCESS|FAILURE)$' <<<"$1" || true; } |
    sed -E 's/^  (.*) - [A-Z]+$/\1/'
}

# Diagnostics go to stderr: callers use `$(run ...)`, which would otherwise
# capture them into the variable instead of showing them.
run() {
  local target="$1"
  local output
  set +e
  output="$("./test/${target}" 2>&1)"
  local status=$?
  set -e
  if [[ "${status}" -ne 0 ]]; then
    echo "Expected ${target} to succeed (fail_on is empty), got ${status}." >&2
    echo "${output}" >&2
    exit 1
  fi
  echo "${output}"
}

baseline="$(run multifile_example_mutation_test)"
baseline_names="$(mutant_names "${baseline}")"

if [[ -z "${baseline_names}" ]]; then
  echo "Expected the unfiltered fixture to generate mutants."
  echo "${baseline}"
  exit 1
fi

# The fixture spans two files, which is what makes the glob cases meaningful.
if ! grep -q 'multifile/lib\.rs' <<<"${baseline_names}" ||
   ! grep -q 'multifile/math\.rs' <<<"${baseline_names}"; then
  echo "Expected the baseline to cover both fixture files."
  echo "${baseline_names}"
  exit 1
fi

# --- examine_re -------------------------------------------------------------
examine_names="$(mutant_names "$(run filter_examine_re_mutation_test)")"
if [[ -z "${examine_names}" ]]; then
  echo "Expected examine_re to keep at least one mutant."
  exit 1
fi
if grep -v 'replace + with' <<<"${examine_names}"; then
  echo "Expected every remaining mutant to match the examine_re pattern."
  echo "${examine_names}"
  exit 1
fi
if [[ "$(wc -l <<<"${examine_names}")" -ge "$(wc -l <<<"${baseline_names}")" ]]; then
  echo "Expected examine_re to reduce the mutant count."
  exit 1
fi

# --- file glob --------------------------------------------------------------
# A glob containing "/" matches the whole workspace-relative path. That it
# matches at all is the point: cargo-mutants only ever sees the basename.
file_names="$(mutant_names "$(run filter_file_glob_mutation_test)")"
if [[ -z "${file_names}" ]]; then
  echo "Expected the file glob to keep math.rs mutants."
  exit 1
fi
if grep -q 'multifile/lib\.rs' <<<"${file_names}"; then
  echo "Expected file = [\"test/multifile/math.rs\"] to exclude lib.rs mutants."
  echo "${file_names}"
  exit 1
fi
if ! grep -q 'multifile/math\.rs' <<<"${file_names}"; then
  echo "Expected file = [\"test/multifile/math.rs\"] to keep math.rs mutants."
  echo "${file_names}"
  exit 1
fi

# --- exclude glob -----------------------------------------------------------
# A bare filename matches anywhere in the tree.
exclude_names="$(mutant_names "$(run filter_exclude_glob_mutation_test)")"
if grep -q 'multifile/math\.rs' <<<"${exclude_names}"; then
  echo "Expected exclude = [\"math.rs\"] to drop math.rs mutants."
  echo "${exclude_names}"
  exit 1
fi
if ! grep -q 'multifile/lib\.rs' <<<"${exclude_names}"; then
  echo "Expected exclude = [\"math.rs\"] to keep lib.rs mutants."
  echo "${exclude_names}"
  exit 1
fi

# file and exclude together must partition the baseline.
combined="$(printf '%s\n%s\n' "${file_names}" "${exclude_names}" | sort)"
if [[ "${combined}" != "$(sort <<<"${baseline_names}")" ]]; then
  echo "Expected the file and exclude sets to partition the unfiltered set."
  diff <(echo "${combined}") <(sort <<<"${baseline_names}") || true
  exit 1
fi

# --- error_values -----------------------------------------------------------
# Without this, cargo-mutants only generates Ok(..) replacements, so the error
# path of a fallible function is never mutated.
error_names="$(mutant_names "$(run filter_error_values_mutation_test)")"
if ! grep -q 'Err(String::from("mutated"))' <<<"${error_names}"; then
  echo "Expected error_values to add an Err(..) replacement."
  echo "${error_names}"
  exit 1
fi
