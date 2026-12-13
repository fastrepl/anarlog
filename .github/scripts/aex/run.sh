set -x
swiftc -O -o /tmp/raw raw.swift && /tmp/raw; echo "raw exit $?"
mkdir -p /tmp/AET.app/Contents/MacOS
swiftc -O -o /tmp/AET.app/Contents/MacOS/aet aeapp.swift
cat > /tmp/AET.app/Contents/Info.plist <<'P'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>so.anarlog.aetest</string>
<key>CFBundleExecutable</key><string>aet</string>
<key>CFBundleName</key><string>AET</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>LSUIElement</key><true/>
</dict></plist>
P
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f /tmp/AET.app
for mode in success exit terminate cancel; do
  echo "=== $mode"
  for i in 1 2 3; do
    /tmp/AET.app/Contents/MacOS/aet $mode > /tmp/aet.log 2>&1 &
    pid=$!
    sleep 2
    t0=$(python3 -c 'import time;print(time.time()*1000)')
    out=$(osascript -e 'tell application id "so.anarlog.aetest" to quit' 2>&1); rc=$?
    t1=$(python3 -c 'import time;print(time.time()*1000)')
    sleep 0.3
    alive=$(kill -0 $pid 2>/dev/null && echo alive || echo exited)
    echo "MODE=$mode run=$i rc=$rc ms=$(python3 -c "print(round($t1-$t0))") out=[$out] app=$alive"
    cat /tmp/aet.log
    [ $mode = cancel ] && osascript -e 'tell application id "so.anarlog.aetest" to quit' 2>&1 | head -1
    kill $pid 2>/dev/null; wait $pid 2>/dev/null
  done
done
