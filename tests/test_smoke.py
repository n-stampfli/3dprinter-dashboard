"""Smoke test: the server starts with a pretended printer (tests/stub_server.py, scratch data folder, no device,
no network) and its pages and read-only APIs answer.
Run: python3 -m unittest tests.test_smoke   (from the project folder)"""
import http.client
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))


class ServerSmoke(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        s = socket.socket(); s.bind(("127.0.0.1", 0)); cls.port = s.getsockname()[1]; s.close()
        cls.tmp = tempfile.TemporaryDirectory()
        cls.proc = subprocess.Popen([sys.executable, os.path.join(HERE, "stub_server.py"), cls.tmp.name, str(cls.port)],
                                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", cls.port), 0.2).close(); return
            except OSError:
                time.sleep(0.1)
        cls.proc.kill(); cls.tmp.cleanup()
        raise RuntimeError("stub server did not start")

    @classmethod
    def tearDownClass(cls):
        cls.proc.terminate(); cls.proc.wait(5); cls.tmp.cleanup()

    def get(self, path):
        c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        c.request("GET", path)
        r = c.getresponse()
        body = r.read()
        c.close()
        return r.status, r.getheader("Content-Type", ""), body

    def test_pages(self):
        for path, marker in (("/", b"<html"), ("/spaghetti", b"<html"), ("/design/tokens.css", b"--")):
            with self.subTest(path=path):
                st, ctype, body = self.get(path)
                self.assertEqual(st, 200)
                self.assertIn(marker, body.lower() if marker == b"<html" else body)

    def test_status_has_common_shape(self):
        st, ctype, body = self.get("/api/status")
        self.assertEqual(st, 200)
        self.assertIn("application/json", ctype)
        out = json.loads(body)
        self.assertIsInstance(out, list)
        self.assertGreaterEqual(len(out), 1)
        self.assertIsInstance(out[0], dict)
        self.assertIn("spaghetti", out[0])

    def test_read_only_apis_answer_json(self):
        for path in ("/api/history", "/api/queue", "/api/archive", "/api/stats", "/api/maintenance",
                     "/api/room", "/api/spaghetti/log", "/launcher-status"):
            with self.subTest(path=path):
                st, ctype, body = self.get(path)
                self.assertEqual(st, 200, body[:200])
                json.loads(body)

    def test_unknown_path_is_404(self):
        self.assertEqual(self.get("/no-such-page")[0], 404)


if __name__ == "__main__":
    unittest.main()
