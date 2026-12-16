#!/usr/bin/env bash
# Diagnostic only (ANAR-116): installs a desktop DMG, seeds the screens fixtures, and shoots Home
# with the dock, a note with the More menu and its Move to picker open, and Settings, each in
# light and dark appearance, as window captures with their macOS chrome and as full screens.
#
#   corner-shots.sh <dmg> <out-dir> <fixtures-dir> <side>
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
  echo "::error::Home with the sidebar did not render"
  quit
  exit 1
fi
sleep 3
frontmost
sw=$((vw - 190 < 1200 ? vw - 190 : 1200))
sh=$((vh - 130 < 800 ? vh - 130 : 800))
place $((vx + 20)) $((vy + 20)) "$sw" "$sh"
note "window 1 at $(frame)"

themes() {
  local name=$1
  shift
  for dark in false true; do
    appearance "$dark"
    "$@" "$name-$([[ $dark == true ]] && echo dark || echo light)"
  done
  appearance false
}

home_shot() { shot "$1"; }
themes home home_shot

pressed=$(ax_press "$note_title" contains)
note "AX press '$note_title': $pressed"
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
[[ -n "$opened" ]] && check note-open PASS "the note page opened" || check note-open FAIL "the note did not open"

menus_shot() {
  local name=$1
  shot "$name-note"
  note "AX press 'More': $(ax_press More)"
  sleep 1.5
  ax_dump "$name-more" full
  if grep -q "Move to" "$out/ax-$name-more.tsv"; then
    check "$name-more" PASS "the More menu opened"
  else
    check "$name-more" FAIL "no 'Move to' row after pressing More"
  fi
  shot "$name-more"
  note "AX press 'Move to': $(ax_press 'Move to')"
  sleep 2
  ax_dump "$name-move-to" full
  if grep -q "See all folders" "$out/ax-$name-move-to.tsv"; then
    check "$name-move-to" PASS "the Move to picker opened"
  else
    check "$name-move-to" FAIL "no 'See all folders' after pressing Move to"
  fi
  shot "$name-move-to"
  frontmost
  key 'key code 53'
  sleep 1
  has 'Open in New Window' && { key 'key code 53'; sleep 1; }
  return 0
}
[[ -n "$opened" ]] && themes note menus_shot

frontmost
key 'keystroke "," using command down'
settings=
for _ in $(seq 1 8); do
  sleep 2
  has 'Search settings' && { settings=1; break; }
done
if [[ -n "$settings" ]]; then
  check settings PASS "Cmd-, opened Settings"
  settings_shot() { shot "$1"; }
  themes settings settings_shot
  ax_dump general full
  note "AX press Meetings: $(ax_press Meetings)"
  sleep 2
  ax_dump meetings full
  if ! grep -q 'Only me' "$out/ax-meetings.tsv"; then
    read -r x y w h < <(awk -F '\t' '($4=="Meetings" || $5=="Meetings" || $6=="Meetings") && $9>0 {print $7,$8,$9,$10; exit}' "$out/ax-general.tsv")
    if [[ -n "${x:-}" && -n "${y:-}" ]]; then
      pointer click $((x+w/2)) $((y+h/2))
      sleep 2
      ax_dump meetings full
    fi
  fi
  themes meetings settings_shot
  if grep -Eq 'Only me|Who can open new meeting notes|Prepare a brief before meetings' "$out/ax-meetings.tsv"; then
    check meetings PASS "Meetings opened"
  else
    check meetings FAIL "Meetings did not open"
  fi
else
  check settings FAIL "Cmd-, did not open Settings"
  shot settings-failed
fi

quit
cat "$checks"
! grep -q '^FAIL ' "$checks"
