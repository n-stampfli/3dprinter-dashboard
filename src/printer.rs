//! printers/bambu.py: the Bambu adapter. Every printer adapter returns the same status shape.

use crate::camera::Camera;
use crate::config::Hooks;
use crate::exc::{Kind, R, fail};
use crate::json::{self, Value, object};
use crate::mqtt;
use crate::py::{self, PyStr};
use crate::pyv;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

const STAGES: [&str; 22] = [
    "Printing", "Auto bed levelling", "Heating the bed", "Sweeping XY mechanics", "Changing filament", "Paused (M400)",
    "Paused: filament ran out", "Heating the nozzle", "Calibrating extrusion", "Scanning the bed surface",
    "Inspecting the first layer", "Identifying the build plate", "Calibrating micro lidar", "Homing the toolhead",
    "Cleaning the nozzle tip", "Checking nozzle temperature", "Paused by user", "Paused: front cover fell",
    "Calibrating micro lidar", "Calibrating extrusion flow", "Paused: nozzle temperature problem",
    "Paused: bed temperature problem",
];
const SPEEDS: [(&str, u8); 4] = [("silent", 1), ("standard", 2), ("sport", 3), ("ludicrous", 4)];
pub const MODEL_NAME: &str = "Bambu Lab A1 mini";
const MODEL_ID: &str = "N1";
/// The merged report may not grow without end (Python's can).
const MAX_KEYS: usize = 4096;
/// A start command the printer never confirms holds further starts this long.
const START_HOLD_SECONDS: f64 = 120.0;
/// A report with one of these, received after a start command, shows that the printer has taken it.
const TAKEN: [&str; 4] = ["PREPARE", "RUNNING", "PAUSE", "FAILED"];
const ENDED: &str = "Another print ended during the upload: the plate may not be empty.";
pub const HELD_UNCONFIRMED: &str =
    "The last print has not been confirmed by the printer yet: wait until it reports the new print (at most 2 minutes)";
pub const HELD_NO_REPORT: &str = "Waiting for the printer's first report since it connected: try again in a few seconds";
const CONNECTION_CHANGED: &str =
    "The connection to the printer changed since this was checked: nothing was sent. Try again.";

