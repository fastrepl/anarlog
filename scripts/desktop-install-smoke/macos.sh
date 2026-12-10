#!/usr/bin/env bash
# Installs the desktop DMG into /Applications and checks that the app passes Gatekeeper, reports
# the expected package, and launches to the first onboarding screen in its accessibility tree.
#
#   macos.sh <dmg> <channel> <version> <out-dir>
set -euo pipefail

dmg=$1
channel=$2
version=$3
out=$4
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
kill -0 "$pid" 2>/dev/null || fail "the app exited during the smoke test"
kill "$pid" 2>/dev/null || true
finish
