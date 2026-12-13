#!/usr/bin/env bash
# Drives the note page's title-bar row (fastrepl/anarlog#8785) on an installed macOS build:
# a drag in its empty part, a double-click there and a second one, then a click, typing and a
# drag-select in the note title. Logs the window frame and the row's AX elements before and after
# each step, and screenshots the screen and the window.
#
#   titlebar-check.sh <dmg> <out-dir> <fixtures-dir> <target>
set -uo pipefail

dmg=$1
out=$2
fixtures=$3
target=$4
here=$(cd "$(dirname "$0")" && pwd)
note_title="Weekly product sync"
mkdir -p "$out"
log="$out/log.txt"
checks="$out/checks.txt"
: >"$checks"
note() { echo "$(date '+%H:%M:%S') $*" | tee -a "$log"; }
check() {
  note "CHECK $2 $1: $3"
  echo "$2 $1: $3" >>"$checks"
}
abs() { echo $(($1 < 0 ? -$1 : $1)); }
near() { (($(abs $(($1 - $2))) <= $3)); }
pointer() { swift "$here/pointer.swift" "$@" 2>>"$out/pointer.err"; }

note "target=$target dmg=$(basename "$dmg")"
sw_vers | tee -a "$log"
system_profiler SPDisplaysDataType >"$out/displays.txt" 2>&1 || true
action=$(defaults read -g AppleActionOnDoubleClick 2>/dev/null || true)
note "defaults read -g AppleActionOnDoubleClick: '${action}' ($([[ -n "$action" ]] && echo set || echo 'unset; gpui then calls zoom:'))"
note "com.apple.WindowManager EnableTiledWindowMargins: '$(defaults read com.apple.WindowManager EnableTiledWindowMargins 2>/dev/null || echo unset)'"
note "pointer trust: $(pointer trust)"
pointer screen | tee -a "$log"
pointer display 1920 1080 | tee -a "$log"
sleep 3
pointer screen | tee -a "$log"
read -r vx vy vw vh < <(pointer screen | awk '$1 == "screen" && $2 == 0 {print $9, $10, $11, $12}')
note "visible frame of the main screen: $vx,$vy ${vw}x$vh"

# Harness self-test: the same synthetic double-click on a TextEdit document's native title bar.
echo "title-bar double-click self-test" >"$out/selftest.txt"
open -a TextEdit "$out/selftest.txt"
te() { osascript -e "tell application \"System Events\" to tell process \"TextEdit\" to $1" 2>>"$out/osascript.err"; }
te_frame() { te 'get {position, size} of window 1' | tr -d ' ' | tr ',' ' ' | awk 'NF == 4 {printf "%d %d %d %d\n", $1, $2, $3, $4}'; }
want="$((vx + 100)) $((vy + 100)) 700 500"
for _ in $(seq 1 15); do
  te "set position of window 1 to {$((vx + 100)), $((vy + 100))}" >/dev/null
  te "set size of window 1 to {700, 500}" >/dev/null
  sleep 1
  [[ "$(te_frame)" == "$want" ]] && break
done
read -r ax0 ay0 aw0 ah0 < <(te_frame)
if [[ "$ax0 $ay0 $aw0 $ah0" == "$want" ]]; then
  pointer double $((ax0 + aw0 * 8 / 10)) $((ay0 + 14))
  sleep 2.5
  read -r ax1 ay1 aw1 ah1 < <(te_frame)
  screencapture -x "$out/selftest-textedit-screen.png" || true
  detail="double-clicked TextEdit's title bar at ($((ax0 + aw0 * 8 / 10)),$((ay0 + 14))): window $ax0,$ay0 ${aw0}x$ah0 -> ${ax1:-?},${ay1:-?} ${aw1:-?}x${ah1:-?}"
  if [[ -n "${aw1:-}" ]] && ((aw1 != aw0 || ah1 != ah0)); then
    check selftest-native-double-click PASS "$detail"
  else
    check selftest-native-double-click FAIL "$detail"
  fi
else
  screencapture -x "$out/selftest-textedit-screen.png" || true
  check selftest-native-double-click SKIP "TextEdit's window never reached $want (last read '$ax0 $ay0 $aw0 $ah0')"
