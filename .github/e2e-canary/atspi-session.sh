#!/usr/bin/env bash
# Runs inside dbus-run-session: starts the AT-SPI bus and registry, sets
# org.a11y.Status.IsEnabled=true (accesskit_unix publishes nothing until it is), reads it back,
# checks the registry answers on the a11y bus, then runs the given command with all of it live.
set -euo pipefail
logs="${RUNNER_TEMP:?}/canary/logs"
# The daemons get their own log files: inheriting stdout would keep a caller's $(...) open forever.
/usr/libexec/at-spi-bus-launcher --launch-immediately > "$logs/at-spi-bus-launcher.log" 2>&1 &
launcher=$!
sleep 1
/usr/libexec/at-spi2-registryd > "$logs/at-spi2-registryd.log" 2>&1 &
registry=$!
trap 'kill "$registry" "$launcher" 2> /dev/null || true' EXIT
sleep 1
# --print-reply matters: without it dbus-send flags the call no-reply and the launcher drops the Set.
dbus-send --session --print-reply --dest=org.a11y.Bus /org/a11y/bus org.freedesktop.DBus.Properties.Set \
  string:org.a11y.Status string:IsEnabled variant:boolean:true > /dev/null
enabled=$(dbus-send --session --print-reply --dest=org.a11y.Bus /org/a11y/bus \
  org.freedesktop.DBus.Properties.Get string:org.a11y.Status string:IsEnabled | awk '/boolean/ { print $3 }')
echo "is-enabled=$enabled"
bus=$(dbus-send --session --print-reply --dest=org.a11y.Bus /org/a11y/bus org.a11y.Bus.GetAddress | awk -F'"' '/string/ { print $2 }')
echo "a11y-bus=$bus"
children=$(dbus-send --bus="$bus" --print-reply --dest=org.a11y.atspi.Registry /org/a11y/atspi/accessible/root \
  org.freedesktop.DBus.Properties.Get string:org.a11y.atspi.Accessible string:ChildCount | awk '/int32/ { print $3 }')
echo "registry-root-children=$children"
"$@"