pub struct Options {
    pub bed_levelling: bool,
    pub flow_cali: bool,
    pub vibration_cali: bool,
    pub layer_inspect: bool,
    pub timelapse: bool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What decides whether a print may be started. Python has none of this but the send lock, and so can start a print
/// twice (the printer still says IDLE after a start) or start one on the state from before a reconnect.
#[derive(Default)]
struct Gate {
    /// Python's send lock: an upload and start is under way.
    sending: bool,
    /// The start command that no report has confirmed yet.
    unconfirmed: Option<Unconfirmed>,
    /// The connection on which a report with gcode_state has arrived.
    reported_on: u64,
    /// Reports that changed gcode_state or the job's name, not for pause and resume (print_mark() of Python).
    prints: u64,
}

/// The full guard of one send, run again as its start command goes out.
pub type Guard = Box<dyn Fn(&Value) -> R<Option<(u16, String)>> + std::marker::Send>;

/// Why a start command was not sent, or was not sent for sure.
pub enum NotStarted {
    /// The guards said no as the command was about to go out: nothing was sent.
    Refused(String),
    Failed(String),
}

impl From<String> for NotStarted {
    fn from(why: String) -> Self {
        NotStarted::Failed(why)
    }
}

#[derive(Clone, Copy)]
struct Unconfirmed {
    /// The number of the start command.
    number: u64,
    /// The server's time when it was handed over.
    since: f64,
    /// Whether a FAILED report confirms it: not while the printer may only be repeating the FAILED it showed
    /// already when the command was handed over. Any other state after the command ends that doubt.
    failed_counts: bool,
}

/// The right to upload and start one print: what Python's send lock is, tied to the connection it was checked on.
pub struct SendSlot {
    printer: Arc<Printer>,
    /// The connection the guards were checked on: the start command goes out on this one or not at all.
    connection: u64,
    /// print_mark() as it was before the first check.
    seen: u64,
    guard: Guard,
}

impl Drop for SendSlot {
    fn drop(&mut self) {
        lock(&self.printer.gate).sending = false;
    }
}

/// The merged partial reports, in the order a Python dict keeps them. Never cleared.
#[derive(Default, Clone)]
pub struct Raw {
    at: HashMap<PyStr, usize>,
    entries: Vec<(PyStr, Value)>,
    updated: Option<f64>,
}

impl Raw {
    fn set(&mut self, key: PyStr, value: Value) {
        match self.at.get(&key) {
            Some(&i) => self.entries[i].1 = value,
            None if self.entries.len() < MAX_KEYS => {
                self.at.insert(key.clone(), self.entries.len());
                self.entries.push((key, value));
            }
            None => {}
        }
    }
    fn get(&self, key: &str) -> Option<&Value> {
        self.at.get(&py::pystr(key)).map(|&i| &self.entries[i].1)
    }
    fn val(&self, key: &str) -> &Value {
        self.get(key).unwrap_or(&pyv::NONE)
    }
}

/// The pairs of dict.update(x), or None where Python raises.
fn pairs(data: Value) -> Option<Vec<(PyStr, Value)>> {
    match data {
        Value::Dict(entries) => Some(entries),
        Value::List(items) => {
            let mut out = Vec::new();
            for item in items {
                match item {
                    Value::List(mut pair) if pair.len() == 2 => {
                        let value = pair.pop()?;
                        match pair.pop()? {
                            Value::Str(key) => out.push((key, value)),
                            Value::List(_) | Value::Dict(_) => return None, // unhashable
                            _ => {} // a key that is no str is never looked up
                        }
                    }
                    Value::Str(s) if s.len() == 2 => out.push((vec![s[0]], Value::Str(vec![s[1]]))),
                    Value::Dict(mut d) if d.len() == 2 => {
                        let second = d.pop()?.0;
                        out.push((d.pop()?.0, Value::Str(second)));
                    }
                    _ => return None,
                }
            }
            Some(out)
        }
        _ => None,
    }
}

pub struct Printer {
    pub name: &'static str,
    ip: String,
    serial: String,
    code: String,
    hooks: Arc<Hooks>,
    raw: Mutex<Raw>,
    online: AtomicBool,
    client: OnceLock<mqtt::Client>,
    gate: Mutex<Gate>,
    /// How many start commands have been handed to the MQTT client.
    handed: AtomicU64,
    pub camera: Arc<Camera>,
}

struct Link(Arc<Printer>);

impl mqtt::Events for Link {
    fn connected(&self) {
        let p = &self.0;
        p.online.store(true, Ordering::SeqCst);
        if let Some(c) = p.client.get() {
            c.subscribe(&format!("device/{}/report", p.serial));
        }
        p.request_full_status();
    }
    fn disconnected(&self) {
        self.0.online.store(false, Ordering::SeqCst);
    }
    fn message(&self, payload: &[u8]) {
        self.0.on_message(payload);
    }
}

impl Printer {
    pub fn new(name: &'static str, ip: &str, serial: &str, code: &str, hooks: Arc<Hooks>) -> Arc<Printer> {
        let camera = Camera::new(ip, code, hooks.clone());
        Arc::new(Printer {
            name,
            ip: ip.into(),
            serial: serial.into(),
            code: code.into(),
            hooks,
            raw: Mutex::default(),
            online: AtomicBool::new(false),
            client: OnceLock::new(),
            gate: Mutex::default(),
            handed: AtomicU64::new(0),
            camera,
        })
    }

    pub fn start(self: &Arc<Self>) {
        if self.hooks.stub.is_some() {
            return;
        }
        let me = self.clone();
        mqtt::Client::start(self.ip.clone(), self.hooks.mqtt_port, "bblp", self.code.clone(), self.hooks.loopback_only, move |client| {
            let _ = me.client.set(client);
            Arc::new(Link(me.clone()))
        });
        let me = self.clone();
        crate::spawn(move || {
            loop {
                me.hooks.clock.pause("refresh", 20.0);
                me.request_full_status();
            }
        });
    }

