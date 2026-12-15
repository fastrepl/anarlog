#!/usr/bin/env bash
set -euo pipefail

out=$(realpath -m "$1")
shift
mkdir -p "$out"

root=$(mktemp -d)
export HOME="$root/home"
export XDG_RUNTIME_DIR="$root/run"
export XDG_CONFIG_HOME="$HOME/.config"
export XDG_DATA_HOME="$HOME/.local/share"
export XDG_CACHE_HOME="$HOME/.cache"
mkdir -p "$HOME" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_CACHE_HOME"
mkdir -m 700 "$XDG_RUNTIME_DIR"
export LANG=C.UTF-8 LC_ALL=C.UTF-8 LANGUAGE=en TZ=UTC
unset PULSE_SERVER WAYLAND_DISPLAY

pids=()
cleanup() {
  for ((i = ${#pids[@]} - 1; i >= 0; i--)); do
    kill "${pids[i]}" >/dev/null 2>&1 || true
    wait "${pids[i]}" 2>/dev/null || true
  done
  rm -rf "$root"
}
trap cleanup EXIT

wait_for() {
  local what=$1
  shift
  for _ in $(seq 1 100); do
    if "$@" >/dev/null 2>&1; then return 0; fi
    sleep 0.1
  done
  echo "session: $what did not come up" >&2
  return 1
}

export DISPLAY=:99
Xvfb "$DISPLAY" -screen 0 1440x900x24 -nolisten tcp >"$out/xvfb.log" 2>&1 &
pids+=($!)
wait_for "Xvfb on $DISPLAY" xdpyinfo -display "$DISPLAY"

export DBUS_SESSION_BUS_ADDRESS="unix:path=$XDG_RUNTIME_DIR/bus"
dbus-daemon --session --address="$DBUS_SESSION_BUS_ADDRESS" --nofork --nopidfile \
  >"$out/dbus.log" 2>&1 &
pids+=($!)
wait_for "the D-Bus session bus" dbus-send --session --dest=org.freedesktop.DBus \
  --type=method_call --print-reply /org/freedesktop/DBus org.freedesktop.DBus.ListNames

/usr/libexec/at-spi-bus-launcher --launch-immediately >"$out/at-spi.log" 2>&1 &
pids+=($!)
wait_for "the AT-SPI bus" dbus-send --session --dest=org.a11y.Bus --print-reply \
  /org/a11y/bus org.a11y.Bus.GetAddress
/usr/libexec/at-spi2-registryd >>"$out/at-spi.log" 2>&1 &
pids+=($!)
dbus-send --session --dest=org.a11y.Bus --print-reply /org/a11y/bus \
  org.freedesktop.DBus.Properties.Set string:org.a11y.Status string:IsEnabled variant:boolean:true \
  >/dev/null

fluxbox >"$out/fluxbox.log" 2>&1 &
pids+=($!)
wait_for "fluxbox" sh -c 'xprop -root _NET_SUPPORTING_WM_CHECK | grep -q "window id"'

printf e2e | gnome-keyring-daemon --login >"$out/keyring.log" 2>&1
gnome-keyring-daemon --start --components=secrets >>"$out/keyring.log" 2>&1

pulseaudio -n --daemonize=no --exit-idle-time=-1 --log-target=stderr \
  -L module-native-protocol-unix >"$out/pulseaudio.log" 2>&1 &
pids+=($!)
wait_for "PulseAudio" pactl info
export E2E_SPEAKER_SINK=e2e_speaker E2E_MIC_SINK=e2e_mic_feed E2E_MIC_SOURCE=e2e_mic
pactl load-module module-null-sink sink_name="$E2E_SPEAKER_SINK" \
  sink_properties=device.description=E2E-Speaker >/dev/null
pactl load-module module-null-sink sink_name="$E2E_MIC_SINK" \
  sink_properties=device.description=E2E-Mic-Feed >/dev/null
pactl load-module module-remap-source master="$E2E_MIC_SINK.monitor" \
  source_name="$E2E_MIC_SOURCE" source_properties=device.description=E2E-Microphone >/dev/null
pactl set-default-sink "$E2E_SPEAKER_SINK"
pactl set-default-source "$E2E_MIC_SOURCE"
printf 'pcm.!default { type pulse }\nctl.!default { type pulse }\n' >"$HOME/.asoundrc"

"$@"
