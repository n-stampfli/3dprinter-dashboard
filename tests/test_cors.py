"""CORS of /launcher-status: only the origins named in CORS_ORIGINS are echoed, none without the setting; POSTs from
our own page work over https too. Run: python3 -m unittest tests.test_cors"""
import http.client, os, socket, subprocess, sys, tempfile, time, unittest

HERE = os.path.dirname(os.path.abspath(__file__))
ALLOWED = ("https://start.example.test", "https://printer.example.test")


class Cors(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        s = socket.socket(); s.bind(("127.0.0.1", 0)); cls.port = s.getsockname()[1]; s.close()
        cls.tmp = tempfile.TemporaryDirectory()
        cls.proc = subprocess.Popen([sys.executable, os.path.join(HERE, "stub_server.py"), cls.tmp.name, str(cls.port)],
                                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                    env={**os.environ, "STUB_CORS": ",".join(ALLOWED)})
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", cls.port), 0.2).close(); return
            except OSError:
                time.sleep(0.1)
        raise RuntimeError("stub server did not start")

    @classmethod
    def tearDownClass(cls):
        cls.proc.terminate(); cls.proc.wait(5); cls.tmp.cleanup()

    def req(self, method, path, headers, body=None):
        c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        c.request(method, path, body=body, headers={"Host": "localhost", **headers})
        r = c.getresponse(); r.read(); c.close()
        return r

    def allow(self, origin):
        r = self.req("GET", "/launcher-status", {"Origin": origin} if origin else {})
        self.assertEqual(r.status, 200)
        return r.getheaders(), r.getheader("Access-Control-Allow-Origin")

    def test_allowed_origins_are_echoed(self):
        for o in ALLOWED:
            self.assertEqual(self.allow(o)[1], o)

    def test_other_sites_get_no_allow_header(self):
        for o in (None, "https://evil.example", ALLOWED[0] + "/", "http://start.example.test", "null"):
            hs, v = self.allow(o)
            self.assertIsNone(v, o)
            self.assertNotIn("access-control-allow-origin", [k.lower() for k, _ in hs], o)

    def test_post_from_own_page_over_https(self):
        b = b'{"price": 25}'
        h = {"X-Dashboard": "1", "Content-Type": "application/json", "Content-Length": str(len(b))}
        for origin, want in (("https://localhost", 200), ("http://localhost", 200), ("https://evil.example", 403)):
            self.assertEqual(self.req("POST", "/api/settings/price", {**h, "Origin": origin}, b).status, want, origin)

if __name__ == "__main__":
    unittest.main()
