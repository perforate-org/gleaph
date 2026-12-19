#!/usr/bin/env bash
# CI/dedicated-machine PocketIC gate. Runs every test binary independently so one hang cannot
# block the rest, with a per-binary timeout. Dictionary analyzer tests are ignored in the fast
# binary; set CI_INCLUDE_DICTIONARY=1 to run them after the main sweep.
#
# Do not run this on a laptop concurrently with other builds: PocketIC tests are sensitive to CPU
# contention and the wall time can double. CI_SHARD_INDEX / CI_SHARD_COUNT split the sorted test
# files round-robin so a slow hosted runner can run the suite as a matrix.
set -euo pipefail
cd "$(dirname "$0")/.."

out="${CI_POCKETIC_OUT:-target/audit/ci-pocket-ic}"
mkdir -p "$out"
summary="$out/summary.txt"
: > "$summary"
failures=0
shard_index="${CI_SHARD_INDEX:-0}"
shard_count="${CI_SHARD_COUNT:-1}"
test_index=0

names=()
for file in crates/pocket-ic-tests/tests/*.rs; do
  current_index=$test_index
  test_index=$((test_index + 1))
  if [ "$((current_index % shard_count))" -eq "$shard_index" ]; then
    names+=("$(basename "$file" .rs)")
  fi
done

# Build this shard's binaries and the canister wasm before the timed loop, so the per-binary
# timeout measures one test binary and not the cold workspace build that the first one would pay.
build_args=()
for name in "${names[@]}"; do
  build_args+=(--test "$name")
done
start=$(date +%s)
rc=0
cargo test -p gleaph-pocket-ic-tests "${build_args[@]}" --no-run > "$out/build.log" 2>&1 || rc=$?
printf 'build rc=%s secs=%s\n' "$rc" "$(( $(date +%s) - start ))" | tee -a "$summary"
if [ "$rc" -ne 0 ]; then
  printf 'DONE failures=build\n' | tee -a "$summary"
  exit 1
fi

for name in "${names[@]}"; do
  start=$(date +%s)
  rc=0
  threads="${CI_TEST_THREADS:-4}"
  if command -v timeout >/dev/null 2>&1; then
    timeout 900 cargo test -p gleaph-pocket-ic-tests --test "$name" -- --test-threads="$threads" > "$out/$name.log" 2>&1 || rc=$?
  elif command -v gtimeout >/dev/null 2>&1; then
    gtimeout 900 cargo test -p gleaph-pocket-ic-tests --test "$name" -- --test-threads="$threads" > "$out/$name.log" 2>&1 || rc=$?
  else
    cargo test -p gleaph-pocket-ic-tests --test "$name" -- --test-threads="$threads" > "$out/$name.log" 2>&1 || rc=$?
  fi
  secs=$(( $(date +%s) - start ))
  printf '%s rc=%s secs=%s\n' "$name" "$rc" "$secs" | tee -a "$summary"
  if [ "$rc" -ne 0 ]; then
    failures=$((failures + 1))
  fi
done

if [ "${CI_INCLUDE_DICTIONARY:-0}" = "1" ]; then
  start=$(date +%s)
  rc=0
  TEXT_DICT_TEST_THREADS="${TEXT_DICT_TEST_THREADS:-4}" scripts/text-dictionary-e2e.sh > "$out/text-dictionary.log" 2>&1 || rc=$?
  secs=$(( $(date +%s) - start ))
  printf 'text-dictionary rc=%s secs=%s\n' "$rc" "$secs" | tee -a "$summary"
  if [ "$rc" -ne 0 ]; then
    failures=$((failures + 1))
  fi
fi

printf 'DONE failures=%s\n' "$failures" | tee -a "$summary"
exit "$failures"
