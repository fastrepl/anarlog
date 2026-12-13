#!/usr/bin/env bash
# Throwaway: CI order (workspace lib tests, then the a11y binary) with probes only in the a11y run.
set -u
iterations=${ITERATIONS:-10}
out=${GITHUB_WORKSPACE}/flake-out
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
bash "$here/state.sh" baseline "$out/state_0.txt"
for i in $(seq 1 "$iterations"); do
  marker="$out/marker_$i"
  touch "$marker"
  bash "$here/state.sh" "pre_lib_$i" "$out/state_$i.txt"
  lstart=$(date +%s)
  perl -e 'alarm shift; exec @ARGV' 900 cargo test --locked --workspace --lib -q > "$out/lib_${i}.log" 2>&1
  lrc=$?
  pkill -f 'target/debug/deps/' 2>/dev/null
  lib="lib rc=$lrc dur=$(( $(date +%s) - lstart ))s $(grep -E '^test result' "$out/lib_${i}.log" | tr '\n' ' ')"
  bash "$here/state.sh" "post_lib_$i" "$out/state_$i.txt" "$marker"
  log="$out/a11y_${i}.log"
  touch "$out/marker_a11y_$i"
  start=$(date +%s)
  ANAR94_PROBE=1 perl -e 'alarm shift; exec @ARGV' 600 cargo test --locked --workspace --test a11y -- --show-output > "$log" 2>&1
  rc=$?
  pkill -f 'target/debug/deps/' 2>/dev/null
  bash "$here/state.sh" "post_a11y_$i" "$out/state_$i.txt" "$out/marker_a11y_$i"
  line="a11y $i rc=$rc dur=$(( $(date +%s) - start ))s [$lib] $(grep -o 'never saw [^:]*' "$log" | head -1) $(grep -E '^test .*FAILED$' "$log" | tr '\n' ' ')"
  echo "$line" | tee -a "$out/summary.txt"
  grep -E 'PROBE [0-9]+ (cfg |on_active)' "$log" | sed "s/^/  [$i] /" | cut -c1-600 >> "$out/summary.txt"
done
echo "=== totals"
echo "pass=$(grep -c '^a11y .* rc=0 ' "$out/summary.txt") fail=$(grep -c '^a11y .* rc=[1-9]' "$out/summary.txt") live_transcript=$(grep -c '^a11y .*never saw the live transcript' "$out/summary.txt") batch_starts=$(grep -c 'transcription=Batch' "$out/summary.txt")" | tee -a "$out/summary.txt"
