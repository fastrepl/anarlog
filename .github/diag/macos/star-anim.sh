#!/usr/bin/env bash
# Shoots Home's GitHub star card on an installed desktop build: the resting Star on GitHub button
# in light and dark, then a screen recording of the pointer hovering it, leaving, coming back and
# clicking it (the star fills in, then pops with small stars before GitHub opens). A second take
# repeats the hover and click as a burst of stills of the button.
#
#   star-anim.sh <dmg> <out-dir> <fixtures-dir>
set -uo pipefail

dmg=$1
out=$2
fixtures=$3
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
log="$out/log.txt"
note() { echo "$(date '+%H:%M:%S') $*" | tee -a "$log"; }
bin=$(mktemp -d)
swiftc -O "$here/pointer.swift" -o "$bin/pointer" 2>>"$out/pointer.err" || { note "pointer.swift did not compile"; exit 1; }
pointer() { "$bin/pointer" "$@" 2>>"$out/pointer.err"; }

note "dmg=$(basename "$dmg")"
sw_vers | tee -a "$log"
system_profiler SPDisplaysDataType >"$out/displays.txt" 2>&1 || true
note "pointer trust: $(pointer trust)"
pointer display 1920 1080 | tee -a "$log"
sleep 3
pointer screen | tee -a "$log"
read -r vx vy vw vh < <(pointer screen | awk '$1 == "screen" && $2 == 0 {print $9, $10, $11, $12}')
note "visible frame of the main screen: $vx,$vy ${vw}x$vh"

mount=$(mktemp -d)
hdiutil attach -nobrowse -readonly -mountpoint "$mount" "$dmg" >/dev/null
source_app=$(find "$mount" -maxdepth 1 -name '*.app' -print -quit)
app="/Applications/$(basename "$source_app")"
rm -rf "$app"
ditto "$source_app" "$app"
hdiutil detach "$mount" >/dev/null
exe="$app/Contents/MacOS/$(defaults read "$app/Contents/Info" CFBundleExecutable)"
identifier=$(defaults read "$app/Contents/Info" CFBundleIdentifier)
note "app=$app identifier=$identifier"
if python3 -I "$here/build_sha.py" "$exe" ${EXPECT_SHAS:-} >"$out/build-sha.txt"; then
  note "build-sha PASS: $(tr '\n' ' ' <"$out/build-sha.txt")"
else
  note "build-sha FAIL: $(tr '\n' ' ' <"$out/build-sha.txt")"
  exit 1
fi

pid=
se() { osascript -e "tell application \"System Events\" to tell (first process whose unix id is $pid) to $1" 2>>"$out/osascript.err"; }
launch() {
  ANARLOG_DISABLE_SENTRY=1 "$exe" >>"$out/app-$1.log" 2>&1 &
  pid=$!
}
wait_for() {
  local text=$1 tries=$2 name=$3
  for _ in $(seq 1 "$tries"); do
    if se "get entire contents of window 1" >"$out/ax-$name.txt" && grep -q "$text" "$out/ax-$name.txt"; then
      return 0
    fi
    kill -0 "$pid" 2>/dev/null || return 1
    sleep 2
  done
  return 1
}
quit() {
  kill "$pid" 2>/dev/null || true
  for _ in $(seq 1 30); do kill -0 "$pid" 2>/dev/null || break; sleep 1; done
  kill -9 "$pid" 2>/dev/null || true
  sleep 2
}
frontmost() {
  osascript -e 'tell application "System Events" to set frontmost of (first process whose unix id is '"$pid"') to true' 2>>"$out/osascript.err" || true
}
frame() { se "get {position, size} of window 1" | tr -d ' ' | tr ',' ' ' | awk 'NF == 4 {printf "%d %d %d %d\n", $1, $2, $3, $4}'; }
place() {
  for _ in $(seq 1 5); do
    se "set position of window 1 to {$1, $2}" >/dev/null
    se "set size of window 1 to {$3, $4}" >/dev/null
    sleep 1
    [[ "$(frame)" == "$1 $2 $3 $4" ]] && return 0
  done
  note "could not place the window at $1,$2 $3x$4: it is at $(frame)"
}
# The first element of the window whose description or name is $1, as "x y w h".
ax_rect() {
  osascript <<OSA 2>>"$out/osascript.err"
tell application "System Events" to tell (first process whose unix id is $pid)
  repeat with e in (entire contents of window 1)
    try
      if (description of e) is "$1" or (name of e) is "$1" or (title of e) is "$1" then
        set {ex, ey} to position of e
        set {ew, eh} to size of e
        return (ex as text) & " " & (ey as text) & " " & (ew as text) & " " & (eh as text)
      end if
    end try
  end repeat
end tell
return ""
OSA
}
appearance() {
  osascript -e "tell application \"System Events\" to tell appearance preferences to set dark mode to $1" 2>>"$out/osascript.err"
  sleep 3
}
grab() { screencapture -x -o -R"$2" "$out/$1.png" || note "screencapture $1 failed"; }
pad() { echo "$(($1 - $5)),$(($2 - $5)),$(($3 + 2 * $5)),$(($4 + 2 * $5))"; }

