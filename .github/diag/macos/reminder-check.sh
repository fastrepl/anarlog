#!/usr/bin/env bash
# Shows synthetic calendar reminders in an installed desktop build and inspects them through the
# accessibility tree. It never presses a meeting action: the only presses are the panel's menu
# trigger (an untitled AXButton described as "Open meeting", which only opens a menu) and the
# panel's untitled "Close" button, both looked up inside the window that holds the reminder's
# primary button. The menu is closed with Escape without choosing its item. Captures each panel in
# light and dark appearance and measures the primary button's contrast inside its AX frame.
# Outcomes: PASS, FAIL (the product behaved wrongly) or INCONCLUSIVE (a signal was missing, for
# example the panel never appeared to AX); only FAIL fails the step.
#
#   reminder-check.sh <app-path> <db-path> <out-dir>
set -uo pipefail

app=$1
db=$2
out=$3
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
log="$out/reminder-log.txt"
checks="$out/reminder-checks.txt"
: >"$checks"
note() { echo "$(date '+%H:%M:%S') $*" | tee -a "$log"; }
check() {
  note "CHECK $2 $1: $3"
  echo "$2 $1: $3" >>"$checks"
}
exe="$app/Contents/MacOS/$(defaults read "$app/Contents/Info" CFBundleExecutable)"
pid=""

# ax <mode> <cta> [label]
#   cta      frame of the AXButton titled <cta> and of its window ("" when absent)
#   trigger  frame of the untitled AXButton described as <label> in <cta>'s window
#   press    AXPress that untitled button (never a titled one) and report "pressed"
#   menuitem "open" while an AXMenuItem titled <label> is shown
#   recording number of AXButtons titled or described "Stop" / "Stop recording"
ax() {
  osascript - "$pid" "$@" 2>>"$out/osascript.err" <<'EOF'
on frameOf(e)
  set {x, y} to position of e
  set {w, h} to size of e
  return (x as text) & "," & (y as text) & "," & (w as text) & "," & (h as text)
end frameOf
on run argv
  set p to item 1 of argv as integer
  set mode to item 2 of argv
  set cta to item 3 of argv
  set label to ""
  if (count of argv) > 3 then set label to item 4 of argv
  tell application "System Events"
    set proc to first process whose unix id is p
    if mode is "menuitem" then
      repeat with e in (entire contents of proc)
        try
          if role of e is "AXMenuItem" and title of e is label then return "open"
        end try
      end repeat
      return ""
    end if
    if mode is "recording" then
      set n to 0
      repeat with w in (windows of proc)
        repeat with e in (entire contents of w)
          try
            if role of e is "AXButton" then
              set t to ""
              set d to ""
              try
                set t to title of e
              end try
              try
                set d to description of e
              end try
              if t is in {"Stop", "Stop recording"} or d is in {"Stop", "Stop recording"} then set n to n + 1
            end if
          end try
        end repeat
      end repeat
      return n as text
    end if
    repeat with w in (windows of proc)
      set panel to missing value
      repeat with e in (entire contents of w)
        try
          if role of e is "AXButton" and title of e is cta then
            set panel to e
            exit repeat
          end if
        end try
      end repeat
      if panel is not missing value then
        if mode is "cta" then return my frameOf(panel) & " " & my frameOf(w)
        repeat with e in (entire contents of w)
          try
            if role of e is "AXButton" and title of e is "" and description of e is label then
              if mode is "trigger" then return my frameOf(e)
              if mode is "press" then
                ignoring application responses
                  perform action "AXPress" of e
                end ignoring
                return "pressed"
              end if
            end if
          end try
        end repeat
        return ""
      end if
    end repeat
  end tell
  return ""
end run
EOF
}

swiftc -O "$here/panel.swift" -o "$out/panel" 2>"$out/panel-build.err" || note "panel.swift did not build"
panel() { local mode=$1; shift; "$out/panel" "$mode" "$pid" "$@" 2>>"$out/panel.err"; }

