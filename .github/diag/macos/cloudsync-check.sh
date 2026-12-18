#!/usr/bin/env bash
# Signed CloudSync gate (ANAR-151) for an installed macOS desktop build from a release run:
# checks that the app and Contents/Frameworks/cloudsync.dylib carry the same Developer ID team,
# that the app runs under the hardened runtime with library validation intact, then launches it
# with an isolated --profile and proves the extension mapped and initialized: lsof shows the
# dylib in the process, the profile's app database gains the extension's own tables, and the log
# has no local-only fallback or SQLx panic. No account, network sync or personal data.
#
#   cloudsync-check.sh <dmg> <out-dir> <side>
set -uo pipefail

dmg=$1
out=$2
side=$3
mkdir -p "$out"
log="$out/cloudsync-log.txt"
res="$out/cloudsync.txt"
: >"$res"
note() { echo "$(date '+%H:%M:%S') $*" | tee -a "$log"; }
check() {
  note "CHECK $2 $1: $3"
  echo "$2 $1: $3" >>"$res"
}

note "side=$side dmg=$(basename "$dmg") $(shasum -a 256 "$dmg" | cut -d' ' -f1)"
sw_vers | tee -a "$log"
mount=$(mktemp -d)
hdiutil attach -nobrowse -readonly -mountpoint "$mount" "$dmg" >/dev/null
source_app=$(find "$mount" -maxdepth 1 -name '*.app' -print -quit)
app="/Applications/$(basename "$source_app")"
rm -rf "$app"
ditto "$source_app" "$app"
hdiutil detach "$mount" >/dev/null
exe="$app/Contents/MacOS/$(defaults read "$app/Contents/Info" CFBundleExecutable)"
lib="$app/Contents/Frameworks/cloudsync.dylib"
note "app=$app version=$(defaults read "$app/Contents/Info" CFBundleShortVersionString) identifier=$(defaults read "$app/Contents/Info" CFBundleIdentifier)"

codesign -dvvv "$app" >"$out/codesign-app.txt" 2>&1
codesign -dvvv "$lib" >"$out/codesign-dylib.txt" 2>&1
codesign -d --entitlements - --xml "$app" >"$out/entitlements.plist" 2>/dev/null
codesign --verify --deep --strict --verbose=2 "$app" >"$out/verify.txt" 2>&1
verify=$?
spctl --assess --type execute --verbose=4 "$app" >"$out/spctl.txt" 2>&1
spctl_rc=$?
cat "$out/codesign-app.txt" "$out/codesign-dylib.txt" "$out/verify.txt" "$out/spctl.txt" >>"$log"
field() { sed -n "s/^$1=//p" "$2" | head -1; }
app_team=$(field TeamIdentifier "$out/codesign-app.txt")
lib_team=$(field TeamIdentifier "$out/codesign-dylib.txt")
app_auth=$(field Authority "$out/codesign-app.txt")
lib_auth=$(field Authority "$out/codesign-dylib.txt")
app_flags=$(grep -o 'flags=0x[0-9a-f]*([^)]*)' "$out/codesign-app.txt" | head -1)
lib_flags=$(grep -o 'flags=0x[0-9a-f]*([^)]*)' "$out/codesign-dylib.txt" | head -1)
note "app: team=$app_team authority=$app_auth $app_flags"
note "dylib: team=$lib_team authority=$lib_auth $lib_flags"
if [[ -f "$lib" && -n "$app_team" && "$app_team" != "not set" && "$app_team" == "$lib_team" ]]; then
  check same-team PASS "app and cloudsync.dylib TeamIdentifier=$app_team"
else
  check same-team FAIL "app TeamIdentifier='$app_team', dylib TeamIdentifier='$lib_team'"
fi
if [[ "$app_auth" == "Developer ID Application:"* && "$lib_auth" == "Developer ID Application:"* ]]; then
  check developer-id PASS "both signed by Developer ID Application (app: $app_auth; dylib: $lib_auth)"
else
  check developer-id FAIL "app authority '$app_auth', dylib authority '$lib_auth'"
fi
if [[ "$app_flags" == *runtime* ]]; then
  check hardened-runtime PASS "app $app_flags"
else
  check hardened-runtime FAIL "app flags '$app_flags'"
