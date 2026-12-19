#!/usr/bin/env bash
set -euo pipefail

dmg=$1
channel=$2
version=$3
out=$4
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"

failures=()
fail() {
  echo "::error::$1"
  failures+=("$1")
}
finish() {
  if [[ ${#failures[@]} -eq 0 ]]; then
    echo "Smoke test passed for $channel $version"
    exit 0
  fi
  exit 1
}

mount=$(mktemp -d)
hdiutil attach -nobrowse -readonly -mountpoint "$mount" "$dmg" >/dev/null
source_app=$(find "$mount" -maxdepth 1 -name '*.app' -print -quit)
if [[ -z "$source_app" ]]; then
  hdiutil detach "$mount" >/dev/null
  fail "$dmg holds no app"
  finish
fi
app="/Applications/$(basename "$source_app")"
rm -rf "$app"
ditto "$source_app" "$app"
hdiutil detach "$mount" >/dev/null

codesign --verify --deep --strict "$app" >"$out/codesign.txt" 2>&1 || fail "codesign rejected $app"
spctl --assess --type execute -vv "$app" >"$out/spctl.txt" 2>&1 || fail "Gatekeeper rejected $app"
grep -q 'source=Notarized Developer ID' "$out/spctl.txt" || fail "$app is not notarized"

exe="$app/Contents/MacOS/$(defaults read "$app/Contents/Info" CFBundleExecutable)"
if "$exe" --print-package >"$out/print-package.json" 2>"$out/print-package.err"; then
  jq -e --arg channel "$channel" --arg version "$version" \
    '.channel == $channel and .version == $version and .bundle_type == "App" and .resources != null' \
    "$out/print-package.json" >/dev/null &&
    [[ -d "$(jq -r .resources "$out/print-package.json")" ]] ||
    fail "--print-package reported $(jq -c . "$out/print-package.json"), expected $channel $version App with an existing resources directory"
else
  fail "--print-package failed"
fi

ANARLOG_DISABLE_SENTRY=1 "$exe" >"$out/app.log" 2>&1 &
pid=$!
welcome=false
for _ in $(seq 1 45); do
  if osascript -e "tell application \"System Events\" to tell (first process whose unix id is $pid) to get entire contents of window 1" \
    >"$out/accessibility.txt" 2>"$out/osascript.err" && grep -q 'Start with permissions' "$out/accessibility.txt"; then
    welcome=true
    break
  fi
  kill -0 "$pid" 2>/dev/null || break
  sleep 2
done
screencapture -x "$out/launched.png" || true
$welcome || fail "the first onboarding screen ('Start with permissions') did not render within 90 s"

se() { osascript -e "tell application \"System Events\" to tell (first process whose unix id is $pid) to $1" 2>>"$out/osascript.err"; }
frame() { se 'get {position, size} of window 1' | tr -d ' ' | tr ',' ' ' | grep -E '^-?[0-9]+ -?[0-9]+ [0-9]+ [0-9]+$'; }
moved=false
problem="dragging the title bar did not move the window (see title-bar-drag.txt)"
if $welcome; then
  se 'set frontmost to true' >/dev/null || true
  sleep 0.5
  for spot in "45 16" "45 24" "60 16" "30 16"; do
    read -r percent offset <<<"$spot"
    read -r x0 y0 w0 h0 < <(frame) || { problem="could not read the window frame (see osascript.err)"; break; }
    x=$((x0 + w0 * percent / 100))
    y=$((y0 + offset))
    swift "$here/drag.swift" "$x" "$y" $((x + 144)) $((y + 96)) 2>>"$out/drag.err" ||
      { problem="the drag helper failed (see drag.err)"; break; }
    read -r x1 y1 w1 h1 < <(frame) || { problem="could not read the window frame (see osascript.err)"; break; }
    echo "pressed ($x,$y) and dragged by (144,96): $x0,$y0 ${w0}x$h0 -> $x1,$y1 ${w1}x$h1" >>"$out/title-bar-drag.txt"
    if [[ "$x1 $y1" != "$x0 $y0" && "$w1 $h1" == "$w0 $h0" ]]; then
      moved=true
      break
    fi
  done
  screencapture -x "$out/dragged.png" || true
  $moved || { echo "$problem" >>"$out/title-bar-drag.txt"; fail "$problem"; }
fi
kill -0 "$pid" 2>/dev/null || fail "the app exited during the smoke test"
kill "$pid" 2>/dev/null || true
finish
