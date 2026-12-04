#!/usr/bin/env bash
# TCC.db helpers for the canary. Hosted macOS images run with SIP off, so root can write both
# databases; macOS 27 is reported to block this, which is what the canary measures.
#   tcc.sh show                      rows for the canary's services in both databases
#   tcc.sh grant CLIENTS_FILE SVC... insert, read back and restart tccd; exits 1 if any write fails
set -uo pipefail

SYSTEM_DB="/Library/Application Support/com.apple.TCC/TCC.db"
USER_DB="$HOME/Library/Application Support/com.apple.TCC/TCC.db"
if ! sudo test -e "$USER_DB"; then
  found=$(sudo lsof -a -c tccd -u "$(id -un)" -Fn 2> /dev/null | sed -n 's/^n//p' | grep -E '\.db$' | grep -v REG.db | head -1 || true)
  [ -n "$found" ] || found=$(sudo find "$HOME/Library" /private/var/db -name 'TCC.db' 2> /dev/null | head -1 || true)
  [ -n "$found" ] && USER_DB="$found"
fi
DATABASES=("$SYSTEM_DB" "$USER_DB")
[ -n "${TCC_SYSTEM_ONLY:-}" ] && DATABASES=("$SYSTEM_DB")
SERVICES_SQL="'kTCCServiceAccessibility','kTCCServiceMicrophone','kTCCServiceAudioCapture','kTCCServiceScreenCapture'"

# sql DB STATEMENT: one statement with a busy timeout, retried while tccd holds the lock.
sql() {
  local db="$1" statement="$2" attempt out
  for attempt in 1 2 3 4 5; do
    if out=$(sudo sqlite3 -cmd ".timeout 10000" "$db" "$statement" 2>&1); then
      printf '%s' "$out"
      return 0
    fi
    echo "sqlite attempt $attempt on $db failed: $out" >&2
    case "$out" in *locked*) sleep $((attempt * 2)) ;; *) break ;; esac
  done
  printf '%s' "$out"
  return 1
}

show() {
  for db in "${DATABASES[@]}"; do
    echo "== $db"
    sudo ls -le "$db" 2>&1 || true
    sql "$db" "SELECT service, client, client_type, auth_value, auth_reason FROM access WHERE service IN ($SERVICES_SQL) ORDER BY service, client;" || true
    echo
  done
}

grant() {
  local clients_file="$1"
  shift
  local failures=0 writes=0 db client service quoted row out
  for db in "${DATABASES[@]}"; do
    while IFS= read -r client; do
      [ -n "$client" ] || continue
      quoted=${client//\'/\'\'}
      for service in "$@"; do
        writes=$((writes + 1))
        if ! out=$(sql "$db" "INSERT OR REPLACE INTO access(service,client,client_type,auth_value,auth_reason,auth_version,csreq,policy_id,indirect_object_identifier_type,indirect_object_identifier,indirect_object_code_identity,flags,last_modified) VALUES('$service','$quoted',1,2,4,1,NULL,NULL,0,'UNUSED',NULL,0,$(date +%s));"); then
          echo "WRITE-FAIL $db $service $client: $out"
          failures=$((failures + 1))
          continue
        fi
        row=$(sql "$db" "SELECT auth_value FROM access WHERE service='$service' AND client='$quoted' AND client_type=1;")
        if [ "$row" = "2" ]; then
          echo "granted $service -> $client in $db"
        else
          echo "READBACK-FAIL $db $service $client: '$row'"
          failures=$((failures + 1))
        fi
      done
    done < "$clients_file"
  done
  # Both the system daemon and the per-user agent cache decisions.
  sudo launchctl kickstart -k system/com.apple.tccd 2>&1 || sudo killall tccd 2>&1 || true
  launchctl kickstart -k "gui/$(id -u)/com.apple.tccd" 2>&1 || killall tccd 2>&1 || true
  sleep 3
  echo "tcc-writes=$writes tcc-failures=$failures"
  [ "$failures" -eq 0 ]
}

case "${1:-}" in
  show) show ;;
  grant) shift; grant "$@" ;;
  *) echo "usage: tcc.sh show | grant CLIENTS_FILE SERVICE..." >&2; exit 64 ;;
esac
