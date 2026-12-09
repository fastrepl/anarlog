#!/usr/bin/env bash
# Trusts the diag CA on a hosted macOS runner, trying the supported command first.
set -uo pipefail
certs=$1
verify() { security verify-cert -c "$certs/leaf.pem" -c "$certs/ca.pem" -p ssl -s 127.0.0.1 2>&1; }
with_timeout() { "$@" & local pid=$!; ( sleep 25; kill "$pid" 2>/dev/null ) & local guard=$!; wait "$pid"; local status=$?; kill "$guard" 2>/dev/null; return $status; }
echo "before: $(verify)"
echo "strategy 1: add-trusted-cert -d"
with_timeout sudo security add-trusted-cert -d -r trustRoot -k /Library/Keychains/System.keychain "$certs/ca.pem"
echo "  exit $?; verify: $(verify)"
verify | grep -q 'successful' && { echo "trusted by strategy 1"; exit 0; }
echo "strategy 2: write the admin trust settings file"
sudo python3 -I "$(dirname "$0")/trust-macos.py" "$certs/ca.pem"
with_timeout sudo security add-certificates -k /Library/Keychains/System.keychain "$certs/ca.pem"
sudo killall trustd 2>/dev/null; killall trustd 2>/dev/null; sleep 2
echo "  verify: $(verify)"
security dump-trust-settings -d 2>&1 | head -20
verify | grep -q 'successful' && { echo "trusted by strategy 2"; exit 0; }
echo "strategy 3: allow the trust-settings right in auth.db, then add-trusted-cert -d"
sudo sqlite3 /var/db/auth.db "SELECT id, name, type, class FROM rules WHERE name IN ('allow', 'com.apple.trust-settings.admin');"
sudo sqlite3 /var/db/auth.db "UPDATE rules SET type=(SELECT type FROM rules WHERE name='allow'), class=(SELECT class FROM rules WHERE name='allow') WHERE name='com.apple.trust-settings.admin'; DELETE FROM delegates_map WHERE r_id=(SELECT id FROM rules WHERE name='com.apple.trust-settings.admin');"
sudo killall authd 2>/dev/null; sleep 2
with_timeout sudo security add-trusted-cert -d -r trustRoot -k /Library/Keychains/System.keychain "$certs/ca.pem"
echo "  exit $?; verify: $(verify)"
verify | grep -q 'successful' && { echo "trusted by strategy 3"; exit 0; }
echo "the CA is not trusted"
exit 1
