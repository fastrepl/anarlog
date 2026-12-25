import json
import os
import tempfile
import threading
import unittest
from unittest import mock

import fake_providers


class ObservedLock:
    def __init__(self, contended):
        self.lock = threading.Lock()
        self.contended = contended

    def __enter__(self):
        if not self.lock.acquire(blocking=False):
            self.contended.set()
            self.lock.acquire()

    def __exit__(self, *error):
        self.lock.release()


class SaveStateTest(unittest.TestCase):
    def test_a_save_during_another_save_does_not_take_its_temp_file(self):
        settled = threading.Event()
        replace = os.replace

        def save():
            try:
                fake_providers.save_state()
            finally:
                settled.set()

        other = threading.Thread(target=save, daemon=True)

        def replace_after_the_other_save_settles(source, target):
            if threading.current_thread() is not other:
                other.start()
                self.assertTrue(settled.wait(10))
            replace(source, target)

        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "state.json")
            with (
                mock.patch.object(fake_providers, "state_path", path),
                mock.patch.object(fake_providers, "state_lock", ObservedLock(settled)),
                mock.patch.object(
                    fake_providers.os, "replace", replace_after_the_other_save_settles
                ),
            ):
                fake_providers.save_state()
                other.join(10)
                self.assertFalse(other.is_alive())
            with open(path) as file:
                self.assertEqual(json.load(file), fake_providers.state)
            self.assertEqual(os.listdir(directory), ["state.json"])


if __name__ == "__main__":
    unittest.main()
