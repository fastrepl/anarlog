#!/usr/bin/env bash
# Linux probes for the hosted-runner canary: one subcommand per workflow step.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
source "$here/lib.sh"

loud() { awk -v value="$1" 'BEGIN { exit !(value != "-inf" && value + 0 > -60) }'; }
field() { sed -nE "s/.*(^| )$1=([^ ]+).*/\2/p" <<<"$2" | head -1; }

# Records from SOURCE with parecord while FEED runs, then reports the recording's level.
record_while() {
  local source="$1" file="$2"
  shift 2
  parecord -d "$source" --file-format=wav --rate=48000 --channels=1 --format=s16le "$file" &
  local recorder=$!
  sleep 0.5
  "$@" || true
  sleep 0.5
  kill -INT "$recorder" 2>/dev/null || true
  wait "$recorder" 2>/dev/null || true
  python3 -I "$here/wavstats.py" "$file"
}

report_level() {
  local stats="$1" what="$2"
  local rms
  rms=$(field rms_dbfs "$stats")
  if loud "$rms"; then
    finish "✅" "$what: $stats (fixture ≈ -19 dBFS RMS)"
  else
    finish "❌" "$what came back silent: $stats"
  fi
}

pipewire() {
  begin "P5a PipeWire present by default"
  packages=$(dpkg-query -W -f='${db:Status-Abbrev} ${Package} ${Version}\n' 'pipewire*' 'wireplumber*' 'pulseaudio*' 2>/dev/null | awk '$1 == "ii" { print $2 "=" $3 }' | xargs || true)
  running=$(pgrep -a 'pipewire|wireplumber|pulseaudio' | xargs || true)
  echo "installed: ${packages:-none}"
  echo "running: ${running:-none}"
  ls -la /run/user/ 2>&1 || true
  if [ -n "$running" ]; then
    finish "✅" "running: $running; installed: ${packages:-none}"
  else
    finish "❌" "no audio daemon running; installed: ${packages:-none}"
  fi
}

pulse() {
  begin "P5b PulseAudio null sink + remap source (vspk/vmic)"
  sudo apt-get install -y --no-install-recommends pulseaudio pulseaudio-utils sox alsa-utils libasound2-plugins
  pulseaudio --version
  pulseaudio --start --exit-idle-time=-1
  pactl info
  pactl load-module module-null-sink sink_name=vspk sink_properties=device.description=vspk
  pactl load-module module-remap-source master=vspk.monitor source_name=vmic source_properties=device.description=vmic
  pactl set-default-sink vspk
  pactl set-default-source vmic
  pactl list short sinks
  pactl list short sources
  stats=$(record_while vmic "$CANARY_DIR/logs/vmic.wav" timeout 5 paplay -d vspk "$FIXTURE_WAV")
  echo "$stats"
  report_level "$stats" "vmic recorded paplay→vspk"
}

pipe_source() {
  begin "P5c module-pipe-source fed from a FIFO"
  fifo="$CANARY_DIR/mic.fifo"
  pactl load-module module-pipe-source source_name=fakemic file="$fifo" format=s16le rate=48000 channels=1
  ls -la "$fifo"
  feed() { sox "$FIXTURE_WAV" -t raw -e signed -b 16 -r 48000 -c 1 - trim 0 5 > "$fifo"; }
  stats=$(record_while fakemic "$CANARY_DIR/logs/fakemic.wav" feed)
  echo "$stats"
  report_level "$stats" "fakemic recorded the FIFO feed"
}

alsa() {
  begin "P5d ALSA client capture through the pulse plugin"
  arecord -L | grep -E '^(default|pulse)' || true
  file="$CANARY_DIR/logs/alsa.wav"
  arecord -D pulse -f S16_LE -r 48000 -c 1 -d 4 "$file" &
  recorder=$!
  sleep 0.5
  timeout 4 paplay -d vspk "$FIXTURE_WAV" || true
  wait "$recorder" || true
  stats=$(python3 -I "$here/wavstats.py" "$file")
  echo "$stats"
  report_level "$stats" "arecord -D pulse (default source vmic)"
}

atspi() {
  begin "P6 AT-SPI bus with IsEnabled=true under Xvfb + fluxbox"
  sudo apt-get install -y --no-install-recommends xvfb fluxbox at-spi2-core dbus-x11 x11-utils
  start_display
  out=$(dbus-run-session -- bash "$here/atspi-session.sh" true 2>&1)
  echo "$out"
  enabled=$(field is-enabled "$out")
  children=$(field registry-root-children "$out")
  if [ "$enabled" = "true" ] && [ -n "$children" ]; then
    finish "✅" "IsEnabled read back $enabled; registry root answers on the a11y bus (children=$children)"
  else
    finish "❌" "IsEnabled=${enabled:-unread}, registry children=${children:-unread}"
  fi
}

