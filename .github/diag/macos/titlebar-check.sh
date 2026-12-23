#!/usr/bin/env bash
# Drives the macOS title-bar row of an installed desktop build (fastrepl/anarlog#8785 and its
# reland): drags, double-clicks, clicks and drag-selects in the note page's header with the sidebar
# hidden and shown, in the note's own window, the header's folder link, on a folder page and on
# What's new (shot in light and dark appearance), plus drags from
# the top of Settings, Contacts (with a contact shown, then with none) and Automations. Logs the
# window frame and the row's AX elements around each step, screenshots each one, writes
# checks.txt, and exits with verdict.py's judgement for the target (both are expected to pass).
#
#   titlebar-check.sh <dmg> <out-dir> <fixtures-dir> <control|candidate>
set -uo pipefail

dmg=$1
out=$2
fixtures=$3
target=$4
here=$(cd "$(dirname "$0")" && pwd)
note_title="Weekly product sync"
folder_name="Research"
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
key() { osascript -e "tell application \"System Events\" to $1" 2>>"$out/osascript.err"; }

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
codesign -dv "$app" >>"$log" 2>&1 || note "codesign -dv: the app bundle is not signed"
"$exe" --print-package >"$out/print-package.json" 2>/dev/null || true
tee -a "$log" <"$out/print-package.json"
if python3 -I "$here/build_sha.py" "$exe" ${EXPECT_SHAS:-} >"$out/build-sha.txt"; then
  check build-sha PASS "the binary carries the expected commit: $(tr '\n' ' ' <"$out/build-sha.txt")"
else
  check build-sha FAIL "the binary does not carry '${EXPECT_SHAS:-}': $(tr '\n' ' ' <"$out/build-sha.txt")"
fi

