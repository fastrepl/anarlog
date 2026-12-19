#!/usr/bin/env bash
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
exe="/usr/bin/$package"

failures=()
if "$exe" --print-package >"$out/print-package.json" 2>"$out/print-package.err"; then
  jq -e --arg channel "$channel" --arg version "$version" \
    '.channel == $channel and .version == $version and .bundle_type == "Deb" and .resources != null' \
    "$out/print-package.json" >/dev/null &&
    [[ -d "$(jq -r .resources "$out/print-package.json")" ]] ||
    failures+=("--print-package reported $(jq -c . "$out/print-package.json"), expected $channel $version Deb with an existing resources directory")
else
  failures+=("--print-package failed")
fi
if "$here/../desktop-e2e-linux/session.sh" "$out" "$python" "$here/linux.py" --app "$exe" --out "$out"; then
  [[ "$(tail -n 1 "$out/title-bar-drag.txt")" == moved ]] ||
    failures+=("dragging the title bar did not move the window (see title-bar-drag.txt)")
else
  failures+=("the app did not launch to the first onboarding screen (see linux.log)")
fi

for failure in "${failures[@]}"; do echo "::error::$failure"; done
[[ ${#failures[@]} -eq 0 ]]
