#!/usr/bin/env bash
set -uo pipefail

harness=$1
out=$2
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
work=$(mktemp -d)
swiftc -O "$here/pointer.swift" -o "$work/pointer" || exit 1
swiftc -O "$here/backdrop.swift" -o "$work/backdrop" || exit 1
swiftc -O "$here/panel.swift" -o "$work/panel" || exit 1

note() { echo "$(date '+%H:%M:%S') $*" | tee -a "$out/log.txt"; }
pointer() { "$work/pointer" "$@" 2>>"$out/pointer.err"; }
state() { tail -n 1 "$out/bar-$run.log"; }
away() { pointer move 60 150; sleep 1.2; }
pressed() { grep -c 'backdrop pressed' "$out/backdrop-$run.txt"; }
report() { note "$run $1: backdrop presses=$(pressed) $(state)"; }
shot() {
  screencapture -x "$out/$run-$1.png" || note "screencapture failed for $1"
  report "shot $1"
}
appearance() {
  osascript -e "tell application \"System Events\" to tell appearance preferences to set dark mode to $1" 2>>"$out/osascript.err"
  sleep 3
}
access() {
  defaults write com.apple.universalaccess "$1" -bool "$2" 2>>"$out/access.err"
  killall cfprefsd 2>/dev/null
  sleep 2
  note "set $1 to $2, reads $(defaults read com.apple.universalaccess "$1" 2>&1)"
}
place() {
  read -r x y w h < <(state | grep -oE 'frame=[-0-9.,]+' | head -n 1 | cut -d= -f2 | awk -F, '{printf "%d %d %d %d\n", $1, $2, $3, $4}')
  [[ "$w" == 108 ]] || note "the bar is $w wide, not compact"
  stop="$((x + 39)) $((y + 44))"
  plate="$((x + 16)) $((y + 44))"
  pin="$((x + 85)) $((y + 44))"
}
start() {
  run=$1
  "$harness" "$out/bar-$run.log" "$2" ${3:-} >"$out/harness-$run.txt" 2>&1 &
  harness_pid=$!
  for _ in $(seq 1 30); do [[ -s "$out/bar-$run.log" ]] && break; sleep 1; done
  sleep 1
  "$work/backdrop" "${backdrop:-}" >"$out/backdrop-$run.txt" 2>&1 &
  backdrop_pid=$!
  sleep 3
  away
  place
  report "started"
}
finish() {
  kill "$harness_pid" "$backdrop_pid" 2>/dev/null
  wait "$harness_pid" "$backdrop_pid" 2>/dev/null
  sleep 1
}
events() {
  start "events" capture
  pointer move $plate
  sleep 1.5
  report "pointer on the edge of Stop"
  away
  report "pointer away"
  pointer click $pin
  away
  report "one click on Pin, pointer away"
  pointer click $pin
  away
  report "second click on Pin, pointer away"
  pointer drag $plate $((x + 16 - 260)) $((y + 44 - 180))
  sleep 0.5
  away
  report "drag from the edge of Stop"
  place
  pointer drag $pin $((x + 85 + 200)) $((y + 44 + 60))
  sleep 0.5
  away
  report "drag from Expand"
  place
  pointer click $plate
  sleep 0.6
  report "one click on the edge of Stop"
  away
  pointer click $stop
  sleep 0.6
  report "one click on the middle of Stop"
  finish
}
walk() {
  local mode=$1
  away
  place
  shot "$mode-rest"
  pointer move $stop
  sleep 1.5
  shot "$mode-hover"
  away
  shot "$mode-left"
  pointer click $pin
  away
  shot "$mode-pinned"
  pointer click $pin
  away
  shot "$mode-unpinned"
}
film() {
  (screencapture -x -v -V 7 "$out/$run.mov" >>"$out/video.txt" 2>&1) &
  local video=$!
  sleep 2
  pointer move $stop
  sleep 2
  pointer move 60 150
  wait "$video"
}
panels() {
  "$work/panel" "$1" >"$out/panel-$run-$1.txt" 2>&1 &
  panel_pid=$!
  sleep 3
}
look() {
  start "$1" capture
  for mode in light dark; do
    appearance "$([[ "$mode" == dark ]] && echo true || echo false)"
    panels "$mode"
    walk "$mode"
    kill "$panel_pid"
    [[ "$1" == clear ]] && film && mv "$out/clear.mov" "$out/clear-$mode.mov"
  done
  finish
  appearance false
}

sw_vers | tee "$out/system.txt"
system_profiler SPDisplaysDataType >>"$out/system.txt" 2>&1
pointer display 1920 1080 >>"$out/system.txt"
sleep 3
pointer screen | tee -a "$out/system.txt"

access reduceMotion false
access reduceTransparency false
appearance false
events
look clear
backdrop=light look onlight
backdrop=dark look ondark
access reduceTransparency true
look reduced
exit 0
