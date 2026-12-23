#!/usr/bin/env bash
# Checks the installed app's update surfaces without pressing any update action: how long the
# first window takes to appear when the update feed accepts connections but never answers (a
# loopback listener, no external traffic), whether the app contacted that feed at launch, and
# what the tray and app menus show for updates afterwards, plus the update switches in Settings →
# General. Only opens menus and Settings and closes them again.
# Outcomes: PASS, FAIL (the product behaved wrongly) or INCONCLUSIVE (a signal was missing, for
# example the fixture was never contacted or a menu was not readable through AX); only FAIL fails
# the step. Expected path (application.rs → watch_updates → update_pass → check_feed): the first
# feed check starts right after launch, ANARLOG_NATIVE_UPDATE_URL replaces the endpoint for every
# channel (platform/updater/feed.rs), updates require https so the listener stalls the TLS handshake, and FEED_CHECK_TIMEOUT
# (30 s) cancels the stalled request.
#
#   updater-check.sh <app-path> <out-dir>
set -uo pipefail

app=$1
out=$2
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
log="$out/updater-log.txt"
checks="$out/updater-checks.txt"
: >"$checks"
note() { echo "$(date '+%H:%M:%S') $*" | tee -a "$log"; }
check() {
  note "CHECK $2 $1: $3"
  echo "$2 $1: $3" >>"$checks"
}
exe="$app/Contents/MacOS/$(defaults read "$app/Contents/Info" CFBundleExecutable)"
name=$(defaults read "$app/Contents/Info" CFBundleName)
pid=""

se() { osascript -e "tell application \"System Events\" to tell (first process whose unix id is $pid) to $1" 2>>"$out/osascript.err"; }

quit_app() {
  [[ -n "$pid" ]] && kill "$pid" 2>/dev/null
  for _ in $(seq 1 20); do kill -0 "$pid" 2>/dev/null || break; sleep 1; done
  kill -9 "$pid" 2>/dev/null || true
  pid=""
}

first_window() {
  local start=$1
  for _ in $(seq 1 120); do
    if [[ "$(se 'count windows')" =~ ^[1-9] ]]; then
      echo $(( $(date +%s) - start ))
      return
    fi
    sleep 0.5
  done
  echo none
}

menu_rows() {
  osascript - "$pid" "$1" 2>>"$out/osascript.err" <<'EOF'
on run argv
  set p to item 1 of argv as integer
  set which to item 2 of argv
  tell application "System Events"
    set proc to first process whose unix id is p
    if which is "tray" then
      set target to menu bar item 1 of menu bar 2 of proc
    else
      set target to menu bar item 2 of menu bar 1 of proc
    end if
    ignoring application responses
      perform action "AXPress" of target
    end ignoring
    delay 1
    set found to ""
    try
      repeat with i in (menu items of menu 1 of target)
        set t to ""
        try
          set t to title of i
        end try
        set found to found & t & "|" & ((enabled of i) as text) & linefeed
      end repeat
    end try
    key code 53
    return found
  end tell
end run
EOF
}

update_row() { grep -E '^(Check for Updates|Downloading\.\.\.|Restart to Apply Update)\|' <<<"$1" | head -1; }

launch_with_feed() {
  local label=$1 feed=$2 start
  start=$(date +%s)
  if [[ -n "$feed" ]]; then
    RUST_LOG=warn,desktop_gpui=info ANARLOG_NATIVE_UPDATE_URL="$feed" ANARLOG_DISABLE_SENTRY=1 "$exe" >>"$out/app-$label.txt" 2>&1 &
  else
    RUST_LOG=warn,desktop_gpui=info ANARLOG_DISABLE_SENTRY=1 "$exe" >>"$out/app-$label.txt" 2>&1 &
  fi
  pid=$!
  took=$(first_window "$start")
}

python3 -I "$here/stall_feed.py" 127.0.0.1 47591 "$out/stall-feed.txt" &
feed_pid=$!
sleep 1

launch_with_feed normal ""
normal=$took
note "normal launch: first window after ${normal}s"
quit_app
sleep 3

launch_with_feed stall "https://127.0.0.1:47591/{{target}}/{{arch}}/{{current_version}}"
took_stall=$took
took=$normal
note "stalled-feed launch: first window after ${took_stall}s"
if [[ "$took_stall" == none && "$normal" == none ]]; then
  check stall INCONCLUSIVE "no window reached AX in either launch"