fi
if grep -q 'disable-library-validation' "$out/entitlements.plist"; then
  check library-validation FAIL "the app entitlements disable library validation"
else
  check library-validation PASS "no disable-library-validation entitlement ($(grep -o '<key>[^<]*</key>' "$out/entitlements.plist" | sed 's/<[^>]*>//g' | tr '\n' ' '))"
fi
if ((verify == 0)) && ((spctl_rc == 0)); then
  check gatekeeper PASS "codesign --verify --deep --strict ok; spctl: $(grep -o 'source=.*' "$out/spctl.txt" | head -1)"
else
  check gatekeeper FAIL "codesign verify rc=$verify, spctl rc=$spctl_rc: $(tr '\n' ' ' <"$out/spctl.txt")"
fi

profile=$(mktemp -d)/profile
mkdir -p "$profile"
note "launching with --profile $profile"
ANARLOG_DISABLE_SENTRY=1 RUST_LOG=info,ort=warn,tantivy=error "$exe" --profile "$profile" >"$out/cloudsync-app.log" 2>&1 &
pid=$!
mapped=
db_tables=
for i in $(seq 1 90); do
  kill -0 "$pid" 2>/dev/null || break
  if [[ -z "$mapped" ]]; then
    mapped=$(lsof -Fn -p "$pid" 2>/dev/null | sed -n 's/^n//p' | grep -i 'cloudsync' | sort -u | tr '\n' ';')
  fi
  if [[ -z "$db_tables" ]]; then
    while IFS= read -r db; do
      t=$(sqlite3 -readonly "$db" "SELECT group_concat(name, ',') FROM sqlite_master WHERE type = 'table' AND name IN ('cloudsync_site_id', 'cloudsync_settings', 'cloudsync_table_settings', 'cloudsync_schema_versions')" 2>/dev/null)
      [[ -n "$t" ]] && db_tables="$(basename "$db"): $t"
    done < <(find "$profile" -type f \( -name '*.db' -o -name '*.sqlite' -o -name '*.sqlite3' \) 2>/dev/null)
  fi
  [[ -n "$mapped" && -n "$db_tables" && $i -ge 45 ]] && break
  sleep 1
done
alive=no
kill -0 "$pid" 2>/dev/null && alive=yes
sudo lsof -p "$pid" >"$out/lsof.txt" 2>&1 || true
sudo vmmap "$pid" 2>&1 | grep -i cloudsync >"$out/vmmap-cloudsync.txt" || true
find "$profile" -maxdepth 3 -type f | sed "s#$profile/##" | sort >"$out/profile-files.txt"
screencapture -x "$out/cloudsync-screen.png" 2>/dev/null || true
note "alive=$alive after ${i}s"
if [[ "$mapped" == *"$app/Contents/Frameworks/cloudsync.dylib"* ]]; then
  check dylib-mapped PASS "lsof: $mapped"
else
  check dylib-mapped FAIL "lsof shows '${mapped:-nothing}' for cloudsync"
fi
if [[ -n "$db_tables" ]]; then
  check extension-initialized PASS "profile database has the extension's tables ($db_tables)"
else
  check extension-initialized FAIL "no cloudsync internal tables in the profile databases ($(tr '\n' ' ' <"$out/profile-files.txt"))"
fi
bad=$(grep -niE 'local-only mode|cloudsync extension is unavailable|panicked|expected error code|failed to load sqlite-sync|expected sqlite-sync|library load disallowed|not valid for use in process|code signature' "$out/cloudsync-app.log" | head -5)
if [[ "$alive" == yes && -z "$bad" ]]; then
  check no-fallback PASS "still running after ${i}s with no local-only fallback, load error or panic in $(wc -l <"$out/cloudsync-app.log" | tr -d ' ') log lines"
else
  check no-fallback FAIL "alive=$alive; $(echo "$bad" | tr '\n' ' ')"
fi
kill -TERM "$pid" 2>/dev/null
for _ in $(seq 1 20); do kill -0 "$pid" 2>/dev/null || break; sleep 1; done
kill -KILL "$pid" 2>/dev/null || true
wait "$pid" 2>/dev/null
rm -rf "$profile"
cat "$res"
! grep -q '^FAIL' "$res"
