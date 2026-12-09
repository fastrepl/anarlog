#!/usr/bin/env bash
# Quiet-update proof on a hosted macOS runner. Explore mode drives an installed build through
# onboarding, Settings, a recording and the quit confirmation, dumping the AX tree at each step.
# Prove mode installs build A, serves build B from the local HTTPS feed, and walks the scenarios.
#   macos.sh <explore|prove> <dmg-A> <channel> <version-A> <version-B> <out> <axtool>
set -uo pipefail
mode=$1 dmg=$2 channel=$3 version_a=$4 version_b=$5 out=$6 ax=$7
mkdir -p "$out"
timeline="$out/timeline.txt"
checks="$out/checks.txt"
case "$channel" in stable) product=Anarlog ;; staging) product="Anarlog Staging" ;; nightly) product="Anarlog Nightly" ;; *) product="Anarlog $channel" ;; esac
identifier="com.hyprnote.$channel"
app="/Applications/$product.app"
pending_dir="$HOME/Library/Caches/$identifier/pending-update"
toast_re='ready to install|is available|Downloading|Download update|Restart to update|What.s new in'
launch_n=0

note() { local line; line="$(date '+%H:%M:%S').$(perl -MTime::HiRes=time -e 'printf "%03d", (time*1000)%1000') $*"; echo "$line"; echo "$line" >>"$timeline"; }
check() { local name=$1 ok=$2 detail=$3 verdict=FAIL; [[ "$ok" == 1 ]] && verdict=PASS; note "CHECK $verdict $name: $detail"; echo "$verdict $name: $detail" >>"$checks"; }
shot() { screencapture -x "$out/$1.png" 2>/dev/null || note "screenshot $1 failed"; }
exe_path() { echo "$app/Contents/MacOS/$(defaults read "$app/Contents/Info" CFBundleExecutable 2>/dev/null)"; }
installed_version() { defaults read "$app/Contents/Info" CFBundleShortVersionString 2>/dev/null || echo none; }
package_version() { "$(exe_path)" --print-package 2>/dev/null | jq -r .version 2>/dev/null || echo error; }
pending() { ls -l "$pending_dir" 2>/dev/null | awk 'NR>1 {printf "%s (%s bytes) ", $9, $5}'; }
app_pids() { pgrep -f "^$(exe_path)" || true; }
main_pid() { app_pids | head -1; }
state() { note "STATE $1 installed=$(installed_version) pending=[$(pending)] procs=[$(ps -axo pid=,ppid=,command= | grep -E "$product.app|anarlog|installer" | grep -v grep | tr '\n' ';')]"; }
running_version() {
  local pid; pid=$(main_pid)
  [[ -n "$pid" ]] || { echo none; return; }
  local exe; exe=$(exe_path)
  local running_inode installed_inode
  running_inode=$(lsof -p "$pid" -a -d txt -Fin 2>/dev/null | awk -v exe="$exe" '/^i/ {inode=substr($0,2)} /^n/ && substr($0,2)==exe {print inode; exit}')
  installed_inode=$(stat -f %i "$exe")
  echo "pid=$pid running_inode=$running_inode installed_inode=$installed_inode installed_version=$(installed_version) print_package=$(package_version)"
}
running_is() {
  local r; r=$(running_version)
  [[ "$r" =~ running_inode=([0-9]+)\ installed_inode=([0-9]+) && "${BASH_REMATCH[1]}" == "${BASH_REMATCH[2]}" && "$r" == *"installed_version=$1 "* ]]
}
has() { local pid; pid=$(main_pid); [[ -n "$pid" ]] && "$ax" has "$pid" "$1" "${2:-0}" >/dev/null 2>&1; }
press() { local pid; pid=$(main_pid); [[ -n "$pid" ]] || return 1; local r; r=$("$ax" press "$pid" "$1" "${2:-0}" 2>&1); note "press '$1': $r"; [[ "$r" != not\ found* ]]; }
dump() { local pid; pid=$(main_pid); [[ -n "$pid" ]] && "$ax" dump "$pid" >"$out/ax-$1.txt" 2>&1; note "ax $1: $(wc -l <"$out/ax-$1.txt" 2>/dev/null) lines"; }
frontmost() { osascript -e "tell application \"System Events\" to set frontmost of (first process whose unix id is $(main_pid)) to true" >/dev/null 2>&1; sleep 0.5; }
# The quit alert is missing from the app's AX tree and Return doesn't reach it, so these fall
# back to reading the screen (Vision OCR) and clicking Stop and Quit where it is drawn.
alert_shown() {
  has 'A recording is in progress|Stop recording and quit|Stop and Quit' "$2" && { note "$1: quit alert in the AX tree"; return 0; }
  screencapture -x "$out/$1-alert-probe.png"
  local r; r=$("$ax" ocr "$out/$1-alert-probe.png" '(?i)recording is in progress|Stop and Quit' 2>&1); note "$1: ocr: $r"
  [[ "$r" == *"read '"* ]]
}
confirm_quit() {
  local tag=${1:-quit}
  if press '^(Stop and Quit|OK)$' 3; then return 0; fi
  frontmost
  screencapture -x "$out/$tag-before-confirm-click.png"
  local r; r=$("$ax" ocrclick "$out/$tag-before-confirm-click.png" '^Stop and Quit$' 2>&1); note "$tag: ocrclick: $(echo "$r" | tr '\n' ';')"
  if [[ "$r" != *clicked* ]]; then note "$tag: alertclick: $("$ax" alertclick "$(main_pid)" '^(Stop and Quit|OK)$' 0.75 2>&1 | tr '\n' ';')"; fi
  sleep 2
  shot "$tag-after-confirm-click"
}
# Polls every running copy of the app for a toast for $2 seconds from now, in the background;
# its marker file and screenshot are named after $1.
watch_toast() {
  local tag=$1 seconds=$2 re='(?i)account updated|configure cloud sign-in'
  rm -f "$out/$tag-toast-seen"
  (
    local end=$((SECONDS + seconds)) pid
    while ((SECONDS < end)); do
      for pid in $(app_pids); do
        local hit
        if hit=$("$ax" has "$pid" "$re" 0 2>&1); then
          echo "pid=$pid +$((seconds - (end - SECONDS)))s match: $hit" >"$out/$tag-toast-seen"
          shot "$tag-toast"
          "$ax" dump "$pid" >"$out/ax-$tag-toast.txt" 2>&1
          exit 0
        fi
      done
      sleep 0.3
    done
  ) &
  toast_watcher=$!
}
cmd_key() { frontmost; osascript -e "tell application \"System Events\" to keystroke \"$1\" using command down"; note "pressed Cmd+$1"; }
launch() {
  launch_n=$((launch_n + 1))
  "$(exe_path)" >>"$out/$1.log" 2>&1 &
  launched_pid=$!
  note "launched $(exe_path) as pid $launched_pid ($1)"
}
wait_window() {
  local deadline=$((SECONDS + $1))
  while ((SECONDS < deadline)); do
    local pid; pid=$(main_pid)
    if [[ -n "$pid" ]] && "$ax" windows 0.2 "$product" 2>/dev/null | grep -q "pid=$pid .*layer=0 onscreen=true"; then return 0; fi
    sleep 0.5
  done
  return 1
}
watch_quit() {
  local tag=$1 seconds=$2 start=$SECONDS n=0
  while ((SECONDS - start < seconds)); do
    [[ -z "$(app_pids)" ]] && { note "$tag: app exited after $((SECONDS - start)) s"; return 0; }
    if ((n % 6 == 0)); then
      echo "+$((SECONDS - start))s $("$ax" dump "$(main_pid)" 2>/dev/null | grep -Ei 'quit|paused|saving|save|recording' | tr '\n' '/')" >>"$out/$tag-quit-watch.txt"
      ((n % 18 == 0)) && shot "$(printf '%s-quit-watch-%03d' "$tag" $((SECONDS - start)))"
    fi
    n=$((n + 1)); sleep 0.5
  done
  note "$tag: app still running after $seconds s"
  return 1
}
wait_no_app() { local deadline=$((SECONDS + $1)); while ((SECONDS < deadline)); do [[ -z "$(app_pids)" ]] && return 0; sleep 0.25; done; return 1; }
wait_pending() { local deadline=$((SECONDS + $2)); while ((SECONDS < deadline)); do [[ -f "$pending_dir/$1" ]] && return 0; sleep 0.5; done; return 1; }
finish_onboarding() {
  has '^(Skip|Get started|Open Anarlog|New note|Start with permissions|Create account)$' 90 || note 'onboarding controls never appeared'
  dump onboarding-start
  grant_system_audio
  if has 'Help Anarlog listen to others' 2; then
    shot onboarding-permissions-stuck
    skip_onboarding_in_db
    launch "relaunch-after-onboarding-fallback"
    wait_window 90
    sleep 3
  fi
  # AXPress on these GPUI buttons is unreliable, so each step clicks the button it reads on screen.
  local r
  for _ in $(seq 20); do
    has '^New note$' 2 && break
    screencapture -x "$out/onboarding-step.png"
    r=$("$ax" ocrclick "$out/onboarding-step.png" '^(Open Anarlog|Skip|Skip for now|Continue)\s*[>›]?$' 2>&1 | grep -v IOService | tr '\n' ';')
    note "onboarding step: $r"
    if [[ "$r" != *clicked* ]]; then press '^(Open Anarlog|Skip|Skip for now|Continue)$' 4 || sleep 2; fi
    sleep 3
  done
  if ! has '^New note$' 20; then
    shot onboarding-stuck
    note 'onboarding did not finish on screen; marking it done in the database and relaunching'
    pkill -9 -f "$app/Contents/MacOS/"; wait_no_app 15
    skip_onboarding_in_db
    launch relaunch-after-onboarding-stuck
    wait_window 90
    has '^New note$' 30
  fi
  note "onboarding done: New note visible=$(has '^New note$' && echo yes || echo no)"
}
# Samples windows and processes from a launch until the app settles. A window of the launched pid
# would mean the old version showed UI before the update installed.
sample_launch() {
  local tag=$1 seconds=$2
  "$ax" windows "$seconds" "$product" >"$out/$tag-windows.txt" 2>&1 &
  local sampler=$!
  local start=$SECONDS shot_at=0 i=0
  : >"$out/$tag-procs.txt"
  local seen=""
  while ((SECONDS - start < seconds)); do
    local t=$(( (SECONDS - start) ))
    while read -r pid ppid cmd; do
      [[ -z "$pid" ]] && continue
      if [[ " $seen " != *" $pid "* ]]; then seen="$seen $pid"; echo "+${t}s process pid=$pid ppid=$ppid $cmd" >>"$out/$tag-procs.txt"; fi
    done < <(ps -axo pid=,ppid=,command= | grep -F "$product.app" | grep -v grep)
    if ((i % 5 == 0 && t < 14)); then shot "$(printf '%s-%02d' "$tag" "$i")"; fi
    i=$((i + 1))
    sleep 0.2
  done
  wait "$sampler"
  note "sampled $tag: $(wc -l <"$out/$tag-windows.txt") window rows, $(wc -l <"$out/$tag-procs.txt") processes"
}
toasts() { local pid; pid=$(main_pid); [[ -n "$pid" ]] && "$ax" dump "$pid" 2>/dev/null | grep -Ei "$toast_re" || true; }
# The privacy grants a person gives in onboarding, written to TCC.db (hosted runners have SIP off)
# with the app's designated requirement, which tccd checks for system audio recording.
grant_tcc() {
  local req hex user_db system_db
  req=$(codesign -d -r- "$app" 2>&1 | sed -n 's/^designated => //p')
  echo "$req" | csreq -r- -b "$out/csreq.bin"
  hex=$(xxd -p "$out/csreq.bin" | tr -d '\n')
  user_db="$HOME/Library/Application Support/com.apple.TCC/TCC.db"
  system_db="/Library/Application Support/com.apple.TCC/TCC.db"
  for row in "$user_db:kTCCServiceMicrophone" "$user_db:kTCCServiceAudioCapture" "$system_db:kTCCServiceAudioCapture" "$system_db:kTCCServiceAccessibility" "$system_db:kTCCServiceScreenCapture"; do
    sudo sqlite3 "${row%%:*}" "INSERT OR REPLACE INTO access (service, client, client_type, auth_value, auth_reason, auth_version, csreq, indirect_object_identifier, flags, last_modified) VALUES ('${row##*:}', '$identifier', 0, 2, 3, 1, X'$hex', 'UNUSED', 0, CAST(strftime('%s','now') AS INTEGER));"
  done
  sudo killall tccd 2>/dev/null; killall tccd 2>/dev/null
  note "granted TCC for $identifier with requirement: $req"
}
# Onboarding's permission step needs microphone, system audio and Accessibility. When the TCC rows
# don't satisfy system audio, ask for it the way a person would and allow the system prompt.
grant_system_audio() {
  has 'Help Anarlog listen to others' 3 || return 0
  note 'system audio not granted by TCC.db; requesting it'
  press 'Help Anarlog listen to others' 3
  sleep 3
  shot onboarding-system-audio-prompt
  for name in UserNotificationCenter universalAccessAuthWarn tccd SecurityAgent CoreServicesUIAgent; do
    for pid in $(pgrep -x "$name"); do
      "$ax" dump "$pid" >"$out/ax-prompt-$name.txt" 2>&1
      if "$ax" press "$pid" '^(Allow|OK|Open System Settings)$' 1 >>"$timeline" 2>&1; then note "pressed a prompt button in $name"; fi
    done
  done
  sleep 3
}
# Last resort for onboarding: mark it done in the app's settings table while the app is closed.
skip_onboarding_in_db() {
  local db
  db=$(find "$HOME/Library/Application Support" -name app.db -print0 2>/dev/null | xargs -0 ls -t 2>/dev/null | head -1)
  note "onboarding fallback: setting onboarding_needed=false in $db"
  pkill -f "^$(exe_path)"; wait_no_app 20
  sqlite3 "$db" "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES ('onboarding_needed', 'false');" 2>&1 | tee -a "$timeline"
}
install_a() {
  pkill -9 -f "$app/Contents/MacOS/" 2>/dev/null; sleep 1
  local mount; mount=$(mktemp -d)
  hdiutil attach -nobrowse -readonly -mountpoint "$mount" "$dmg" >/dev/null
  rm -rf "$app"
  ditto "$mount/$product.app" "$app"
  hdiutil detach "$mount" >/dev/null
  rm -rf "$pending_dir"
  note "installed A from dmg: installed=$(installed_version) print_package=$(package_version) pending=[$(pending)]"
  grant_tcc
}
start_recording() {
  press '^New note$' 10 || return 1
  sleep 3
  dump new-note
  press '^Record$' 15 || return 1
  local live=0
  has '^Stop$' 45 && live=1
  dump recording
  note "recording live (Stop visible) = $live"
  [[ $live == 1 ]]
}

