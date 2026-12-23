#!/usr/bin/env bash
set -uo pipefail

out=$1
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
work=$(mktemp -d)
swiftc -O "$here/layers.swift" -o "$work/layers" 2>&1 | tee "$out/build.txt"
[[ -x "$work/layers" ]] || exit 1
swiftc -O "$here/pointer.swift" -o "$work/pointer" || exit 1

seq=0
note() { echo "$(date '+%H:%M:%S') $*" | tee -a "$out/log.txt"; }
send() {
  local role=$1
  shift
  seq=$((seq + 1))
  echo "$seq $*" >"$work/$role.next"
  mv "$work/$role.next" "$work/$role.cmd"
  for _ in $(seq 1 75); do
    grep -q "^settled $seq " "$out/$role.txt" 2>/dev/null && break
    sleep 0.2
  done
  note "$(grep "^settled $seq " "$out/$role.txt" || echo "no answer to $role $seq $*")"
}
shot() {
  screencapture -x "$out/$1.png" || note "screencapture failed for $1"
  note "shot $1"
}
state() {
  local name=$1
  shift
  send note "$@"
  sleep 0.5
  shot "$name"
}
access() {
  defaults write com.apple.universalaccess "$1" -bool "$2" 2>>"$out/access.err"
  killall cfprefsd 2>/dev/null
  sleep 2
  note "set $1 to $2, reads $(defaults read com.apple.universalaccess "$1" 2>&1)"
}
start() {
  : >"$work/note.cmd"
  : >"$work/outer.cmd"
  : >"$out/note.txt"
  : >"$out/outer.txt"
  "$work/layers" outer "$work/outer.cmd" >>"$out/outer.txt" 2>&1 &
  outer_pid=$!
  sleep 2
  "$work/layers" note "$work/note.cmd" >>"$out/note.txt" 2>&1 &
  note_pid=$!
  for _ in $(seq 1 50); do grep -q '^content ' "$out/note.txt" && break; sleep 0.2; done
  note "$(grep '^content ' "$out/note.txt" || echo 'the note window did not start')"
  "$work/pointer" move 60 150
  send outer magenta
}
finish() {
  kill "$note_pid" "$outer_pid" 2>/dev/null
  wait "$note_pid" "$outer_pid" 2>/dev/null
  cp "$out/note.txt" "$out/note-$1.txt"
  cp "$out/outer.txt" "$out/outer-$1.txt"
}
press() {
  local before after
  before=$(grep -c '^press ' "$out/note.txt")
  "$work/pointer" click "$2" "$3"
  sleep 0.8
  after=$(grep -c '^press ' "$out/note.txt")
  note "press $1: count=$((after - before)) last=$(grep '^press ' "$out/note.txt" | tail -n 1)"
}

sw_vers | tee "$out/system.txt"
"$work/pointer" display 1920 1080 >>"$out/system.txt"
sleep 3
"$work/pointer" screen | tee -a "$out/system.txt"
access reduceMotion false
access reduceTransparency false

start
state blue-none light none blue beside pass marks
state blue-glass light glass blue beside pass marks
shot blue-glass-again
state orange-none light none orange beside pass marks
state orange-glass light glass orange beside pass marks
state blue-glass-return light glass blue beside pass marks
send outer green
sleep 1
shot blue-glass-outer-green
state hole-green light hole blue beside pass marks
send outer magenta
sleep 1
shot hole-magenta
state stripes-none light none stripes beside pass marks
state stripes-glass light glass stripes beside pass marks

state light-on-light light glass light beside pass rows
state light-on-dark light glass dark beside pass rows
state dark-on-dark dark glass dark beside pass rows
state dark-on-light dark glass light beside pass rows
state light-dense light glass lightdense beside pass rows
state dark-dense dark glass darkdense beside pass rows
state light-split light glass split beside pass rows
state light-opaque light opaque lightdense beside pass rows
state dark-opaque dark opaque darkdense beside pass rows
state inside-light light glass lightdense inside pass rows
state inside-dark-on-light dark glass light inside pass rows

read -r _ cx cy _ < <(grep '^content ' "$out/note.txt")
for hit in pass block; do
  send note light glass light beside "$hit" rows
  press "$hit info panel" $((cx + 580)) $((cy + 340))
  press "$hit menu panel" $((cx + 840)) $((cy + 300))
  press "$hit gap" $((cx + 726)) $((cy + 200))
  press "$hit bare note" $((cx + 200)) $((cy + 500))
done
send note light glass light beside pass rows
"$work/pointer" move $((cx + 840)) $((cy + 300))
"$work/pointer" move $((cx + 580)) $((cy + 340))
send note light glass lightdense beside pass rows
"$work/pointer" move 60 150
finish clear

access reduceTransparency true
start
state reduced-light-on-light light glass light beside pass rows
state reduced-dark-on-dark dark glass dark beside pass rows
state reduced-light-on-dark light glass dark beside pass rows
state reduced-dark-on-light dark glass light beside pass rows
state reduced-stripes light glass stripes beside pass marks
finish reduced
exit 0
