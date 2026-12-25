"""A thin layer over xa11y, so the journey reads as user steps and the driver can be swapped.

Everything goes through the AT-SPI tree the app publishes. GPUI answers an AT-SPI press with a
synthesized click at the node's centre and has no scroll-into-view, so anything off screen is
scrolled into the window with the mouse wheel first. GPUI's X11 backend reports the window
extents it opened with rather than the size the window manager gave it, so the visible area comes
from X. AT-SPI has no string set-value, so text is typed with synthesized key events into the
focused field.
"""

import re
import subprocess
import time
from collections import namedtuple

import xa11y

xa11y.set_default_timeout(20)

STALE_ATTEMPTS = 5

Rect = namedtuple("Rect", "x y width height")


def x11(*command):
    return subprocess.run(command, capture_output=True, text=True, check=True).stdout


def settled(read):
    for _ in range(STALE_ATTEMPTS - 1):
        try:
            return read()
        except xa11y.ElementStaleError:
            time.sleep(0.1)
    return read()


class Driver:
    def __init__(self, pid, timeout=90):
        deadline = time.monotonic() + timeout
        while True:
            try:
                self.app = xa11y.App.by_pid(pid, timeout=2)
                break
            except xa11y.XA11yError:
                if time.monotonic() > deadline:
                    raise
                time.sleep(0.5)
        self.input = xa11y.input_sim()
        self.pid = pid

    def locator(self, selector):
        return self.app.locator(selector)

    def dump(self):
        return self.app.dump()

    def window(self):
        name, bounds = settled(self.window_name_and_bounds)
        width, height = self.client_size(name)
        return Rect(
            bounds.x,
            bounds.y,
            min(bounds.width, width),
            min(bounds.height, height),
        )

    def window_name_and_bounds(self):
        window = self.locator("window").first().element()
        return window.name, window.bounds

    def client_size(self, name):
        """The size of this process's top-level X window with the given title."""
        clients = x11("xprop", "-root", "_NET_CLIENT_LIST")
        for window in re.findall(r"0x[0-9a-f]+", clients):
            props = x11("xprop", "-id", window, "_NET_WM_PID", "WM_NAME")
            if f"= {self.pid}\n" in props and f'= "{name}"' in props:
                info = x11("xwininfo", "-id", window)
                return (
                    int(re.search(r"Width: (\d+)", info)[1]),
                    int(re.search(r"Height: (\d+)", info)[1]),
                )
        raise LookupError(f"no X window titled {name!r} for process {self.pid}")

    def wait(self, selector, timeout=30):
        return settled(
            lambda: self.locator(selector).first().wait_attached(timeout=timeout)
        )

    def wait_gone(self, selector, timeout=30):
        settled(lambda: self.locator(selector).wait_detached(timeout=timeout))

    def exists(self, selector):
        return settled(lambda: self.locator(selector).count() > 0)

    def wait_until(self, describe, check, timeout=30, interval=0.5):
        deadline = time.monotonic() + timeout
        last = None
        while time.monotonic() < deadline:
            try:
                last = check()
            except xa11y.ElementStaleError:
                last = None
            if last:
                return last
            time.sleep(interval)
        raise TimeoutError(f"timed out after {timeout}s waiting for {describe}")

    def viewport(self, element):
        """The bounds that clip the element: its nearest smaller scrolling ancestor, or the window."""
        window = self.window()
        bounds = element.bounds
        node = element.parent()
        while node is not None and node.role != "window":
            area = node.bounds
            if (
                area is not None
                and 0 < area.height < window.height
                and (
                    bounds.y < area.y or bounds.y + bounds.height > area.y + area.height
                )
            ):
                return area
            node = node.parent()
        return window

    def reveal(self, selector):
        """Scroll the element under the selector fully into view with the mouse wheel."""
        last = None
        for _ in range(80):
            element = self.wait(selector)
            bounds, area = element.bounds, self.viewport(element)
            if bounds.y >= area.y and bounds.y + bounds.height <= area.y + area.height:
                return
            if bounds == last:
                raise TimeoutError(
                    f"{selector} at {bounds} is outside {area} and does not scroll"
                )
            last = bounds
            x = min(max(bounds.x + 10, area.x + 10), area.x + area.width - 10)
            y = area.y + area.height // 2
            self.input.scroll((x, y), 0, 3 if bounds.y > area.y else -3)
            time.sleep(0.25)
        raise TimeoutError(f"could not scroll {selector} into view")

    def press(self, selector):
        def act():
            self.reveal(selector)
            self.locator(selector).first().press()

        settled(act)

    def focus(self, selector):
        def act():
            self.reveal(selector)
            self.locator(selector).first().focus()

        settled(act)

    def type_into(self, selector, text):
        """Replace a text field's contents the way a user would, then press Return."""
        self.focus(selector)
        time.sleep(0.2)
        self.input.chord("a", ["Ctrl"])
        self.input.type_text(text)
        self.input.press("Enter")

    def choose(self, combo, option):
        """Open a combo box and pick one of its options by name."""
        self.press(combo)
        self.press(option)
