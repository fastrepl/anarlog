#!/usr/bin/env bash

set -euo pipefail

if [[ ${EAS_BUILD_PLATFORM:-} != ios || -z ${SENTRY_AUTH_TOKEN:-} || ${SENTRY_DISABLE_AUTO_UPLOAD:-} == true ]]; then
  exit 0
fi
cd "$(dirname "${BASH_SOURCE[0]}")/.."

shopt -s nullglob
archives=(ios/build/*.dSYM.zip)
if ((${#archives[@]} == 0)); then
  echo "No dSYM archive found in apps/mobile/ios/build" >&2
  exit 1
fi

dsyms=$(mktemp -d)
trap 'rm -rf "$dsyms"' EXIT
for archive in "${archives[@]}"; do
  unzip -q "$archive" -d "$dsyms"
done

sentry_cli=${SENTRY_CLI_EXECUTABLE:-$(node --print "require('path').join(require('path').dirname(require.resolve('@sentry/cli/package.json', { paths: [require.resolve('@sentry/react-native/package.json')] })), 'bin', 'sentry-cli')")}
"$sentry_cli" debug-files upload "$dsyms"
