#!/usr/bin/env bash
# macOS probes for the hosted-runner canary: one subcommand per workflow step.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
source "$here/lib.sh"
PROBE="$CANARY_DIR/bin/canary-probe"
HELPER="$CANARY_DIR/bin/anarlog-meeting-capture"
CLIENTS="$CANARY_DIR/tcc-clients.txt"
SERVICES=(kTCCServiceAccessibility kTCCServiceMicrophone kTCCServiceAudioCapture kTCCServiceScreenCapture)
export HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_CLEANUP=1

loud() { awk -v value="$1" 'BEGIN { exit !(value != "-inf" && value + 0 > -60) }'; }
field() { sed -nE "s/.*(^| )$1=([^ ]+).*/\2/p" <<<"$2" | head -1; }

# Runs a command while afplay plays the fixture through the default output.
while_playing() {
  afplay "$FIXTURE_WAV" &
  local player=$! status=0
  sleep 1
  "$@" || status=$?
  kill "$player" 2>/dev/null || true
  wait "$player" 2>/dev/null || true
  return "$status"
}

# The real executable of this shell and of every ancestor up to launchd: TCC attributes a
# request to the responsible process, which on a runner is one of these.
ancestors() {
  local pid=$$ exe next
  while [ "$pid" -gt 1 ]; do
    exe=$(ps -p "$pid" -o comm= 2>/dev/null | sed 's/^ *//') || break
    case "$exe" in /*) realpath "$exe" 2>/dev/null || echo "$exe" ;; esac
    next=$(ps -p "$pid" -o ppid= 2>/dev/null | tr -d ' ') || break
    [ -n "$next" ] && [ "$next" != "$pid" ] || break
    pid=$next
  done
}

build_probe() {
  swiftc -O -o "$PROBE" "$here/probe.swift" \
    -Xlinker -sectcreate -Xlinker __TEXT -Xlinker __info_plist -Xlinker "$here/probe-Info.plist"
}

build() {
  begin "S0 build probe + meeting-capture helper"
  build_probe
  package="$GITHUB_WORKSPACE/tools/meeting-capture"
  swift build -c release --package-path "$package" --product anarlog-meeting-capture
  cp "$(swift build -c release --package-path "$package" --show-bin-path)/anarlog-meeting-capture" "$HELPER"
  finish "✅" "$(swiftc --version 2>&1 | head -1)"
}

info() {
  begin "P1 SIP / OS / Xcode"
  sip=$(csrutil status 2>&1 | head -1)
  os="$(sw_vers -productName) $(sw_vers -productVersion) ($(sw_vers -buildVersion))"
  xcode=$(xcodebuild -version 2>/dev/null | tr '\n' ' ')
  echo "$sip"
  echo "$os"
  echo "$xcode"
  uname -a
  id
  echo "process ancestry:"
  pid=$$
  while [ "$pid" -gt 1 ]; do
    ps -p "$pid" -o pid=,ppid=,user=,comm= || break
    pid=$(ps -p "$pid" -o ppid= | tr -d ' ')
  done
  finish "✅" "$sip $os; $xcode; $(uname -m)"
}

tcc_before() {
  begin "P2a TCC rows on the image (read, before any write)"
  out=$(bash "$here/tcc.sh" show 2>&1)
  echo "$out" | tee "$CANARY_DIR/logs/tcc-before.txt"
  rows=$(grep -c '^kTCCService' <<<"$out" || true)
  audio=$(grep -c '^kTCCServiceAudioCapture' <<<"$out" || true)
  if grep -qiE 'unable to open|authori[sz]ation denied|not permitted|Error:' <<<"$out"; then
    finish "❌" "read failed: $(grep -m1 -iE 'unable to open|authori[sz]ation denied|not permitted|Error:' <<<"$out" | cut -c1-160)"
  else
    finish "✅" "$rows rows for Accessibility/Microphone/AudioCapture/ScreenCapture across both DBs; AudioCapture rows: $audio"
  fi
}

tcc_locate() {
  begin "P2a TCC database locations"
  found=$(sudo find "$HOME/Library" /Library /private/var/db -name 'TCC*.db' 2> /dev/null | sort | tr '\n' ' ')
  echo "$found"
  sudo ls -la "$HOME/Library/Application Support/com.apple.TCC/" 2>&1 || true
  finish "✅" "TCC databases found: ${found:-none}"
}

# Input Monitoring is a system-DB service the image does not seed, so it shows whether a
# system-DB write is honoured at all (the image's own rows already cover AX, mic and screen).
listen_event() {
  begin "P2f system-DB write takes for an unseeded service (ListenEvent → hosted agent)"
  before=$(field 'kTCCServiceListenEvent' "$("$PROBE" preflight | sed 's/tcc-preflight //')")
  ancestors | tail -1 > "$CANARY_DIR/tcc-listen.txt"
  status=0
  out=$(TCC_SYSTEM_ONLY=1 bash "$here/tcc.sh" grant "$CANARY_DIR/tcc-listen.txt" kTCCServiceListenEvent 2>&1) || status=$?
  echo "$out"
  after=$(field 'kTCCServiceListenEvent' "$("$PROBE" preflight | sed 's/tcc-preflight //')")
  detail="write+read-back: $([ "$status" -eq 0 ] && echo ok || echo failed); preflight before=$before after=$after (0 granted, 1 denied, 2 unknown)"
  if [ "$status" -eq 0 ] && [ "$after" = "0" ]; then
    finish "✅" "$detail"
  else
    finish "❌" "$detail"
  fi
}

blackhole() {
  begin "P3 BlackHole 2ch + coreaudiod restart"
  "$PROBE" devices | tee "$CANARY_DIR/logs/devices-before.txt"
  before=$(awk -F= '/^device-count=/ { print $2 }' "$CANARY_DIR/logs/devices-before.txt")
  brew install --cask blackhole-2ch 2>&1 | tail -15
  sudo killall coreaudiod || true
  appeared=""
  for attempt in $(seq 1 30); do
    sleep 2
    if "$PROBE" devices > "$CANARY_DIR/logs/devices-after.txt" 2>&1 && grep -q 'name="BlackHole' "$CANARY_DIR/logs/devices-after.txt"; then
      appeared=$((attempt * 2))
      break
    fi
  done
  cat "$CANARY_DIR/logs/devices-after.txt"
  system_profiler SPAudioDataType > "$CANARY_DIR/logs/system_profiler.txt" 2>&1 || true
  cat "$CANARY_DIR/logs/system_profiler.txt"
  profiler=$(grep -q 'BlackHole 2ch' "$CANARY_DIR/logs/system_profiler.txt" && echo listed || echo "not listed")
  if [ -z "$appeared" ]; then
    finish "❌" "BlackHole never appeared within 60 s of the coreaudiod restart (devices before: $before)"
    return
  fi
  out_before=$(sed -nE 's/^default-output="(.*)"/\1/p' "$CANARY_DIR/logs/devices-after.txt")
  in_before=$(sed -nE 's/^default-input="(.*)"/\1/p' "$CANARY_DIR/logs/devices-after.txt")
  "$PROBE" set-default "BlackHole 2ch"
  "$PROBE" devices | tee "$CANARY_DIR/logs/devices-default.txt"
  out_after=$(sed -nE 's/^default-output="(.*)"/\1/p' "$CANARY_DIR/logs/devices-default.txt")
  in_after=$(sed -nE 's/^default-input="(.*)"/\1/p' "$CANARY_DIR/logs/devices-default.txt")
  finish "✅" "devices before install: $before; BlackHole in Core Audio after $appeared s, system_profiler: $profiler; default out/in on its own: '$out_before'/'$in_before', after set-default: '$out_after'/'$in_after'"
}

tap() {
  begin "P4 process tap $1"
  "$PROBE" preflight 2>&1 | tee -a "$CANARY_DIR/logs/preflight.txt"
  out=$(while_playing "$PROBE" tap 5 2>&1) || true
  echo "$out"
  line=$(grep '^tap buffers' <<<"$out" || true)
  if [ -z "$line" ]; then
    finish "❌" "tap did not run: $(tail -2 <<<"$out" | tr '\n' ' ')"
  elif loud "$(field rms_dbfs "$line")"; then
    finish "✅" "tap heard afplay: $line"
  else
    finish "❌" "tap returned silence: $line"
  fi
}

# AudioCapture for exactly one client, to learn which row TCC consults for a tap.
grant_audio() {
  case "$1" in
    probe) client="$PROBE" ;;
    responsible) client=$(ancestors | tail -1) ;;
  esac
  begin "P2b-$1 AudioCapture row for $client only"
  echo "$client" > "$CANARY_DIR/tcc-$1.txt"
  status=0
  out=$(bash "$here/tcc.sh" grant "$CANARY_DIR/tcc-$1.txt" kTCCServiceAudioCapture 2>&1) || status=$?
  echo "$out"
  if [ "$status" -eq 0 ]; then
    finish "✅" "$(grep 'tcc-writes' <<<"$out")"
  else
    finish "❌" "$(grep -m1 -E 'WRITE-FAIL|READBACK-FAIL' <<<"$out" | cut -c1-220)"
  fi
}

grant() {
  begin "P2b TCC insert + read-back, system and user DB"
  {
    echo "$PROBE"
    echo "$HELPER"
    echo /bin/bash
    echo /bin/zsh
    echo /bin/sh
    ancestors
    tr ':' '\n' <<<"${TCC_EXTRA_CLIENTS:-}"
  } | awk 'NF && !seen[$0]++' > "$CLIENTS"
  echo "clients:"
  cat "$CLIENTS"
  status=0
  out=$(bash "$here/tcc.sh" grant "$CLIENTS" "${SERVICES[@]}" 2>&1) || status=$?
  echo "$out" | tee "$CANARY_DIR/logs/tcc-grant.txt"
  bash "$here/tcc.sh" show > "$CANARY_DIR/logs/tcc-after.txt" 2>&1 || true
  counts=$(grep 'tcc-writes' <<<"$out" || echo "no summary")
  if [ "$status" -eq 0 ]; then
    finish "✅" "$counts; $(wc -l < "$CLIENTS" | tr -d ' ') clients (probe, helper, shells, runner ancestry) × 4 services; tccd restarted"
  else
    finish "❌" "$counts; first error: $(grep -m1 -E 'WRITE-FAIL|READBACK-FAIL' <<<"$out" | cut -c1-220)"
  fi
}

takes() {
  begin "P2c grants as the probe sees them $1 (AXIsProcessTrusted, TCC preflight)"
  out=$("$PROBE" preflight 2>&1)
  echo "$out" | tee -a "$CANARY_DIR/logs/preflight.txt"
  ax=$(field ax-trusted "$out")
  summary=$(tr '\n' ' ' <<<"$out" | sed 's/tcc-preflight //g')
  if [ "$ax" = "true" ]; then
    finish "✅" "$summary"
  else
    finish "❌" "$summary"
  fi
}

mic() {
  begin "P2d Microphone grant takes (capture from the default input)"
  out=$(while_playing "$PROBE" mic 4 2>&1) || true
  echo "$out"
  line=$(grep '^mic buffers' <<<"$out" || true)
  device=$(sed -nE 's/^mic-device="(.*)"/\1/p' <<<"$out")
  if [ -z "$line" ]; then
    finish "❌" "capture did not run on '$device': $(tail -2 <<<"$out" | tr '\n' ' ')"
  elif loud "$(field rms_dbfs "$line")"; then
    finish "✅" "'$device' captured afplay→BlackHole loopback: $line"
  else
    finish "❌" "'$device' returned silence: $line"
  fi
}

helper_record() {
  sleep 15 | "$HELPER" record --output "$1" --capture-id canary --scope system \
    --microphone-processing plain --accessibility off --seconds 5 \
    > "$CANARY_DIR/logs/helper-stdout.bin" 2> "$CANARY_DIR/logs/helper-stderr.txt"
}

helper() {
  begin "P4c meeting-capture helper (production tap + mic code), 5 s system scope"
  dir="$CANARY_DIR/helper-capture"
  rm -rf "$dir"
  mkdir -m 700 "$dir"
  status=0
  while_playing helper_record "$dir" || status=$?
  cat "$CANARY_DIR/logs/helper-stderr.txt" || true
  cat "$dir/capture.journal" 2>/dev/null || true
  strings "$CANARY_DIR/logs/helper-stdout.bin" | grep -E 'event=(failed|started|ended|call-audio|microphone)' | head -20 || true
  ended=$(grep -h 'event=ended' "$dir/capture.journal" 2>/dev/null | tail -1 || true)
  failed=$(strings "$CANARY_DIR/logs/helper-stdout.bin" | grep -m1 'event=failed' || true)
  if [ -z "$ended" ]; then
    finish "❌" "helper exited $status without an ended event: ${failed:-$(tail -1 "$CANARY_DIR/logs/helper-stderr.txt" 2>/dev/null)}"
    return
  fi
  remote=$(field remotePeak "$ended")
  microphone=$(field microphonePeak "$ended")
  verdict=$(awk -v r="$remote" -v m="$microphone" 'BEGIN { print ((r + 0 > 0.001 && m + 0 > 0.001) ? "✅" : "❌") }')
  finish "$verdict" "remotePeak=$remote microphonePeak=$microphone; $(cut -c1-200 <<<"$ended")"
}

tcc_log() {
  begin "P2e tccd decisions (log excerpt)"
  sudo log show --last 20m --style compact --predicate 'subsystem == "com.apple.TCC"' > "$CANARY_DIR/logs/tccd.log" 2>&1 || true
  grep -E 'AUTHREQ_(ATTRIBUTION|RESULT)|kTCCService(AudioCapture|Microphone|Accessibility|ScreenCapture)' "$CANARY_DIR/logs/tccd.log" | tail -60 || true
  finish "✅" "$(wc -l < "$CANARY_DIR/logs/tccd.log" | tr -d ' ') TCC log lines in the artifact"
}

app() {
  begin "P9 app launch + xa11y tree"
  binary="$1"
  if [ ! -f "$binary" ]; then
    finish "❌" "no debug binary: the macOS build failed (see the gpui_macos job)"
    return
  fi
  home="$CANARY_DIR/home"
  mkdir -p "$home"
  chmod +x "$binary"
  otool -L "$binary" | head -40
  build_probe
  {
    echo "$PROBE"
    echo "$XA11Y_PYTHON_REAL"
    ancestors
  } | awk 'NF && !seen[$0]++' > "$CLIENTS"
  bash "$here/tcc.sh" grant "$CLIENTS" kTCCServiceAccessibility kTCCServiceScreenCapture || true
  HOME="$home" VITE_API_URL=http://127.0.0.1:9 ANARLOG_NATIVE_UPDATE_URL=http://127.0.0.1:9/ \
    ANARLOG_DISABLE_SENTRY=1 RUST_LOG=info "$binary" > "$CANARY_DIR/logs/app.log" 2>&1 &
  pid=$!
  sleep 15
  if ! kill -0 "$pid" 2>/dev/null; then
    tail -40 "$CANARY_DIR/logs/app.log"
    finish "❌" "app exited during startup: $(grep -m1 -iE 'panic|error' "$CANARY_DIR/logs/app.log" | cut -c1-200)"
    return
  fi
  screencapture -x "$CANARY_DIR/trees/macos-screen.png" 2>&1 || true
  dump=$("$XA11Y_PYTHON" -I "$here/dump_tree.py" "$pid" "$CANARY_DIR/trees/macos-tree.json" 150 2>&1) || true
  echo "$dump"
  "$PROBE" ax-dump "$pid" "$CANARY_DIR/trees/macos-ax.json" 60 2>&1 | tail -5 || true
  kill "$pid" 2>/dev/null || true
  summary=$(sed -n 's/^CANARY_SUMMARY //p' <<<"$dump")
  nodes=$(python3 -I -c 'import json,sys; print(json.loads(sys.argv[1] or "{}").get("nodes", 0))' "$summary")
  if [ "${nodes:-0}" -gt 1 ]; then
    finish "✅" "$summary"
  else
    finish "❌" "tree did not get past the root: ${summary:-$(tail -1 <<<"$dump")}"
  fi
}

"$@"
