#!/usr/bin/env python3
"""Time how long a desktop app takes from launch to a usable main window.

Compares builds of Anarlog with each other and with any other app (macOS Calculator):

  launch_timing.py seed --profile /tmp/anlg-bench Anarlog.app
  launch_timing.py measure --profile /tmp/anlg-bench --runs 10 Anarlog.app
  launch_timing.py measure --runs 10 /System/Applications/Calculator.app
  launch_timing.py measure --cold --runs 5 --profile /tmp/anlg-bench Anarlog.app

Each run starts the clock right before the launch request (LaunchServices through 'open' on
macOS, exec on Linux) and reports, in milliseconds from that point:

  window       the app's first on-screen normal window (macOS only; works for any app)
  first_frame  Anarlog's first presented frame of the main window
  ready_frame  Anarlog's first presented frame with the note list loaded: the usable window

Anarlog reports its own milestones when ANLG_STARTUP_TIMING names a file (see
apps/desktop-gpui/src/startup_timing.rs). Builds without that hook report only 'window'.
Anarlog always runs with an isolated '--profile'; never point it at real data.

'seed' fills a profile with N meetings (default 5,000), like a real library: each has its
notes, half of them a summary, and one has 20,000 words of notes. Warm runs follow an untimed
launch. Cold runs drop the file cache first: 'purge' on macOS, drop_caches on Linux (both need
passwordless sudo); without it the run evicts the app bundle and the profile from the cache
instead and says so in its output.
"""

from __future__ import annotations

import argparse
import ctypes
import json
import os
import platform
import plistlib
import signal
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

MACOS = platform.system() == "Darwin"
MARK_PREFIX = "anarlog-startup "
READY = "ready_frame"
TIMEOUT_S = 60.0


def now_us() -> int:
    return time.time_ns() // 1000


class Windows:
    """Polls the window server for an app's first on-screen normal window (macOS)."""

    def __init__(self) -> None:
        cg = ctypes.cdll.LoadLibrary(
            "/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics"
        )
        cf = ctypes.cdll.LoadLibrary(
            "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation"
        )
        self.libproc = ctypes.cdll.LoadLibrary("/usr/lib/libproc.dylib")
        vp = ctypes.c_void_p
        cg.CGWindowListCopyWindowInfo.restype = vp
        cg.CGWindowListCopyWindowInfo.argtypes = [ctypes.c_uint32, ctypes.c_uint32]
        cf.CFArrayGetCount.restype = ctypes.c_long
        cf.CFArrayGetCount.argtypes = [vp]
        cf.CFArrayGetValueAtIndex.restype = vp
        cf.CFArrayGetValueAtIndex.argtypes = [vp, ctypes.c_long]
        cf.CFDictionaryGetValue.restype = vp
        cf.CFDictionaryGetValue.argtypes = [vp, vp]
        cf.CFNumberGetValue.restype = ctypes.c_bool
        cf.CFNumberGetValue.argtypes = [vp, ctypes.c_int, vp]
        cf.CFStringCreateWithCString.restype = vp
        cf.CFStringCreateWithCString.argtypes = [vp, ctypes.c_char_p, ctypes.c_uint32]
        cf.CFRelease.argtypes = [vp]
        self.cg, self.cf = cg, cf
        key = lambda name: cf.CFStringCreateWithCString(None, name.encode(), 0x08000100)
        self.pid_key = key("kCGWindowOwnerPID")
        self.layer_key = key("kCGWindowLayer")
        self.alpha_key = key("kCGWindowAlpha")
        self.bounds_key = key("kCGWindowBounds")
        self.width_key = key("Width")
        self.height_key = key("Height")

    def number(self, dictionary, key) -> float:
        value = ctypes.c_double()
        ref = self.cf.CFDictionaryGetValue(dictionary, key)
        if not ref:
            return 0.0
        # kCFNumberDoubleType; the value is exact for the integers and floats read here.
        self.cf.CFNumberGetValue(ref, 13, ctypes.byref(value))
        return value.value

    def path(self, pid: int) -> str:
        buffer = ctypes.create_string_buffer(4096)
        length = self.libproc.proc_pidpath(pid, buffer, 4096)
        return buffer.value[:length].decode(errors="replace") if length > 0 else ""

    def processes(self, binary: Path) -> set[int]:
        """Pids of the running processes started from 'binary'."""
        target = os.path.realpath(binary)
        count = self.libproc.proc_listallpids(None, 0)
        if count <= 0:
            return set()
        pids = (ctypes.c_int * (count + 64))()
        count = self.libproc.proc_listallpids(pids, ctypes.sizeof(pids))
        return {
            pid
            for pid in pids[: max(count, 0)]
            if pid and (path := self.path(pid)) and os.path.realpath(path) == target
        }

    def owners(self) -> set[int]:
        return {pid for pid, _ in self.visible()}

    def visible(self) -> list[tuple[int, float]]:
        """Owner pid and area of each on-screen window in the normal layer."""
        # kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements
        windows = self.cg.CGWindowListCopyWindowInfo(1 | 16, 0)
        found = []
        if not windows:
            return found
        try:
            for index in range(self.cf.CFArrayGetCount(windows)):
                window = self.cf.CFArrayGetValueAtIndex(windows, index)
                if self.number(window, self.layer_key) != 0:
                    continue
                if self.number(window, self.alpha_key) <= 0:
                    continue
                bounds = self.cf.CFDictionaryGetValue(window, self.bounds_key)
                if not bounds:
                    continue
                area = self.number(bounds, self.width_key) * self.number(
                    bounds, self.height_key
                )
                found.append((int(self.number(window, self.pid_key)), area))
        finally:
            self.cf.CFRelease(windows)
        return found

    def first(
        self, app: Path, before: set[int], deadline: float, launcher: subprocess.Popen
    ) -> tuple[int, int] | None:
        """Waits for a new on-screen window of at least 200x200 owned by a process in 'app'."""
        prefix = os.path.realpath(app) + "/"
        owned: dict[int, bool] = {}
        while time.monotonic() < deadline:
            for pid, area in self.visible():
                if pid in before or area < 200 * 200:
                    continue
                if pid not in owned:
                    path = self.path(pid)
                    if not path:
                        continue
                    owned[pid] = os.path.realpath(path).startswith(prefix)
                if owned[pid]:
                    return now_us(), pid
            if launcher.poll() not in (None, 0):
                raise SystemExit(f"{' '.join(launcher.args)} failed")
            time.sleep(0.002)
        return None