seed() {
  python3 -I "$here/seed_home.py" "$db" "$fixtures" >>"$out/seed.txt"
  # The fixtures hold three finished meetings; leaving the star card unanswered makes Home ask.
  sqlite3 "$db" "DELETE FROM app_settings WHERE id = 'github_star_prompt_answered'"
}

# Opens Home with the card and reads where the card and its Star button sit.
home() {
  launch "$1"
  if ! wait_for 'Enjoying Anarlog' 45 "home-$1"; then
    screencapture -x "$out/home-$1-failed-screen.png" || true
    note "::error::Home did not show the star card ($1)"
    quit
    exit 1
  fi
  frontmost
  place $((vx + 40)) $((vy + 40)) 1000 680
  sleep 2
  read -r cx cy cw ch < <(ax_rect "Enjoying Anarlog?")
  read -r sx sy sw sh < <(ax_rect "Star on GitHub")
  note "$1: window $(frame); card $cx,$cy ${cw}x$ch; star $sx,$sy ${sw}x$sh" | tee -a "$out/rects.txt"
  if [[ -z "${sw:-}" ]]; then
    note "::error::no Star on GitHub element"
    quit
    exit 1
  fi
  star_x=$((sx + 19))
  star_y=$((sy + sh / 2))
  away_x=$((cx + cw / 3))
  away_y=$((cy + ch + 140))
  pointer move "$away_x" "$away_y" >/dev/null
  sleep 1
}

appearance false
launch first
wait_for 'Start with permissions' 45 first || note "::warning::onboarding not seen on first launch"
quit
support="$HOME/Library/Application Support"
db=$(ls -t "$support/$identifier/app.db" "$support/anarlog/app.db" 2>/dev/null | head -1)
note "db=$db"
seed

# Take 1: the resting button in light and dark, then a recording of hover, leave, hover, click.
home recording
screencapture -x "$out/home-light-screen.png" || true
grab home-light "$(frame | awk '{print $1","$2","$3","$4}')"
grab card-light "$(pad "$cx" "$cy" "$cw" "$ch" 8)"
grab button-light "$(pad "$sx" "$sy" "$sw" "$sh" 10)"
appearance true
grab home-dark "$(frame | awk '{print $1","$2","$3","$4}')"
grab card-dark "$(pad "$cx" "$cy" "$cw" "$ch" 8)"
grab button-dark "$(pad "$sx" "$sy" "$sw" "$sh" 10)"
appearance false
frontmost
sleep 1
screencapture -v -V 9 -x "$out/hover-click.mov" >>"$out/screencapture.log" 2>&1 &
recorder=$!
sleep 2
note "recording: hover"
pointer move "$star_x" "$star_y" >/dev/null
sleep 1.2
note "recording: leave"
pointer move "$away_x" "$away_y" >/dev/null
sleep 0.8
note "recording: hover again"
pointer move "$star_x" "$star_y" >/dev/null
sleep 1.0
note "recording: click"
pointer click "$star_x" "$star_y" >/dev/null
note "recording: clicked"
wait "$recorder"
note "recording done: $(ls -la "$out/hover-click.mov" 2>&1)"
sleep 2
screencapture -x "$out/after-click-screen.png" || true
quit
osascript -e 'tell application "Safari" to quit' 2>>"$out/osascript.err" || true

# Take 2: the same hover and click as a burst of stills of the button.
seed
home burst
region=$(pad "$sx" "$sy" "$sw" "$sh" 14)
pointer move "$star_x" "$star_y" >/dev/null &
for i in $(seq -w 1 12); do
  grab "burst-hover-$i" "$region"
done
wait
sleep 1
"$bin/pointer" click "$star_x" "$star_y" 2>>"$out/pointer.err" &
for i in $(seq -w 1 12); do
  grab "burst-click-$i" "$region"
done
wait
note "burst done"
quit
exit 0
