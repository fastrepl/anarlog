"""Launches the installed app once so it creates its database, seeds Home, relaunches it and
screenshots the main window with the sidebar expanded and collapsed.

Run it inside scripts/desktop-e2e-linux/session.sh, which gives it a fresh home directory.
"""

import argparse
import glob
import os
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


def shot(out, name, driver=None):
    path = os.path.join(out, f"{name}-screen.png")
    subprocess.run(["import", "-window", "root", path], check=False)
    if driver is None:
        return
    bounds = driver.window()
    with open(os.path.join(out, "windows.txt"), "a") as log:
        log.write(f"{name}: {bounds}\n")
    crop = f"{bounds.width}x{bounds.height}+{bounds.x}+{bounds.y}"
    subprocess.run(
        ["convert", path, "-crop", crop, "+repage", os.path.join(out, f"{name}.png")],
        check=False,
    )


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
        time.sleep(3)
        subprocess.run(["xdotool", "mousemove", "0", "0"], check=False)
        time.sleep(1)
        shot(args.out, "expanded", driver)
        driver.locator("button[name='Hide sidebar']").first().press()
        driver.wait("button[name='Show sidebar']", timeout=20)
        time.sleep(1)
        subprocess.run(["xdotool", "mousemove", "0", "0"], check=False)
        time.sleep(2)
        shot(args.out, "collapsed", driver)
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
