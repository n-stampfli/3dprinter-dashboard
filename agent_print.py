#!/usr/bin/env python3
"""Print a model on the A1 mini from the command line, for scripts and agents. Talks to the dashboard's agent
socket (AGENT_SOCKET); needs no browser, no login, no .env.

  agent_print.py MODEL.stl --by script               slice, show print time + grams, then start
  agent_print.py MODEL.stl --by script --quote-only  slice and show print time + grams, do not start
  agent_print.py MODEL.stl --by script --plate-clear the last print is finished/failed and you checked that the plate is clear
  agent_print.py --status                          printer state and what a print would be refused for now
  agent_print.py --log                             the last agent actions

Always: A1 mini 0.4 nozzle, Generic PLA, 0.20mm Standard (the Layout card's settings), plate 1, the page's
default calibration ticks. Socket: --socket or AGENT_SOCKET, default /run/printer-dashboard/print.sock.
Exit code: 0 started (or quote shown), 2 refused by a guard, 1 any other error. --json prints one JSON object."""
import argparse
import http.client
import json
import os
import socket
import sys
import time

DEFAULT_SOCKET = "/run/printer-dashboard/print.sock"


class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path, timeout):
        super().__init__("localhost", timeout=timeout)
        self.path = path

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect(self.path)


def call(sock, method, path, body=None, timeout=30, ctype="application/json"):
    c = UnixHTTP(sock, timeout)
    try:
        headers = {"Content-Type": ctype} if body is not None else {}
        c.request(method, path, body=body, headers=headers)
        r = c.getresponse()
        data = r.read()
    finally:
        c.close()
    try:
        return r.status, json.loads(data)
    except ValueError:
        return r.status, {"error": data[:200].decode("utf-8", "replace")}


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("model", nargs="?", help=".stl or .3mf file")
    ap.add_argument("--by", default=os.environ.get("USER", ""), help="who asks (logged), default $USER")
    ap.add_argument("--plate-clear", action="store_true", help="you checked that the plate is clear")
    ap.add_argument("--quote-only", action="store_true", help="slice and show time + grams, do not print")
    ap.add_argument("--status", action="store_true")
    ap.add_argument("--log", action="store_true")
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--socket", default=os.environ.get("AGENT_SOCKET") or DEFAULT_SOCKET)
    a = ap.parse_args(argv)

    out = {}

    def done(code, text):
        if a.json:
            print(json.dumps(out))
        elif text:
            print(text)
        return code

    try:
        if a.status or a.log:
            st, out = call(a.socket, "GET", "/status" if a.status else "/log")
            if a.json or a.log:
                return done(0 if st == 200 else 1, json.dumps(out, indent=1))
            p = out.get("printer", {})
            return done(0, f"{p.get('name')}: {'online' if p.get('online') else 'OFFLINE'}, state {p.get('state')}, "
                           f"job {p.get('job') or '-'}, {p.get('progress') or 0}%\n"
                           f"a print now: {out.get('refused_now') or 'would start'}\n"
                           f"with --plate-clear: {out.get('refused_now_if_plate_clear') or 'would start'}")
        if not a.model:
            ap.error("name a model file, or use --status / --log")
        if not a.quote_only:                    # refuse before a slice that could not be printed anyway
            st, pre = call(a.socket, "GET", "/status")
            why = pre.get("refused_now_if_plate_clear" if a.plate_clear else "refused_now") if st == 200 else pre.get("error")
            if why:
                out["print"] = {"error": why}
                return done(2 if st == 200 else 1, f"refused: {why}")
        name = os.path.basename(a.model)
        with open(a.model, "rb") as f:
            data = f.read()
        from urllib.parse import quote
        st, sl = call(a.socket, "POST", f"/slice?name={quote(name)}&by={quote(a.by)}", data, timeout=400,
                      ctype="application/octet-stream")
        out["slice"] = sl
        if st != 200:
            return done(2 if st == 409 else 1, f"slice failed: {sl.get('error')}")
        quote_line = (f"{name}: {sl['time']}, {sl['grams'] or 0:.1f} g "
                      f"({sl['printer_model']}, {sl['filament']}, {sl['process']})")
        if len(sl.get("plates") or []) > 1:
            quote_line += f"\nNOTE: {len(sl['plates'])} plates; only plate 1 is printed"
        if a.quote_only:
            return done(0, quote_line)
        if not a.json:
            print(quote_line, flush=True)
        st, pr = call(a.socket, "POST", "/print",
                      json.dumps({"id": sl["id"], "by": a.by, "plate_clear": a.plate_clear}).encode())
        out["print"] = pr
        if st != 200:
            return done(2 if st == 409 else 1, f"refused: {pr.get('error')}")
        stage = {}
        for _ in range(300):                    # upload + start: usually seconds, give it 5 min
            _, stage = call(a.socket, "GET", f"/send/{pr['token']}")
            if stage.get("stage") in ("started", "error"):
                break
            time.sleep(1)
        out["send"] = stage
        if stage.get("stage") == "started":
            return done(0, "started")
        return done(1, f"not started: {stage.get('error') or stage.get('stage')}")
    except (OSError, http.client.HTTPException) as e:
        out["error"] = str(e)
        return done(1, f"cannot reach the dashboard's agent socket {a.socket}: {e}")


if __name__ == "__main__":
    sys.exit(main())