note "ax trusted: $("$ax" trusted)"
note "audio devices: $(system_profiler SPAudioDataType 2>/dev/null | grep -E '^        [A-Za-z].*:$' | tr -d '\n')"

if [[ "$mode" == explore ]]; then
  install_a
  launch explore-launch1
  wait_window 90 || note 'no window within 90 s'
  sleep 5
  shot explore-01-launched
  dump explore-launch1
  finish_onboarding
  shot explore-02-onboarded
  "$ax" ocr "$out/explore-02-onboarded.png" . >"$out/ocr-explore-02-onboarded.txt" 2>&1
  note "ocr self-test: $(grep -c , "$out/ocr-explore-02-onboarded.txt") text lines read from explore-02-onboarded"
  dump explore-onboarded
  "$ax" menuitems "$(main_pid)" >"$out/ax-menuitems.txt" 2>&1
  cmd_key ,
  sleep 4
  shot explore-03-settings
  dump explore-settings
  press '^Go home$' 5
  sleep 2
  dump explore-home
  live=0; start_recording && live=1
  shot explore-05-recording
  state explore-recording
  check explore-recording-live "$live" 'Stop visible after Record'
  cmd_key q
  sleep 3
  shot explore-06-after-cmd-q
  dump explore-after-cmd-q
  confirm=0; alert_shown explore 8 && confirm=1
  check explore-confirm-shown "$confirm" 'Stop and Quit dialog (AX or OCR)'
  confirm_quit explore
  gone=0; watch_quit explore 90 && gone=1
  shot explore-07-after-quit
  state explore-after-quit
  check explore-quit-exits "$gone" 'app exited'
