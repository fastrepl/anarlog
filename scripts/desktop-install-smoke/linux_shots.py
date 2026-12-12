"""Launches the installed app once so it creates its database, seeds Home, relaunches it and
screenshots the main window with the sidebar expanded and collapsed.

Run it inside scripts/desktop-e2e-linux/session.sh, which gives it a fresh home directory.
"""

import argparse
import glob
import os
import re
import subprocess
import sys
import time

import xa11y

sys.path.insert(
    0,
    os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "desktop-e2e-linux"),
)

from a11y import Driver  # noqa: E402


def wait_for(app, selector, timeout=90):
    driver = Driver(app.pid)
    deadline = time.monotonic() + timeout
    while True:
        try:
            driver.wait(selector, timeout=10)
            return driver
        except xa11y.XA11yError:
            if time.monotonic() > deadline or app.poll() is not None:
                raise
            time.sleep(1)


def app_window(pid):
    """The app's largest visible X window, without the window manager's frame."""
    found = subprocess.run(
        ["xdotool", "search", "--onlyvisible", "--pid", str(pid)],
        capture_output=True, text=True,
    ).stdout.split()
    if not found:
        found = subprocess.run(
            ["xdotool", "search", "--onlyvisible", "--class", "anarlog"],
            capture_output=True, text=True,
        ).stdout.split()
    best = None
    for window in found:
        geometry = subprocess.run(
            ["xdotool", "getwindowgeometry", "--shell", window],
            capture_output=True, text=True,
        ).stdout
        values = dict(line.split("=", 1) for line in geometry.split() if "=" in line)
        area = int(values.get("WIDTH", 0)) * int(values.get("HEIGHT", 0))
        if best is None or area > best[0]:
            best = (area, window, values)
    return best


def run(*command):
    return subprocess.run(list(command), capture_output=True, text=True).stdout


def frame(window):
    """The window manager's frame around an app window: its ancestor just below the root."""
    current = window
    while True:
        line = next(
            (line for line in run("xwininfo", "-tree", "-id", current).splitlines()
             if "Parent window id:" in line),
            "",
        )
        parent = re.search(r"Parent window id: (0x[0-9a-fA-F]+)", line)
        if parent is None or "(the root window)" in line:
            return current
        current = parent.group(1)


def geometry(window):
    info = run("xwininfo", "-id", window)

    def value(key):
        return int(re.search(rf"{key}:\s+(-?\d+)", info).group(1))

    return (
        value("Absolute upper-left X"),
        value("Absolute upper-left Y"),
        value("Width") + 2 * value("Border width"),
        value("Height") + 2 * value("Border width"),
    )


def shot(out, name, pid=None):
    """The whole screen, the app window with the window manager's frame around it, and the
    app's own window inside the frame."""
    path = os.path.join(out, f"{name}-screen.png")
    subprocess.run(["import", "-window", "root", path], check=False)
    if pid is None:
        return
    window = app_window(pid)
    with open(os.path.join(out, "windows.txt"), "a") as log:
        log.write(f"{name}: {window}\n")
        if not window:
            return
        top = frame(window[1])
        x, y, width, height = geometry(top)
        log.write(f"{name} frame: {top} {width}x{height}+{x}+{y}\n")
        log.write(run("xprop", "-id", window[1], "WM_NAME", "_NET_WM_NAME", "_MOTIF_WM_HINTS"))
        log.write(run("xwininfo", "-tree", "-id", top))
    subprocess.run(
        ["convert", path, "-crop", f"{width}x{height}+{x}+{y}", "+repage",
         os.path.join(out, f"{name}.png")],
        check=False,
    )
    subprocess.run(
        ["import", "-window", window[1], os.path.join(out, f"{name}-client.png")], check=False
    )


def rest_pointer(pid):
    """Moves the real pointer onto the empty middle of the title bar, so no hover lingers where
    an accessibility press clicked."""
    window = app_window(pid)
    if window:
        width = int(window[2].get("WIDTH", 900))
        for x in (width // 2 - 40, width // 2):
            subprocess.run(
                ["xdotool", "mousemove", "--window", window[1], str(x), "20"], check=False
            )
            time.sleep(0.3)
    time.sleep(1)


def launch(app_path, out, name):
    env = dict(os.environ, ANARLOG_DISABLE_SENTRY="1")
    with open(os.path.join(out, f"app-{name}.log"), "w") as log:
        return subprocess.Popen([app_path], stdout=log, stderr=subprocess.STDOUT, env=env)


def stop(app):
    app.terminate()
    try:
        app.wait(timeout=30)
    except subprocess.TimeoutExpired:
        app.kill()
        app.wait()
    time.sleep(2)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--app", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--fixtures", required=True)
    parser.add_argument("--seed", required=True)
    args = parser.parse_args()
    subprocess.run(["xdpyinfo"], stdout=open(os.path.join(args.out, "xdpyinfo.txt"), "w"))
    with open(os.path.join(args.out, "wm.txt"), "w") as log:
        log.write(run("xprop", "-root", "_NET_SUPPORTING_WM_CHECK", "_NET_SUPPORTED"))

    app = launch(args.app, args.out, "first")
    try:
        wait_for(app, "heading[name='Create account']")
    finally:
        shot(args.out, "first-launch")
        stop(app)

    data = os.environ["XDG_DATA_HOME"]
    dbs = glob.glob(os.path.join(data, "*", "app.db"))
    print("databases:", dbs)
    if len(dbs) != 1:
        raise SystemExit(f"expected one app.db under {data}, found {dbs}")
    with open(os.path.join(args.out, "seed.txt"), "w") as log:
        subprocess.run(
            [sys.executable, "-I", args.seed, dbs[0], args.fixtures],
            check=True, stdout=log, stderr=subprocess.STDOUT,
        )

    app = launch(args.app, args.out, "second")
    try:
        driver = wait_for(app, "button[name='Hide sidebar']")
        time.sleep(2)
        if driver.exists("button[name='Dismiss']"):
            driver.locator("button[name='Dismiss']").first().press()
            driver.wait_gone("button[name='Dismiss']", timeout=10)
        time.sleep(2)
        rest_pointer(app.pid)
        shot(args.out, "expanded", app.pid)
        driver.locator("button[name='Hide sidebar']").first().press()
        driver.wait("button[name='Show sidebar']", timeout=20)
        time.sleep(1)
        rest_pointer(app.pid)
        time.sleep(1)
        shot(args.out, "collapsed", app.pid)
    except BaseException:
        shot(args.out, "failed")
        try:
            with open(os.path.join(args.out, "a11y-dump.txt"), "w") as dump:
                dump.write(str(Driver(app.pid).dump()))
        except Exception as error:  # noqa: BLE001
            print("dump failed:", error)
        raise
    finally:
        stop(app)


if __name__ == "__main__":
    main()
