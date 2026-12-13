#!/usr/bin/env python3
"""Throwaway: osascript quit against the real app, allowed and refused (never merged)."""
import os, subprocess, sys, tempfile, time

APP, LABEL = sys.argv[1], sys.argv[2]
EXE = os.path.join(APP, "Contents/MacOS/desktop-gpui")
BUNDLE = "so.anarlog.quitbench"
RUNS = int(os.environ.get("RUNS", "10"))
QUIT = ["osascript", "-e", f'with timeout of {os.environ.get("AE_TIMEOUT", "120")} seconds\ntell application id "{BUNDLE}" to quit\nend timeout']
DIAG = os.environ.get("DIAG") == "1"
DUMP = '''on run argv
  set pid to (item 1 of argv) as integer
  tell application "System Events"
    set p to first process whose unix id is pid
    set out to "frontmost=" & (frontmost of p) & " windows=" & (count windows of p)
    repeat with w in windows of p
      set out to out & linefeed & "window [" & (name of w as text) & "] role=" & (role of w) & " subrole=" & (subrole of w)
      repeat with e in UI elements of w
        try
          set out to out & linefeed & "  " & (role of e) & " [" & (name of e as text) & "]"
        end try
      end repeat
      repeat with s in sheets of w
        set out to out & linefeed & "  sheet with buttons " & (name of every button of s as text)
      end repeat
    end repeat
  end tell
  return out
end run'''

CLICK = '''on run argv
  set label to item 2 of argv
  tell application "System Events"
    if not (exists process "UserNotificationCenter") then return "none: no UserNotificationCenter"
    tell process "UserNotificationCenter"
      repeat with w in windows
        if exists button label of w then
          click button label of w
          return "clicked"
        end if
      end repeat
      return "none: windows=" & (count windows)
    end tell
  end tell
end run'''


def ms():
    return time.time() * 1000.0


def windows(pid):
    out = subprocess.run(["osascript", "-e",
                          f'tell application "System Events" to count windows of (first process whose unix id is {pid})'],
                         capture_output=True, text=True)
    try:
        return int(out.stdout.strip())
    except ValueError:
        return 0


def launch(recording):
    work = tempfile.mkdtemp(prefix="ae-")
    profile = os.path.join(work, "profile")
    os.makedirs(profile)
    env = dict(os.environ, RUST_LOG="warn")
    if recording:
        env["ANARLOG_QUIT_BENCH_RECORDING"] = "1"
    if DIAG:
        env["RUST_LOG"] = "info"
        env["ANARLOG_QUIT_TIMING"] = "1"
    proc = subprocess.Popen([EXE, "--profile", profile], env=env, stdout=subprocess.DEVNULL,
                            stderr=open(os.path.join(work, "stderr.log"), "w"))
    proc.work = work
    end = time.time() + 180
    while time.time() < end and windows(proc.pid) == 0:
        if proc.poll() is not None:
            return proc, "exited at launch"
        time.sleep(0.5)
    time.sleep(3)
    return proc, None


def finish(proc, wait=15):
    try:
        proc.wait(timeout=wait)
        return "exited"
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()
        return "still running"


def allowed(i):
    proc, err = launch(False)
    if err:
        return {"scenario": "allowed", "run": i, "error": err}
    t0 = ms()
    out = subprocess.run(QUIT, capture_output=True, text=True, timeout=150)
    t1 = ms()
    app = finish(proc)
    return {"scenario": "allowed", "run": i, "rc": out.returncode, "out": (out.stdout + out.stderr).strip(),
            "osascript_ms": round(t1 - t0), "app": app}


def prompted(i, label):
    proc, err = launch(True)
    if err:
        return {"scenario": label, "run": i, "error": err}
    t0 = ms()
    quit = subprocess.Popen(QUIT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    clicked, t_click, last_click = "none", None, ""
    end = time.time() + 30
    while time.time() < end and quit.poll() is None:
        r = subprocess.run(["osascript", "-e", CLICK, str(proc.pid), label], capture_output=True, text=True, timeout=20)
        last_click = (r.stdout.strip() + " " + r.stderr.strip()).strip()
        if DIAG:
            d = subprocess.run(["osascript", "-e", DUMP, str(proc.pid)], capture_output=True, text=True, timeout=20)
            print(f"DIAG t+{round(ms() - t0)} click=[{r.stdout.strip()}|{r.stderr.strip()}] dump=[{d.stdout.strip()}|{d.stderr.strip()}]", flush=True)
            if not os.path.exists(f"/tmp/diag-{label.replace(' ', '')}-{i}.png"):
                subprocess.run(["screencapture", "-x", f"/tmp/diag-{label.replace(' ', '')}-{i}.png"])
            time.sleep(1)
        if r.stdout.strip().startswith("clicked"):
            clicked, t_click = r.stdout.strip(), ms()
            break
        time.sleep(0.2)
    try:
        output, _ = quit.communicate(timeout=150)
    except subprocess.TimeoutExpired:
        quit.kill()
        output, _ = quit.communicate()
        output = "osascript timed out: " + (output or "")
    t1 = ms()
    returned_before_click = t_click is None
    app = finish(proc, 15 if label == "Stop and Quit" else 3)
    if DIAG:
        print("STDERR tail:\n" + "".join(open(os.path.join(proc.work, "stderr.log")).readlines()[-25:]), flush=True)
    return {"scenario": label, "run": i, "rc": quit.returncode, "out": (output or "").strip(), "click": clicked,
            "osascript_ms": round(t1 - t0), "after_click_ms": None if t_click is None else round(t1 - t_click),
            "returned_before_click": returned_before_click, "app": app, "last_click": last_click}


rows = []
for i in range(RUNS):
    for run in (allowed, lambda i: prompted(i, "Keep Recording"), lambda i: prompted(i, "Stop and Quit")):
        r = run(i)
        print(f"{LABEL} {r}", flush=True)
        rows.append(r)


def pct(values, q):
    values = sorted(values)
    return values[max(0, -(-len(values) * q // 100) - 1)] if values else "-"


print(f"\n## {LABEL}")
print("| scenario | runs | osascript rc | output | ms median | ms p90 | after click median | app afterwards |")
print("|---|---|---|---|---|---|---|---|")
for s in ("allowed", "Keep Recording", "Stop and Quit"):
    rs = [r for r in rows if r["scenario"] == s and "error" not in r]
    errs = len([r for r in rows if r["scenario"] == s and "error" in r])
    rcs = sorted(set(r["rc"] for r in rs))
    outs = sorted(set(r["out"] for r in rs))
    apps = sorted(set(r["app"] for r in rs))
    tot = [r["osascript_ms"] for r in rs]
    ac = [r["after_click_ms"] for r in rs if r.get("after_click_ms") is not None]
    print(f"| {s} | {len(rs)}/{len(rs)+errs} | {rcs} | {outs} | {pct(tot,50)} | {pct(tot,90)} | {pct(ac,50)} | {apps} |")
