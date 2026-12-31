"""Home-screen icon (without it iOS shows only a letter): the pages reference only same-host paths for the
touch icon and manifest, and the server hands out /apple-touch-icon.png (180x180 PNG) and the manifest WITHOUT
login, also in server mode with a login token set (iOS fetches the icon without cookies).
Run: python3 -m unittest tests.test_icons   (from the project folder)"""
import http.client
import json
import os
import re
import socket
import struct
import subprocess
import sys
import tempfile
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
WEB = os.path.join(os.path.dirname(HERE), "web")
PAGES = {n: open(os.path.join(WEB, n), encoding="utf-8").read() for n in ("index.html", "spaghetti.html")}


def png_size(b):
    assert b[:8] == b"\x89PNG\r\n\x1a\n"
    return struct.unpack(">II", b[16:24])


class Html(unittest.TestCase):
    def test_only_same_host_references(self):
        for name, page in PAGES.items():
            with self.subTest(page=name):
                self.assertIn('<link rel="apple-touch-icon" href="/apple-touch-icon.png">', page)
                self.assertIn('<link rel="manifest" href="/manifest.webmanifest">', page)
                # everything the page LOADS (<link href>, src= of img/script/iframe) is a same-host path; plain
                # <a href> help links (Bambu error wiki) are clicks, not loads, and JS-built src=${...} are skipped
                refs = re.findall(r'''<link\b[^>]*\bhref\s*=\s*["']([^"']*)["']''', page)
                refs += re.findall(r'''(?<![\w-])src\s*=\s*["']([^"'$]+)["']''', page)
                self.assertTrue(refs)
                for ref in refs:
                    self.assertTrue(ref.startswith("/") and not ref.startswith("//"), f"{name}: {ref}")
        self.assertIn('name="apple-mobile-web-app-capable"', PAGES["index.html"])

    def test_manifest_icons_same_host(self):
        m = json.load(open(os.path.join(WEB, "manifest.webmanifest"), encoding="utf-8"))
        self.assertEqual(m["start_url"], "/")
        self.assertTrue(m["icons"])
        for ic in m["icons"]:
            self.assertTrue(ic["src"].startswith("/") and not ic["src"].startswith("//"), ic["src"])
            w, h = png_size(open(os.path.join(WEB, ic["src"].lstrip("/").replace(
                "apple-touch-icon.png", "icons/apple-touch-icon.png")), "rb").read())
            self.assertEqual(f"{w}x{h}", ic["sizes"])


class ServedWithoutLogin(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        s = socket.socket(); s.bind(("127.0.0.1", 0)); cls.port = s.getsockname()[1]; s.close()
        cls.tmp = tempfile.TemporaryDirectory()
        env = dict(os.environ, STUB_LOGIN="test-only-made-up-token")
        cls.proc = subprocess.Popen([sys.executable, os.path.join(HERE, "stub_server.py"), cls.tmp.name, str(cls.port)],
                                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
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
        c.request("GET", path, headers={"Host": "printer.example.test"})
        r = c.getresponse(); body = r.read(); c.close()
        return r.status, r.getheader("Content-Type", ""), body

    def test_login_still_required_for_page(self):
        self.assertEqual(self.get("/")[0], 401)
        self.assertEqual(self.get("/api/status")[0], 401)

    def test_touch_icon(self):
        for path in ("/apple-touch-icon.png", "/icons/apple-touch-icon.png"):
            st, ctype, body = self.get(path)
            self.assertEqual((st, ctype), (200, "image/png"), path)
            self.assertEqual(png_size(body), (180, 180))

    def test_manifest_and_256(self):
        for path in ("/manifest.webmanifest", "/manifest.json"):
            st, ctype, body = self.get(path)
            self.assertEqual((st, ctype), (200, "application/manifest+json"), path)
            self.assertEqual(json.loads(body)["short_name"], "3D Printers")
        st, ctype, body = self.get("/icons/app-256.png")
        self.assertEqual((st, png_size(body)), (200, (256, 256)))
        self.assertEqual(self.get("/icons/../Cargo.toml")[0], 401)
