#!/usr/bin/env bash
set -uo pipefail

harness=$1
out=$2
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
work=$(mktemp -d)
swiftc -O "$here/pointer.swift" -o "$work/pointer" || exit 1
swiftc -O "$here/backdrop.swift" -o "$work/backdrop" || exit 1

note() { echo "$(date '+%H:%M:%S') $*" | tee -a "$out/log.txt"; }
pointer() { "$work/pointer" "$@" 2>>"$out/pointer.err"; }
state() { tail -n 1 "$out/bar-$run.log"; }
away() { pointer move 60 150; sleep 1.2; }
shot() {
  screencapture -x "$out/$run-$1.png" || note "screencapture failed for $1"
  note "$run-$1 $(state)"
}
appearance() {
  osascript -e "tell application \"System Events\" to tell appearance preferences to set dark mode to $1" 2>>"$out/osascript.err"
  sleep 3
}
place() {
  read -r x y < <(state | sed -E 's/.* frame=(-?[0-9.]+),(-?[0-9.]+),.*/\1 \2/' | awk '{printf "%d %d\n", $1, $2}')
  stop="$((x + 39)) $((y + 44))"
  pin="$((x + 85)) $((y + 44))"
}
start() {
  run=$1
  "$harness" "$out/bar-$run.log" >"$out/harness-$run.txt" 2>&1 &
  harness_pid=$!
  for _ in $(seq 1 30); do [[ -s "$out/bar-$run.log" ]] && break; sleep 1; done
  sleep 2
  note "$run started: $(state)"
  "$work/backdrop" >"$out/backdrop-$run.txt" 2>&1 &
  backdrop_pid=$!
  away
  sleep 3
  note "$run foreground: $(osascript -e 'tell application "System Events" to name of first process whose frontmost is true' 2>>"$out/osascript.err")"
  note "$run backdrop: $(tail -n 1 "$out/backdrop-$run.txt")"
  note "$run bar: $(state)"
}
finish() {
  kill "$harness_pid" "$backdrop_pid" 2>/dev/null
  wait "$harness_pid" "$backdrop_pid" 2>/dev/null
  sleep 1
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
  pointer move $stop
  sleep 1
  pointer click $pin
  away
  shot "$mode-pinned"
  pointer click $pin
  away
  shot "$mode-unpinned"
}

sw_vers | tee "$out/system.txt"
system_profiler SPDisplaysDataType >>"$out/system.txt" 2>&1
pointer display 1920 1080 >>"$out/system.txt"
sleep 3
pointer screen | tee -a "$out/system.txt"
pointer trust | tee -a "$out/system.txt"

appearance false
start glass
walk light

(screencapture -x -v -V 7 "$out/hover.mov" >>"$out/video.txt" 2>&1) &
video=$!
sleep 2
pointer move $stop
sleep 2
pointer move 60 150
wait "$video"

place
note "before drag: $(state)"
pointer drag $stop $((x + 39 - 260)) $((y + 44 - 180))
sleep 0.5
away
note "after drag: $(state)"
shot light-dragged
place
pointer click $stop
sleep 0.5
note "after one click on Stop: $(state)"
away

appearance true
walk dark
finish

defaults write com.apple.universalaccess reduceTransparency -bool true 2>>"$out/reduce.txt" ||
  sudo defaults write "$HOME/Library/Preferences/com.apple.universalaccess" reduceTransparency -bool true 2>>"$out/reduce.txt"
killall cfprefsd 2>/dev/null
sleep 2
appearance false
start reduced
if state | grep -q 'reduceTransparency=true'; then
  walk light
  appearance true
  walk dark
else
  note "Reduce Transparency could not be turned on"
  shot light-not-reduced
fi
finish
exit 0
