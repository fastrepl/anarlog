#!/usr/bin/env bash
# After a stable release is published, installs the previous signed stable build and lets its own
# updater move it to the new version from the live stable feed, exactly as a user's copy would:
# launch, wait for the update to be downloaded and staged, quit, relaunch, and confirm the bundle
# on disk is the new, still signed and notarized version. Presses nothing in the app; the tray
# menu is only opened and closed to read the update row. Outcomes: PASS, FAIL (the product behaved
# wrongly) or INCONCLUSIVE (a signal was missing, e.g. the feed did not offer the new version yet).
#
#   upgrade-check.sh <old-dmg> <old-version> <new-version> <out-dir>
set -uo pipefail

dmg=$1
old=$2
new=$3
out=$4
mkdir -p "$out"
log="$out/upgrade-log.txt"
checks="$out/upgrade-checks.txt"
: >"$checks"
note() { echo "$(date '+%H:%M:%S') $*" | tee -a "$log"; }
check() {
  note "CHECK $2 $1: $3"
  echo "$2 $1: $3" >>"$checks"
}
finish() {
  note "summary: $(cut -d' ' -f1 "$checks" | sort | uniq -c | tr '\n' ' ')"
  grep -q '^FAIL' "$checks" && exit 1
  exit 0
}

mount=$(mktemp -d)
hdiutil attach -nobrowse -readonly -mountpoint "$mount" "$dmg" >/dev/null
source_app=$(find "$mount" -maxdepth 1 -name '*.app' -print -quit)
app="/Applications/$(basename "$source_app")"
rm -rf "$app"
ditto "$source_app" "$app"
hdiutil detach "$mount" >/dev/null
plist="$app/Contents/Info"
exe="$app/Contents/MacOS/$(defaults read "$plist" CFBundleExecutable)"
identifier=$(defaults read "$plist" CFBundleIdentifier)
installed=$(defaults read "$plist" CFBundleShortVersionString)
if [[ "$installed" != "$old" ]]; then
  check install FAIL "installed $installed, expected $old"
  finish
fi
check install PASS "installed $identifier $installed"

arch=$(uname -m | sed 's/arm64/aarch64/')
feed="https://desktop.anarlog.so/update/darwin-$arch/$old?channel=stable"
code=$(curl -sL -o "$out/feed.json" -w '%{http_code}' "$feed")
offered=$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1])).get("version",""))' "$out/feed.json" 2>/dev/null)
note "feed $feed -> HTTP $code version '${offered}'"
if [[ "$code" != 200 || "$offered" != "$new" ]]; then
  check feed INCONCLUSIVE "the live feed offers '${offered:-nothing}' (HTTP $code) to $old, not $new; no upgrade to observe"
  finish
fi
check feed PASS "the live feed offers $new to $old"

pid=""
start_app() {
  ANARLOG_DISABLE_SENTRY=1 "$exe" >>"$out/app-$1.txt" 2>&1 &
  pid=$!
  note "launched $1 pid $pid"
}
stop_app() {
  kill "$pid" 2>/dev/null
  for _ in $(seq 1 30); do kill -0 "$pid" 2>/dev/null || break; sleep 1; done
  kill -9 "$pid" 2>/dev/null || true
}
tray_row() {
  osascript - "$pid" 2>>"$out/osascript.err" <<'EOF'
on run argv
  tell application "System Events"
    set target to menu bar item 1 of menu bar 2 of (first process whose unix id is (item 1 of argv as integer))
    ignoring application responses
      perform action "AXPress" of target
    end ignoring
    delay 1
    set row to ""
    try
      repeat with i in (menu items of menu 1 of target)
        if title of i is in {"Check for Updates", "Downloading...", "Restart to Apply Update"} then set row to title of i
      end repeat
    end try
    key code 53
    return row
  end tell
end run
EOF
}
support="$HOME/Library/Application Support"
pending() { find "$HOME/Library/Caches" "$support" -maxdepth 4 -type f -path "*/pending-update/$new" -print -quit 2>/dev/null; }

start_app first
staged=""
for i in $(seq 1 45); do
  sleep 20
  row=$(tray_row)
  file=$(pending)
  note "t=$((i * 20))s tray='${row:-?}' pending='${file:-none}' partial='$(find "$HOME/Library/Caches" "$support" -maxdepth 4 -path '*/pending-update/.partial' -print -quit 2>/dev/null)'"
  if [[ -n "$file" ]]; then
    staged=1
    break
  fi
  kill -0 "$pid" 2>/dev/null || { check first-run FAIL "$old exited while waiting for the update"; finish; }
done
screencapture -x "$out/staged-screen.png" || true
if [[ -z "$staged" ]]; then
  check stage FAIL "$old did not stage $new within 15 min although the feed offers it"
  stop_app
  finish
fi
check stage PASS "$old staged $new (tray '${row:-?}')"
stop_app
sleep 3

start_app second
version=""
for _ in $(seq 1 60); do
  sleep 3
  version=$(defaults read "$plist" CFBundleShortVersionString 2>/dev/null)
  [[ "$version" == "$new" ]] && break
done
sleep 20
screencapture -x "$out/after-relaunch-screen.png" || true
if [[ "$version" != "$new" ]]; then
  check install-on-launch FAIL "the bundle is still $version after relaunching with $new staged"
  finish
fi
check install-on-launch PASS "relaunching installed $new into $app"
codesign --verify --deep --strict "$app" >"$out/codesign.txt" 2>&1 &&
  check signature PASS "codesign accepts the updated bundle" ||
  check signature FAIL "codesign rejects the updated bundle"
spctl --assess --type execute -vv "$app" >"$out/spctl.txt" 2>&1
grep -q 'source=Notarized Developer ID' "$out/spctl.txt" &&
  check notarization PASS "Gatekeeper reports a notarized Developer ID app" ||
  check notarization FAIL "Gatekeeper does not report a notarized Developer ID app"
"$exe" --print-package >"$out/print-package.json" 2>/dev/null
grep -q "\"version\":\"$new\"" <(tr -d ' \n' <"$out/print-package.json") &&
  check package PASS "--print-package reports $new" ||
  check package FAIL "--print-package reports $(tr -d '\n' <"$out/print-package.json")"
running=$(pgrep -f "$app/Contents/MacOS/" | head -1)
if [[ -n "$running" ]]; then
  check relaunch PASS "the updated app is running (pid $running)"
  kill "$running" 2>/dev/null || true
else
  check relaunch INCONCLUSIVE "no updated app process after install; launch it manually to compare"
fi
pkill -f "$app/Contents/MacOS/" 2>/dev/null || true
finish
