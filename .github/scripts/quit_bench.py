#!/usr/bin/env python3
"""Throwaway macOS quit timing harness (never merged).

Launches the bundled app with a scratch profile, waits for it to be ready, triggers one quit
entry point and measures trigger -> process exit on the wall clock shared with the app's marks.
"""
import os, re, subprocess, sys, tempfile, threading, time, glob

APP, LABEL, AEQUIT = sys.argv[1], sys.argv[2], sys.argv[3]
EXE = os.path.join(APP, "Contents/MacOS/desktop-gpui")
RUNS = int(os.environ.get("RUNS", "20"))
ENTRIES = os.environ.get("ENTRIES", "menu cmdq keystroke tray dock").split()
SCENARIOS = os.environ.get("SCENARIOS", "idle edit job").split()
EXIT_TIMEOUT = 40


def now_ms():
    return time.time() * 1000.0


def persisted(work):
    profile = os.path.join(work, "profile")
    db = os.path.join(profile, "library.sqlite")
    hits = 0
    if os.path.exists(db):
        dump = subprocess.run(["sqlite3", db, ".dump"], capture_output=True, text=True).stdout
        hits += dump.count("zebrafishmark")
    for path in glob.glob(os.path.join(profile, "**", "*"), recursive=True):
        if os.path.isfile(path) and not path.endswith((".sqlite", ".sqlite-wal", ".sqlite-shm")):
            try:
                with open(path, "rb") as f:
                    if b"zebrafishmark" in f.read():
                        hits += 1
            except OSError:
                pass
    return hits > 0


def run_one(entry, scenario, i):
    work = tempfile.mkdtemp(prefix="qb-")
    profile = os.path.join(work, "profile")
    os.makedirs(profile)
    env = dict(os.environ, ANARLOG_QUIT_BENCH_DIR=work, ANARLOG_QUIT_TIMING="1", RUST_LOG="warn")
    proc = subprocess.Popen([EXE, "--profile", profile], env=env, stdout=subprocess.DEVNULL,
                            stderr=subprocess.PIPE, text=True, bufsize=1)
    marks, lines = [], []

    def reader():
        for line in proc.stderr:
            lines.append(line.rstrip())
            m = re.match(r".*QUIT_(?:BENCH|TIMING) (\d+\.\d+) (.*)", line.strip())
            if m:
                marks.append((float(m.group(1)), m.group(2)))

    threading.Thread(target=reader, daemon=True).start()

    def wait_mark(prefix, timeout):
        end = time.time() + timeout
        while time.time() < end:
            for t, name in marks:
                if name.startswith(prefix):
                    return t
            if proc.poll() is not None:
                return None
            time.sleep(0.01)
        return None

    result = {"entry": entry, "scenario": scenario, "run": i}
    if wait_mark("ready", 180) is None:
        result["error"] = "never ready"
        proc.kill()
        print("\n".join(lines[-40:]))
        return result
    time.sleep(2.0)
    # Every entry point starts from the same state: the app frontmost, as a user quitting it.
    subprocess.run([AEQUIT, str(proc.pid), "activate"], capture_output=True, text=True)
    time.sleep(0.5)
    tmp = os.path.join(work, "trigger.tmp")
    with open(tmp, "w") as f:
        f.write(f"{entry} {scenario}\n")
    os.rename(tmp, os.path.join(work, "trigger"))
    t_hook = wait_mark(f"trigger {entry}", 30)
    if t_hook is None:
        result["error"] = f"hook never fired (exit={proc.poll()})"
        proc.kill()
        print("\n".join(lines[-30:]))
        return result
    if entry == "dock":
        out = subprocess.run([AEQUIT, str(proc.pid)], capture_output=True, text=True)
        t0 = float(out.stdout.strip() or now_ms())
    elif entry == "keystroke":
        t0 = now_ms()
        out = subprocess.run(["osascript", "-e",
                              'tell application "System Events" to keystroke "q" using command down'],
                             capture_output=True, text=True)
        if out.returncode != 0:
            result["error"] = "keystroke unavailable: " + out.stderr.strip()[:120]
            proc.kill()
            proc.wait()
            return result
    else:
        t0 = t_hook
    try:
        proc.wait(timeout=EXIT_TIMEOUT)
        t1 = now_ms()
        t_req = next((t for t, name in marks if name == "quit requested" and t >= t0 - 1), None)
        if t_req is None:
            result["error"] = "quit never reached quit_now"
        else:
            result["ms"] = round(t1 - t_req)
            result["deliver"] = round(t_req - t0)
    except subprocess.TimeoutExpired:
        result["error"] = f"no exit within {EXIT_TIMEOUT}s"
        proc.kill()
        proc.wait()
    time.sleep(0.3)
    result["stages"] = " | ".join(f"{name} +{round(t - t0)}" for t, name in marks if t >= t0 - 5)
    if scenario == "shield":
        result["shield_saved"] = os.path.exists(os.path.join(work, "shield-saved"))
    if scenario == "edit":
        result["edit_saved"] = persisted(work)
        result["dirty_at_quit"] = any("dirty_editor=true" in name for _, name in marks)
    return result


rows = []
# Entry points take turns within each round, so runner drift over the job hits them all alike.
for scenario in SCENARIOS:
    for i in range(int(os.environ.get(f"RUNS_{scenario}", RUNS))):
        for entry in ENTRIES:
            r = run_one(entry, scenario, i)
            print(f"{LABEL} {r}", flush=True)
            rows.append(r)

def pct(values, q):
    values = sorted(values)
    if not values:
        return "-"
    return values[max(0, -(-len(values) * q // 100) - 1)]


print(f"\n## {LABEL}")
print("Quit = quit_now's first line to process exit. Delivery = injected event to quit_now.")
print("")
print("| scenario | entry | runs | quit median | quit p90 | delivery median | delivery p90 | notes |")
print("|---|---|---|---|---|---|---|---|")
for scenario in SCENARIOS:
    for entry in ENTRIES:
        rs = [r for r in rows if r["entry"] == entry and r["scenario"] == scenario]
        ms = [r["ms"] for r in rs if "ms" in r]
        dv = [r["deliver"] for r in rs if "deliver" in r]
        notes = set(r.get("error", "") for r in rs if r.get("error"))
        if scenario == "shield":
            notes.add(f"shielded save landed {sum(1 for r in rs if r.get('shield_saved'))}/{len(rs)}")
        if scenario == "edit":
            notes.add(f"saved {sum(1 for r in rs if r.get('edit_saved'))}/{len(rs)}")
            notes.add(f"dirty {sum(1 for r in rs if r.get('dirty_at_quit'))}/{len(rs)}")
        print(f"| {scenario} | {entry} | {len(ms)}/{len(rs)} | {pct(ms, 50)} | {pct(ms, 90)} | {pct(dv, 50)} | {pct(dv, 90)} | {'; '.join(sorted(notes))} |")
print("")
print("Raw quit ms per run:")
for scenario in SCENARIOS:
    for entry in ENTRIES:
        rs = [r for r in rows if r["entry"] == entry and r["scenario"] == scenario]
        print(f"- {scenario} {entry}: {', '.join(str(r.get('ms', 'x')) for r in rs)}")