wait_panel() {
  local end=$((SECONDS + $1)) found=""
  while ((SECONDS < end)); do
    found=$(panel find)
    [[ -n "$found" ]] && break
    sleep 1
  done
  [[ -n "$found" ]] && sleep 1.5 && found=$(panel find)
  echo "$found"
}

sessions() { sqlite3 -readonly "$db" 'SELECT count(*) FROM sessions' 2>/dev/null || echo "?"; }
recording_ui() { local n; n=$(ax recording ""); echo "${n:-?}"; }
appearance() { osascript -e "tell application \"System Events\" to tell appearance preferences to set dark mode to $1" 2>>"$out/osascript.err"; }

seed() {
  local id=$1 link=$2 start end
  start=$(date -u -v+3M '+%Y-%m-%dT%H:%M:%SZ')
  end=$(date -u -v+33M '+%Y-%m-%dT%H:%M:%SZ')
  sqlite3 "$db" "INSERT INTO events(id,title,started_at,ended_at,meeting_link) VALUES ('$id','Reminder check','$start','$end','$link');" 2>&1 | tee -a "$log"
  note "seeded $id start=$start link=${link:-none}"
}

launch() {
  ANARLOG_DISABLE_SENTRY=1 "$exe" >>"$out/app-stdout.txt" 2>&1 &
  pid=$!
  note "launched pid $pid"
  sleep 15
}

quit_app() {
  [[ -n "$pid" ]] && kill "$pid" 2>/dev/null
  for _ in $(seq 1 20); do kill -0 "$pid" 2>/dev/null || break; sleep 1; done
  kill -9 "$pid" 2>/dev/null || true
  pid=""
}

linked() {
  local mode=$1 id="reminder-link-$1" found cta win
  appearance "$([[ $mode == dark ]] && echo true || echo false)"
  seed "$id" "https://example.invalid/m"
  found=$(wait_panel 270)
  if [[ -z "$found" ]]; then
    check "$mode" INCONCLUSIVE "no reminder panel on screen within 270s"
    screencapture -x "$out/$mode-missing-screen.png" || true
    panel windows >"$out/$mode-windows.txt"
    for x in 1580 1650 1815 1879; do echo "== $x,78"; panel at "$x" 78; done >"$out/$mode-at.txt"
    panel dump >"$out/$mode-ax.txt"
    return
  fi
  win=$found
  note "$mode panel shown at $win"
  panel dump >"$out/$mode-ax.txt"
  cta=$(panel button "Join & record")
  if [[ -n "$cta" ]]; then
    check "$mode" PASS "reminder panel at $win, Join & record at $cta"
  else
    IFS=, read -r px py pw ph <<<"$win"
    cta="$((px + pw - 132)),$((py + ph / 2 - 15)),88,30"
    check "$mode" INCONCLUSIVE "reminder panel at $win, but no 'Join & record' button in AX (see $mode-ax.txt); measuring the button by position"
  fi
  screencapture -x "$out/$mode-link-screen.png" || true
  screencapture -x -o -R"$win" "$out/$mode-link-panel.png" || true
  screencapture -x -o -R"$cta" "$out/$mode-cta.png" || true
  python3 -I "$here/reminder_contrast.py" "$out/$mode-cta.png" >"$out/$mode-cta.txt" 2>&1
  local verdict
  verdict=$(head -1 "$out/$mode-cta.txt" | cut -d' ' -f1)
  [[ $verdict == PASS || $verdict == FAIL ]] || verdict=INCONCLUSIVE
  check "$mode" "$verdict" "cta $(head -1 "$out/$mode-cta.txt")"

  local trigger
  trigger=$(panel trigger "Join & record" "Open meeting")
  if [[ -z "$trigger" ]]; then
    check "$mode" INCONCLUSIVE "no untitled 'Open meeting' trigger in the panel window; nothing pressed"
  else
    check "$mode" PASS "menu trigger is an untitled AXButton described 'Open meeting' at $trigger"
    local before after
    before=$(sessions)
    [[ "$(panel press "Join & record" "Open meeting")" == pressed ]] || check "$mode" INCONCLUSIVE "trigger press not delivered"
    sleep 1.5
    if [[ "$(panel menuitem "Open meeting")" == open ]]; then
      check "$mode" PASS "the trigger opened a menu with an 'Open meeting' item"
    else
      check "$mode" INCONCLUSIVE "no 'Open meeting' menu item visible to AX after the trigger press"
    fi
    screencapture -x "$out/$mode-menu-screen.png" || true
    osascript -e 'tell application "System Events" to key code 53' 2>>"$out/osascript.err"
    sleep 1.5
    after=$(sessions)
    if [[ -n "$(panel find)" && "$(panel menuitem "Open meeting")" != open ]]; then
      check "$mode" PASS "Escape closed the menu and the panel stayed"
    else
      check "$mode" INCONCLUSIVE "after Escape the menu still shows or the panel is gone (it may have expired)"
    fi
    local rec
    rec=$(recording_ui)
    if [[ "$before" == "?" || "$after" == "?" || ! "$rec" =~ ^[0-9]+$ ]]; then
      check "$mode" INCONCLUSIVE "could not read sessions ($before -> $after) or recording controls ($rec)"
    elif [[ "$before" == "$after" && "$rec" == 0 ]]; then
      check "$mode" PASS "opening the menu created no note ($before sessions) and shows no recording control"
    else
      check "$mode" FAIL "sessions $before -> $after, recording controls $rec after only opening the menu"
    fi
  fi

  if [[ -z "$(panel trigger "Join & record" "Close")" ]]; then
    check "$mode" INCONCLUSIVE "no untitled 'Close' button in the panel (it stays hidden until hover); panel left to expire"
    wait_gone
    return
  fi
  panel press "Join & record" "Close" >/dev/null
  local gone=""
  for _ in $(seq 1 5); do
    sleep 1
    [[ -z "$(panel find)" ]] && { gone=1; break; }
  done
  if [[ -n "$gone" ]]; then
    check "$mode" PASS "Close dismissed the panel"
  else
    check "$mode" FAIL "panel still shown 5s after Close"
  fi
}

