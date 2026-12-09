#!/usr/bin/env bash
# Installs the desktop .deb with apt and checks that the app reports the expected package and
# launches to the first onboarding screen in a throwaway desktop session.
#
#   linux.sh <deb> <channel> <version> <out-dir> <python>
set -euo pipefail

deb=$(realpath "$1")
channel=$2
version=$3
out=$(realpath -m "$4")
python=$5
here=$(dirname "$(realpath "$0")")
mkdir -p "$out"

sudo apt-get install -y "$deb" >"$out/apt.log" 2>&1
package=$(dpkg-deb --field "$deb" Package)
exe=$(dpkg -L "$package" | grep -m1 '^/usr/bin/')

failures=()
if "$exe" --print-package >"$out/print-package.json" 2>"$out/print-package.err"; then
  jq -e --arg channel "$channel" --arg version "$version" \
    '.channel == $channel and .version == $version and .bundle_type == "Deb" and .resources != null' \
    "$out/print-package.json" >/dev/null ||
    failures+=("--print-package reported $(jq -c . "$out/print-package.json"), expected $channel $version Deb with resources")
else
  failures+=("--print-package failed")
fi
"$here/../desktop-e2e-linux/session.sh" "$out" "$python" "$here/linux.py" --app "$exe" --out "$out" ||
  failures+=("the app did not launch to the first onboarding screen (see linux.log)")

for failure in "${failures[@]}"; do echo "::error::$failure"; done
[[ ${#failures[@]} -eq 0 ]]
