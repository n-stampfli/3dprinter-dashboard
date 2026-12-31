# 3dprinter-dashboard

A web dashboard for a Bambu Lab A1 mini 3D printer that talks to it over your local network only, written in Rust.

![The dashboard with a pretended printer in the middle of a print](docs/screenshot.png)

## What it does
- Shows the printer's state, progress, finish time and temperatures; pause, resume, stop, light and speed.
- Shows the printer camera and, optionally, a second ESP32 camera above the plate.
- Arranges models on the plate in 3D, slices them with Bambu Studio or OrcaSlicer and sends the print.
- Keeps a print history, queue, library, statistics and maintenance list in SQLite.
- Optional: a camera check for failed prints (Google Gemini), phone alerts (ntfy), a room sensor for temperature and
  humidity, and a Unix socket so that a script can print (`agent_print.py`).

It needs the printer in LAN mode (recent firmware also needs Developer Mode). No Bambu account is used.

## Install and start
Linux, git, Rust 1.97 or newer and a C compiler. The server uses Linux features (Unix sockets). Slicing, and the tests, also
need `xvfb-run` (Debian/Ubuntu packages: `git`, `build-essential`, `xvfb`, `xauth`).

1. Make your settings file: copy `.env.example` to `.env` in the repository folder and fill it in (every line is explained
   there); `PRINTER_IP`, `PRINTER_SERIAL` and `PRINTER_ACCESS_CODE` are required.
2. Build and start:

```sh
cargo build --release --locked
./target/release/printer-dashboard
```

Open http://127.0.0.1:8770. `--port=` and `--db=` change the port and the database file.

The program looks for `web/`, `design/` and the settings file in a folder above itself or in the current folder;
`DASH_APP` names that folder. `DASH_DATA` names where the data goes. For slicing, set `SLICER_BIN` to the slicer
program and `SLICER_PROFILES` to its `resources/profiles/BBL` folder.

`DASH_SERVER=1` makes the server listen on all interfaces. Set `DASH_TOKEN` then, and do not expose it to the
internet: it speaks plain HTTP.

### Printing from a script
Set `AGENT_SOCKET=/some/folder/print.sock`; access is decided by the folder's permissions. Then:

```sh
python3 agent_print.py --socket /some/folder/print.sock --status
python3 agent_print.py --socket /some/folder/print.sock model.stl --by script --quote-only
```
Without `--quote-only` the print starts. It is refused while the printer is busy, offline or in an unknown state, and
after a finished or failed print until you pass `--plate-clear`.

### Sensor boards
`firmware/printercam` (ESP32-CAM with a light ring) and `firmware/roomsensor` (ESP32-C3 with a BME280) are Arduino
sketches (Arduino ESP32 core; libraries Adafruit NeoPixel and Adafruit BME280); wiring is described at the top of each. Fill in `secrets.h` as `secrets.h.example` shows.

## Tests
The tests use a pretended printer, camera and slicer on your own computer. The Python ones need Python 3. Run them one
after another, not side by side. They need no printer and no settings file, but `xvfb-run` must be installed.

```sh
cargo test --release
cargo build --release --example testserver
export RUST_TESTSERVER=$PWD/target/release/examples/testserver
python3 -m unittest tests.test_smoke tests.test_cors tests.test_icons tests.test_agent_print
```

## Limits and what was not tested
- Only the A1 mini with a 0.4 mm nozzle: the machine profile is fixed. One printer.
- The Rust server was not run against a real printer, camera, slicer or sensor. It is a rewrite of an earlier Python
  program and was compared with it; those comparisons are not part of this repository.
- The connection to the printer uses TLS without checking its certificate (the printer's is self-made).
- The firmware sketches were not compiled while preparing this repository.
- Times are shown in the server's time zone (`TZ`).

## Licence and credits
MIT, Copyright (c) 2026 n-stampfli. The fonts Sora and Noto are under the SIL Open Font License; details and the Rust
crates are listed in `THIRD-PARTY.md`. Not affiliated with Bambu Lab.