    fn request_topic(&self) -> String {
        format!("device/{}/request", self.serial)
    }

    fn request_full_status(&self) {
        // standard "pushall": asks the printer to report everything; changes nothing
        if let Some(c) = self.client.get()
            && self.online.load(Ordering::SeqCst)
        {
            // never waits: this runs on the MQTT thread too
            c.publish_nowait(&self.request_topic(), r#"{"pushing": {"sequence_id": "0", "command": "pushall"}}"#);
        }
    }

    fn on_message(&self, payload: &[u8]) {
        // read first: only a start command handed over before this report arrived can be confirmed by it
        let handed_before = self.handed.load(Ordering::SeqCst);
        let Ok(value) = json::loads(payload) else { return };
        let Value::Dict(entries) = value else { return };
        let print = py::pystr("print");
        let Some((_, data)) = entries.into_iter().find(|(k, _)| *k == print) else { return };
        if !pyv::truthy(&data) {
            return;
        }
        let Some(pairs) = pairs(data) else { return };
        let state_key = py::pystr("gcode_state");
        let state = pairs.iter().rev().find(|(k, _)| *k == state_key).map(|(_, v)| v.clone());
        // the gate is held while the merged report changes, so claim() sees both or neither
        let mut gate = lock(&self.gate);
        let mut raw = lock(&self.raw);
        let job = |raw: &Raw| (raw.get("gcode_state").cloned(), raw.get("subtask_name").cloned());
        let was = job(&raw);
        for (key, value) in pairs {
            raw.set(key, value);
        }
        let now = job(&raw);
        if now != was {
            let held = |state: &Option<Value>| state.as_ref().is_some_and(|s| is(s, "RUNNING") || is(s, "PAUSE"));
            if now.1 != was.1 || !(held(&was.0) && held(&now.0)) {
                gate.prints += 1;
            }
        }
        raw.updated = Some(self.hooks.clock.now());
        if let Some(state @ Value::Str(_)) = &state {
            gate.reported_on = self.connection();
            if let Some(start) = gate.unconfirmed.as_mut().filter(|u| u.number <= handed_before) {
                let failed = is(state, "FAILED");
                start.failed_counts |= !failed;
                if TAKEN.iter().any(|t| is(state, t)) && (!failed || start.failed_counts) {
                    gate.unconfirmed = None;
                }
            }
        }
    }

    // ---- the gate in front of a start ----

    /// The number of the current printer connection. Read it before the checks for a command are made.
    pub fn connection(&self) -> u64 {
        self.client.get().map_or(0, mqtt::Client::connection)
    }

    /// A number that moves when another print is, or was, on the plate. Pause and resume leave it.
    /// For a start, read it before the checks for the print are made.
    pub fn print_mark(&self) -> u64 {
        lock(&self.gate).prints
    }

    /// Why a start would be held back now, apart from Python's guards and the send lock.
    fn held(&self, gate: &mut Gate, connection: u64) -> Option<&'static str> {
        if let Some(start) = gate.unconfirmed {
            let now = self.hooks.clock.now();
            if now < start.since {
                gate.unconfirmed = Some(Unconfirmed { since: now, ..start }); // the clock was set back: count from here
                return Some(HELD_UNCONFIRMED);
            }
            if now - start.since < START_HOLD_SECONDS {
                return Some(HELD_UNCONFIRMED);
            }
            gate.unconfirmed = None;
        }
        let reported = self.hooks.stub.is_some() || (gate.reported_on == connection && connection == self.connection());
        (!reported).then_some(HELD_NO_REPORT)
    }

    /// Python's SEND_LOCK.locked().
    pub fn sending(&self) -> bool {
        lock(&self.gate).sending
    }

    /// held(), for the agent's status.
    pub fn held_now(&self) -> Option<&'static str> {
        let connection = self.connection();
        self.held(&mut lock(&self.gate), connection)
    }

