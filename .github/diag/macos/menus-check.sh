#!/usr/bin/env bash
# Diagnostic only (diag/native-menus-verify): right-clicks the desktop app's context menus in an
# installed build and shoots each open menu, on Home (a note row and an Upcoming event row),
# Templates and Contacts. Checks whether each menu is the system NSMenu (candidate) or the drawn
# one (control), that a row picked in the menu runs its action, and, with the candidate's diag
# logging, that the main thread keeps working while a native menu is open: background-fed
# foreground ticks, window renders and no hang report. A last launch opens the menu from inside a
# foreground task (the shape the change avoids) as a negative control.
#
#   menus-check.sh <dmg> <out-dir> <fixtures-dir> <control|candidate>
set -uo pipefail

dmg=$1
out=$2
fixtures=$3
target=$4
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
last_rect=""
log="$out/log.txt"
checks="$out/checks.txt"
: >"$checks"
note() { echo "$(date '+%H:%M:%S') $*" | tee -a "$log"; }
check() {
  note "CHECK $2 $1: $3"
  echo "$2 $1: $3" >>"$checks"
}
pointer() { swift "$here/pointer.swift" "$@" 2>>"$out/pointer.err"; }
right() { swift "$here/right.swift" "$@" 2>>"$out/pointer.err"; }
menuwin() { swift "$here/menuwin.swift" "$pid" 2>>"$out/pointer.err"; }
key() { osascript -e "tell application \"System Events\" to $1" 2>>"$out/osascript.err"; }
now_ms() { python3 -c 'import time; print(int(time.time() * 1000))'; }

note "target=$target dmg=$(basename "$dmg")"
sw_vers | tee -a "$log"
note "pointer trust: $(pointer trust)"
pointer display 1920 1080 | tee -a "$log"
sleep 3
read -r vx vy vw vh < <(pointer screen | awk '$1 == "screen" && $2 == 0 {print $9, $10, $11, $12}')
note "visible frame of the main screen: $vx,$vy ${vw}x$vh"
osascript -e 'tell application "System Events" to tell appearance preferences to set dark mode to false' 2>>"$out/osascript.err"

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
  sleep 1
  screencapture -x "$out/$name-screen.png" || true
  rect=$(se "get {position, size} of $win" | tr -d ' ')
  echo "$name window position,size: $rect" | tee -a "$out/windows.txt"
  last_rect=$rect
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
# Sets rx, ry, rw, rh to the row named or described like $2 (a substring) in a fresh dump $1.
row() {
  local line
  ax_dump "$1" full
  line=$(python3 -I "$here/find_row.py" "$out/ax-$1.tsv" "$2" 2>&1) || { note "$1: $line"; return 1; }
  note "$1: $line"
  read -r _ rx ry rw rh _ <<<"$line"
}
close_menu() {
  key 'key code 53'
  sleep 1.5
}
expected=$([[ "$target" == candidate ]] && echo native || echo drawn)
# menu_check <name> <row text> <menu item>: right-clicks the row and shoots the open menu, then
# reports whether it is the system menu (a popup-menu window of the app, level 101) or the drawn
# one (no such window, the item in the window's tree). Leaves the menu open; sets menus.
menu_check() {
  local name=$1 label=$2 item=$3 popup items drawn kind x y mx my
  frontmost
  if ! row "$name-row" "$label"; then
    screencapture -x "$out/$name-no-row-screen.png" || true
    check "$name" SKIP "no row like '$label'"
    return 1
  fi
  x=$((rx + rw / 2))
  y=$((ry + rh / 2))
  right "$x" "$y"
  sleep 2
  screencapture -x "$out/$name-screen.png" || true
  menus=$(menuwin)
  echo "$menus" >"$out/menu-$name.tsv"
  popup=$(grep -c '^window' <<<"$menus")
  items=$(awk -F'\t' '$1 == "item" {printf "%s%s%s", sep, $2, ($7 == "false" ? " (disabled)" : ""); sep = ", "}' <<<"$menus")
  if ((popup > 0)); then
    kind=native
    drawn=n/a
  elif has "$item"; then
    kind=drawn
    drawn=yes
  else
    kind=none
    drawn=no
  fi
  note "$name: $popup popup-menu windows, items '$items', drawn '$item': $drawn"
  if [[ "$kind" == native && -n "$items" && "$items" != *"$item"* ]]; then
    check "$name" FAIL "right-click at ($x,$y) on '$label' opened a system menu without '$item': '$items'"
  elif [[ "$kind" == "$expected" ]]; then
    check "$name" PASS "right-click at ($x,$y) on '$label' opened the $kind menu${items:+: $items}"
  else
    check "$name" FAIL "right-click at ($x,$y) on '$label' opened $kind, expected $expected (drawn '$item': $drawn)"
  fi
  if [[ "$kind" == native ]]; then
    read -r mx my < <(awk -F'\t' '$1 == "window" {print $2, $3; exit}' <<<"$menus")
    if ((mx - x <= 8 && x - mx <= 8 && my - y <= 8 && y - my <= 8)); then
      check "$name-position" PASS "the menu's top-left ($mx,$my) is at the pointer ($x,$y)"
    else
      check "$name-position" FAIL "the menu's top-left ($mx,$my) is away from the pointer ($x,$y)"
    fi
  fi
}
open_page() {
  frontmost
  key 'keystroke "k" using command down'
  sleep 1.5
  key "keystroke \"$1\""
  sleep 1.5
  key 'key code 36'
  sleep 3
}
# live_check <name> <log>: holds the open menu for 5 s, closes it and judges the diag log lines
# written meanwhile. Needs the candidate's diag logging.
live_check() {
  local name=$1 app_log=$2 t0 t1 verdict
  t0=$(now_ms)
  sleep 2.5
  screencapture -x "$out/$name-held-1-screen.png" || true
  sleep 2.5
  screencapture -x "$out/$name-held-2-screen.png" || true
  t1=$(now_ms)
  close_menu
  sleep 4
  verdict=$(python3 -I "$here/live.py" "$app_log" "$t0" "$t1" 2>&1)
  note "$name: $verdict" >&2
  echo "$verdict"
}

