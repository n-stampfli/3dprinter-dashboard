"""Print on command for an agent (the agent socket and agent_print.py): guards and access.
Starts the test server with a FAKE printer, a fake slicer and a fake ntfy (tests/stub_server.py, STUB_AGENT);
nothing reaches a printer, the slicer or the phone. Run: python3 -m unittest tests.test_agent_print"""
import contextlib
import http.client
import io
import json
import os
import socket
import stat
import subprocess
import sys
import tempfile
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))
import agent_print  # noqa: E402

RAW = {"idle": {"gcode_state": "IDLE"}, "printing": {"gcode_state": "RUNNING", "mc_percent": 40},
       "finished": {"gcode_state": "FINISH"}, "failed": {"gcode_state": "FAILED"}, "unknown": {}}


class AgentPrint(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        s = socket.socket(); s.bind(("127.0.0.1", 0)); cls.port = s.getsockname()[1]; s.close()
        cls.tmp = tempfile.TemporaryDirectory()
        cls.data = os.path.join(cls.tmp.name, "data"); os.mkdir(cls.data)
        cls.sock = os.path.join(cls.tmp.name, "print.sock")
        cls.model = os.path.join(cls.tmp.name, "cube.stl")
        with open(cls.model, "wb") as f:
            f.write(b"solid cube\nendsolid cube\n")
        cls.proc = subprocess.Popen([sys.executable, os.path.join(HERE, "stub_server.py"), cls.data, str(cls.port)],
                                    env={**os.environ, "STUB_AGENT": cls.sock},
                                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(100):
            if os.path.exists(cls.sock):
                try:
                    socket.create_connection(("127.0.0.1", cls.port), 0.2).close(); return
                except OSError:
                    pass
            time.sleep(0.1)
        cls.proc.kill(); cls.tmp.cleanup()
        raise RuntimeError("stub server did not start")

    @classmethod
    def tearDownClass(cls):
        cls.proc.terminate(); cls.proc.wait(5); cls.tmp.cleanup()

    # ---- helpers ----
    def printer(self, state, online=True, sliced_for="Bambu Lab A1 mini"):
        with open(os.path.join(self.data, "stub-printer.json"), "w") as f:
            json.dump({"raw": RAW[state], "online": online}, f)
        with open(os.path.join(self.data, "stub-sliced-for"), "w") as f:
            f.write(sliced_for)

    def calls(self, kind=None):
        try:
            with open(os.path.join(self.data, "stub-calls.jsonl")) as f:
                out = [json.loads(line) for line in f]
        except FileNotFoundError:
            return []
        return [c for c in out if kind is None or c["call"] == kind]

    def log(self):
        with open(os.path.join(self.data, "agent-prints.jsonl")) as f:
            return [json.loads(line) for line in f]

    def cli(self, *args):
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            code = agent_print.main(["--socket", self.sock, "--json", *args])
        return code, json.loads(buf.getvalue())

    def run_print(self, *extra):
        before = len(self.calls("start_print"))
        code, out = self.cli(self.model, "--by", "script", *extra)
        return code, out, len(self.calls("start_print")) - before

    # ---- the happy path ----
    def test_idle_prints_with_layout_card_settings_logs_and_alerts(self):
        self.printer("idle")
        ntfy_before = len(self.calls("ntfy"))
        code, out, started = self.run_print()
        self.assertEqual((code, started), (0, 1), out)
        self.assertEqual(out["send"]["stage"], "started")
        self.assertEqual((out["slice"]["seconds"], out["slice"]["grams"], out["slice"]["time"]), (3900, 12.5, "1 h 05 min"))
        sl = self.calls("slice")[-1]
        self.assertEqual((sl["process"], sl["filament"]), ("0.20mm Standard @BBL A1M", "Generic PLA @BBL A1M"))
        sp = self.calls("start_print")[-1]
        self.assertEqual(sp["plate"], "Metadata/plate_1.gcode")
        self.assertEqual(sp["options"], {"bed_levelling": True, "flow_cali": True, "vibration_cali": True,
                                         "layer_inspect": False, "timelapse": False})
        for _ in range(50):                      # the alert + "started" line come right after the start command
            if len(self.calls("ntfy")) > ntfy_before:
                break
            time.sleep(0.1)
        n = self.calls("ntfy")[-1]
        self.assertEqual(n["title"], "A1 mini: print started by script")
        self.assertIn("cube.stl: 1 h 05 min, 12 g", n["message"])
        self.assertEqual(n["priority"], "default")
        entries = [e for e in self.log() if e.get("token") == out["print"]["token"]]
        self.assertEqual([e["action"] for e in entries], ["print", "started"])
        for e in entries:
            self.assertEqual((e["by"], e["file"], e["uid"]), ("script", "cube.stl", os.getuid()))
            self.assertRegex(e["time"], r"^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d$")

    def test_quote_only_does_not_print(self):
        self.printer("idle")
        code, out, started = self.run_print("--quote-only")
        self.assertEqual((code, started), (0, 0))
        self.assertNotIn("print", out)
        self.assertEqual(out["slice"]["grams"], 12.5)

    # ---- guards ----
    def assert_refused(self, why, *extra):
        """The server refuses (409, logged) even when asked directly, and the CLI refuses with exit 2
        without slicing first."""
        plate_clear = "--plate-clear" in extra
        before = len(self.calls("start_print"))
        with open(self.model, "rb") as f:
            st, sl = self.raw("POST", "/slice?name=cube.stl&by=script", f.read())
        self.assertEqual(st, 200, sl)
        st, out = self.raw("POST", "/print", json.dumps({"id": sl["id"], "by": "script", "plate_clear": plate_clear}).encode())
        self.assertEqual(st, 409, out)
        self.assertIn(why, out["error"])
        last = self.log()[-1]
        self.assertEqual((last["action"], last["ok"], last["by"], last["file"]), ("print", False, "script", "cube.stl"))
        slices = len(self.calls("slice"))
        code, out, started = self.run_print(*extra)
        self.assertEqual((code, started), (2, 0), out)
        self.assertIn(why, out["print"]["error"])
        self.assertEqual(len(self.calls("start_print")), before)
        if "sliced for" not in why:            # the model check needs the sliced file, the others come first
            self.assertEqual(len(self.calls("slice")), slices)

    def test_offline_refused(self):
        self.printer("idle", online=False)
        self.assert_refused("offline", "--plate-clear")

    def test_busy_refused(self):
        self.printer("printing")
        self.assert_refused("busy", "--plate-clear")

    def test_unknown_state_refused(self):
        self.printer("unknown")
        self.assert_refused("unknown", "--plate-clear")

    def test_sliced_for_another_printer_refused(self):
        self.printer("idle", sliced_for="Bambu Lab H2S")
        self.assert_refused("sliced for Bambu Lab H2S")

    def test_finished_needs_plate_clear(self):
        self.printer("finished")
        self.assert_refused("plate_clear")
        code, out, started = self.run_print("--plate-clear")
        self.assertEqual((code, started), (0, 1), out)
        self.assertTrue([e for e in self.log() if e.get("token") == out["print"]["token"]][0]["plate_clear"])

    def test_failed_needs_plate_clear(self):
        self.printer("failed")
        self.assert_refused("plate_clear")
        code, out, started = self.run_print("--plate-clear")
        self.assertEqual((code, started), (0, 1), out)

    def test_status_says_what_would_be_refused(self):
        self.printer("finished")
        code, out = self.cli("--status")
        self.assertIn("plate_clear", out["refused_now"])
        self.assertIsNone(out["refused_now_if_plate_clear"])

    # ---- requests the API must turn down ----
    def raw(self, method, path, body=None):
        c = agent_print.UnixHTTP(self.sock, 10)
        with contextlib.suppress(BrokenPipeError):     # a refusal may be answered before the body is read
            c.request(method, path, body=body)
        r = c.getresponse(); data = r.read(); c.close()
        return r.status, json.loads(data)

    def test_only_ids_sliced_through_the_agent_api(self):
        self.printer("idle")
        os.makedirs(os.path.join(self.data, "uploads"), exist_ok=True)
        fake = "0" * 32
        with open(os.path.join(self.data, "uploads", fake + ".3mf"), "wb") as f:
            f.write(b"x")
        st, out = self.raw("POST", "/print", json.dumps({"id": fake, "by": "script", "plate_clear": True}).encode())
        self.assertEqual(st, 400)
        self.assertIn("slice the model through this API", out["error"])

    def test_who_is_required(self):
        st, _ = self.raw("POST", "/print", json.dumps({"id": "1", "plate_clear": True}).encode())
        self.assertEqual(st, 400)
        st, _ = self.raw("POST", "/slice?name=a.stl", b"solid")
        self.assertEqual(st, 400)

    # ---- access ----
    def test_socket_is_owner_and_group_only(self):
        mode = os.stat(self.sock).st_mode
        self.assertTrue(stat.S_ISSOCK(mode))
        self.assertEqual(stat.S_IMODE(mode), 0o660)

    def test_web_port_has_no_agent_routes_and_keeps_its_checks(self):
        def post(path, headers):
            c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
            c.request("POST", path, body=b"{}", headers={"Host": "localhost", "Content-Length": "2", **headers})
            r = c.getresponse(); r.read(); c.close()
            return r.status
        for path in ("/print", "/slice?name=a.stl&by=script", "/agent/print"):
            self.assertEqual(post(path, {}), 403, path)                         # no X-Dashboard: forbidden
            self.assertEqual(post(path, {"X-Dashboard": "1"}), 404, path)      # own page: no such route
        self.assertEqual(post("/api/print", {}), 403)
        self.assertEqual(post("/api/print", {"X-Dashboard": "1", "Origin": "https://evil.example"}), 403)
        before = len(self.calls("start_print"))
        self.printer("idle")
        self.assertEqual(post("/api/print", {"X-Dashboard": "1"}), 400)       # page path still needs a file + confirm
        self.assertEqual(len(self.calls("start_print")), before)


if __name__ == "__main__":
    unittest.main()