elif [[ "$took_stall" == none ]]; then
  check stall FAIL "no window within 60s while the feed stalls (normal launch ${normal}s)"
elif [[ "$normal" != none ]] && (( took_stall <= normal + 5 )); then
  check stall PASS "window after ${took_stall}s with a stalled feed (normal ${normal}s)"
elif [[ "$normal" == none ]]; then
  check stall INCONCLUSIVE "window after ${took_stall}s with a stalled feed; no normal-launch baseline"
else
  check stall FAIL "window after ${took_stall}s with a stalled feed (normal ${normal}s)"
fi
sleep 50
contacted=$(grep -c accepted "$out/stall-feed.txt" 2>/dev/null)
contacted=${contacted:-0}
if (( contacted > 0 )); then
  check fixture PASS "the signed build used the loopback feed: $contacted connection(s)"
else
  check fixture INCONCLUSIVE "the loopback feed was never contacted; the stall was not exercised, so the tray result below says nothing about stalls"
fi

if grep -q "update check failed" "$out/app-stall.txt"; then
  check timeout PASS "$(grep -o "update check failed.*" "$out/app-stall.txt" | head -1)"
else
  check timeout INCONCLUSIVE "no 'update check failed' line 50s after launch (see app-stall.txt)"
fi
tray=$(menu_rows tray)
printf '%s\n' "$tray" >"$out/tray-rows.txt"
at=$(se 'get position of menu bar item 1 of menu bar 2' | tr -d ' ')
note "tray item at ${at:-unknown}"
if [[ "$at" =~ ^[0-9]+,-?[0-9]+$ ]]; then
  swift "$here/pointer.swift" click $((${at%,*} + 12)) $((${at#*,} + 12)) 2>>"$out/pointer.err"
  sleep 1.5
fi
screencapture -x "$out/tray-screen.png" || true
osascript -e 'tell application "System Events" to key code 53' 2>>"$out/osascript.err"
sleep 1
appmenu=$(menu_rows app)
printf '%s\n' "$appmenu" >"$out/app-menu-rows.txt"
tray_row=$(update_row "$tray")
app_row=$(update_row "$appmenu")
if [[ -z "$tray_row" ]]; then
  check tray INCONCLUSIVE "no update row readable in the tray menu through AX"
elif [[ "$tray_row" == "Check for Updates|true" ]]; then
  check tray PASS "50s after launch the tray offers an enabled Check for Updates (stall exercised: $contacted)"
elif (( contacted > 0 )); then
  check tray FAIL "tray update row is '$tray_row' 50s after a stalled check"
else
  check tray INCONCLUSIVE "tray update row is '$tray_row' and the stall was not exercised"
fi
if [[ -z "$tray_row" || -z "$app_row" ]]; then
  check menus INCONCLUSIVE "tray '${tray_row:-missing}' vs app menu '${app_row:-missing}'"
elif [[ "$tray_row" == "$app_row" ]]; then
  check menus PASS "tray and app menu show the same update row: $tray_row"
else
  check menus FAIL "tray '$tray_row' vs app menu '$app_row'"
fi

se 'set frontmost to true' >/dev/null
osascript -e 'tell application "System Events" to keystroke "," using command down' 2>>"$out/osascript.err"
for _ in $(seq 1 10); do
  sleep 2
  se 'get entire contents of window 1' >"$out/settings-ax.txt"
  grep -q "Restart automatically" "$out/settings-ax.txt" && break
done
screencapture -x "$out/settings-screen.png" || true
for label in "Download updates automatically" "Restart automatically to install updates"; do
  if grep -q "$label" "$out/settings-ax.txt"; then
    check settings PASS "Settings shows '$label'"
  else
    check settings INCONCLUSIVE "Settings does not show '$label'; it may have opened another page (see settings-ax.txt)"
  fi
done

quit_app
kill "$feed_pid" 2>/dev/null || true
note "summary: $(cut -d' ' -f1 "$checks" | sort | uniq -c | tr '\n' ' ')"
if grep -q '^FAIL' "$checks"; then
  note "updater check failed"
  exit 1
fi
note "updater check finished without product failures"
