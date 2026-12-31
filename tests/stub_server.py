"""Starts the Rust test server (examples/testserver.rs) with a pretended printer and a scratch data folder; nothing
contacts a device or the network. Usage: python3 tests/stub_server.py <datadir> <port>; STUB_LOGIN, STUB_AGENT and
STUB_CORS switch on the login, the agent socket and allowed origins. RUST_TESTSERVER = path of the built program."""
import json
import os
import signal
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
BINARY = os.environ.get("RUST_TESTSERVER") or os.path.join(ROOT, "target", "debug", "examples", "testserver")


def main():
    data, port = sys.argv[1], sys.argv[2]
    settings = {"PRINTER_IP": "127.0.0.2", "PRINTER_SERIAL": "FAKE", "PRINTER_ACCESS_CODE": "x"}
    env = dict(os.environ, DASH_DATA=data, TEST_APP=ROOT, TEST_STUB=data)
    env.pop("DASH_SERVER", None)
    env.pop("AGENT_SOCKET", None)
    settings["CORS_ORIGINS"] = os.environ.get("STUB_CORS", "")
    if os.environ.get("STUB_LOGIN"):
        env["DASH_SERVER"] = "1"
        settings["DASH_TOKEN"] = os.environ["STUB_LOGIN"]
    if os.environ.get("STUB_AGENT"):
        calls = os.path.join(data, "stub-calls.jsonl")

        class Ntfy(BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_POST(self):
                message = self.rfile.read(int(self.headers["Content-Length"])).decode("utf-8")
                with open(calls, "a") as f:
                    f.write(json.dumps({"call": "ntfy", "title": self.headers["Title"], "message": message,
                                        "priority": self.headers["Priority"], "tags": self.headers["Tags"]}) + "\n")
                self.send_response(200)
                self.send_header("Content-Length", "0")
                self.end_headers()

        ntfy = ThreadingHTTPServer(("127.0.0.1", 0), Ntfy)
        threading.Thread(target=ntfy.serve_forever, daemon=True).start()
        settings["NTFY_URL"] = "http://127.0.0.1:%d/topic" % ntfy.server_address[1]
        env["AGENT_SOCKET"] = os.environ["STUB_AGENT"]
        profiles = os.path.join(data, "stub-profiles")
        names = {"machine": ["Bambu Lab A1 mini 0.4 nozzle"],
                 "process": ["0.16mm Optimal @BBL A1M", "0.20mm Standard @BBL A1M"],
                 "filament": ["Generic PETG @BBL A1M", "Generic PLA @BBL A1M", "Generic PLA Silk @BBL A1M"]}
        for folder, entries in names.items():
            os.makedirs(os.path.join(profiles, folder), exist_ok=True)
            for name in entries:
                with open(os.path.join(profiles, folder, name + ".json"), "w", encoding="utf-8") as f:
                    json.dump({"name": name}, f)
        env.update(SLICER_BIN=os.path.join(HERE, "stub_slicer.py"), SLICER_PROFILES=profiles, STUB_DATA=data)
    path = os.path.join(data, "stub-settings")
    with open(path, "w", encoding="utf-8") as f:
        f.writelines("%s=%s\n" % kv for kv in settings.items())
    env["TEST_SETTINGS"] = path
    child = subprocess.Popen([BINARY, "--port=" + port, "--db=" + os.path.join(data, "history.db")], env=env,
                             stdin=subprocess.DEVNULL)
    signal.signal(signal.SIGTERM, lambda *a: child.terminate())
    sys.exit(child.wait())


if __name__ == "__main__":
    main()
