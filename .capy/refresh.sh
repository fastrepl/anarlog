#!/usr/bin/env bash
# Capy refresh: reinstall only when the install inputs changed since the last install.
set -euo pipefail
cd "$(dirname "$0")/.."
. .capy/lib.sh

stamp="$(install_inputs_hash)"
if [ "$(cat "$ANARLOG_CAPY_STATE/install-inputs" 2>/dev/null)" = "$stamp" ]; then
  exit 0
fi
bash .capy/tools.sh
pnpm install --frozen-lockfile
mkdir -p "$ANARLOG_CAPY_STATE"
echo "$stamp" >"$ANARLOG_CAPY_STATE/install-inputs"
