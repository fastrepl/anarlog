import unittest
from collections import namedtuple
from unittest import mock

import xa11y

import a11y
from a11y import Driver


class Tree:
    def __init__(self, stale_reads):
        self.stale_reads = stale_reads

    def locator(self, selector):
        return self

    def count(self):
        if self.stale_reads:
            self.stale_reads -= 1
            raise xa11y.ElementStaleError("removed")
        return 1


class DriverTest(unittest.TestCase):
    def test_a_node_removed_during_a_lookup_does_not_fail_it(self):
        driver = Driver.__new__(Driver)
        driver.app = Tree(stale_reads=1)
        self.assertTrue(driver.exists("button[name='New']"))

    def test_the_window_is_clipped_to_the_size_the_window_manager_gave_it(self):
        Bounds = namedtuple("Bounds", "x y width height")
        driver = Driver.__new__(Driver)
        driver.pid = 42
        driver.window_name_and_bounds = lambda: ("Anarlog", Bounds(0, 0, 1440, 878))
        replies = {
            (
                "xprop",
                "-root",
                "_NET_CLIENT_LIST",
            ): "_NET_CLIENT_LIST(WINDOW): window id # 0x1, 0x2\n",
            (
                "xprop",
                "-id",
                "0x1",
                "_NET_WM_PID",
                "WM_NAME",
            ): '_NET_WM_PID(CARDINAL) = 7\nWM_NAME(STRING) = "Anarlog"\n',
            (
                "xprop",
                "-id",
                "0x2",
                "_NET_WM_PID",
                "WM_NAME",
            ): '_NET_WM_PID(CARDINAL) = 42\nWM_NAME(STRING) = "Anarlog"\n',
            ("xwininfo", "-id", "0x2"): "  Width: 1440\n  Height: 853\n",
        }
        with mock.patch.object(a11y, "x11", lambda *command: replies[command]):
            self.assertEqual(driver.window(), (0, 0, 1440, 853))


if __name__ == "__main__":
    unittest.main()