    /// Checks everything and takes the send lock in one step: no report and no other start fits in between.
    /// `connection` and `seen` (print_mark()) were read before the caller's own checks; `guard` runs those checks again on
    /// the state as it is now, here and once more as the start command goes out. Err: status code and text.
    pub fn claim(
        self: &Arc<Self>,
        connection: u64,
        seen: u64,
        guard: Guard,
    ) -> R<Result<SendSlot, (u16, String)>> {
        let mut gate = lock(&self.gate);
        if gate.sending {
            return Ok(Err((409, "Another send is in progress".into())));
        }
        if let Some(refusal) = guard(&self.status()?)? {
            return Ok(Err(refusal));
        }
        if let Some(why) = self.held(&mut gate, connection) {
            return Ok(Err((409, why.into())));
        }
        gate.sending = true;
        Ok(Ok(SendSlot { printer: self.clone(), connection, seen, guard }))
    }

    // ---- sending prints ----

    pub fn upload_file(&self, path: &std::path::Path, remote_name: &str) -> Result<(), String> {
        if let Some(stub) = &self.hooks.stub {
            stub.upload(remote_name);
            return Ok(());
        }
        crate::ftps::upload(&self.ip, self.hooks.ftps_port, &self.code, path, remote_name, self.hooks.loopback_only)
    }

    /// Hands one command to the MQTT client, for the connection it was checked on and no other.
    fn hand(&self, connection: u64, command: &Value) -> Result<mqtt::Handed, String> {
        let client = self.client.get().filter(|_| self.online.load(Ordering::SeqCst)).ok_or("Printer is not connected")?;
        client.hand(Some(connection), &self.request_topic(), &json::dumps(command)).map_err(|refused| match refused {
            mqtt::Refused::NotConnected => "Message publish failed: The client is not currently connected.".into(),
            mqtt::Refused::OtherConnection => CONNECTION_CHANGED.into(),
        })
    }

    fn send(&self, connection: u64, command: Value) -> Result<(), String> {
        self.hand(connection, &command)?.wait()
    }

    /// The start command. Once it is handed over, further starts are held until a report confirms it (or for
    /// START_HOLD_SECONDS), whatever the wait for it says.
    pub fn start_print(&self, slot: &SendSlot, remote_name: &str, plate_gcode: &str, md5: &str, o: &Options) -> Result<(), NotStarted> {
        if let Some(stub) = &self.hooks.stub {
            stub.start_print(remote_name, plate_gcode, o);
            return Ok(());
        }
        let subtask = remote_name.strip_suffix(".gcode.3mf").unwrap_or(remote_name);
        let t = Value::text;
        let command = object([(
            "print",
            object([
                ("sequence_id", t("0")),
                ("command", t("project_file")),
                ("param", t(plate_gcode)),
                ("project_id", t("0")),
                ("profile_id", t("0")),
                ("task_id", t("0")),
                ("subtask_id", t("0")),
                ("subtask_name", t(subtask)),
                ("file", t(remote_name)),
                ("url", t(&format!("file:///sdcard/{remote_name}"))),
                ("md5", t(md5)),
                ("timelapse", Value::Bool(o.timelapse)),
                ("bed_type", t("auto")),
                ("bed_levelling", Value::Bool(o.bed_levelling)),
                ("flow_cali", Value::Bool(o.flow_cali)),
                ("vibration_cali", Value::Bool(o.vibration_cali)),
                ("layer_inspect", Value::Bool(o.layer_inspect)),
                ("use_ams", Value::Bool(false)),
                ("ams_mapping", Value::List(Vec::new())),
            ]),
        )]);
        let handed = {
            let mut gate = lock(&self.gate);
            // the checks were made before the upload: once more, on the state as it is with the gate held
            let status = self.status().map_err(|e| e.msg)?;
            let online = status.get("online").is_some_and(pyv::truthy);
            let free = status.get("state").is_some_and(|s| is(s, "idle") || is(s, "finished") || is(s, "failed"));
            if online && free && gate.prints != slot.seen {
                return Err(NotStarted::Refused(ENDED.into()));
            }
            if let Some((_, why)) = (slot.guard)(&status).map_err(|e| e.msg)? {
                return Err(NotStarted::Refused(why));
            }
            // the state before the command: on_message() changes it only under the gate, so no report fits in between
            let failed_before = lock(&self.raw).get("gcode_state").is_some_and(|s| is(s, "FAILED"));
            let handed = self.hand(slot.connection, &command)?;
            let number = self.handed.fetch_add(1, Ordering::SeqCst) + 1;
            gate.unconfirmed = Some(Unconfirmed { number, since: self.hooks.clock.now(), failed_counts: !failed_before });
            handed
        };
        Ok(handed.wait()?)
    }

