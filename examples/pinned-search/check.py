"""Use a fresh connection for each request, including the empty line."""

import os
from pathlib import Path
import socket
import unittest


class SearchTest(unittest.TestCase):
    def test_count(self):
        path = Path(os.environ["ANNEAL_SERVICE_MATCHER_SOCK"])
        for text, count in [("apple pear plum apple", 4), ("berry", 0), ("", 0)]:
            with self.subTest(text=text), socket.socket(socket.AF_UNIX) as client:
                client.settimeout(3)
                client.connect(str(path))
                client.sendall((text + "\n").encode())
                with client.makefile("r") as reader:
                    self.assertEqual(reader.readline(), f"{count}\n")


if __name__ == "__main__":
    unittest.main()