pid=
# The window the AX helpers act on: "" for window 1, else a window's title.
win_name=
win="window 1"
use_window() {
  win_name=$1
  if [[ -z "$win_name" ]]; then win="window 1"; else win="(first window whose name is \"$win_name\")"; fi
}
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
has() { se "get entire contents of $win" | grep -q "$1"; }
quit() {
  kill "$pid" 2>/dev/null || true
  for _ in $(seq 1 30); do kill -0 "$pid" 2>/dev/null || break; sleep 1; done
  kill -9 "$pid" 2>/dev/null || true
  sleep 2
}
frontmost() {
  osascript -e 'tell application "System Events" to set frontmost of (first process whose unix id is '"$pid"') to true' 2>>"$out/osascript.err" || true
  [[ -n "$win_name" ]] && se "perform action \"AXRaise\" of $win" >/dev/null
  return 0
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
shot() {
  local name=$1 rect
  frontmost
  sleep 2
  screencapture -x "$out/$name-screen.png" || true
  rect=$(se "get {position, size} of $win" | tr -d ' ')
  echo "$name window position,size: $rect" | tee -a "$out/windows.txt"
  [[ -n "$rect" ]] && screencapture -x -o -R"$rect" "$out/$name.png" || true
}
# Switches the system to dark (true) or light (false) appearance; the app follows it live. Some
# pages repaint only on their next frame, so a 1-point resize and back draws the window again.
appearance() {
  local x y w h
  osascript -e "tell application \"System Events\" to tell appearance preferences to set dark mode to $1" 2>>"$out/osascript.err"
  sleep 2
  read -r x y w h < <(frame)
  if [[ -n "${h:-}" ]]; then
    se "set size of $win to {$((w - 1)), $h}" >/dev/null
    sleep 0.5
    place "$x" "$y" "$w" "$h" || true
  fi
}
# Shots the window as <name> in light appearance, then as <name>-dark.
shot_themes() {
  shot "$1"
  appearance true
  shot "$1-dark"
  appearance false
}
# Presses (AXPress) the first element of the window whose name or description is $1, or contains
# it with "contains" as $2.
ax_press() {
  local test="is"
  [[ "${2:-}" == contains ]] && test="contains"
  osascript <<EOF 2>>"$out/osascript.err"
tell application "System Events" to tell (first process whose unix id is $pid)
  set els to entire contents of $win
  repeat with k from 1 to count of els
    set e to item k of els
    try
      if (description of e) $test "$1" or (name of e) $test "$1" then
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
# Every element of the window as TSV: index, role, subrole, description, name, value, x, y, w, h,
# focused, selected text. "band" keeps only elements starting in the window's top 160 points.
ax_dump() {
  local name=$1 mode=${2:-band} started=$SECONDS
  osascript - "$pid" "$mode" "$win_name" >"$out/ax-$name.tsv" 2>>"$out/osascript.err" <<'EOF'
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
  set winName to item 3 of argv
  set dumpLines to {}
  tell application "System Events" to tell (first process whose unix id is thePid)
    if winName is "" then
      set w to window 1
    else
      set w to first window whose name is winName
    end if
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
          set {r, sr, d, n, v, f, sel, ph} to {"", "", "", "", "", "", "", ""}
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
            try
              set ph to value of attribute "AXPlaceholderValue" of e
            end try
          end if
          set end of dumpLines to (i as text) & tab & my clean(r) & tab & my clean(sr) & tab & my clean(d) & tab & my clean(n) & tab & my clean(v) & tab & ex & tab & ey & tab & ew & tab & eh & tab & my clean(f) & tab & my clean(sel) & tab & my clean(ph)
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
  note "ax dump $name ($mode, window '${win_name:-1}'): $(grep -c -v -E '^(window|error)' "$out/ax-$name.tsv") elements in $((SECONDS - started)) s $(grep -m1 '^error' "$out/ax-$name.tsv" | tr '\t' ' ')"
}
# Point finders: each dumps the AX tree as $1 and sets gx, gy, or returns 1.
gap_point() {
  local name=$1 kind=$2
  shift 2
  ax_dump "$name"
  if ! python3 -I "$here/gap.py" "$kind" "$out/ax-$name.tsv" "$@" >"$out/gap-$name.txt" 2>&1; then
    tee -a "$log" <"$out/gap-$name.txt"
    return 1
  fi
  tee -a "$log" <"$out/gap-$name.txt"
  read -r _ gx gy _ < <(grep '^POINT' "$out/gap-$name.txt")
}
row_point() { gap_point "$1" point; }
main_point() { gap_point "$1" point main; }
sidebar_point() { gap_point "$1" point sidebar; }
gutter_point() { gap_point "$1" gutter; }
top_point() { gap_point "$1" top; }
# Field finders: each dumps the AX tree as $1 and sets tx, ty, tw, th and title_line, or returns 1.
field_line() {
  local name=$1
  shift
  ax_dump "$name"
  title_line=$(python3 -I "$here/gap.py" "$1" "$out/ax-$name.tsv" "${@:2}" 2>&1) || { note "$name: $title_line"; return 1; }
  note "$name: $title_line"
  read -r _ tx ty tw th _ <<<"$title_line"
}
title_field() { field_line "$1" title; }
# field_line over the whole window, for a field below its top 160 points.
field_full() {
  local name=$1
  shift
  ax_dump "$name" full
  title_line=$(python3 -I "$here/gap.py" "$1" "$out/ax-$name.tsv" "${@:2}" 2>&1) || { note "$name: $title_line"; return 1; }
  note "$name: $title_line"
  read -r _ tx ty tw th _ <<<"$title_line"
}
providers_field() { field_full "$1" field deepgram; }
folder_field() { field_line "$1" field "$folder_name"; }
# Sets ex_x, ex_y, ex_w, ex_h to the element named $2 in a fresh dump $1.
element() {
  local line
  ax_dump "$1" full
  line=$(python3 -I "$here/gap.py" element "$out/ax-$1.tsv" "$2" 2>&1) || { note "$1: $line"; return 1; }
  note "$1: $line"
  read -r _ ex_x ex_y ex_w ex_h _ <<<"$line"
}
# Sets ex_x, ex_y, ex_w, ex_h and tab_line to the title-bar row's element named $2 in a fresh dump $1.
tab_element() {
  ax_dump "$1" full
  tab_line=$(python3 -I "$here/gap.py" tab "$out/ax-$1.tsv" "$2" 2>&1) || { note "$1: $tab_line"; return 1; }
  note "$1: $tab_line"
  read -r _ ex_x ex_y ex_w ex_h _ <<<"$tab_line"
}
skip_all() {
  local reason=$1
  shift
  for name in "$@"; do check "$name" SKIP "$reason"; done
}

dx=150
dy=90
steps=24
# The window must keep up with the pointer from the press: within 4 points per axis. A move that
# starts from the first drag event instead trails it by one step, ceil(|d| / steps) per axis.
tol_x=4
tol_y=4
# drag_check <name> <point-finder>: presses where the finder points and drags by (dx, dy) in
# $steps events; passes when the window moved with the pointer to within 4 points and kept its
# size. Puts the window back afterwards.
drag_check() {
  local name=$1 finder=$2 x0 y0 w0 h0 x1 y1 w1 h1 mx my lag detail
  frontmost
  if ! "$finder" "$name-before"; then
    shot "$name-no-point"
    check "$name" SKIP "no point to press: see gap-$name-before.txt"
    return
  fi
  read -r x0 y0 w0 h0 < <(frame)
  shot "$name-before"
  pointer drag "$gx" "$gy" $((gx + dx)) $((gy + dy)) "$steps"
  sleep 1.5
  read -r x1 y1 w1 h1 < <(frame)
  shot "$name-after"
  mx=$((x1 - x0))
  my=$((y1 - y0))
  if ((mx == dx && my == dy)); then
    lag="exact"
  else
    lag="off by ($((mx - dx)),$((my - dy))); one step is ($(((dx + steps - 1) / steps)),$(((dy + steps - 1) / steps)))"
  fi
  detail="pressed ($gx,$gy), dragged by ($dx,$dy) in $steps steps: window $x0,$y0 ${w0}x$h0 -> $x1,$y1 ${w1}x$h1, moved ($mx,$my), $lag; tolerance ($tol_x,$tol_y)"
  if near "$mx" $dx $tol_x && near "$my" $dy $tol_y && ((w1 == w0 && h1 == h0)); then
    check "$name" PASS "$detail"
  else
    check "$name" FAIL "$detail"
  fi
  [[ "$x1 $y1 $w1 $h1" != "$x0 $y0 $w0 $h0" ]] && place "$x0" "$y0" "$w0" "$h0"
}
# zoom_check <name> <point-finder>: double-clicks where the finder points (zoom, as
# AppleActionOnDoubleClick says), then again at a fresh point to restore (<name>-restore).
zoom_check() {
  local name=$1 finder=$2 x2 y2 w2 h2 x3 y3 w3 h3 x4 y4 w4 h4 minimized detail expected verdict tolerance
  frontmost
  if ! "$finder" "$name-before"; then
    shot "$name-no-point"
    skip_all "no point to double-click: see gap-$name-before.txt" "$name" "$name-restore"
    return
  fi
  read -r x2 y2 w2 h2 < <(frame)
  shot "$name-before"
  pointer double "$gx" "$gy"
  sleep 2.5
  read -r x3 y3 w3 h3 < <(frame)
  minimized=$(se "get value of attribute \"AXMinimized\" of $win")
  shot "$name-after"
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
  check "$name" "$verdict" "expected $expected; $detail"
  frontmost
  if ((x3 == x2 && y3 == y2 && w3 == w2 && h3 == h2)); then
    check "$name-restore" SKIP "the first double-click left the window at $x2,$y2 ${w2}x$h2, so there is nothing to restore"
  elif "$finder" "$name-restore-before"; then
    shot "$name-restore-before"
    pointer double "$gx" "$gy"
    sleep 2.5
    read -r x4 y4 w4 h4 < <(frame)
    shot "$name-restore-after"
    detail="double-clicked ($gx,$gy): window $x3,$y3 ${w3}x$h3 -> $x4,$y4 ${w4}x$h4; before the first double-click $x2,$y2 ${w2}x$h2"
    if near "$x4" "$x2" 4 && near "$y4" "$y2" 4 && near "$w4" "$w2" 4 && near "$h4" "$h2" 4; then
      check "$name-restore" PASS "$detail"
    else
      check "$name-restore" FAIL "$detail"
    fi
  else
    check "$name-restore" SKIP "no point to double-click after zooming: see gap-$name-restore-before.txt"
  fi
  read -r x4 y4 w4 h4 < <(frame)
  [[ "$x4 $y4 $w4 $h4" != "$x2 $y2 $w2 $h2" ]] && place "$x2" "$y2" "$w2" "$h2"
}
# select_check <name> <field-finder>: drags from just inside the field's start towards its end;
# passes when the window stayed put and the field reports selected text.
select_check() {
  local name=$1 finder=$2 sx ex sy field x0 y0 w0 h0 x1 y1 w1 h1 before selected detail
  frontmost
  if ! "$finder" "$name-before"; then
    shot "$name-no-field"
    check "$name" SKIP "the field is not in the window: see ax-$name-before.tsv"
    return
  fi
  before=$title_line
  sx=$((tx + 6))
  ex=$((tx + (tw > 152 ? 146 : tw - 6)))
  sy=$((ty + th / 2))
  field="$tx,$ty ${tw}x$th"
  read -r x0 y0 w0 h0 < <(frame)
  shot "$name-before"
  pointer drag "$sx" "$sy" "$ex" "$sy" 16
  sleep 1.5
  read -r x1 y1 w1 h1 < <(frame)
  "$finder" "$name-after" || true
  shot "$name-after"
  selected=$(sed -n 's/.* selected=//p' <<<"$title_line")
  detail="dragged ($sx,$sy) -> ($ex,$sy) inside the field at $field: window $x0,$y0 ${w0}x$h0 -> $x1,$y1 ${w1}x$h1; before [$before] after [$title_line]"
  if [[ "$x1 $y1 $w1 $h1" != "$x0 $y0 $w0 $h0" ]]; then
    check "$name" FAIL "window moved by ($((x1 - x0)),$((y1 - y0))); $detail"
    place "$x0" "$y0" "$w0" "$h0"
  elif ((${#selected} < 2)); then
    check "$name" FAIL "window did not move but no text was selected; $detail"
  else
    check "$name" PASS "window did not move and '$selected' is selected; $detail"
  fi
}
# A click in the window's body below the header, so no header field is focused. (Escape would
# leave a note page for Home, or close a note's own window.)
blur() {
  local x y w h
  frontmost
  read -r x y w h < <(frame)
  [[ -n "${w:-}" ]] || return 1
  pointer click $((x + w * 6 / 10)) $((y + h * 6 / 10))
  sleep 1
}
# Shows the sidebar on a note page (Cmd-\), which a window narrowing below the note's minimum hides.
show_sidebar() {
  has 'Hide sidebar' && return 0
  blur
  key 'keystroke "\\" using command down'
  sleep 1.5
  has 'Hide sidebar'
}
click_title() {
  frontmost
  title_field "$1" || return 1
  pointer click $((tx + tw / 2)) $((ty + th / 2))
  sleep 1
}
# toggle_check <name> <label> <expect>: clicks the button named <label> with the pointer; passes
# when the window stayed put and the window then shows a button named <expect>.
toggle_check() {
  local name=$1 label=$2 expect=$3 x0 y0 w0 h0 x1 y1 w1 h1 cx cy detail
  frontmost
  if ! element "$name-before" "$label"; then
    shot "$name-no-button"
    check "$name" SKIP "no '$label' button in the window"
    return
  fi
  cx=$((ex_x + ex_w / 2))
  cy=$((ex_y + ex_h / 2))
  read -r x0 y0 w0 h0 < <(frame)
  shot "$name-before"
  pointer click "$cx" "$cy"
  sleep 1.5
  read -r x1 y1 w1 h1 < <(frame)
  shot "$name-after"
  detail="clicked '$label' at ($cx,$cy): window $x0,$y0 ${w0}x$h0 -> $x1,$y1 ${w1}x$h1"
  if [[ "$x1 $y1 $w1 $h1" != "$x0 $y0 $w0 $h0" ]]; then
    check "$name" FAIL "window moved; $detail"
    place "$x0" "$y0" "$w0" "$h0"
  elif ! has "$expect"; then
    check "$name" FAIL "window did not move but no '$expect' button appeared; $detail"
  else
    check "$name" PASS "window did not move and '$expect' appeared; $detail"
  fi
}
# shows_check <name> <label> <element> <shown|gone>: clicks the element named <label> with the
# pointer; passes when the window stayed put and an element named <element> is then shown (or gone).
shows_check() {
  local name=$1 label=$2 target=$3 want=$4 x0 y0 w0 h0 x1 y1 w1 h1 cx cy detail state
  frontmost
  if ! element "$name-before" "$label"; then
    shot "$name-no-button"
    check "$name" SKIP "no '$label' in the window"
    return
  fi
  cx=$((ex_x + ex_w / 2))
  cy=$((ex_y + ex_h / 2))
  read -r x0 y0 w0 h0 < <(frame)
  shot "$name-before"
  pointer click "$cx" "$cy"
  sleep 2
  read -r x1 y1 w1 h1 < <(frame)
  shot "$name-after"
  element "$name-after" "$target" && state=shown || state=gone
  detail="clicked '$label' at ($cx,$cy): window $x0,$y0 ${w0}x$h0 -> $x1,$y1 ${w1}x$h1; '$target' $state"
  if [[ "$x1 $y1 $w1 $h1" != "$x0 $y0 $w0 $h0" ]]; then
    check "$name" FAIL "window moved; $detail"
    place "$x0" "$y0" "$w0" "$h0"
  elif [[ "$state" != "$want" ]]; then
    check "$name" FAIL "window did not move but '$target' is $state, expected $want; $detail"
  else
    check "$name" PASS "window did not move and '$target' is $want; $detail"
  fi
}
# tab_check <name> <label> <element> <shown|gone>: clicks the view tab named <label> in the
# title-bar row with the pointer; passes when the window stayed put and the tab then reads as
# selected (AX value 1), or the tab body's element named <element> is shown (or gone) as expected.
tab_check() {
  local name=$1 label=$2 target=$3 want=$4 x0 y0 w0 h0 x1 y1 w1 h1 cx cy detail state
  frontmost
  if ! tab_element "$name-before" "$label"; then
    shot "$name-no-tab"
    check "$name" SKIP "no '$label' tab in the title-bar row"
    return
  fi
  cx=$((ex_x + ex_w / 2))
  cy=$((ex_y + ex_h / 2))
  read -r x0 y0 w0 h0 < <(frame)
  shot "$name-before"
  pointer click "$cx" "$cy"
  sleep 2
  read -r x1 y1 w1 h1 < <(frame)
  shot "$name-after"
  tab_element "$name-after" "$label" || tab_line="no '$label' tab after the click"
  element "$name-body" "$target" && state=shown || state=gone
  detail="clicked '$label' at ($cx,$cy): window $x0,$y0 ${w0}x$h0 -> $x1,$y1 ${w1}x$h1; tab [$tab_line]; '$target' $state"
  if [[ "$x1 $y1 $w1 $h1" != "$x0 $y0 $w0 $h0" ]]; then
    check "$name" FAIL "window moved; $detail"
    place "$x0" "$y0" "$w0" "$h0"
  elif [[ "$tab_line" == *" value=1 "* || "$tab_line" == *" value=true "* || "$state" == "$want" ]]; then
    check "$name" PASS "window did not move and the tab opened; $detail"
  else
    check "$name" FAIL "window did not move but the tab did not open; $detail"
  fi
}
# button_check <name> <label>: presses the button named <label> and drags 120 points right; passes
# when the window stayed put, because a press on a control must not start a window move.
button_check() {
  local name=$1 label=$2 x0 y0 w0 h0 x1 y1 w1 h1 cx cy detail
  frontmost
  if ! element "$name-before" "$label"; then
    shot "$name-no-button"
    check "$name" SKIP "no '$label' button in the window"
    return
  fi
  cx=$((ex_x + ex_w / 2))
  cy=$((ex_y + ex_h / 2))
  read -r x0 y0 w0 h0 < <(frame)
  shot "$name-before"
  pointer drag "$cx" "$cy" $((cx + 120)) "$cy" 24
  sleep 1.5
  read -r x1 y1 w1 h1 < <(frame)
  shot "$name-after"
  detail="pressed '$label' at ($cx,$cy) ($ex_x,$ex_y ${ex_w}x$ex_h), dragged 120 right: window $x0,$y0 ${w0}x$h0 -> $x1,$y1 ${w1}x$h1"
  if [[ "$x1 $y1 $w1 $h1" == "$x0 $y0 $w0 $h0" ]]; then
    check "$name" PASS "window did not move; $detail"
  else
    check "$name" FAIL "window moved by ($((x1 - x0)),$((y1 - y0))); $detail"
    place "$x0" "$y0" "$w0" "$h0"
  fi
}
finish() {
  local verdict status
  use_window ""
  note "windows: $(se 'count windows')"
  quit
  verdict=$(python3 -I "$here/verdict.py" target "$target" "$checks")
  status=$?
  echo "$verdict" | tee "$out/verdict.txt" | tee -a "$log"
  {
    echo "### $target ($(defaults read "$app/Contents/Info" CFBundleShortVersionString), $identifier)"
    echo
    echo "**$(head -1 <<<"$verdict")**"
    echo
    echo "Build: $(cat "$out/build.txt" 2>/dev/null || echo unknown). AppleActionOnDoubleClick: '${action:-unset}'. Visible frame: $vx,$vy ${vw}x$vh."
    echo
    sed 's/^/- /' "$checks"
  } >>"${GITHUB_STEP_SUMMARY:-/dev/null}"
  exit "$status"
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
if ! wait_for '[ew] sidebar' 45 home; then
  screencapture -x "$out/home-failed-screen.png" || true
  echo "::error::Home did not render"
  finish
fi
if [[ -n "${DIAG_QUICK:-}" ]]; then
  quit
  exit 0
fi
# From 2.0.21 the sidebar is a drawer over the page: closed on Home, dismissed by a press outside it.
drawer=
has 'Hide sidebar' || drawer=1
note "sidebar: $([[ -n "$drawer" ]] && echo drawer || echo column)"
sleep 3
frontmost
sw=$((vw - 190 < 1200 ? vw - 190 : 1200))
sh=$((vh - 130 < 800 ? vh - 130 : 800))
note "window before resizing: $(frame)"
place $((vx + 20)) $((vy + 20)) "$sw" "$sh"
note "windows: $(se 'count windows'); window 1 set to $(frame)"
shot home

pressed=$(ax_press "$note_title" contains)
note "AX press '$note_title': $pressed"
if [[ "$pressed" == "not found" ]]; then
  read -r wx wy ww wh < <(frame)
  swift "$here/wheel.swift" $((wx + ww * 6 / 10)) $((wy + wh / 2)) -30 6 2>>"$out/wheel.err" || true
  sleep 1
  pressed=$(ax_press "$note_title" contains)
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
  finish
fi
sleep 2
ax_dump note-full full
note "windows after opening the note: $(se 'count windows')"
shot_themes note-open

# 1. The note page with the sidebar hidden (opening a note hides it).
drag_check drag row_point
zoom_check zoom row_point
drag_check gutter-drag gutter_point

frontmost
if title_field title-before; then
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
  key 'keystroke " diag"'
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
else
  shot title-missing
  skip_all "no title field in the header" title-click title-type
fi
select_check title-drag-select title_field
blur
select_check title-drag-select-unfocused title_field

# 2. The same note page with the sidebar shown for the visit (Cmd-\).
# Zoom goes last: restoring narrows the window, and the note page then hides its sidebar again.
sidebar_checks=(sidebar-note-drag sidebar-top-row-drag sidebar-gutter-drag sidebar-note-title-drag-select-unfocused
  sidebar-note-title-drag-select sidebar-note-zoom sidebar-note-zoom-restore)
show_sidebar || show_sidebar
if wait_for 'Hide sidebar' 3 note-sidebar; then
  ax_dump note-sidebar-full full
  shot_themes note-sidebar
  drag_check sidebar-note-drag main_point
  show_sidebar
  ax_dump before-widen full
  edge=
  [[ -z "$drawer" ]] && read -r edge mid < <(awk -F '\t' '$5 == "Workspace" { print $7+$9+2, $8+80; exit }' "$out/ax-before-widen.tsv")
  if [[ -n "$edge" ]]; then
    pointer drag "$edge" "$mid" "$((edge+80))" "$mid" "$steps"
    sleep 1
  fi
  drag_check sidebar-top-row-drag sidebar_point
  ax_dump after-widen full
  read -r wide mid < <(awk -F '\t' '$5 == "Workspace" { print $7+$9+2, $8+80; exit }' "$out/ax-after-widen.tsv")
  if [[ -n "$wide" && -n "$edge" ]] && ((wide > edge)); then
    pointer drag "$wide" "$mid" "$((edge-2))" "$mid" "$steps"
    sleep 1
  fi
  show_sidebar
  drag_check sidebar-gutter-drag gutter_point
  if [[ -n "$drawer" ]]; then
    skip_all "the drawer covers the title" sidebar-note-title-drag-select-unfocused sidebar-note-title-drag-select
  else
    show_sidebar
    blur
    select_check sidebar-note-title-drag-select-unfocused title_field
    show_sidebar
    click_title sidebar-title-click
    select_check sidebar-note-title-drag-select title_field
  fi
  show_sidebar
  zoom_check sidebar-note-zoom main_point
else
  shot note-sidebar-failed
  skip_all "Cmd-\\ did not show the sidebar on the note page" "${sidebar_checks[@]}"
fi

# 3. The note in its own window (More > Open in New Window).
standalone_checks=(standalone-title-drag-select-unfocused standalone-title-drag-select standalone-drag standalone-zoom
  standalone-zoom-restore)
frontmost
main_name=$(se 'get name of window 1')
note "AX press 'More': $(ax_press More)"
sleep 1.5
ax_dump more-menu full
shot more-menu
note "AX press 'Open in New Window': $(ax_press 'Open in New Window')"
windows=1
for _ in $(seq 1 10); do
  sleep 1
  windows=$(se 'count windows')
  ((windows >= 2)) && break
done
note "windows after Open in New Window: $windows; names: $(se 'get name of every window')"
note_window=
if ((windows >= 2)); then
  for i in $(seq 1 "$windows"); do
    name=$(se "get name of window $i")
    [[ -n "$name" && "$name" != "missing value" && "$name" != "$main_name" ]] && { note_window=$name; break; }
  done
fi
if [[ -n "$note_window" ]]; then
  use_window "$note_window"
  sleep 2
  place $((vx + 80)) $((vy + 60)) $((sw - 160)) $((sh - 100))
  # Its AX tree first lists only the traffic lights; the content follows a moment later.
  for _ in $(seq 1 10); do
    title_field standalone-ax >/dev/null && break
    sleep 2
  done
  ax_dump standalone-full full
  shot_themes standalone
  blur
  select_check standalone-title-drag-select-unfocused title_field
  click_title standalone-title-click
  select_check standalone-title-drag-select title_field
  drag_check standalone-drag row_point
  zoom_check standalone-zoom row_point
  frontmost
  key 'keystroke "w" using command down'
  for _ in $(seq 1 10); do
    sleep 1
    (($(se 'count windows') < windows)) && break
  done
  if (($(se 'count windows') >= windows)); then
    note "Cmd-W left the note window open; pressing its close button"
    se "click (first button whose subrole is \"AXCloseButton\") of $win" >/dev/null
    sleep 2
  fi
  use_window ""
  note "windows after closing the note window: $(se 'count windows')"
else
  shot standalone-failed
  skip_all "the note's own window did not open" "${standalone_checks[@]}"
fi

# 4. The note header's folder link with the sidebar hidden, which opens the folder's page and
# leaves the window where it is. Then a folder page with the sidebar shown, then the sidebar toggle
# in the title-bar row.
folder_checks=(folder-drag folder-zoom folder-zoom-restore folder-name-drag-select sidebar-toggle-hide sidebar-toggle-show)
use_window ""
frontmost
place $((vx + 20)) $((vy + 20)) "$sw" "$sh"
if has 'Hide sidebar'; then
  note "AX press 'Hide sidebar': $(ax_press 'Hide sidebar')"
  sleep 1
fi
read -r bx by bw bh < <(frame)
if ! title_field breadcrumb-note >/dev/null; then
  shot breadcrumb-click-no-note
  check breadcrumb-click SKIP "the main window does not show the note"
elif ! element breadcrumb-click-before "$folder_name" || ((ex_y > by + ${drawer:+1}60)); then
  shot breadcrumb-click-no-link
  check breadcrumb-click SKIP "no '$folder_name' element in the note's header"
else
  cx=$((ex_x + ex_w / 2))
  cy=$((ex_y + ex_h / 2))
  shot breadcrumb-click-before
  pointer click "$cx" "$cy"
  sleep 2
  read -r x1 y1 w1 h1 < <(frame)
  shot breadcrumb-click-after
  detail="clicked '$folder_name' at ($cx,$cy) ($ex_x,$ex_y ${ex_w}x$ex_h): window $bx,$by ${bw}x$bh -> $x1,$y1 ${w1}x$h1"
  if [[ "$x1 $y1 $w1 $h1" != "$bx $by $bw $bh" ]]; then
    check breadcrumb-click FAIL "window moved; $detail"
    place "$bx" "$by" "$bw" "$bh"
  elif ! folder_field breadcrumb-click-after >/dev/null; then
    check breadcrumb-click FAIL "window did not move but the folder page did not open; $detail"
  else
    check breadcrumb-click PASS "window did not move and the folder page opened; $detail"
  fi
fi
if has 'Show sidebar'; then
  note "AX press 'Show sidebar': $(ax_press 'Show sidebar')"
  sleep 1
fi
if ! has 'Hide sidebar'; then
  key 'keystroke "\\" using command down'
  sleep 1.5
fi
opened=
# The breadcrumb's click may already show the folder page; pressing its sidebar row again doesn't
# keep it open.
if folder_field folder-open >/dev/null; then
  opened=1
else
  note "AX press '$folder_name': $(ax_press "$folder_name")"
  for _ in $(seq 1 6); do
    sleep 2
    folder_field folder-open >/dev/null && { opened=1; break; }
  done
fi
ax_dump folder-full full
shot folder-open
if [[ -n "$opened" ]]; then
  drag_check folder-drag main_point
  zoom_check folder-zoom main_point
  if [[ -n "$drawer" ]] && has 'Hide sidebar'; then
    note "AX press 'Hide sidebar': $(ax_press 'Hide sidebar')"
    sleep 1
  fi
  select_check folder-name-drag-select folder_field
  [[ -n "$drawer" ]] && toggle_check sidebar-toggle-show 'Show sidebar' 'Hide sidebar'
  toggle_check sidebar-toggle-hide 'Hide sidebar' 'Show sidebar'
  ax_dump folder-sidebar-hidden full
  shot_themes folder-sidebar-hidden
  [[ -z "$drawer" ]] && toggle_check sidebar-toggle-show 'Show sidebar' 'Hide sidebar'
else
  skip_all "the $folder_name folder page did not open (no '$folder_name' text field)" "${folder_checks[@]}"
fi

# 5. What's new (Cmd-K > Release notes) with the sidebar hidden.
frontmost
key 'keystroke "k" using command down'
sleep 1.5
key 'keystroke "Release notes"'
sleep 1.5
shot whatsnew-picker
key 'key code 36'
sleep 3
if has 'Hide sidebar'; then
  note "AX press 'Hide sidebar': $(ax_press 'Hide sidebar')"
  sleep 1
fi
ax_dump whatsnew-full full
shot_themes whatsnew-open
if folder_field whatsnew-not-folder >/dev/null || title_field whatsnew-not-note >/dev/null; then
  skip_all "What's new did not replace the previous page" whatsnew-drag whatsnew-zoom whatsnew-zoom-restore
else
  grep -qi "what.s new\|release" "$out/ax-whatsnew-full.tsv" || note "no 'What's new' text in the AX tree; see whatsnew-open.png"
  drag_check whatsnew-drag row_point
  zoom_check whatsnew-zoom row_point
fi

# 6. Drags from the top padding of pages whose own sidebar replaces the workspace's: Settings,
# Contacts (which shows a contact whenever one exists) and the Automations overview. Each page is
# recognised by an element only it has.
open_page() {
  frontmost
  key 'keystroke "k" using command down'
  sleep 1.5
  key "keystroke \"$1\""
  sleep 1.5
  key 'key code 36'
  sleep 3
}
frontmost
key 'keystroke "," using command down'
sleep 3
ax_dump settings-full full
shot settings-open
settings_checks=(settings-top-drag settings-header-drag settings-providers-drag-select settings-button-no-drag
  settings-tab-click settings-back-click)
if has 'Search settings'; then
  drag_check settings-top-drag top_point
  # The header row at the back arrow's height, beside the page title (ANAR-106).
  drag_check settings-header-drag row_point
  # 2.0.17 splits AI into Voice and Intelligence (fastrepl/anarlog#8827).
  if has 'Intelligence'; then ai_page=Voice; ai_tab=Intelligence; else ai_page=AI; ai_tab='Summaries and chat'; fi
  note "AX press '$ai_page': $(ax_press "$ai_page")"
  sleep 2
  ax_dump settings-ai-full full
  shot settings-ai-open
  # Search providers…: type a query, then drag-select it.
  if field_full settings-providers placeholder "Search providers"; then
    pointer click $((tx + tw / 2)) $((ty + th / 2))
    sleep 1
    key 'keystroke "deepgram"'
    sleep 2
    select_check settings-providers-drag-select providers_field
  else
    shot settings-providers-no-field
    check settings-providers-drag-select SKIP "no 'Search providers' field in the window: see ax-settings-providers.tsv"
  fi
  # A press on a control in the band must not move the window.
  button_check settings-button-no-drag 'Go home'
  # AI's tabs (or Intelligence in the nav) still click and show the reasoning effort row.
  shows_check settings-tab-click "$ai_tab" "$([[ -n "$drawer" ]] && echo ChatGPT || echo 'Reasoning effort')" shown
  # The back arrow still clicks: Settings closes.
  shows_check settings-back-click 'Go home' 'Search settings' gone
  if has 'Search settings'; then
    note "AX press 'Go home': $(ax_press 'Go home')"
    sleep 2
  fi
else
  skip_all "Cmd-, did not open Settings" "${settings_checks[@]}"
fi
for page in "Contacts:Add contact" "Automations:Save meetings to Google Drive"; do
  marker=${page#*:}
  page=${page%%:*}
  name="$(tr '[:upper:]' '[:lower:]' <<<"$page")-top-drag"
  open_page "$page"
  ax_dump "$page-full" full
  shot "$page-open"
  if has "$marker"; then
    drag_check "$name" top_point
  else
    skip_all "Cmd-K '$page' did not open the page (no '$marker' in the window)" "$name"
  fi
done

# 6b. ANAR-96: a note with view tabs (Vendor review: Summary, Memos, Transcript), whose tabs now
# lead the header's actions on the right. With the sidebar hidden, then in the note's own window:
# the tabs click in the title-bar row without moving the window, a press on a tab doesn't drag it,
# the row's empty space left of them drags, and the title keeps its place on each tab.
tabs_title="Vendor review"
tabs_checks=(tabs-transcript-click tabs-title-place tabs-drag tabs-title-drag-select tabs-tab-no-drag
  tabs-summary-click)
tabs_standalone_checks=(tabs-standalone-transcript-click tabs-standalone-title-place tabs-standalone-drag
  tabs-standalone-title-drag-select tabs-standalone-summary-click)
use_window ""
open_page "$tabs_title"
if has 'Hide sidebar'; then
  note "AX press 'Hide sidebar': $(ax_press 'Hide sidebar')"
  sleep 1
fi
frontmost
place $((vx + 20)) $((vy + 20)) "$sw" "$sh"
sleep 1
if title_field tabs-open && [[ "$title_line" == *"value=$tabs_title"* ]] && tab_element tabs-open-tab Transcript; then
  ax_dump tabs-full full
  shot_themes tabs-summary
  summary_x=$tx
  tab_check tabs-transcript-click Transcript 'Generate summary' gone
  shot_themes tabs-transcript
  title_field tabs-transcript-title
  if ((tx == summary_x)); then
    check tabs-title-place PASS "the title starts at x=$tx on the Summary and Transcript tabs"
  else
    check tabs-title-place FAIL "the title starts at x=$summary_x on Summary but x=$tx on Transcript"
  fi
  drag_check tabs-drag row_point
  blur
  select_check tabs-title-drag-select title_field
  blur
  button_check tabs-tab-no-drag Transcript
  tab_check tabs-summary-click Summary 'Generate summary' shown

  frontmost
  main_name=$(se 'get name of window 1')
  note "AX press 'More': $(ax_press More)"
  sleep 1.5
  note "AX press 'Open in New Window': $(ax_press 'Open in New Window')"
  windows=1
  for _ in $(seq 1 10); do
    sleep 1
    windows=$(se 'count windows')
    ((windows >= 2)) && break
  done
  note_window=
  if ((windows >= 2)); then
    for i in $(seq 1 "$windows"); do
      name=$(se "get name of window $i")
      [[ -n "$name" && "$name" != "missing value" && "$name" != "$main_name" ]] && { note_window=$name; break; }
    done
  fi
  if [[ -n "$note_window" ]]; then
    use_window "$note_window"
    sleep 2
    place $((vx + 80)) $((vy + 60)) $((sw - 160)) $((sh - 100))
    for _ in $(seq 1 10); do
      title_field tabs-standalone-ax >/dev/null && break
      sleep 2
    done
    ax_dump tabs-standalone-full full
    shot_themes tabs-standalone-summary
    title_field tabs-standalone-title
    summary_x=$tx
    tab_check tabs-standalone-transcript-click Transcript 'Generate summary' gone
    shot_themes tabs-standalone-transcript
    title_field tabs-standalone-transcript-title
    if ((tx == summary_x)); then
      check tabs-standalone-title-place PASS "the title starts at x=$tx on the Summary and Transcript tabs"
    else
      check tabs-standalone-title-place FAIL "the title starts at x=$summary_x on Summary but x=$tx on Transcript"
    fi
    drag_check tabs-standalone-drag row_point
    blur
    select_check tabs-standalone-title-drag-select title_field
    blur
    tab_check tabs-standalone-summary-click Summary 'Generate summary' shown
    frontmost
    key 'keystroke "w" using command down'
    for _ in $(seq 1 10); do
      sleep 1
      (($(se 'count windows') < windows)) && break
    done
    if (($(se 'count windows') >= windows)); then
      se "click (first button whose subrole is \"AXCloseButton\") of $win" >/dev/null
      sleep 2
    fi
    use_window ""
  else
    shot tabs-standalone-failed
    skip_all "the note's own window did not open" "${tabs_standalone_checks[@]}"
  fi
  # A long title fills the row up to the tabs before it ends in an ellipsis (shots only).
  frontmost
  if click_title tabs-long-click; then
    key 'keystroke "a" using command down'
    sleep 0.5
    key 'keystroke "Vendor review with Northwind procurement, security, legal and finance on the analytics renewal and the data retention terms for next year"'
    sleep 1
    blur
    title_field tabs-long-title
    shot_themes tabs-long
  fi
else
  shot tabs-open-failed
  skip_all "Cmd-K '$tabs_title' did not open the note with its tabs in the title-bar row" "${tabs_checks[@]}" "${tabs_standalone_checks[@]}"
fi

# 7. Contacts with no contact selected. The page shows the owner or the first contact whenever one
# exists, so this relaunches with the fixtures' contacts removed.
quit
sqlite3 "$db" "DELETE FROM session_participants; DELETE FROM humans; DELETE FROM organizations;" 2>&1 | tee -a "$log"
note "contacts left: $(sqlite3 "$db" 'SELECT count(*) FROM humans') people, $(sqlite3 "$db" 'SELECT count(*) FROM organizations') organizations"
launch third
if wait_for 'button' 45 third; then
  sleep 3
  frontmost
  place $((vx + 20)) $((vy + 20)) "$sw" "$sh"
  open_page Contacts
  ax_dump contacts-empty-full full
  shot contacts-empty-open
  if ! has 'Add contact'; then
    skip_all "Cmd-K 'Contacts' did not open the page (no 'Add contact' in the window)" contacts-empty-top-drag
  elif has 'This is me'; then
    skip_all "a contact is still selected" contacts-empty-top-drag
  else
    drag_check contacts-empty-top-drag top_point
  fi
else
  screencapture -x "$out/third-launch-failed-screen.png" || true
  skip_all "the app showed no window after removing the contacts" contacts-empty-top-drag
fi

finish