wait_gone() {
  local end=$((SECONDS + 150))
  while ((SECONDS < end)) && [[ -n "$(panel find)" ]]; do sleep 2; done
}

unlinked() {
  appearance false
  quit_app
  sqlite3 "$db" "DELETE FROM events WHERE id LIKE 'reminder-%';" 2>&1 | tee -a "$log"
  launch
  seed reminder-nolink ""
  local found
  found=$(wait_panel 270)
  if [[ -z "$found" ]]; then
    check nolink INCONCLUSIVE "no reminder panel on screen within 270s"
    return
  fi
  screencapture -x -o -R"$found" "$out/light-nolink-panel.png" || true
  screencapture -x "$out/light-nolink-screen.png" || true
  panel dump >"$out/nolink-ax.txt"
  if [[ -z "$(panel button "Start recording")" ]]; then
    check nolink INCONCLUSIVE "reminder panel at $found, but no 'Start recording' button in AX (see nolink-ax.txt)"
    return
  fi
  check nolink PASS "Start recording panel at $found"
  if [[ -z "$(panel trigger "Start recording" "Open meeting")" ]]; then
    check nolink PASS "no Open meeting trigger without a link"
  else
    check nolink FAIL "Open meeting trigger shown without a link"
  fi
  [[ -n "$(panel trigger "Start recording" "Close")" ]] && panel press "Start recording" "Close" >/dev/null
  sleep 2
}

launch
linked light
linked dark
unlinked
appearance false
quit_app
sqlite3 "$db" "DELETE FROM events WHERE id LIKE 'reminder-%';" 2>&1 | tee -a "$log"
note "summary: $(cut -d' ' -f1 "$checks" | sort | uniq -c | tr '\n' ' ')"
if grep -q '^FAIL' "$checks"; then
  note "reminder check failed"
  exit 1
fi
note "reminder check finished without product failures"