start_display() {
  Xvfb :99 -screen 0 1280x1024x24 -ac > "$CANARY_DIR/logs/xvfb.log" 2>&1 &
  export DISPLAY=:99
  for _ in $(seq 1 20); do xdpyinfo > /dev/null 2>&1 && break; sleep 0.5; done
  xdpyinfo | grep -E 'dimensions|vendor string'
  fluxbox > "$CANARY_DIR/logs/fluxbox.log" 2>&1 &
  sleep 2
}

# The app run: called through atspi-session.sh so the AT-SPI bus is live and enabled.
app_inner() {
  begin "P9 app launch + xa11y tree"
  binary="$1"
  home="$CANARY_DIR/home"
  mkdir -p "$home"
  vulkaninfo --summary 2>&1 | grep -E 'deviceName|driverName|apiVersion' | head -6 || true
  env -u WAYLAND_DISPLAY HOME="$home" XDG_DATA_HOME="$home/.local/share" XDG_CONFIG_HOME="$home/.config" \
    XDG_CACHE_HOME="$home/.cache" XDG_STATE_HOME="$home/.local/state" \
    VITE_API_URL=http://127.0.0.1:9 ANARLOG_NATIVE_UPDATE_URL=http://127.0.0.1:9/ ANARLOG_DISABLE_SENTRY=1 \
    RUST_LOG=info "$binary" > "$CANARY_DIR/logs/app.log" 2>&1 &
  pid=$!
  sleep 15
  if ! kill -0 "$pid" 2>/dev/null; then
    tail -40 "$CANARY_DIR/logs/app.log"
    finish "❌" "app exited during startup: $(grep -m1 -iE 'panic|error' "$CANARY_DIR/logs/app.log" | cut -c1-200)"
    return
  fi
  xwininfo -root -tree | grep -vE 'has no name|^\s*$' | head -30 || true
  import -window root "$CANARY_DIR/trees/linux-screen.png" 2>&1 || true
  # IsEnabled was already true when the app started. Run 1 showed accesskit never activating
  # then, so read once as-is, then flip IsEnabled off and on, then nudge a repaint.
  attempt() {
    dump=$("$XA11Y_PYTHON" -I "$here/dump_tree.py" "$pid" "$CANARY_DIR/trees/linux-tree-$1.json" "$2" 2>&1) || true
    echo "$dump"
    summary=$(sed -n 's/^CANARY_SUMMARY //p' <<<"$dump")
    nodes=$(python3 -I -c 'import json,sys; print(json.loads(sys.argv[1] or "{}").get("nodes", 0))' "$summary")
    echo "attempt $1: $nodes nodes; activated: $(grep -c 'Accessibility activated' "$CANARY_DIR/logs/app.log" || true)"
  }
  attempt as-launched 20
  how="IsEnabled=true set before launch"
  if [ "$nodes" -le 1 ]; then
    for value in false true; do
      dbus-send --session --dest=org.a11y.Bus /org/a11y/bus org.freedesktop.DBus.Properties.Set \
        string:org.a11y.Status string:IsEnabled variant:boolean:$value
      sleep 2
    done
    attempt after-toggle 60
    how="IsEnabled toggled false→true after launch"
  fi
  if [ "$nodes" -le 1 ]; then
    window=$(xdotool search --pid "$pid" --onlyvisible 2> /dev/null | head -1 || true)
    [ -n "$window" ] && xdotool windowactivate --sync "$window" mousemove --window "$window" 200 200 2>&1 || true
    attempt after-nudge 60
    how="IsEnabled toggled, then window activated + pointer moved"
  fi
  grep -iE 'wgpu|vulkan|adapter|accessib|a11y' "$CANARY_DIR/logs/app.log" | cut -c1-200 | head -20 || true
  import -window root "$CANARY_DIR/trees/linux-screen-after.png" 2>&1 || true
  kill "$pid" 2>/dev/null || true
  summary="$how; $summary"
  if [ "${nodes:-0}" -gt 1 ]; then
    finish "✅" "$summary"
  else
    finish "❌" "tree did not get past the root: ${summary:-$(tail -1 <<<"$dump")}"
  fi
}

app() {
  if [ ! -f "$1" ]; then
    begin "P9 app launch + xa11y tree"
    finish "❌" "no debug binary: the Linux build failed (see the build step)"
    return
  fi
  start_display
  dbus-run-session -- bash "$here/atspi-session.sh" bash "$here/linux.sh" app_inner "$1"
}

"$@"
