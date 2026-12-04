#!/usr/bin/env bash
# Windows probes for the hosted-runner canary (Git Bash): one subcommand per workflow step.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
source "$here/lib.sh"

field() { sed -nE "s/.*(^| )$1=([^ ]+).*/\2/p" <<<"$2" | head -1; }
ps1() { powershell -NoProfile -ExecutionPolicy Bypass -File "$(cygpath -w "$here/windows.ps1")" "$@"; }

session() {
  begin "W0 session + UIA root (Windows PowerShell UIAutomationClient)"
  out=$(ps1 session 2>&1)
  echo "$out"
  children=$(field uia-root-children "$out")
  finish "✅" "session id $(field session-id "$out"), UserInteractive=$(field user-interactive "$out"), UIA root children=${children:-unread}"
}

audio() {
  begin "P7 start Audiosrv + AudioEndpointBuilder; endpoints before/after"
  out=$(ps1 audio "$XA11Y_PYTHON" "$(cygpath -w "$here/audio_devices.py")" 2>&1)
  echo "$out"
  services=$(grep -E '^after service' <<<"$out" | sed 's/^after service //' | tr '\n' ' ')
  detail="before: pnp endpoints=$(field before-pnp-endpoints "$out"), WASAPI devices=$(field before-wasapi-devices "$out"); after: pnp endpoints=$(field after-pnp-endpoints "$out"), WASAPI devices=$(field after-wasapi-devices "$out"); services after: $services"
  if grep -q 'Audiosrv=Running' <<<"$services"; then
    finish "✅" "$detail"
  else
    finish "❌" "$detail"
  fi
}

vbcable() {
  begin "P8 VB-CABLE"
  finish "n/a" "blocked on licence; not downloaded or installed. https://vb-audio.com/Services/licensing.htm: in a professional context or any company 'a license must be paid'"
}

app() {
  begin "P9 app launch + xa11y tree"
  binary="$1"
  if [ ! -f "$binary" ]; then
    finish "❌" "no debug binary: the Windows build failed (see the build step)"
    return
  fi
  home="$CANARY_DIR/home"
  mkdir -p "$home"
  # The PID goes through a file: the app inherits PowerShell's stdout handle, so a $(...) pipe never closes.
  HOME="$home" VITE_API_URL=http://127.0.0.1:9 ANARLOG_NATIVE_UPDATE_URL=http://127.0.0.1:9/ \
    ANARLOG_DISABLE_SENTRY=1 RUST_LOG=info ps1 launch "$(cygpath -w "$binary")" "$(cygpath -w "$CANARY_DIR/logs")" > "$CANARY_DIR/logs/launch.txt"
  winpid=$(tr -d '\r' < "$CANARY_DIR/logs/launch.txt" | tail -1)
  echo "windows pid: $winpid"
  sleep 15
  if ! tasklist //FI "PID eq $winpid" | grep -q "$winpid"; then
    cat "$CANARY_DIR/logs/app.out.log" "$CANARY_DIR/logs/app.err.log" 2>/dev/null | tail -40
    finish "❌" "app exited during startup: $(grep -h -m1 -iE 'panic|error' "$CANARY_DIR"/logs/app.*.log | cut -c1-200)"
    return
  fi
  ps1 screenshot "$(cygpath -w "$CANARY_DIR/trees/windows-screen.png")" || true
  dump=$("$XA11Y_PYTHON" -I "$(cygpath -w "$here/dump_tree.py")" "$winpid" "$(cygpath -w "$CANARY_DIR/trees/windows-tree.json")" 150 2>&1) || true
  echo "$dump"
  taskkill //PID "$winpid" //F || true
  summary=$(sed -n 's/^CANARY_SUMMARY //p' <<<"$dump" | tr -d '\r')
  nodes=$("$XA11Y_PYTHON" -I -c 'import json,sys; print(json.loads(sys.argv[1] or "{}").get("nodes", 0))' "$summary" | tr -d '\r')
  if [ "${nodes:-0}" -gt 1 ]; then
    finish "✅" "$summary"
  else
    finish "❌" "tree did not get past the root: ${summary:-$(tail -1 <<<"$dump")}"
  fi
}

"$@"
