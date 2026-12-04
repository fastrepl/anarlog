# Helpers for the throwaway hosted-runner canary. Source from a bash step.
# Every probe step calls `begin NAME` first and `finish STATUS DETAIL` last; a step that dies
# in between still records a row, so the matrix never silently loses a cell.

# Git Bash on Windows needs POSIX paths for its own tools.
if command -v cygpath > /dev/null 2>&1; then
  CANARY_DIR="$(cygpath -u "${RUNNER_TEMP:?}")/canary"
  WORKSPACE="$(cygpath -u "$GITHUB_WORKSPACE")"
else
  CANARY_DIR="${RUNNER_TEMP:?}/canary"
  WORKSPACE="$GITHUB_WORKSPACE"
fi
mkdir -p "$CANARY_DIR/logs" "$CANARY_DIR/bin" "$CANARY_DIR/trees"
RESULTS="$CANARY_DIR/results.md"
# 48 kHz mono speech, about -19 dBFS RMS over its first 8 s.
FIXTURE_WAV="$WORKSPACE/crates/data/src/english_1/audio_part6_48000hz.wav"

begin() {
  CANARY_PROBE="$1"
  CANARY_DONE=""
  trap 'status=$?; if [ -z "$CANARY_DONE" ]; then finish "⚠️" "probe script exited $status before reporting (see step log)"; fi' EXIT
  echo "::group::$CANARY_PROBE"
}

finish() {
  CANARY_DONE=1
  printf '| %s | %s | %s | %s |\n' "$CANARY_RUNNER" "$CANARY_PROBE" "$1" "${2//|//}" >> "$RESULTS"
  echo "::endgroup::"
  echo "RESULT [$CANARY_RUNNER] $CANARY_PROBE: $1 $2"
}

# Appends this job's rows to the step summary.
summarize() {
  {
    echo "### Canary results: $CANARY_RUNNER"
    echo
    echo "| Runner | Probe | Result | Detail |"
    echo "|---|---|---|---|"
    cat "$RESULTS" 2>/dev/null || echo "| $CANARY_RUNNER | (none) | ⚠️ | no probe reported |"
  } >> "$GITHUB_STEP_SUMMARY"
}