fi
osascript -e 'tell application "TextEdit" to quit saving no' 2>>"$out/osascript.err" || true
sleep 2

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
"$exe" --print-package >"$out/print-package.json" 2>/dev/null || true
tee -a "$log" <"$out/print-package.json"
python3 -I "$here/build_sha.py" "$exe" ${EXPECT_SHAS:-} | tee "$out/build-sha.txt" | tee -a "$log"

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
frame() { se 'get {position, size} of window 1' | tr -d ' ' | tr ',' ' ' | awk '{printf "%d %d %d %d\n", $1, $2, $3, $4}'; }
shot() {
  local name=$1 rect
  frontmost
  sleep 2
  screencapture -x "$out/$name-screen.png" || true
  rect=$(se 'get {position, size} of window 1' | tr -d ' ')
  echo "$name window position,size: $rect" | tee -a "$out/windows.txt"
  [[ -n "$rect" ]] && screencapture -x -o -R"$rect" "$out/$name.png" || true
}
ax_press() {
  osascript <<EOF 2>>"$out/osascript.err"
tell application "System Events" to tell (first process whose unix id is $pid)
  set els to entire contents of window 1
  repeat with k from 1 to count of els
    set e to item k of els
    try
      if (description of e) contains "$1" or (name of e) contains "$1" then
        set label to (role of e) & " '" & (description of e) & "'"
        perform action "AXPress" of e
        return "pressed #" & k & " " & label
      end if
    end try
  end repeat
end tell
return "not found"
EOF
}
# Every element of window 1 as TSV: index, role, subrole, description, name, value, x, y, w, h,
# focused, selected text. "band" keeps only elements starting in the window's top 160 points.
ax_dump() {
  local name=$1 mode=${2:-band} started=$SECONDS
  osascript - "$pid" "$mode" >"$out/ax-$name.tsv" 2>>"$out/osascript.err" <<'EOF'
on clean(v)
  try
    if v is missing value then return ""
    set s to v as text
  on error
    return "?"
  end try
  if length of s > 80 then set s to text 1 thru 80 of s
  set saved to AppleScript's text item delimiters
  set AppleScript's text item delimiters to {tab, return, linefeed}
  set parts to text items of s
  set AppleScript's text item delimiters to " "
  set s to parts as text
  set AppleScript's text item delimiters to saved
  return s
end clean

on run argv
  set thePid to (item 1 of argv) as integer
  set dumpMode to item 2 of argv
  set dumpLines to {}
  tell application "System Events" to tell (first process whose unix id is thePid)
    set w to window 1
    set {wx, wy} to position of w
    set {ww, wh} to size of w
    set end of dumpLines to "window" & tab & wx & tab & wy & tab & ww & tab & wh
    set els to entire contents of w
    set failures to 0
    repeat with i from 1 to count of els
      set e to item i of els
      try
        set {ex, ey} to position of e
        set {ew, eh} to size of e
        if dumpMode is "full" or ey < wy + 160 then
          set {r, sr, d, n, v, f, sel} to {"", "", "", "", "", "", ""}
          try
            set r to role of e
          end try
          try
            set sr to subrole of e
          end try
          try
            set d to description of e
          end try
          try
            set n to name of e
          end try
          try
            set v to value of e
          end try
          try
            set f to focused of e
          end try
          if r is "AXTextField" or r is "AXTextArea" then
            try
              set sel to value of attribute "AXSelectedText" of e
            end try
          end if
          set end of dumpLines to (i as text) & tab & my clean(r) & tab & my clean(sr) & tab & my clean(d) & tab & my clean(n) & tab & my clean(v) & tab & ex & tab & ey & tab & ew & tab & eh & tab & my clean(f) & tab & my clean(sel)
        end if
      on error errMsg
        set failures to failures + 1
        if failures < 4 then set end of dumpLines to "error" & tab & (i as text) & tab & errMsg
      end try
    end repeat
  end tell
  set AppleScript's text item delimiters to linefeed
  return dumpLines as text
end run
EOF
  note "ax dump $name ($mode): $(grep -c -v -E '^(window|error)' "$out/ax-$name.tsv") elements in $((SECONDS - started)) s $(grep -m1 '^error' "$out/ax-$name.tsv" | tr '\t' ' ')"
}
# Dumps the AX tree as $1 and sets gx, gy to the middle of the row's largest empty gap.
row_point() {
  ax_dump "$1"
  if ! python3 -I "$here/gap.py" point "$out/ax-$1.tsv" >"$out/gap-$1.txt" 2>&1; then
    tee -a "$log" <"$out/gap-$1.txt"
    return 1
  fi
  tee -a "$log" <"$out/gap-$1.txt"
  read -r _ gx gy _ < <(grep '^POINT' "$out/gap-$1.txt")
}
# Dumps the AX tree as $1 and sets tx, ty, tw, th and title_line from the note title's field.
title_field() {
  ax_dump "$1"
  title_line=$(python3 -I "$here/gap.py" title "$out/ax-$1.tsv" 2>&1) || { note "$1: $title_line"; return 1; }
  note "$1: $title_line"
  read -r _ tx ty tw th _ <<<"$title_line"
}
finish() {
  note "windows: $(se 'count windows')"
  quit
  {
    echo "### $target ($(defaults read "$app/Contents/Info" CFBundleShortVersionString), $identifier)"
    echo
    echo "AppleActionOnDoubleClick: '${action:-unset}'. Visible frame: $vx,$vy ${vw}x$vh."
    echo
    sed 's/^/- /' "$checks"
  } >>"${GITHUB_STEP_SUMMARY:-/dev/null}"
  exit "${1:-0}"
}