fi

if [[ "$mode" == prove ]]; then
  # Scenarios 1 and 4 share build A's first session.
  install_a
  ok=0; [[ "$(installed_version)" == "$version_a" ]] && ok=1; check A-installed $ok "installed=$(installed_version)"
  launch L1
  wait_window 90
  finish_onboarding
  shot S1-a-onboarded
  seen_toasts=""
  downloaded=0
  deadline=$((SECONDS + 180))
  while ((SECONDS < deadline)); do
    seen_toasts+=$(toasts)
    [[ -f "$pending_dir/$version_b" ]] && { downloaded=1; break; }
    sleep 1
  done
  state L1-after-download
  check S1-downloaded $downloaded "pending-update holds $(pending)"
  for _ in 1 2 3 4 5 6 7 8; do seen_toasts+=$(toasts); sleep 1; done
  dump S1-after-download
  shot S1-b-downloaded-no-toast
  "$ax" menuitems "$(main_pid)" >"$out/ax-menuitems-after-download.txt" 2>&1
  ok=0; [[ -z "$seen_toasts" ]] && ok=1; check S1-no-update-toast $ok "update-like names seen: $(echo "$seen_toasts" | tr '\n' '/' | head -c 400)"
  ok=0; grep -q 'Restart to Apply Update' "$out/ax-menuitems-after-download.txt" && ok=1; check S1-app-menu-restart-to-apply $ok 'app menu item reads Restart to Apply Update'

  # Scenario 4: quitting during a live recording asks first and skips the install.
  live=0; start_recording && live=1
  shot S4-a-recording
  check S4-recording-live $live 'Record pressed and Stop shown'
  cmd_key q
  sleep 2
  confirm=0; alert_shown S4 10 && confirm=1
  shot S4-b-confirm
  dump S4-confirm
  check S4-confirm-shown $confirm 'A recording is in progress alert (AX or OCR; screenshot S4-b-confirm)'
  confirm_quit S4
  ok=0; watch_quit S4 60 && ok=1
  check S4-quit-exited $ok 'the app exited after the confirmed quit'
  if [[ $ok == 0 ]]; then
    shot S4-c0-still-running-after-confirm
    dump S4-after-confirm
    note 'the confirmed quit did not exit; ending the process so the next launch can be checked'
    pkill -9 -f "^$(exe_path)"; wait_no_app 15
  fi
  sleep 10
  state S4-after-confirmed-quit
  shot S4-c-quit-no-install
  ok=0; [[ "$(installed_version)" == "$version_a" && "$(package_version)" == "$version_a" ]] && ok=1; check S4-no-install-at-quit $ok "installed=$(installed_version) print_package=$(package_version)"
  ok=0; [[ -f "$pending_dir/$version_b" ]] && ok=1; check S4-pending-kept $ok "pending=$(pending)"

  launch L3
  l3=$launched_pid
  sample_launch S4-next-launch 40
  wait_window 60
  sleep 8
  state S4-after-next-launch
  shot S4-d-relaunched-new-version
  dump S4-relaunched
  ok=0; ! grep -q "pid=$l3 " "$out/S4-next-launch-windows.txt" && ok=1; check S4-next-launch-no-old-window $ok "windows of launch pid $l3: $(grep -c "pid=$l3 " "$out/S4-next-launch-windows.txt")"
  ok=0; [[ "$(installed_version)" == "$version_b" ]] && ok=1; check S4-next-launch-installed $ok "installed=$(installed_version)"
  ok=0; running_is "$version_b" && ok=1; check S4-next-launch-runs-new $ok "$(running_version)"
  ok=0; has "Updated to Anarlog $version_b" 5 && ok=1; check S4-updated-notice $ok 'Updated to notice in the AX tree'

  # Scenario 3: an exit without Quit leaves the download for the next launch.
  install_a
  launch L4
  wait_window 90
  downloaded=0; wait_pending "$version_b" 180 && downloaded=1
  sleep 3
  check S3-downloaded $downloaded "pending=$(pending)"
  shot S3-a-downloaded
  cmd_key ,
  ok=0; has '^Restart to Apply Update$' 15 && ok=1
  shot S1-c-settings-restart-to-apply
  dump S1-settings
  check S1-settings-restart-to-apply $ok 'Settings > General shows Restart to Apply Update'
  pkill -9 -f "$app/Contents/MacOS/"
  wait_no_app 15
  state S3-killed
  ok=0; [[ "$(installed_version)" == "$version_a" && -f "$pending_dir/$version_b" ]] && ok=1; check S3-killed-kept-pending $ok "installed=$(installed_version) pending=$(pending)"
  launch L5
  l5=$launched_pid
  sample_launch S3-next-launch 40
  wait_window 60
  sleep 8
  state S3-after-next-launch
  shot S3-b-relaunched-new-version
  dump S3-relaunched
  ok=0; ! grep -q "pid=$l5 " "$out/S3-next-launch-windows.txt" && ok=1; check S3-next-launch-no-old-window $ok "windows of launch pid $l5: $(grep -c "pid=$l5 " "$out/S3-next-launch-windows.txt")"
  ok=0; [[ "$(installed_version)" == "$version_b" ]] && ok=1; check S3-next-launch-installed $ok "installed=$(installed_version)"
  ok=0; running_is "$version_b" && ok=1; check S3-next-launch-runs-new $ok "$(running_version)"

  # Scenario 2: a real Quit (the app menu's Quit item) installs the download and relaunches nothing.
  install_a
  launch L6
  wait_window 90
  downloaded=0; wait_pending "$version_b" 180 && downloaded=1
  sleep 3
  seen_toasts=$(toasts)
  check S2-downloaded $downloaded "pending=$(pending)"
  ok=0; [[ -z "$seen_toasts" ]] && ok=1; check S2-no-update-toast $ok "update-like names: $(echo "$seen_toasts" | tr '\n' '/')"
  shot S2-a-before-quit
  note "app menu Quit: $("$ax" menu "$(main_pid)" '^Quit$' 2>&1)"
  sample_launch S2-quit 40
  state S2-after-quit-40s
  shot S2-b-after-quit
  ok=0; [[ "$(installed_version)" == "$version_b" && "$(package_version)" == "$version_b" ]] && ok=1; check S2-installed-new $ok "installed=$(installed_version) print_package=$(package_version)"
  ok=0; [[ -z "$(app_pids)" ]] && ok=1; check S2-nothing-relaunched $ok "app processes 40 s after quit: $(app_pids | tr '\n' ',')"
  sleep 20
  ok=0; [[ -z "$(app_pids)" ]] && ok=1; check S2-still-closed-60s $ok "app processes 60 s after quit: $(app_pids | tr '\n' ',')"
  state S2-after-quit-60s
  open -a "$app"
  note 'launched with open -a'
  wait_window 90
  sleep 8
  shot S2-c-next-launch-new-version
  dump S2-next-launch
  ok=0; running_is "$version_b" && ok=1; check S2-next-launch-runs-new $ok "$(running_version)"
  ok=0; has "Updated to Anarlog $version_b" 5 && ok=1; check S2-updated-notice $ok 'Updated to notice in the AX tree'
  pkill -9 -f "$app/Contents/MacOS/"
  wait_no_app 15

  # Scenario 6: a link that launches the app while an update is pending is not lost. Signed
  # out, billing/refresh is a no-op refresh without network that answers "Account updated."
  # (or "Configure cloud sign-in..." without cloud). Unknown routes are dropped at intake.
  install_a
  /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$app"
  launch L7
  wait_window 90
  downloaded=0; wait_pending "$version_b" 180 && downloaded=1
  sleep 3
  check S6-downloaded $downloaded "pending=$(pending)"
  pkill -9 -f "$app/Contents/MacOS/"
  wait_no_app 15
  state S6-killed
  case "$channel" in stable) scheme=anarlog ;; *) scheme="anarlog-$channel" ;; esac
  link="$scheme://billing/refresh"
  watch_toast S6 45
  open --stdout "$out/L-S6-link.log" --stderr "$out/L-S6-link.log" "$link" || open "$link"
  note "opened $link with the app closed and $version_b pending"
  sample_launch S6-link-launch 25
  wait_window 60
  wait "$toast_watcher"
  opened=0; [[ -f "$out/S6-toast-seen" ]] && opened=1 && note "S6 toast seen: $(cat "$out/S6-toast-seen")"
  shot S6-a-link-opened
  dump S6-link-launch
  if [[ $opened == 0 ]]; then
    r=$("$ax" ocr "$out/S6-a-link-opened.png" '(?i)account updated|configure cloud sign-in' 2>&1); note "S6 ocr: $r"
    [[ "$r" == *"read '"* ]] && opened=1
  fi
  state S6-after-link-launch
  check S6-link-opened $opened "the app handled $link (its Account updated toast)"
  ok=0; running_is "$version_a" && ok=1; check S6-link-launch-kept-old $ok "the link launch skipped the install: $(running_version)"
  ok=0; [[ -f "$pending_dir/$version_b" ]] && ok=1; check S6-pending-kept $ok "pending=$(pending)"
  pkill -9 -f "$app/Contents/MacOS/"
  wait_no_app 15
  launch L8
  l8=$launched_pid
  sample_launch S6-next-launch 40
  wait_window 60
  sleep 8
  state S6-after-next-launch
  shot S6-b-next-launch-new-version
  ok=0; ! grep -q "pid=$l8 " "$out/S6-next-launch-windows.txt" && ok=1; check S6-next-launch-no-old-window $ok "windows of launch pid $l8: $(grep -c "pid=$l8 " "$out/S6-next-launch-windows.txt")"
  ok=0; [[ "$(installed_version)" == "$version_b" ]] && ok=1; check S6-next-launch-installed $ok "installed=$(installed_version)"
  ok=0; running_is "$version_b" && ok=1; check S6-next-launch-runs-new $ok "$(running_version)"
  pkill -9 -f "$app/Contents/MacOS/"
  wait_no_app 15

  # Control: the same cold link launch with nothing pending shows the link's toast.
  rm -rf "$pending_dir"
  state S6c-before
  watch_toast S6c 45
  open --stdout "$out/L-S6c-link.log" --stderr "$out/L-S6c-link.log" "$link" || open "$link"
  note "opened $link with the app closed and nothing pending"
  wait_window 60
  wait "$toast_watcher"
  opened=0; [[ -f "$out/S6c-toast-seen" ]] && opened=1 && note "S6c toast seen: $(cat "$out/S6c-toast-seen")"
  shot S6c-link-opened-nothing-pending
  if [[ $opened == 0 ]]; then
    r=$("$ax" ocr "$out/S6c-link-opened-nothing-pending.png" '(?i)account updated|configure cloud sign-in' 2>&1); note "S6c ocr: $r"
    [[ "$r" == *"read '"* ]] && opened=1
  fi
  check S6c-control-link-opens-nothing-pending $opened "cold $link launch with nothing pending shows its toast"
  pkill -9 -f "$app/Contents/MacOS/"
fi

note "failed checks: $(grep -c '^FAIL' "$checks" 2>/dev/null || echo 0)"
exit 0
