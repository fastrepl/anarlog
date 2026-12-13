#!/usr/bin/env bash
# Throwaway: loop the a11y binary, alternating #8790's still-clock tail on and off.
set -u
iterations=${ITERATIONS:-10}
out=${GITHUB_WORKSPACE}/flake-out
mkdir -p "$out"
bin=$(find target/debug/deps -maxdepth 1 -type f -name 'a11y-*' ! -name '*.d' -perm -u+x -print0 | xargs -0 ls -t | head -1)
echo "binary: $bin"
for i in $(seq 1 "$iterations"); do
  if [ $((i % 2)) -eq 1 ]; then order="still no_still"; else order="no_still still"; fi
  for variant in $order; do
    log="$out/${variant}_${i}.log"
    start=$(date +%s)
    if [ "$variant" = no_still ]; then
      PROBE_NO_STILL=1 "$bin" --show-output > "$log" 2>&1
    else
      "$bin" --show-output > "$log" 2>&1
    fi
    rc=$?
    line="$variant $i rc=$rc dur=$(( $(date +%s) - start ))s $(grep -o 'never saw [^:]*' "$log" | head -1) $(grep -E '^test .*FAILED$' "$log" | tr '\n' ' ')"
    echo "$line" | tee -a "$out/summary.txt"
  done
done
echo "=== totals"
for variant in still no_still; do
  pass=$(grep -c "^$variant .* rc=0 " "$out/summary.txt")
  fail=$(grep -c "^$variant .* rc=[1-9]" "$out/summary.txt")
  live=$(grep -c "^$variant .*never saw the live transcript" "$out/summary.txt")
  echo "$variant pass=$pass fail=$fail live_transcript=$live" | tee -a "$out/summary.txt"
done