launch first
wait_for 'Start with permissions' 45 first || echo "::warning::onboarding not seen on first launch"
screencapture -x "$out/first-launch-screen.png" || true
quit
# Staging keeps its data under its bundle id; stable under "anarlog" (or a legacy "hyprnote").
support="$HOME/Library/Application Support"
db=$(ls -t "$support/$identifier/app.db" "$support/anarlog/app.db" "$support/hyprnote/app.db" 2>/dev/null | head -1)
note "db=$db"
ls -la "$support" "$(dirname "$db")" >"$out/data-dir.txt" 2>&1
python3 -I "$here/seed_home.py" "$db" "$fixtures" | tee "$out/seed.txt"

launch second
if ! wait_for 'Hide sidebar' 45 home; then
  screencapture -x "$out/home-failed-screen.png" || true
  echo "::error::Home with the sidebar did not render"
  exit 1
fi
sleep 3
frontmost
dx=150
dy=90
sw=$((vw - 190 < 1200 ? vw - 190 : 1200))
sh=$((vh - 130 < 800 ? vh - 130 : 800))
note "window before resizing: $(frame)"
for _ in $(seq 1 5); do
  se "set position of window 1 to {$((vx + 20)), $((vy + 20))}" >/dev/null
  se "set size of window 1 to {$sw, $sh}" >/dev/null
  sleep 1
  [[ "$(frame)" == "$((vx + 20)) $((vy + 20)) $sw $sh" ]] && break
done
note "windows: $(se 'count windows'); window 1 set to $(frame)"
shot home

pressed=$(ax_press "$note_title")
note "AX press '$note_title': $pressed"
if [[ "$pressed" == "not found" ]]; then
  read -r wx wy ww wh < <(frame)
  swift "$here/wheel.swift" $((wx + ww * 6 / 10)) $((wy + wh / 2)) -30 6 2>>"$out/wheel.err" || true
  sleep 1
  pressed=$(ax_press "$note_title")
  note "AX press '$note_title' after scrolling Home down: $pressed"
fi
opened=
for _ in $(seq 1 8); do
  sleep 2
  title_field note-open >/dev/null && { opened=1; break; }
done
if [[ -z "$opened" ]]; then
  ax_dump home-rows full
  row=$(python3 -I "$here/gap.py" row "$out/ax-home-rows.tsv" "$note_title" 2>&1)
  note "AX press did not open the note; clicking the row instead: $row"
  read -r _ rx ry rw rh _ <<<"$row"
  [[ "$row" == ROW* ]] && pointer click $((rx + rw / 2)) $((ry + rh / 2))
  for _ in $(seq 1 8); do
    sleep 2
    title_field note-open >/dev/null && { opened=1; break; }
  done
