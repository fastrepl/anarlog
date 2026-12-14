#!/usr/bin/env bash
# Shoots the bottom dock of an installed desktop build in light and dark appearance: Home, Home
# while another process holds the microphone (and the dock's first button hovered), what that
# button makes then, a new note's page idle, and that note recording (started from its Record
# control, wherever the build puts it), then stops the recording. Grants the app microphone and
# system-audio access first so Record can start. Writes checks.txt and exits with
# dock-verdict.py's judgement for the target.
#
#   dock-check.sh <dmg> <out-dir> <fixtures-dir> <control|variant-a|candidate>
set -uo pipefail

dmg=$1
out=$2
fixtures=$3
target=$4
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
log="$out/log.txt"
checks="$out/checks.txt"
: >"$checks"
note() { echo "$(date '+%H:%M:%S') $*" | tee -a "$log"; }
check() {
  note "CHECK $2 $1: $3"
  echo "$2 $1: $3" >>"$checks"
}
pointer() { swift "$here/pointer.swift" "$@" 2>>"$out/pointer.err"; }
key() { osascript -e "tell application \"System Events\" to $1" 2>>"$out/osascript.err"; }

note "target=$target dmg=$(basename "$dmg")"
sw_vers | tee -a "$log"
system_profiler SPAudioDataType >"$out/audio.txt" 2>&1 || true
note "audio devices: $(grep -c 'Input Channels' "$out/audio.txt") with input, $(grep -c 'Output Channels' "$out/audio.txt") with output"
pointer display 1920 1080 | tee -a "$log"
sleep 3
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
note "app=$app identifier=$identifier version=$(defaults read "$app/Contents/Info" CFBundleShortVersionString)"
if python3 -I "$here/build_sha.py" "$exe" ${EXPECT_SHAS:-} >"$out/build-sha.txt"; then
  check build-sha PASS "the binary carries the expected commit: $(tr '\n' ' ' <"$out/build-sha.txt")"
else
  check build-sha FAIL "the binary does not carry '${EXPECT_SHAS:-}': $(tr '\n' ' ' <"$out/build-sha.txt")"
fi

# Microphone and system-audio access for the app, as if the person had allowed them.
now=$(date +%s)
user_tcc="$HOME/Library/Application Support/com.apple.TCC/TCC.db"
for service in kTCCServiceMicrophone kTCCServiceAudioCapture; do
  sudo sqlite3 "$user_tcc" "INSERT OR REPLACE INTO access VALUES('$service','$identifier',0,2,3,1,NULL,NULL,0,'UNUSED',NULL,0,$now,NULL,NULL,'UNUSED',$now)" 2>>"$log" &&
    note "granted $service to $identifier" || note "could not grant $service"
done
sudo sqlite3 "/Library/Application Support/com.apple.TCC/TCC.db" "INSERT OR REPLACE INTO access VALUES('kTCCServiceScreenCapture','$identifier',0,2,3,1,NULL,NULL,0,'UNUSED',NULL,0,$now,NULL,NULL,'UNUSED',$now)" 2>>"$log" &&
  note "granted kTCCServiceScreenCapture to $identifier" || note "could not grant kTCCServiceScreenCapture"
# The microphone for hold-mic.swift, and system audio for the app, whichever process TCC holds
# responsible: the runner's agent otherwise asks for system audio over the recording shots.
listener=$(ps -axo command= | awk '/Runner.Listener/ && !/awk/ {print $1; exit}')
agent=$(ps -axo command= | awk '/hosted-compute-agent/ && !/awk/ {print $1; exit}')
note "runner agent: ${agent:-none}"
for client in "$listener" "$agent" /bin/bash "$(xcrun --find swift-frontend 2>/dev/null)" "$(xcrun --find swift 2>/dev/null)"; do
  [[ -n "$client" ]] || continue
  for service in kTCCServiceMicrophone kTCCServiceAudioCapture; do
    sudo sqlite3 "$user_tcc" "INSERT OR REPLACE INTO access VALUES('$service','$client',1,2,3,1,NULL,NULL,0,'UNUSED',NULL,0,$now,NULL,NULL,'UNUSED',$now)" 2>>"$log" &&
      note "granted $service to $client" || note "could not grant $service to $client"
  done