launch first
wait_for 'Start with permissions' 45 first || echo "::warning::onboarding not seen on first launch"
quit
support="$HOME/Library/Application Support"
db=$(ls -t "$support/$identifier/app.db" "$support/anarlog/app.db" "$support/hyprnote/app.db" 2>/dev/null | head -1)
note "db=$db"
python3 -I "$here/seed_home.py" "$db" "$fixtures" | tee "$out/seed.txt"
sqlite3 "$db" <"$here/seed_menus.sql" 2>&1 | tee -a "$out/seed.txt"

export ANARLOG_DIAG_TICKS=1
launch second
if ! wait_for 'Hide sidebar' 45 home; then
  screencapture -x "$out/home-failed-screen.png" || true
  check home FAIL "Home with the sidebar did not render"
fi
sleep 3
frontmost
place $((vx + 40)) $((vy + 40)) 1200 800
shot home

# 1. Home: a note row's menu, then picking its first row (Open in New Window) from the menu.
if menu_check home-note "Weekly product sync" "Open in New Window"; then
  close_menu
  before=$(se 'count windows')
  right $((rx + rw / 2)) $((ry + rh / 2))
  sleep 2
  if [[ "$target" == candidate ]]; then
    # The item under the pointer may already be highlighted, so click the item itself.
    menus=$(menuwin)
    at=$(awk -F'\t' '$1 == "item" && $2 == "Open in New Window" {print int($3 + $5 / 2), int($4 + $6 / 2); exit}' <<<"$menus")
    [[ -z "$at" ]] && at=$(awk -F'\t' '$1 == "window" {print int($2 + $4 / 2), $3 + 16; exit}' <<<"$menus")
    note "home-note-pick: clicking at ($at)"
    # shellcheck disable=SC2086
    pointer click $at
  else
    key 'key code 36'
  fi
  sleep 4
  after=$(se 'count windows')
  screencapture -x "$out/home-note-picked-screen.png" || true
  if ((after == before + 1)); then
    check home-note-pick PASS "Open in New Window from the menu opened a window: $before -> $after"
  else
    check home-note-pick FAIL "Open in New Window from the menu: windows $before -> $after"
  fi
  ((after > before)) && key 'keystroke "w" using command down' && sleep 2
  use_window ""
fi

