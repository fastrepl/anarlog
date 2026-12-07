#!/usr/bin/env bash
# Capy initialize: tools, the frozen install and warm caches, captured by the snapshot.
set -euo pipefail
cd "$(dirname "$0")/.."
. .capy/lib.sh

bash .capy/tools.sh

pnpm install --frozen-lockfile
# Web checks and dev need the shared UI build first.
pnpm -F @anlg/ui build
# Warm the cargo caches for the Linux-buildable crates so first checks compile incrementally.
cargo check --locked -p api -p anarlog-cli
(cd apps/desktop-gpui && cargo check --locked)

mkdir -p "$ANARLOG_CAPY_STATE"
install_inputs_hash >"$ANARLOG_CAPY_STATE/install-inputs"