def executable(app: Path) -> Path:
    """The binary itself: a Linux executable, or the one inside a macOS bundle."""
    info = app / "Contents" / "Info.plist"
    if not info.is_file():
        return app
    with info.open("rb") as file:
        return app / "Contents" / "MacOS" / plistlib.load(file)["CFBundleExecutable"]


def is_anarlog(app: Path) -> bool:
    """Anarlog bundles are com.hyprnote.*; a bare executable here is always Anarlog."""
    info = app / "Contents" / "Info.plist"
    if not info.is_file():
        return True
    with info.open("rb") as file:
        identifier = plistlib.load(file).get("CFBundleIdentifier", "")
    return identifier.startswith("com.hyprnote.")


def read_marks(path: Path) -> dict[str, int]:
    marks: dict[str, int] = {}
    if not path.is_file():
        return marks
    # Whole lines only: the app may be appending the last one.
    for line in path.read_text(errors="replace").split("\n")[:-1]:
        if not line.startswith(MARK_PREFIX):
            continue
        name, *fields = line[len(MARK_PREFIX) :].split() or [""]
        values = dict(field.split("=", 1) for field in fields if "=" in field)
        if name and values.get("epoch_us", "").isdigit():
            marks.setdefault(name, int(values["epoch_us"]))
    return marks


def wait_for_mark(launch: Launch, mark: str, deadline: float, window: bool) -> dict:
    while time.monotonic() < deadline:
        marks = read_marks(launch.marks)
        if mark in marks:
            return marks
        # Anarlog marks 'main' long before its window, so a window without marks is a build
        # without the hook.
        if window and not marks:
            return marks
        if launch.exited():
            raise SystemExit(f"{launch.app.name} exited before {mark}")
        time.sleep(0.01)
    marks = read_marks(launch.marks)
    if mark not in marks:
        launch.quit()
        raise SystemExit(
            f"{launch.app.name} didn't reach {mark} within {TIMEOUT_S:.0f} s"
        )
    return marks


def evict(paths: list[Path]) -> None:
    """Drops these files' pages from the file cache without root."""
    libc = ctypes.CDLL(None, use_errno=True)
    libc.mmap.restype = ctypes.c_void_p
    libc.mmap.argtypes = [
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_long,
    ]
    libc.msync.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int]
    libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
    files = []
    for root in paths:
        files += (
            [root] if root.is_file() else [p for p in root.rglob("*") if p.is_file()]
        )
    for file in files:
        if file.is_symlink():
            continue
        try:
            descriptor = os.open(file, os.O_RDONLY)
        except OSError:
            continue
        try:
            size = os.fstat(descriptor).st_size
            if size == 0:
                continue
            if not MACOS:
                os.posix_fadvise(descriptor, 0, 0, os.POSIX_FADV_DONTNEED)
                continue
            # PROT_READ, MAP_SHARED, then msync(MS_INVALIDATE) as vmtouch -e does on macOS.
            address = libc.mmap(None, size, 0x1, 0x1, descriptor, 0)
            if address in (None, ctypes.c_void_p(-1).value):
                continue
            libc.msync(address, size, 0x2)
            libc.munmap(address, size)
        finally:
            os.close(descriptor)