fi
if [[ -z "$opened" ]]; then
  shot note-open-failed
  echo "::error::the note did not open"
  finish 1
fi
sleep 2
ax_dump note-full full
note "windows after opening the note: $(se 'count windows')"
shot note-open

# 1. Drag from the empty part of the title-bar row.
frontmost
row_point drag-before || { shot drag-no-gap; finish 1; }
read -r x0 y0 w0 h0 < <(frame)
shot drag-before
pointer drag "$gx" "$gy" $((gx + dx)) $((gy + dy)) 24
sleep 1.5
read -r x1 y1 w1 h1 < <(frame)
shot drag-after
detail="pressed ($gx,$gy), dragged by ($dx,$dy): window $x0,$y0 ${w0}x$h0 -> $x1,$y1 ${w1}x$h1, moved ($((x1 - x0)),$((y1 - y0)))"
if near $((x1 - x0)) $dx 4 && near $((y1 - y0)) $dy 4 && ((w1 == w0 && h1 == h0)); then
  check drag PASS "$detail"
else
  check drag FAIL "$detail"
fi

# 2. Double-click the same empty part: zoom, then a second double-click to restore.
frontmost
row_point zoom-before || { shot zoom-no-gap; finish 1; }
read -r x2 y2 w2 h2 < <(frame)
shot zoom-before
pointer double "$gx" "$gy"
sleep 2.5
read -r x3 y3 w3 h3 < <(frame)
minimized=$(se 'get value of attribute "AXMinimized" of window 1')
shot zoom-after
detail="double-clicked ($gx,$gy): window $x2,$y2 ${w2}x$h2 -> $x3,$y3 ${w3}x$h3 (minimized=$minimized); visible frame $vx,$vy ${vw}x$vh; AppleActionOnDoubleClick '${action:-unset}'"
case "$action" in
  None) expected=unchanged ;;
  Minimize) expected=minimized ;;
  Fill) expected=fill ;;
  *) expected=zoom ;;
esac
tolerance=4
[[ "$expected" == fill ]] && tolerance=40
case "$expected" in
  unchanged) ((x3 == x2 && y3 == y2 && w3 == w2 && h3 == h2)) && verdict=PASS || verdict=FAIL ;;
  minimized) [[ "$minimized" == true ]] && verdict=PASS || verdict=FAIL ;;
  *) near "$x3" "$vx" $tolerance && near "$y3" "$vy" $tolerance && near "$w3" "$vw" $tolerance && near "$h3" "$vh" $tolerance && verdict=PASS || verdict=FAIL ;;
esac
check zoom "$verdict" "expected $expected; $detail"

frontmost
if ((x3 == x2 && y3 == y2 && w3 == w2 && h3 == h2)); then
  check zoom-restore SKIP "the first double-click left the window at $x2,$y2 ${w2}x$h2, so there is nothing to restore"
elif row_point unzoom-before; then
  shot unzoom-before
  pointer double "$gx" "$gy"
  sleep 2.5
  read -r x4 y4 w4 h4 < <(frame)
  shot unzoom-after
  detail="double-clicked ($gx,$gy): window $x3,$y3 ${w3}x$h3 -> $x4,$y4 ${w4}x$h4; before the first double-click $x2,$y2 ${w2}x$h2"
  if near "$x4" "$x2" 4 && near "$y4" "$y2" 4 && near "$w4" "$w2" 4 && near "$h4" "$h2" 4; then
    check zoom-restore PASS "$detail"
  else
    check zoom-restore FAIL "$detail"
  fi
fi
read -r x4 y4 w4 h4 < <(frame)
if ((x4 != x2 || y4 != y2 || w4 != w2 || h4 != h2)); then
  se "set position of window 1 to {$x2, $y2}" >/dev/null
  se "set size of window 1 to {$w2, $h2}" >/dev/null
  sleep 1
  note "set the window back to $x2,$y2 ${w2}x$h2 for the title steps: now $(frame)"
