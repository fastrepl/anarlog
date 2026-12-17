import unittest

import xa11y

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


if __name__ == "__main__":
    unittest.main()