def drop_caches(app: Path, profile: Path | None) -> str:
    command = (
        ["sudo", "-n", "/usr/sbin/purge"]
        if MACOS
        else ["sudo", "-n", "sh", "-c", "sync; echo 3 > /proc/sys/vm/drop_caches"]
    )
    try:
        if subprocess.run(command, capture_output=True).returncode == 0:
            return "purge" if MACOS else "drop_caches"
    except FileNotFoundError:
        pass
    evict([app] + ([profile] if profile else []))
    return "evict"


class Launch:
    def __init__(
        self,
        app: Path,
        profile: Path | None,
        marks: Path,
        args: list[str],
        direct: bool,
    ) -> None:
        self.app, self.profile, self.marks, self.args = app, profile, marks, args
        self.direct = direct or not MACOS
        self.windows = Windows() if MACOS else None
        self.process: subprocess.Popen | None = None
        self.pid: int | None = None

    def start(self, until: str = READY) -> dict:
        self.marks.unlink(missing_ok=True)
        args = (["--profile", str(self.profile)] if self.profile else []) + self.args
        env = {"ANLG_STARTUP_TIMING": str(self.marks)} if self.profile else {}
        before = self.windows.owners() if self.windows else set()
        running = (
            self.windows.processes(executable(self.app))
            if self.windows and not self.direct
            else set()
        )
        deadline = time.monotonic() + TIMEOUT_S
        if self.direct:
            command = [str(executable(self.app))] + args
        else:
            command = ["/usr/bin/open", "-n"]
            for key, value in env.items():
                command += ["--env", f"{key}={value}"]
            command += [str(self.app)] + (["--args"] + args if args else [])
        start = now_us()
        self.process = subprocess.Popen(
            command,
            env={**os.environ, **env},
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        self.pid = self.process.pid if self.direct else None
        window = None
        if self.windows:
            seen = self.windows.first(self.app, before, deadline, self.process)
            if seen:
                window, self.pid = seen
            elif not self.direct:
                # No window before the deadline; still quit the instance 'open' started.
                launched = self.windows.processes(executable(self.app)) - running
                self.pid = min(launched, default=None)
        marks = (
            wait_for_mark(self, until, deadline, window is not None)
            if self.profile
            else {}
        )
        result = {"window": window}
        result.update(marks)
        return {
            name: None if at is None else (at - start) / 1000
            for name, at in result.items()
        }

    def exited(self) -> bool:
        if self.direct:
            return self.process is not None and self.process.poll() is not None
        if not self.pid:
            return False
        try:
            os.kill(self.pid, 0)
        except ProcessLookupError:
            return True
        return False

    def quit(self, settle_s: float = 0.0) -> None:
        if settle_s:
            time.sleep(settle_s)
        pid = self.pid
        if MACOS and pid:
            # Quits like Cmd-Q, so the app shuts its database down cleanly.
            subprocess.run(
                [
                    "/usr/bin/osascript",
                    "-l",
                    "JavaScript",
                    "-e",
                    f"ObjC.import('AppKit'); $.NSRunningApplication.runningApplicationWithProcessIdentifier({pid}).terminate",
                ],
                capture_output=True,
            )
        elif pid:
            os.kill(pid, signal.SIGTERM)
        deadline = time.monotonic() + 15
        while pid and time.monotonic() < deadline:
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                break
            if (
                self.process
                and self.process.pid == pid
                and self.process.poll() is not None
            ):
                break
            time.sleep(0.05)
        else:
            if pid:
                try:
                    os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
        if self.process:
            self.process.wait(timeout=15)
        time.sleep(1.0)


def fixture(database: Path, notes: int) -> None:
    connection = sqlite3.connect(database)
    with connection:
        # One transaction, so a failed seed leaves no partial library.
        connection.executescript(
            f"""
            BEGIN;
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {notes})
            INSERT INTO sessions (id, title, created_at, started_at, ended_at, folder_path)
            SELECT printf('bench-%05d', i), printf('Benchmark meeting %d', i),
              strftime('%Y-%m-%dT%H:%M:%SZ', 'now', printf('-%d hours', i * 3)), '', '', ''
            FROM n;
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {notes})
            INSERT INTO session_documents (id, session_id, kind, title, body_format, body, sort_order)
            SELECT printf('bench-%05d', i), printf('bench-%05d', i), 'note', '', 'prosemirror_json',
              '{{"type":"doc","content":[{{"type":"paragraph","content":[{{"type":"text","text":"'
                || CASE WHEN i = 1 THEN trim(replace(hex(zeroblob(20000)), '00', 'agenda '))
                   ELSE printf('Notes for benchmark meeting %d.', i) END
                || '"}}]}}]}}',
              0
            FROM n;
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {notes})
            INSERT INTO session_documents (id, session_id, kind, title, body_format, body, sort_order)
            SELECT printf('bench-%05d-summary', i), printf('bench-%05d', i), 'summary', '',
              'prosemirror_json',
              printf('{{"type":"doc","content":[{{"type":"paragraph","content":[{{"type":"text","text":"Summary %d"}}]}}]}}', i),
              0
            FROM n WHERE i % 2 = 0;
            INSERT OR REPLACE INTO app_settings (id, value_json) VALUES ('onboarding_needed', 'false');
            COMMIT;
            """
        )
    connection.close()


def summarize(label: str, runs: list[dict]) -> None:
    names = []
    for run in runs:
        names += [
            name
            for name, value in run.items()
            if name != "run" and isinstance(value, float) and name not in names
        ]
    order = ["window", "first_frame", "ready_frame"]
    names.sort(
        key=lambda name: (order.index(name) if name in order else len(order), name)
    )
    print(f"\n{label}: {len(runs)} runs (ms from launch request)")
    print(f"  {'mark':<28}{'median':>9}{'min':>9}{'max':>9}")
    for name in names:
        values = sorted(run[name] for run in runs if run.get(name) is not None)
        if not values:
            continue
        print(
            f"  {name:<28}{statistics.median(values):>9.1f}{values[0]:>9.1f}{values[-1]:>9.1f}"
        )


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("command", choices=["seed", "measure"])
    parser.add_argument(
        "app", type=Path, help=".app bundle on macOS, executable on Linux"
    )
    parser.add_argument(
        "--profile", type=Path, help="isolated Anarlog profile directory"
    )
    parser.add_argument("--notes", type=int, default=5000)
    parser.add_argument("--runs", type=int, default=10)
    parser.add_argument("--cold", action="store_true")
    parser.add_argument(
        "--direct",
        action="store_true",
        help="exec the binary instead of asking LaunchServices (always on Linux)",
    )
    parser.add_argument("--label")
    parser.add_argument("--json", type=Path, help="append one JSON line per run")
    parser.add_argument("app_args", nargs="*", help="extra arguments after --")
    options = parser.parse_args()

    app = options.app.resolve()
    if not app.exists():
        parser.error(f"{app} does not exist")
    profile = options.profile.resolve() if options.profile else None
    if not profile and is_anarlog(app):
        parser.error(
            "Anarlog needs an isolated --profile; without one it opens real data"
        )
    label = options.label or app.name
    with tempfile.TemporaryDirectory(prefix="launch-timing-") as scratch:
        launch = Launch(
            app, profile, Path(scratch) / "marks.log", options.app_args, options.direct
        )
        if options.command == "seed":
            if not profile:
                parser.error("seed needs --profile")
            if options.notes < 1:
                parser.error("--notes must be at least 1")
            profile.mkdir(parents=True, exist_ok=True)
            database = profile / "library.sqlite"
            if database.exists():
                parser.error(f"{database} already exists; seed a new profile")
            # A new profile opens onboarding instead of the note list.
            launch.start(until="library_loaded")
            launch.quit(settle_s=3)
            fixture(database, options.notes)
            # Lets the app catch up on the new notes (search index) before timed runs.
            launch.start()
            launch.quit(settle_s=20)
            print(f"seeded {profile} with {options.notes} notes")
            return 0

        runs = []
        launch.start()
        launch.quit(settle_s=2)
        for index in range(options.runs):
            cache = drop_caches(app, profile) if options.cold else "warm"
            result = launch.start()
            launch.quit(settle_s=1)
            result = {"run": index + 1, "cache": cache, **result}
            runs.append(result)
            shown = ", ".join(
                f"{name} {value:.1f}"
                for name, value in result.items()
                if name in ("window", "first_frame", READY) and value is not None
            )
            print(
                f"{label} run {index + 1} ({cache}): {shown or 'no window seen'}",
                flush=True,
            )
            if options.json:
                with options.json.open("a") as file:
                    file.write(json.dumps({"label": label, **result}) + "\n")
        summarize(f"{label} ({'cold' if options.cold else 'warm'})", runs)
    return 0


if __name__ == "__main__":
    sys.exit(main())
