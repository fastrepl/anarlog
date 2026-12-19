"""Launches the installed app, waits for the first onboarding screen in its accessibility tree,
and drags the window by its title bar.

Run it inside scripts/desktop-e2e-linux/session.sh, which gives it a fresh home directory.
"""

import argparse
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


def wait_for_welcome(app, timeout=90):
    driver = Driver(app.pid)
    deadline = time.monotonic() + timeout
    while True:
        try:
            driver.wait("heading[name='Create account']", timeout=10)
            return
        except xa11y.XA11yError:
            if time.monotonic() > deadline or app.poll() is not None:
                raise
            time.sleep(1)


def drag_title_bar(app, out):
    driver = Driver(app.pid)
    lines = []
    moved = False
    try:
        moved = drag_spots(driver, lines)
    except xa11y.XA11yError as error:
        lines.append(f"error: {error!r}")
    lines.append("moved" if moved else "did not move")
    with open(os.path.join(out, "title-bar-drag.txt"), "w") as f:
        f.write("\n".join(lines) + "\n")


def drag_spots(driver, lines):
    for fraction, offset in ((0.45, 16), (0.45, 24), (0.6, 16), (0.3, 16)):
        before = driver.window()
        x, y = int(before.x + before.width * fraction), before.y + offset
        driver.input.move_to((x, y))
        time.sleep(0.3)
        driver.input.mouse_down()
        time.sleep(0.25)
        for step in range(1, 13):
            driver.input.move_to((x + 12 * step, y + 8 * step))
            time.sleep(0.04)
        time.sleep(0.3)
        driver.input.mouse_up()
        time.sleep(0.9)
        after = driver.window()
        lines.append(f"pressed ({x},{y}) and dragged by (144,96): {before} -> {after}")
        if (after.x, after.y) != (before.x, before.y) and (
            after.width,
            after.height,
        ) == (before.width, before.height):
            return True
    return False


def screenshot(out, name):
    subprocess.run(["import", "-window", "root", os.path.join(out, name)], check=False)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--app", required=True)
    parser.add_argument("--out", required=True)
    args = parser.parse_args()

    env = dict(os.environ, ANARLOG_DISABLE_SENTRY="1")
    with open(os.path.join(args.out, "linux.log"), "w") as log:
        app = subprocess.Popen(
            [args.app], stdout=log, stderr=subprocess.STDOUT, env=env
        )
    try:
        wait_for_welcome(app)
        screenshot(args.out, "launched.png")
        drag_title_bar(app, args.out)
        screenshot(args.out, "dragged.png")
        if app.poll() is not None:
            raise SystemExit("the app exited during the smoke test")
    except BaseException:
        screenshot(args.out, "failed.png")
        raise
    finally:
        app.terminate()
        try:
            app.wait(timeout=30)
        except subprocess.TimeoutExpired:
            app.kill()


if __name__ == "__main__":
    main()
