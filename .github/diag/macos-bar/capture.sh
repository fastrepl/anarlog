#!/usr/bin/env bash
set -uo pipefail

harness=$1
out=$2
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
work=$(mktemp -d)
swiftc -O "$here/pointer.swift" -o "$work/pointer" || exit 1
swiftc -O "$here/backdrop.swift" -o "$work/backdrop" || exit 1
swiftc -O "$here/tracker.swift" -o "$work/tracker" || echo "tracker did not compile"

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
slide() { pointer move $(($1 - 5)) "$2"; pointer move $(($1 + 5)) "$2"; }
lines() { grep -c "$2" "$1" 2>/dev/null; }
native() {
  local f="$out/bar-$run.native.txt"
  note "$run $1: native entered=$(lines "$f" mouseEntered) moved=$(lines "$f" mouseMoved) exited=$(lines "$f" mouseExited)"
}
tracker() {
  for label in plain restyled; do
    note "tracker $label $1: entered=$(lines "$out/tracker.txt" "$label mouseEntered") moved=$(lines "$out/tracker.txt" "$label mouseMoved") exited=$(lines "$out/tracker.txt" "$label mouseExited")"
  done
}
control() {
  [[ -x "$work/tracker" ]] || return
  "$work/tracker" >"$out/tracker.txt" 2>&1 &
  local tracker_pid=$!
  sleep 3
  tracker "before moving"
  for left in 300 500; do
    pointer move $((left + 54)) 960
    sleep 1
    tracker "one jump to x=$left"
    slide $((left + 54)) 960
    sleep 1
    tracker "slide at x=$left"
    away
    tracker "away from x=$left"
  done
  kill "$tracker_pid"
  wait "$tracker_pid" 2>/dev/null
}
hover() {
  start "$1" "$1"
  native "before moving"
  pointer move $plate
  sleep 1.5
  native "one jump onto Stop"
  shot "jump"
  away
  native "away after the jump"
  report "away after the jump"
  for turn in 1 2 3; do
    slide $stop
    sleep 1.5
    native "slide $turn on Stop"
    shot "slide-$turn"
    away
    native "away after slide $turn"
    report "away after slide $turn"
  done
  pointer click $stop
  sleep 0.6
  report "one click on Stop"
  finish
}
walk() {
  local mode=$1
  away
  place
  shot "$mode-rest"
  slide $stop
  sleep 1.5
  shot "$mode-hover"
  away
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
  slide $stop
  sleep 1.5
  pointer move 60 150
  wait "$video"
}
look() {
  start "$1" capture
  for mode in ${2:-light dark}; do
    appearance "$([[ "$mode" == dark ]] && echo true || echo false)"
    walk "$mode"
    [[ "$1" == clear ]] && film && mv "$out/clear.mov" "$out/clear-$mode.mov"
  done
  finish
  appearance false
}
swap() {
  kill "$backdrop_pid"
  wait "$backdrop_pid" 2>/dev/null
  "$work/backdrop" "$1" >>"$out/backdrop-$run.txt" 2>&1 &
  backdrop_pid=$!
  sleep 4
}
still() {
  backdrop=light start "still" still
  for mode in light dark; do
    appearance "$([[ "$mode" == dark ]] && echo true || echo false)"
    for color in light dark light dark; do
      swap "$color"
      shot "$mode-$color-$((++count))"
    done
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
count=0
control
hover product-hover
backdrop=light look onlight
backdrop=dark look ondark
still
hover retrack
look clear
access reduceTransparency true
backdrop=light look reduced-onlight dark
backdrop=dark look reduced-ondark light
exit 0
