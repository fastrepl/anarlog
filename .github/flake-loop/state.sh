#!/usr/bin/env bash
# Throwaway: names of global state outside the a11y harness's temp profile. Never secret values.
label=$1
out=$2
marker=${3:-}
pattern='hypr|anarlog|char|fastrepl|gpui|desktop|a11y|zed|speech|soniqo|whisper'
{
  echo "===== $label $(date -u +%H:%M:%S)"
  echo "--- keychains"
  perl -e 'alarm shift; exec @ARGV' 30 security list-keychains 2>&1
  echo "--- keychain item names (svce/acct/labl/srvr attributes only; no item data)"
  perl -e 'alarm shift; exec @ARGV' 60 security dump-keychain 2>/dev/null \
    | grep -E '^ +"(svce|acct|labl|srvr)"<blob>=' \
    | sed -E 's/<blob>=0x[0-9A-Fa-f]+ +/<blob>=/' \
    | sort | uniq -c | sort -rn | head -150
  echo "--- defaults domains (filtered)"
  defaults domains 2>/dev/null | tr ',' '\n' | sed 's/^ *//' | grep -i -E "$pattern"
  echo "--- ~/Library/Preferences (filtered)"
  ls -la ~/Library/Preferences 2>/dev/null | grep -i -E "$pattern"
  echo "--- ~/Library/Application Support"
  ls -la ~/Library/Application\ Support 2>/dev/null
  echo "--- ~/Library/Caches (filtered)"
  ls -la ~/Library/Caches 2>/dev/null | grep -i -E "$pattern"
  echo "--- app dirs (depth 3)"
  for d in ~/Library/Application\ Support/com.hyprnote* ~/Library/Application\ Support/*narlog* ~/Library/Application\ Support/com.fastrepl* ~/Library/Caches/com.hyprnote* ~/.anarlog ~/.hyprnote ~/.config/anarlog; do
    [ -e "$d" ] && find "$d" -maxdepth 3 2>/dev/null | head -100
  done
  if [ -n "$marker" ]; then
    echo "--- under HOME, newer than marker (work/cargo/rustup/Developer/Logs pruned)"
    perl -e 'alarm shift; exec @ARGV' 120 find "$HOME" -xdev \( -path "$HOME/work" -o -path "$HOME/.cargo" -o -path "$HOME/.rustup" -o -path "$HOME/Library/Developer" -o -path "$HOME/Library/Logs" \) -prune -o -newer "$marker" -print 2>/dev/null | head -300
    echo "--- /tmp and TMPDIR top level, newer than marker"
    find /tmp/ "${TMPDIR:-/tmp}/" -maxdepth 1 -newer "$marker" 2>/dev/null | head -100
  fi
  echo "--- test processes still running"
  ps -axo pid,etime,pcpu,command | grep -E 'target/debug/deps' | grep -v grep | head -20
} >> "$out" 2>&1
