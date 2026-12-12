#!/usr/bin/env bash
# Installs the desktop DMG, finishes onboarding with the screens fixtures, and screenshots the
# main window on Home with the sidebar expanded and collapsed.
#
#   macos-shots.sh <dmg> <out-dir> <fixtures-dir> <seed.py>
set -uo pipefail

dmg=$1
out=$2
fixtures=$3
seed=$4
mkdir -p "$out"
system_profiler SPDisplaysDataType >"$out/displays.txt" 2>&1 || true

mount=$(mktemp -d)
hdiutil attach -nobrowse -readonly -mountpoint "$mount" "$dmg" >/dev/null
source_app=$(find "$mount" -maxdepth 1 -name '*.app' -print -quit)
app="/Applications/$(basename "$source_app")"
rm -rf "$app"
ditto "$source_app" "$app"
hdiutil detach "$mount" >/dev/null
exe="$app/Contents/MacOS/$(defaults read "$app/Contents/Info" CFBundleExecutable)"
identifier=$(defaults read "$app/Contents/Info" CFBundleIdentifier)
db="$HOME/Library/Application Support/$identifier/app.db"
echo "identifier=$identifier db=$db"
"$exe" --print-package >"$out/print-package.json" 2>/dev/null || true
cat "$out/print-package.json"
python3 -I "$(dirname "$seed")/build_sha.py" "$exe" $EXPECT_SHAS | tee "$out/build-sha.txt"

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
shot() {
  local name=$1 rect
  osascript -e 'tell application "System Events" to set frontmost of (first process whose unix id is '"$pid"') to true' 2>>"$out/osascript.err" || true
  sleep 2
  screencapture -x "$out/$name-screen.png" || true
  rect=$(se 'get {position, size} of window 1' | tr -d ' ')
  echo "$name window position,size: $rect" | tee -a "$out/windows.txt"
  [[ -n "$rect" ]] && screencapture -x -o -R"$rect" "$out/$name.png" || true
}

launch first
wait_for 'Start with permissions' 45 first || echo "::warning::onboarding not seen on first launch"
screencapture -x "$out/first-launch-screen.png" || true
quit
ls -la "$(dirname "$db")" >"$out/data-dir.txt" 2>&1
python3 -I "$seed" "$db" "$fixtures" | tee "$out/seed.txt"

launch second
if ! wait_for 'Hide sidebar' 45 home; then
  screencapture -x "$out/home-failed-screen.png" || true
  echo "::error::Home with the sidebar did not render"
  exit 1
fi
ax_press() {
  osascript <<EOF 2>>"$out/osascript.err"
tell application "System Events" to tell (first process whose unix id is $pid)
  repeat with e in (entire contents of window 1)
    try
      if (description of e) is "$1" or (name of e) is "$1" or (title of e) is "$1" then
        perform action "AXPress" of e
        return "pressed"
      end if
    end try
  end repeat
end tell
return "not found"
EOF
}
sleep 3
shot expanded

# Home pulled on past its top, which shows Open calendar; scrolling down hides it again.
wheel="$(dirname "$seed")/wheel.swift"
read -r wx wy ww wh < <(se 'get {position, size} of window 1' | tr -d ' ' | tr ',' ' ')
if [[ -n "${wh:-}" ]]; then
  px=$((wx + ww * 6 / 10)); py=$((wy + wh * 4 / 10))
  swift "$wheel" "$px" "$py" 30 4 2>>"$out/wheel.err" || echo "::warning::wheel failed"
  sleep 1
  wait_for 'Open calendar' 5 pulled || echo "::warning::Open calendar not in the AX tree after the pull"
  swift "$wheel" 5 5 0 0 2>>"$out/wheel.err" || true
  shot pulled
  swift "$wheel" "$px" "$py" -30 1 2>>"$out/wheel.err" || true
  swift "$wheel" 5 5 0 0 2>>"$out/wheel.err" || true
  sleep 1
fi

pressed=$(ax_press "Hide sidebar")
echo "AX press: $pressed"
if ! wait_for 'Show sidebar' 5 collapsed; then
  echo "AX press did not collapse; trying Cmd+\\"
  osascript -e 'tell application "System Events" to set frontmost of (first process whose unix id is '"$pid"') to true' 2>>"$out/osascript.err" || true
  sleep 1
  osascript -e 'tell application "System Events" to key code 42 using command down' 2>>"$out/osascript.err" || true
  wait_for 'Show sidebar' 10 collapsed || { echo "::error::the sidebar did not collapse"; shot collapse-failed; exit 1; }
fi
sleep 2
shot collapsed
about=$(se 'click menu item "About Anarlog" of menu 1 of menu bar item 2 of menu bar 1' 2>&1) || true
echo "About menu: $about"
sleep 3
screencapture -x "$out/about-screen.png" || true
quit