# 2. Home > Upcoming: an event row's menu (John's screenshot: Delete Event).
frontmost
menu_check upcoming-event "Roadmap review" "Delete Event" && close_menu

# 3. Templates: a template row's menu, held open to check the main thread keeps working.
open_page "Templates"
shot templates
if menu_check templates "Weekly team sync" "Duplicate"; then
  if [[ "$target" == candidate ]]; then
    verdict=$(live_check templates-live "$out/app-second.log")
    case "$verdict" in
      PASS*) check templates-live PASS "${verdict#PASS }" ;;
      *) check templates-live FAIL "${verdict#FAIL }" ;;
    esac
  else
    close_menu
  fi
fi

# 3b. A right-click held for 0.9 s and released in place picks nothing: the menu's first row
# (Unfavorite) still reads the same when the menu opens again.
if row templates-hold-row "Weekly team sync"; then
  x=$((rx + rw / 2))
  y=$((ry + rh / 2))
  right "$x" "$y" 900
  sleep 1.5
  screencapture -x "$out/templates-hold-screen.png" || true
  menus=$(menuwin)
  echo "$menus" >"$out/menu-templates-hold.tsv"
  held_open=$(grep -c '^window' <<<"$menus")
  # Escape only while a menu is open: with none, Templates takes it and leaves the page.
  if ((held_open > 0)) || has "Duplicate"; then close_menu; fi
  right "$x" "$y"
  sleep 2
  screencapture -x "$out/templates-hold-reopened-screen.png" || true
  if has "Unfavorite"; then first=Unfavorite; else first=""; fi
  close_menu
  if [[ "$first" == Unfavorite ]]; then
    check templates-hold PASS "a 0.9 s right-click released in place picked nothing (popup windows after release: $held_open; first row still '$first')"
  else
    check templates-hold FAIL "after a 0.9 s right-click released in place, the first row reads '$first' (popup windows after release: $held_open)"
  fi
fi

# 4. Contacts: an organization row's menu.
open_page "Contacts"
shot contacts
menu_check contacts "Northwind Traders" "Delete Organization" && close_menu

# 5. Dark mode: the same Templates menu after a live switch to dark.
osascript -e 'tell application "System Events" to tell appearance preferences to set dark mode to true' 2>>"$out/osascript.err"
sleep 3
open_page "Templates"
menu_check templates-dark "Weekly team sync" "Duplicate" && close_menu
osascript -e 'tell application "System Events" to tell appearance preferences to set dark mode to false' 2>>"$out/osascript.err"
quit

# 6. Negative control (candidate only): the same menu opened from inside a foreground task.
if [[ "$target" == candidate ]]; then
  ANARLOG_DIAG_MENU_IN_TASK=1 launch in-task
  if wait_for 'Hide sidebar' 45 in-task; then
    sleep 3
    frontmost
    place $((vx + 40)) $((vy + 40)) 1200 800
    open_page "Templates"
    # No accessibility queries once the menu is open: they could wait on the stalled app.
    for _ in 1 2 3 4; do
      row templates-in-task-row "Weekly team sync" && break
      sleep 3
    done
    if [[ -n "$(python3 -I "$here/find_row.py" "$out/ax-templates-in-task-row.tsv" "Weekly team sync" 2>/dev/null)" ]]; then
      right $((rx + rw / 2)) $((ry + rh / 2))
      sleep 1
      verdict=$(live_check templates-in-task-live "$out/app-in-task.log")
      case "$verdict" in
        FAIL*) check negative-control PASS "opened inside a task, the main thread stalled: ${verdict#FAIL }" ;;
        *) check negative-control FAIL "opened inside a task, nothing stalled, so the live check proves nothing: ${verdict#PASS }" ;;
      esac
    else
      check negative-control SKIP "no Weekly team sync row in Templates"
    fi
  else
    check negative-control SKIP "the in-task launch did not reach Home"
  fi
  quit
fi

{
  echo "### $target ($identifier)"
  echo
  echo "Build: $(cat "$out/build.txt" 2>/dev/null || echo unknown)."
  echo
  sed 's/^/- /' "$checks"
} >>"${GITHUB_STEP_SUMMARY:-/dev/null}"
grep -q '^FAIL' "$checks" && exit 1
exit 0