    /// Pause the print `seen` (a print_mark()) was read on. Ok(false), nothing sent: it is no longer the current one.
    pub fn pause_print(&self, connection: u64, seen: u64) -> Result<bool, String> {
        let command = object([("sequence_id", Value::text("0")), ("command", Value::text("pause"))]);
        let handed = {
            let gate = lock(&self.gate); // no report between the look and the command
            if gate.prints != seen {
                return Ok(false);
            }
            self.hand(connection, &object([("print", command)]))?
        };
        handed.wait().map(|()| true)
    }

    /// Pause, resume or stop the current print.
    pub fn control(&self, connection: u64, action: &str) -> Result<(), String> {
        if !matches!(action, "pause" | "resume" | "stop") {
            return Err("unknown action".into());
        }
        let command = object([("sequence_id", Value::text("0")), ("command", Value::text(action))]);
        self.send(connection, object([("print", command)]))
    }

    pub fn has_speed(name: &Value) -> bool {
        matches!(name, Value::Str(s) if SPEEDS.iter().any(|(n, _)| *s == py::pystr(n)))
    }

    pub fn set_speed(&self, connection: u64, name: &Value) -> Result<(), String> {
        let found = SPEEDS.iter().find(|(n, _)| pyv::str_of(name) == py::pystr(n));
        let (_, level) = found.ok_or("unknown speed")?;
        self.send(connection, object([(
            "print",
            object([("sequence_id", Value::text("0")), ("command", Value::text("print_speed")), ("param", Value::text(&level.to_string()))]),
        )]))
    }

    pub fn set_light(&self, connection: u64, on: bool) -> Result<(), String> {
        let mode = if on { "on" } else { "off" };
        self.send(connection, object([(
            "system",
            object([
                ("sequence_id", Value::text("0")),
                ("command", Value::text("ledctrl")),
                ("led_node", Value::text("chamber_light")),
                ("led_mode", Value::text(mode)),
                ("led_on_time", Value::int(500)),
                ("led_off_time", Value::int(500)),
                ("loop_times", Value::int(1)),
                ("interval_time", Value::int(1000)),
            ]),
        )]))?;
        let report = object([("node", Value::text("chamber_light")), ("mode", Value::text(mode))]);
        lock(&self.raw).set(py::pystr("lights_report"), Value::List(vec![report]));
        Ok(())
    }

    /// True only if the sliced file was made for this exact printer model.
    pub fn accepts(info: &Value) -> R<bool> {
        let model = pyv::at(info, "printer_model")?;
        if pyv::truthy(model) {
            return Ok(pyv::eq(model, &Value::text(MODEL_NAME)));
        }
        Ok(pyv::eq(pyv::at(info, "printer_model_id")?, &Value::text(MODEL_ID)))
    }

    /// status(): an error where Python raises on an odd report.
    pub fn status(&self) -> R<Value> {
        self.read_status().map_err(|e| crate::exc::Exc::new(crate::exc::Kind::Report, e.msg))
    }