fi

# 3. The note title: click, type, then drag-select inside its text.
frontmost
title_field title-before || { shot title-missing; finish 1; }
before_line=$title_line
read -r x5 y5 w5 h5 < <(frame)
shot title-before
cx=$((tx + tw / 2))
cy=$((ty + th / 2))
pointer click "$cx" "$cy"
sleep 1
read -r x6 y6 w6 h6 < <(frame)
title_field title-clicked
shot title-clicked
detail="clicked ($cx,$cy) in the title field $tx,$ty ${tw}x$th: window $x5,$y5 ${w5}x$h5 -> $x6,$y6 ${w6}x$h6; before [$before_line] after [$title_line]"
if [[ "$title_line" == *"focused=true"* ]] && ((x6 == x5 && y6 == y5 && w6 == w5 && h6 == h5)); then
  check title-click PASS "$detail"
else
  check title-click FAIL "$detail"
fi

clicked_line=$title_line
frontmost
sleep 0.5
osascript -e 'tell application "System Events" to keystroke " diag"' 2>>"$out/osascript.err"
sleep 1.5
read -r x7 y7 w7 h7 < <(frame)
title_field title-typed
shot title-typed
detail="typed ' diag': window $x6,$y6 ${w6}x$h6 -> $x7,$y7 ${w7}x$h7; before [$clicked_line] after [$title_line]"
if [[ "$title_line" == *diag* && "$clicked_line" != *diag* ]] && ((x7 == x6 && y7 == y6 && w7 == w6 && h7 == h6)); then
  check title-type PASS "$detail"
else
  check title-type FAIL "$detail"
fi

sx=$((tx + 6))
ex=$((tx + (tw > 152 ? 146 : tw - 6)))
sy=$((ty + th / 2))
field="$tx,$ty ${tw}x$th"
shot select-before
read -r x8 y8 w8 h8 < <(frame)
pointer drag "$sx" "$sy" "$ex" "$sy" 16
sleep 1.5
read -r x9 y9 w9 h9 < <(frame)
title_field title-selected
shot select-after
detail="dragged ($sx,$sy) -> ($ex,$sy) inside the title field at $field: window $x8,$y8 ${w8}x$h8 -> $x9,$y9 ${w9}x$h9; after [$title_line]"
if ((x9 == x8 && y9 == y8 && w9 == w8 && h9 == h8)); then
  check title-drag-select PASS "window did not move; $detail"
else
  check title-drag-select FAIL "window moved by ($((x9 - x8)),$((y9 - y8))); $detail"
fi

# The same drag-select on the title while it isn't focused: Escape, then a click in the note body.
frontmost
osascript -e 'tell application "System Events" to key code 53' 2>>"$out/osascript.err"
sleep 1
read -r x10 y10 w10 h10 < <(frame)
pointer click $((x10 + w10 / 2)) $((y10 + h10 * 6 / 10))
sleep 1
title_field title-blurred || { shot title-missing; finish 1; }
sx=$((tx + 6))
ex=$((tx + (tw > 152 ? 146 : tw - 6)))
sy=$((ty + th / 2))
field="$tx,$ty ${tw}x$th"
shot select-unfocused-before
read -r x10 y10 w10 h10 < <(frame)
pointer drag "$sx" "$sy" "$ex" "$sy" 16
sleep 1.5
read -r x11 y11 w11 h11 < <(frame)
blurred_line=$title_line
title_field title-selected-unfocused
shot select-unfocused-after
detail="dragged ($sx,$sy) -> ($ex,$sy) inside the unfocused title field at $field: window $x10,$y10 ${w10}x$h10 -> $x11,$y11 ${w11}x$h11; before [$blurred_line] after [$title_line]"
if ((x11 == x10 && y11 == y10 && w11 == w10 && h11 == h10)); then
  check title-drag-select-unfocused PASS "window did not move; $detail"
else
  check title-drag-select-unfocused FAIL "window moved by ($((x11 - x10)),$((y11 - y10))); $detail"
fi

finish 0
