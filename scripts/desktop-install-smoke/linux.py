"""Launches the installed app and waits for the first onboarding screen in its accessibility tree.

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
    # The tree changes while the window first lays out, so a walk can hit a removed node or miss
    # the heading until it is laid out.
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
