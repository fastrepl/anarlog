#!/usr/bin/env bash
# SCRATCH (ANAR-106): screenshots a debug build's main window, then its Settings window on
# General, AI or Voice and Intelligence, and each AI page's Add model. Team is locked without
# Pro, and clicking it opens the upgrade page in the browser.
#
#   macos.sh <exe> <out-dir> <seed.py>
set -uo pipefail

exe=$1
out=$2
seed=$3
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
profile=$(mktemp -d)/profile
mkdir -p "$profile"
db="$profile/library.sqlite"

pid=
se() { osascript -e "tell application \"System Events\" to tell (first process whose unix id is $pid) to $1" 2>>"$out/osascript.err"; }
pointer() { swift "$here/pointer.swift" "$@" 2>>"$out/pointer.err"; }
launch() {
  ANARLOG_DISABLE_SENTRY=1 ANLG_SCRATCH_SETTINGS="$2" "$exe" --profile "$profile" >>"$out/app-$1.log" 2>&1 &
  pid=$!
}
wait_for() {
  local text=$1 tries=$2 name=$3
  for _ in $(seq 1 "$tries"); do
    if se "get entire contents of window 1" >"$out/ax-$name.txt" && grep -q "$text" "$out/ax-$name.txt"; then
      return 0
    fi
    kill -0 "$pid" 2>/dev/null || return 1
    sleep 2
  done
  return 1
}
quit() {
  kill "$pid" 2>/dev/null || true
  for _ in $(seq 1 30); do kill -0 "$pid" 2>/dev/null || break; sleep 1; done
  kill -9 "$pid" 2>/dev/null || true
  sleep 2
}
shot() {
  local name=$1 rect
  sleep 2
  screencapture -x "$out/$name-screen.png" || true
  rect=$(se 'get {position, size} of window 1' | tr -d ' ')
  echo "$name window position,size: $rect" | tee -a "$out/windows.txt"
  [[ -n "$rect" ]] && screencapture -x -o -R"$rect" "$out/$name.png" || true
}
# "x y w h" of the first element of window 1 whose role is $1 ("*" for any) and whose name or
# description is $2, or starts with it when $3 is "prefix".
ax_rect() {
  osascript - "$pid" "$1" "$2" "${3:-}" 2>>"$out/osascript.err" <<'EOF'
on run argv
  set thePid to (item 1 of argv) as integer
  set theRole to item 2 of argv
  set theName to item 3 of argv
  set prefix to (item 4 of argv) is "prefix"
  tell application "System Events" to tell (first process whose unix id is thePid)
    set els to entire contents of window 1
    repeat with e in els
      try
        if theRole is "*" or role of e is theRole then
          set n to ""
          set d to ""
          try
            set n to (name of e) as text
          end try
          try
            set d to (description of e) as text
          end try
          if n is not theName and not (prefix and n starts with theName) then set n to d
          if n is theName or (prefix and n starts with theName) then
            set p to position of e
            set s to size of e
            return ((item 1 of p) as integer as text) & " " & ((item 2 of p) as integer as text) & " " & ((item 1 of s) as integer as text) & " " & ((item 2 of s) as integer as text) & " " & n
          end if
        end if
      end try
    end repeat
  end tell
  return ""
end run
EOF
}
center() {
  local rect
  rect=$(ax_rect "$@")
  echo "$*: $rect" >>"$out/elements.txt"
  [[ -n "$rect" ]] || { echo "::warning::$*: not found"; return 1; }
  read -r x y w h _ <<<"$rect"
  cx=$((x + w / 2))
  cy=$((y + h / 2))
}
hover() { center "$@" && pointer move "$cx" "$cy"; }
click() { center "$@" && pointer click "$cx" "$cy"; }
away() { pointer move 5 5; }

pointer trust | tee "$out/trust.txt"
launch first ""
for _ in $(seq 1 60); do [[ -f "$db" ]] && break; sleep 2; done
sleep 15
quit
python3 -I "$seed" "$db" | tee "$out/seed.txt"

front() {
  osascript -e 'tell application "System Events" to set frontmost of (first process whose unix id is '"$pid"') to true' 2>>"$out/osascript.err" || true
  se 'set position of window 1 to {40, 60}'
  se 'set size of window 1 to {1180, 880}'
  sleep 5
  away
}

launch home ""
wait_for 'Settings' 60 home || echo "::warning::home: the workspace did not show"
front
shot macos-home
quit

launch settings app
wait_for 'Search settings' 60 settings || echo "::warning::settings: Settings did not show"
front
shot macos-settings-general

click '*' AI && away && shot macos-settings-ai
for page in Voice Intelligence; do
  name=$(tr '[:upper:]' '[:lower:]' <<<"$page")
  if click '*' "$page"; then
    away
    shot "macos-settings-$name"
    if click '*' 'Add model'; then
      away
      shot "macos-settings-$name-add-model"
      click '*' Cancel || se 'key code 53'
      away
      sleep 1
    fi
  fi
done
se 'get entire contents of window 1' >"$out/ax-final.txt"
quit
