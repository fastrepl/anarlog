#!/usr/bin/env bash
# Installs the desktop .deb, finishes onboarding with the screens fixtures, and screenshots the
# main window on Home with the sidebar expanded and collapsed in a throwaway desktop session.
#
#   linux-shots.sh <deb> <out-dir> <fixtures-dir> <python>
set -euo pipefail

deb=$(realpath "$1")
out=$(realpath -m "$2")
fixtures=$(realpath "$3")
python=$4
here=$(dirname "$(realpath "$0")")
mkdir -p "$out"

sudo apt-get install -y "$deb" >"$out/apt.log" 2>&1
package=$(dpkg-deb --field "$deb" Package)
"/usr/bin/$package" --print-package >"$out/print-package.json" 2>/dev/null || true
cat "$out/print-package.json"
python3 -I "$here/build_sha.py" "/usr/bin/$package" $EXPECT_SHAS | tee "$out/build-sha.txt"
"$here/../desktop-e2e-linux/session.sh" "$out" "$python" "$here/linux_shots.py" \
  --app "/usr/bin/$package" --out "$out" --fixtures "$fixtures" --seed "$here/seed_home.py"