    /// status() with the exception Python would raise.
    pub fn read_status(&self) -> R<Value> {
        if let Some((entries, online)) = self.hooks.stub.as_ref().and_then(|s| s.state()) {
            let mut raw = lock(&self.raw);
            *raw = Raw::default();
            for (key, value) in entries {
                raw.set(key, value);
            }
            self.online.store(online, Ordering::SeqCst);
        }
        let r = lock(&self.raw).clone();
        let state = if r.entries.is_empty() {
            "unknown"
        } else if finishing(&r)? {
            "finishing"
        } else {
            state_name(r.val("gcode_state"))?
        };
        let spd = pyv::str_of(r.get("spd_lvl").unwrap_or(&Value::Str(Vec::new())));
        let speed = if !spd.is_empty() && spd.iter().all(|&c| py::is_digit_char(c)) {
            let level = pyv::int(r.val("spd_lvl"))?;
            SPEEDS.iter().find(|(_, v)| i64::from(*v) == level).map(|s| s.0)
        } else {
            None
        };
        let stage = stage(&r)?;
        let errors = hms_codes(&r)?;
        let light = light(&r)?;
        let v = |key: &str| r.val(key).clone();
        Ok(object([
            ("name", Value::text(self.name)),
            ("brand", Value::text("Bambu Lab")),
            ("online", Value::Bool(self.online.load(Ordering::SeqCst))),
            ("state", Value::text(state)),
            ("job", v("subtask_name")),
            ("progress", v("mc_percent")),
            ("minutes_left", v("mc_remaining_time")),
            ("nozzle", v("nozzle_temper")),
            ("nozzle_target", v("nozzle_target_temper")),
            ("bed", v("bed_temper")),
            ("bed_target", v("bed_target_temper")),
            ("wifi", v("wifi_signal")),
            ("updated", pyv::opt_float(r.updated)),
            ("layer", v("layer_num")),
            ("layers", v("total_layer_num")),
            ("speed", pyv::opt_text(speed)),
            ("part_fan", v("cooling_fan_speed")),
            ("stage", pyv::opt_text(stage)),
            ("errors", Value::List(errors)),
            ("light", light.map_or(Value::Null, Value::Bool)),
            ("filament", filament(&r)),
        ]))
    }
}

fn is(v: &Value, text: &str) -> bool {
    matches!(v, Value::Str(s) if s.iter().copied().eq(text.chars().map(u32::from)))
}

/// STATE_MAP.get(gcode_state, "unknown")
fn state_name(v: &Value) -> R<&'static str> {
    if matches!(v, Value::List(_) | Value::Dict(_)) {
        return fail(Kind::Type, format!("unhashable type: '{}'", pyv::type_name(v)));
    }
    let map = [("IDLE", "idle"), ("PREPARE", "preparing"), ("RUNNING", "printing"), ("PAUSE", "paused"), ("FINISH", "finished"), ("FAILED", "failed")];
    Ok(map.iter().find(|(k, _)| is(v, k)).map_or("unknown", |m| m.1))
}

/// int()/float() inside `try ... except (TypeError, ValueError)`: None where caught.
fn caught<T>(r: R<T>) -> R<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) if matches!(e.kind, Kind::Type | Kind::Value) => Ok(None),
        Err(e) => Err(e),
    }
}

fn layer_number(r: &Raw) -> R<i64> {
    let zero = Value::int(0);
    pyv::int(pyv::or(r.val("layer_num"), &zero))
}

fn finishing(r: &Raw) -> R<bool> {
    if !is(r.val("gcode_state"), "RUNNING") {
        return Ok(false);
    }
    let Some(layer) = caught(layer_number(r))? else { return Ok(false) };
    if layer < 1 {
        return Ok(false);
    }
    Ok(caught(pyv::float(r.val("nozzle_target_temper")))? == Some(0.0))
}