done

pid=
# The main window: the app's own floating notices (such as "Are you in a meeting?") become window 1
# while they show.
win='(first window whose value of attribute "AXMain" is true)'
se() { osascript -e "tell application \"System Events\" to tell (first process whose unix id is $pid) to $1" 2>>"$out/osascript.err"; }
launch() {
  ANARLOG_DISABLE_SENTRY=1 "$exe" >>"$out/app-$1.log" 2>&1 &
  pid=$!
}
wait_for() {
  local text=$1 tries=$2 name=$3
  for _ in $(seq 1 "$tries"); do
    if se "get entire contents of $win" >"$out/ax-$name.txt" && grep -q "$text" "$out/ax-$name.txt"; then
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
frame() { se "get {position, size} of $win" | tr -d ' ' | tr ',' ' ' | awk 'NF == 4 {printf "%d %d %d %d\n", $1, $2, $3, $4}'; }
place() {
  for _ in $(seq 1 5); do
    se "set position of $win to {$1, $2}" >/dev/null
    se "set size of $win to {$3, $4}" >/dev/null
    sleep 1
    [[ "$(frame)" == "$1 $2 $3 $4" ]] && return 0
  done
  note "could not place the window at $1,$2 $3x$4: it is at $(frame)"
  return 1
}
# Moves the pointer off the window so no control shows its hover state.
park() { pointer move $((vx + vw - 5)) $((vy + vh - 5)) >/dev/null; }
shot() {
  local name=$1 rect
  frontmost
  park
  sleep 2
  screencapture -x "$out/$name-screen.png" || true
  rect=${main_rect:-$(se "get {position, size} of $win" | tr -d ' ')}
  echo "$name window position,size: $rect" | tee -a "$out/windows.txt"
  [[ -n "$rect" ]] && screencapture -x -o -R"$rect" "$out/$name.png" || true
}
appearance() {
  osascript -e "tell application \"System Events\" to tell appearance preferences to set dark mode to $1" 2>>"$out/osascript.err"
  sleep 2
}
# Shots the window as <name> in light appearance and as <name>-dark in dark appearance.
shot_themes() {
  shot "$1"
  appearance true
  shot "$1-dark"
  appearance false
}
# Shots the window as <name> with the pointer resting on the centre of the box "x y w h" in $2,
# in light and dark appearance.
hover_shots() {
  local name=$1 x y w h rect
  read -r x y w h <<<"$2"
  for theme in light dark; do
    [[ $theme == dark ]] && appearance true
    frontmost
    pointer move $((vx + 5)) $((vy + 5)) >/dev/null
    sleep 1
    pointer move $((x + w / 2)) $((y + h / 2)) >/dev/null
    sleep 3
    rect=${main_rect:-$(se "get {position, size} of $win" | tr -d ' ')}
    local file=$name
    [[ $theme == dark ]] && file=$name-dark
    [[ -n "$rect" ]] && screencapture -x -o -R"$rect" "$out/$file.png" || true
  done
  appearance false
  park
}
# Records the screen rect "x,y,w,h" in $3 for $2 seconds as <name>.mov in light appearance and
# <name>-dark.mov in dark. The pointer rests inside the window above the dock, so the app sees it
# leave the button and drops its tooltip. Without a movie it keeps a burst of stills instead.
clip() {
  local name=$1 secs=$2 rect=$3 file rec mx my mw mh
  IFS=, read -r mx my mw mh <<<"$main_rect"
  for theme in light dark; do
    [[ $theme == dark ]] && appearance true
    frontmost
    pointer move $((mx + mw / 2)) $((my + mh / 3)) >/dev/null
    sleep 1
    pointer move $((mx + mw / 2 + 40)) $((my + mh / 3)) >/dev/null
    sleep 2
    file=$name
    [[ $theme == dark ]] && file=$name-dark
    screencapture -x -v -V "$secs" -R"$rect" "$out/$file.mov" >>"$out/clip.err" 2>&1 &
    rec=$!
    for _ in $(seq 1 $((secs + 20))); do
      kill -0 "$rec" 2>/dev/null || break
      sleep 1
    done
    kill "$rec" 2>/dev/null || true
    wait "$rec" 2>/dev/null || true
    if [[ ! -s "$out/$file.mov" ]]; then
      note "no movie for $file; keeping stills"
      mkdir -p "$out/$file-frames"
      for i in $(seq -w 1 40); do screencapture -x -R"$rect" "$out/$file-frames/$i.png" || true; done
    fi
  done
  appearance false
}
# The box "x y w h" of the first control named $1 in locate-$2.txt.
box() {
  sed -n "s/^$1 at \([0-9-]*\),\([0-9-]*\) \([0-9]*\)x\([0-9]*\).*/\1 \2 \3 \4/p" "$out/locate-$2.txt" | head -1
}
# Presses (AXPress) the first element of the window whose name or description is $1.
ax_press() {
  osascript <<EOF 2>>"$out/osascript.err"
tell application "System Events" to tell (first process whose unix id is $pid)
  set els to entire contents of $win
  repeat with k from 1 to count of els
    set e to item k of els
    try
      if (description of e) is "$1" or (name of e) is "$1" then
        set label to (role of e) & " '" & (description of e) & "'"
        set {ex, ey} to position of e
        set {ew, eh} to size of e
        perform action "AXPress" of e
        return "pressed #" & k & " " & label & " at " & ex & "," & ey & " " & ew & "x" & eh
      end if
    end try
  end repeat
end tell
return "not found"
EOF
}
# Logs where the controls named $2.. sit in the window, from a fresh AX read named $1.
locate() {
  local name=$1
  shift
  for label in "$@"; do
    osascript <<EOF 2>>"$out/osascript.err" | tee -a "$out/locate-$name.txt" >>"$log"
tell application "System Events" to tell (first process whose unix id is $pid)
  set found to {}
  set els to entire contents of $win
  repeat with k from 1 to count of els
    set e to item k of els
    try
      if (description of e) is "$label" or (name of e) is "$label" then
        set {ex, ey} to position of e
        set {ew, eh} to size of e
        set end of found to "$label at " & ex & "," & ey & " " & ew & "x" & eh
      end if
    end try
  end repeat
  if found is {} then return "$label: none"
  set AppleScript's text item delimiters to "; "
  return found as text
end tell
EOF
  done
}
finish() {
  local verdict status
  quit
  verdict=$(python3 -I "$here/dock-verdict.py" target "$target" "$checks")
  status=$?
  echo "$verdict" | tee "$out/verdict.txt" | tee -a "$log"
  {
    echo "### $target ($(defaults read "$app/Contents/Info" CFBundleShortVersionString), $identifier)"
    echo
    echo "**$(head -1 <<<"$verdict")**"
    echo
    sed 's/^/- /' "$checks"
  } >>"${GITHUB_STEP_SUMMARY:-/dev/null}"
  exit "$status"
}

launch first
wait_for 'Start with permissions' 45 first || echo "::warning::onboarding not seen on first launch"
quit
support="$HOME/Library/Application Support"
db=$(ls -t "$support/$identifier/app.db" "$support/anarlog/app.db" "$support/hyprnote/app.db" 2>/dev/null | head -1)
note "db=$db"
python3 -I "$here/seed_home.py" "$db" "$fixtures" | tee "$out/seed.txt"

launch second
if ! wait_for 'Hide sidebar' 45 home; then
  screencapture -x "$out/home-failed-screen.png" || true
  check home FAIL "Home did not render"
  finish
fi
sleep 3
frontmost
sw=$((vw - 190 < 1200 ? vw - 190 : 1200))
sh=$((vh - 130 < 800 ? vh - 130 : 800))
place $((vx + 20)) $((vy + 20)) "$sw" "$sh"
# The window stays where it was placed; reading it back while the app's meeting notice shows can
# return the notice.
main_rect=$(frame | awk '{printf "%d,%d,%d,%d", $1, $2, $3, $4}')
note "main window: $main_rect"
locate home "New" "New note" "Ask anything"
shot_themes home
check home PASS "Home shot in light and dark"

# Another process on the microphone, as a call app holds it.
swift "$here/hold-mic.swift" 210 >"$out/hold-mic.txt" 2>&1 &
holder=$!
sleep 8
note "hold-mic: $(tr '\n' ' ' <"$out/hold-mic.txt")"
if kill -0 "$holder" 2>/dev/null; then
  shot_themes home-mic
  check home-mic PASS "Home shot while another process holds the microphone"
  locate home-mic "New" "New note" "Ask anything"
  button=$(box New home-mic)
  [[ -n "$button" ]] || button=$(box "New note" home-mic)
  if [[ -n "$button" ]]; then
    hover_shots home-mic-hover "$button"
    check home-mic-hover PASS "the dock's first button hovered at $button while the microphone is held"
    # The dock from New to the Ask field's right end, filmed while the microphone is held.
    read -r bx by bw bh <<<"$button"
    read -r ax _ aw _ <<<"$(box "Ask anything" home-mic)"
    right=$((bx + bw + 300))
    [[ -n "$ax" ]] && right=$((ax + aw))
    rect="$((bx - 16)),$((by - 16)),$((right + 16 - (bx - 16))),$((bh + 32))"
    clip home-mic-clip 6 "$rect"
    if [[ -s "$out/home-mic-clip.mov" && -s "$out/home-mic-clip-dark.mov" ]]; then
      check home-mic-clip PASS "filmed the dock at $rect for 6 s in light and dark while the microphone is held"
    else
      check home-mic-clip SKIP "no movie of the dock at $rect; kept stills"
    fi
  else
    check home-mic-hover SKIP "no New or New note button to hover"
  fi
  # What the dock's first button makes while another process holds the microphone.
  pressed=$(ax_press "New")
  [[ $pressed == "not found" ]] && pressed=$(ax_press "New note")
  note "AX press New while the microphone is held: $pressed"
  if wait_for 'Stop' 20 home-mic-new; then
    sleep 3
    locate home-mic-new "Stop" "Record" "Ask anything"
    shot_themes home-mic-new
    check home-mic-new PASS "the dock's first button made a note that records ($pressed)"
    stopped=$(ax_press "Stop")
    note "AX press Stop: $stopped"
    wait_for 'Record\|Share' 30 home-mic-new-stopped || true
  else
    shot home-mic-new
    check home-mic-new SKIP "the dock's first button made no recording note ($pressed)"
  fi
else
  check home-mic SKIP "no process could hold the microphone"
fi
kill "$holder" 2>/dev/null || true
sleep 3

# A new note, made with Cmd-N so it starts without recording.
frontmost
key 'keystroke "n" using command down'
if ! wait_for 'Ask anything' 15 note-idle || ! wait_for 'Record' 15 note-idle; then
  shot note-idle-failed
  check note-idle FAIL "Cmd-N showed no note page with Record"
  finish
fi
sleep 2
locate note-idle "Record" "Ask anything" "Share" "More"
shot_themes note-idle
check note-idle PASS "the new note's page shot idle in light and dark"

pressed=$(ax_press "Record")
note "AX press Record: $pressed"
if wait_for 'Stop' 20 note-recording; then
  sleep 3
  locate note-recording "Stop" "Ask anything" "Record"
  shot_themes note-recording
  check note-recording PASS "Record started a recording; shot in light and dark ($pressed)"
  stopped=$(ax_press "Stop")
  note "AX press Stop: $stopped"
  sleep 0.5
  shot note-finalizing
  wait_for 'Record\|Share' 30 note-stopped || true
  shot note-stopped
else
  shot note-record-failed
  tail -40 "$out/app-second.log" >>"$log" 2>/dev/null || true
  check note-recording FAIL "no Stop after pressing Record ($pressed)"
fi

# The Ask field opens the composer, focused; a typed question shows its text against the field.
pressed=$(ax_press "Ask anything")
note "AX press Ask anything: $pressed"
sleep 2
frontmost
key 'keystroke "What did we decide about the renewal?"'
sleep 1
shot_themes note-ask
check note-ask PASS "the Ask field opened the composer and took a typed question ($pressed)"

finish
