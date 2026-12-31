//! The server for the tests: the same code as the finished program, with what only tests may change (the clock, the
//! ports towards the pretend devices, the two internet services, a pretended printer). It refuses every address
//! that is not loopback. Everything is chosen through TEST_* variables.
//!
//! With TEST_CLOCK the time stands still until a line on stdin moves it: "time <epoch>" sets it, "tick <loop>" lets
//! one background loop do one round, "unlocked" waits until the send lock is free. Each line is answered with "ok" or
//! "no".

use printer_dashboard::clock::Clock;
use printer_dashboard::config::{Hooks, Stub};
use printer_dashboard::json::{self, Value, object};
use printer_dashboard::printer::Options;
use printer_dashboard::py::{self, PyStr};
use printer_dashboard::start;
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

#[derive(Default)]
struct Loop {
    waiting: bool,
    released: u64,
    /// How often the loop has arrived at its pause.
    arrived: u64,
}

#[derive(Default)]
struct State {
    now: f64,
    loops: HashMap<String, Loop>,
}

#[derive(Default)]
struct Virtual {
    state: Mutex<State>,
    changed: Condvar,
}

impl Virtual {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Release the loop's pause and wait until it pauses again.
    fn tick(&self, name: &str) -> bool {
        let limit = Duration::from_secs(90);
        let waiting = |s: &mut State| !s.loops.get(name).is_some_and(|l| l.waiting);
        let (mut state, timeout) = self.changed.wait_timeout_while(self.lock(), limit, waiting).unwrap_or_else(PoisonError::into_inner);
        if timeout.timed_out() {
            return false;
        }
        let entry = state.loops.entry(name.to_string()).or_default();
        entry.released += 1;
        entry.waiting = false;
        let before = entry.arrived;
        self.changed.notify_all();
        let still = |s: &mut State| s.loops.get(name).is_some_and(|l| l.arrived == before);
        !self.changed.wait_timeout_while(state, limit, still).unwrap_or_else(PoisonError::into_inner).1.timed_out()
    }
}

struct TestClock(Arc<Virtual>);

impl Clock for TestClock {
    fn now(&self) -> f64 {
        self.0.lock().now
    }

    fn pause(&self, name: &'static str, _seconds: f64) {
        let mut state = self.0.lock();
        let entry = state.loops.entry(name.to_string()).or_default();
        entry.waiting = true;
        entry.arrived += 1;
        let seen = entry.released;
        self.0.changed.notify_all();
        let paused = |s: &mut State| s.loops.get(name).is_some_and(|l| l.released == seen);
        drop(self.0.changed.wait_while(state, paused).unwrap_or_else(PoisonError::into_inner));
    }
}

/// tests/stub_server.py's pretended printer: its report is read from a file, what would be sent is written down.
struct FilePrinter {
    folder: PathBuf,
    initial: String,
}

impl FilePrinter {
    fn record(&self, entry: &Value) {
        let file = std::fs::OpenOptions::new().append(true).create(true).open(self.folder.join("stub-calls.jsonl"));
        if let Ok(mut f) = file {
            let _ = f.write_all(format!("{}\n", json::dumps(entry)).as_bytes());
        }
    }
}

fn entries(v: Option<&Value>) -> Vec<(PyStr, Value)> {
    match v {
        Some(Value::Dict(d)) => d.clone(),
        _ => Vec::new(),
    }
}

impl Stub for FilePrinter {
    fn state(&self) -> Option<(Vec<(PyStr, Value)>, bool)> {
        match std::fs::read(self.folder.join("stub-printer.json")) {
            Ok(bytes) => {
                let file = json::loads(&bytes).ok()?;
                let online = !matches!(file.get("online"), Some(Value::Bool(false)));
                Some((entries(file.get("raw")), online))
            }
            Err(_) => Some((entries(json::loads(self.initial.as_bytes()).ok().as_ref()), true)),
        }
    }

    fn upload(&self, remote_name: &str) {
        self.record(&object([("call", Value::text("upload")), ("name", Value::text(remote_name))]));
    }

    fn start_print(&self, remote_name: &str, plate_gcode: &str, o: &Options) {
        let options = object([
            ("bed_levelling", Value::Bool(o.bed_levelling)),
            ("flow_cali", Value::Bool(o.flow_cali)),
            ("vibration_cali", Value::Bool(o.vibration_cali)),
            ("layer_inspect", Value::Bool(o.layer_inspect)),
            ("timelapse", Value::Bool(o.timelapse)),
        ]);
        self.record(&object([
            ("call", Value::text("start_print")),
            ("name", Value::text(remote_name)),
            ("plate", Value::text(plate_gcode)),
            ("options", options),
        ]));
    }
}

fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn number<T: std::str::FromStr>(name: &str) -> Option<T> {
    variable(name).and_then(|v| v.parse().ok())
}

fn main() {
    printer_dashboard::start::return_memory();
    let mut hooks = Hooks::real();
    hooks.loopback_only = true;
    // no port of a real device unless a test names one
    hooks.mqtt_port = number("TEST_MQTT_PORT").unwrap_or(9);
    hooks.ftps_port = number("TEST_FTPS_PORT").unwrap_or(9);
    hooks.camera_port = number("TEST_CAMERA_PORT").unwrap_or(9);
    hooks.stream_port = number("TEST_STREAM_PORT").unwrap_or(9);
    hooks.gemini_base = variable("TEST_GEMINI_BASE").unwrap_or_else(|| "http://127.0.0.1:9".into());
    hooks.push_base = variable("TEST_PUSH_BASE").unwrap_or_else(|| "http://127.0.0.1:9".into());
    if let Some(seconds) = number("TEST_SLICE_TIMEOUT") {
        hooks.slice_timeout = Duration::from_secs(seconds);
    }
    if let Some(folder) = variable("TEST_STUB") {
        let initial = variable("STUB_RAW").unwrap_or_else(|| r#"{"gcode_state": "IDLE"}"#.into());
        hooks.stub = Some(Arc::new(FilePrinter { folder: folder.into(), initial }));
    }
    if let Some(start_at) = variable("TEST_CLOCK").and_then(|v| py::float(&py::pystr(&v))) {
        let clock = Arc::new(Virtual::default());
        clock.lock().now = start_at;
        hooks.clock = Arc::new(TestClock(clock.clone()));
        let sending = hooks.sending.clone();
        std::thread::spawn(move || {
            let unlocked = || {
                let end = std::time::Instant::now() + Duration::from_secs(30);
                while sending.get().is_none_or(|busy| busy()) {
                    if std::time::Instant::now() > end {
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                true
            };
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                let done = match line.split_once(' ') {
                    Some(("time", t)) => t.parse().map(|t| clock.lock().now = t).is_ok(),
                    Some(("tick", name)) => clock.tick(name),
                    _ => line == "unlocked" && unlocked(),
                };
                println!("{}", if done { "ok" } else { "no" });
            }
        });
    }
    let (Some(app), Some(settings)) = (variable("TEST_APP"), variable("TEST_SETTINGS")) else {
        eprintln!("TEST_APP and TEST_SETTINGS are needed");
        std::process::exit(2);
    };
    let options = start::Options { app: app.into(), settings: settings.into(), args: std::env::args().skip(1).collect() };
    if let Err(e) = start::run(options, hooks) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
