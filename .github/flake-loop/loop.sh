#!/usr/bin/env bash
# Throwaway: CI order (desktop-gpui lib tests, then the a11y binary), alternating #8790's
# still-clock tail on and off for the a11y run.
set -u
iterations=${ITERATIONS:-10}
out=${GITHUB_WORKSPACE}/flake-out
mkdir -p "$out"
for i in $(seq 1 "$iterations"); do
  if [ $((i % 2)) -eq 1 ]; then variant=still; else variant=no_still; fi
  if [ "${SHARD:-1}" = 2 ]; then
    if [ "$variant" = still ]; then variant=no_still; else variant=still; fi
  fi
  lstart=$(date +%s)
  perl -e 'alarm shift; exec @ARGV' 900 cargo test --locked -p desktop-gpui --lib -q > "$out/lib_${i}.log" 2>&1
  lrc=$?
  lib="lib rc=$lrc dur=$(( $(date +%s) - lstart ))s"
  log="$out/${variant}_${i}.log"
  start=$(date +%s)
  if [ "$variant" = no_still ]; then
    ANAR94_PROBE=1 PROBE_NO_STILL=1 perl -e 'alarm shift; exec @ARGV' 600 cargo test --locked -p desktop-gpui --test a11y -- --show-output > "$log" 2>&1
  else
    ANAR94_PROBE=1 perl -e 'alarm shift; exec @ARGV' 600 cargo test --locked -p desktop-gpui --test a11y -- --show-output > "$log" 2>&1
  fi
  rc=$?
  line="$variant $i rc=$rc dur=$(( $(date +%s) - start ))s [$lib] $(grep -o 'never saw [^:]*' "$log" | head -1) $(grep -E '^test .*FAILED$' "$log" | tr '\n' ' ')"
  echo "$line" | tee -a "$out/summary.txt"
done
echo "=== totals"
for variant in still no_still; do
  pass=$(grep -c "^$variant .* rc=0 " "$out/summary.txt")
  fail=$(grep -c "^$variant .* rc=[1-9]" "$out/summary.txt")
  live=$(grep -c "^$variant .*never saw the live transcript" "$out/summary.txt")
  echo "$variant pass=$pass fail=$fail live_transcript=$live" | tee -a "$out/summary.txt"
done