fn stage(r: &Raw) -> R<Option<&'static str>> {
    let state = r.val("gcode_state");
    if !["RUNNING", "PREPARE", "PAUSE"].iter().any(|s| is(state, s)) {
        return Ok(None);
    }
    if finishing(r)? {
        return Ok(Some("Finishing: cooling down and cleaning up"));
    }
    let current = r.val("stg_cur");
    if matches!(current, Value::Int(_) | Value::Bool(_)) {
        let n = pyv::int(current)?;
        if let Some(name) = usize::try_from(n).ok().and_then(|i| STAGES.get(i))
            && !(n == 0 && !pyv::truthy(r.val("layer_num")))
        {
            return Ok(Some(name));
        }
    }
    let numbers = || -> R<(i64, [f64; 4])> {
        let layer = layer_number(r)?;
        let f = |k: &str| pyv::float(r.val(k));
        Ok((layer, [f("bed_temper")?, f("bed_target_temper")?, f("nozzle_temper")?, f("nozzle_target_temper")?]))
    };
    let Some((layer, [bed, bed_target, nozzle, nozzle_target])) = caught(numbers())? else {
        return Ok(is(state, "RUNNING").then_some("Printing"));
    };
    if layer == 0 {
        if bed_target > 0.0 && bed < bed_target - 2.0 {
            return Ok(Some("Heating the bed"));
        }
        if nozzle_target > 0.0 && nozzle < nozzle_target - 5.0 {
            return Ok(Some("Heating the nozzle"));
        }
        return Ok(Some("Preparing (levelling, cleaning the nozzle)"));
    }
    Ok(Some("Printing"))
}

/// The items a Python `for` gives; a TypeError for what cannot be iterated.
fn items(v: &Value) -> R<Vec<Value>> {
    if !pyv::truthy(v) {
        return Ok(Vec::new());
    }
    match v {
        Value::List(items) => Ok(items.clone()),
        Value::Str(s) => Ok(s.iter().map(|&c| Value::Str(vec![c])).collect()),
        Value::Dict(d) => Ok(d.iter().map(|(k, _)| Value::Str(k.clone())).collect()),
        other => fail(Kind::Type, format!("'{}' object is not iterable", pyv::type_name(other))),
    }
}

/// f"{n:08X}"
fn hex8(n: i64) -> String {
    if n < 0 { format!("-{:07X}", n.unsigned_abs()) } else { format!("{n:08X}") }
}

fn hms_codes(r: &Raw) -> R<Vec<Value>> {
    let mut out = Vec::new();
    for h in items(r.val("hms"))? {
        let pair = || -> R<(i64, i64)> { Ok((pyv::int(pyv::index(&h, "attr")?)?, pyv::int(pyv::index(&h, "code")?)?)) };
        let (a, c) = match pair() {
            Ok(p) => p,
            Err(e) if matches!(e.kind, Kind::Key | Kind::Type | Kind::Value) => continue,
            Err(e) => return Err(e),
        };
        let t: Vec<char> = format!("{}{}", hex8(a), hex8(c)).chars().collect();
        let parts: Vec<String> = (0..4).map(|i| t.iter().skip(i * 4).take(4).collect()).collect();
        out.push(Value::text(&parts.join("-")));
    }
    Ok(out)
}

fn light(r: &Raw) -> R<Option<bool>> {
    for l in items(r.val("lights_report"))? {
        if matches!(l, Value::Dict(_)) && is(pyv::at(&l, "node")?, "chamber_light") {
            return Ok(Some(is(pyv::at(&l, "mode")?, "on")));
        }
    }
    Ok(None)
}

fn filament(r: &Raw) -> Value {
    let t = r.val("vt_tray");
    let get = |k: &str| t.get(k).unwrap_or(&pyv::NONE);
    if !matches!(t, Value::Dict(_)) || !pyv::truthy(get("tray_type")) {
        return Value::Null;
    }
    let empty = Value::Str(Vec::new());
    let colour = pyv::str_of(pyv::or(get("tray_color"), &empty));
    let hex = (6..=8).contains(&colour.len()) && colour.iter().all(|&c| c < 128 && (c as u8).is_ascii_hexdigit());
    let name = pyv::str_of(pyv::or(get("tray_sub_brands"), &empty));
    object([
        ("type", Value::Str(pyv::str_of(get("tray_type")))),
        ("color", if hex { Value::Str([&[35], &colour[..6]].concat()) } else { Value::Null }),
        ("name", if name.is_empty() { Value::Null } else { Value::Str(name) }),
    ])
}
