//! pill_push.py: starts, updates and ends the phone's pill through Scripting's Remote Push service.

use crate::client::{self, Fault, Request};
use crate::clock::Zones;
use crate::config::Hooks;
use crate::exc::{Exc, Kind, R, fail};
use crate::json::{self, Value, object};
use crate::printer::Printer;
use crate::py::{self, PyStr};
use crate::pyv;
use crate::spaghetti::Spaghetti;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

const ACTIVE: [&str; 4] = ["printing", "preparing", "paused", "finishing"];
const TICK: f64 = 10.0;
const STALE_MIN: f64 = 15.0;
const KEEP_HOURS: f64 = 12.0;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn is(v: &Value, t: &str) -> bool {
    matches!(v, Value::Str(s) if s.iter().copied().eq(t.chars().map(u32::from)))
}

fn one_of(v: &Value, list: &[&str]) -> bool {
    list.iter().any(|s| is(v, s))
}

fn civil(utc: f64) -> String {
    let t = crate::clock::Wall::of_seconds(utc.floor() as i64);
    format!("{}T{}.000Z", t.date(), t.hms())
}

fn left(minutes: &Value) -> String {
    let Ok(m) = pyv::int(minutes) else { return String::new() };
    if m <= 0 {
        String::new()
    } else if m >= 60 {
        format!("{}h {:02}m", m / 60, m % 60)
    } else {
        format!("{m} min")
    }
}

/// int(round(value or 0))
fn rounded(v: &Value) -> R<Value> {
    let zero = Value::int(0);
    Ok(Value::Int(pyv::whole(pyv::round(pyv::or(v, &zero))?).into()))
}

/// The same PrintState the phone's live_activity.tsx renders.
pub fn pill_state(st: &Value, check: &Value, zones: &Zones) -> R<Value> {
    let state_of = |title: PyStr, status: PyStr, percent, time: String, nozzle, bed, layer: String, note: PyStr, icon: &str, tint: &str| {
        object([
            ("title", Value::Str(title)),
            ("status", Value::Str(status)),
            ("percent", percent),
            ("left", Value::text(&time)),
            ("nozzle", nozzle),
            ("bed", bed),
            ("layer", Value::text(&layer)),
            ("check", Value::Str(note)),
            ("icon", Value::text(icon)),
            ("tint", Value::text(tint)),
        ])
    };
    let p = py::pystr;
    let zero = || Value::int(0);
    if !pyv::truthy(pyv::at(st, "online")?) {
        return Ok(state_of(p("Printer offline"), p("Offline"), zero(), String::new(), zero(), zero(), String::new(), Vec::new(), "wifi.slash", "#ff453a"));
    }
    let state = pyv::at(st, "state")?;
    let looks = [
        ("printing", "printer.fill", "Printing", "#30d158"),
        ("preparing", "flame.fill", "Preparing", "#ff9f0a"),
        ("finishing", "fan.fill", "Finishing", "#64d2ff"),
        ("paused", "pause.circle.fill", "Paused", "#ffd60a"),
        ("finished", "checkmark.circle.fill", "Finished", "#30d158"),
        ("failed", "exclamationmark.triangle.fill", "Failed", "#ff453a"),
    ];
    let look = looks.iter().find(|l| is(state, l.0)).map_or(("printer", "Idle", "#aeb6c4"), |l| (l.1, l.2, l.3));
    let (mut icon, mut status, mut tint) = (look.0, p(look.1), look.2);
    let empty = Value::Str(Vec::new());
    let Value::Str(stage) = pyv::or(pyv::at(st, "stage")?, &empty) else { return fail(Kind::Attribute, "object has no attribute 'split'") };
    let cut = stage.windows(2).position(|w| w == [32, 40]).unwrap_or(stage.len());
    let stage = py::strip(&stage[..cut]);
    if one_of(state, &["printing", "preparing"]) && !stage.is_empty() && stage != p("Printing") {
        // before layer 1 the printer says "printing" while it heats/levels: show what it really does
        (icon, status, tint) = ("flame.fill", stage.iter().copied().take(40).collect(), "#ff9f0a");
    }
    let mut note: PyStr = Vec::new();
    let c = if pyv::truthy(check) { check } else { &pyv::NONE };
    if pyv::truthy(c) {
        let get = |k: &str| pyv::at(c, k);
        if pyv::truthy(get("enabled")?) && pyv::truthy(get("alert")?) {
            (icon, status, tint) = ("exclamationmark.triangle.fill", p("Possible failure"), "#ff453a");
            let fallback = Value::text("print looks failed");
            let Value::Str(reason) = pyv::or(get("reason")?, &fallback) else { return fail(Kind::Type, "can only concatenate str") };
            note = p("Camera: ");
            note.extend(reason);
        } else if pyv::truthy(get("enabled")?) && pyv::truthy(get("verdict")?) && one_of(state, &["printing", "paused"]) {
            let verdict = get("verdict")?;
            let word = if is(verdict, "ok") { "OK" } else if is(verdict, "failed") { "looks off" } else { "unclear" };
            let checked = get("checked")?;
            let at = if pyv::truthy(checked) {
                let t = zones.local_wall(pyv::float(checked)?).ok_or_else(|| Exc::new(Kind::Value, "year is out of range"))?;
                format!(" {}", crate::clock::Wall::of_seconds(t).hm())
            } else {
                String::new()
            };
            note = p(&format!("Camera {word}{at}"));
        }
    }
    let job = pyv::at(st, "job")?;
    let title = if pyv::truthy(job) {
        let Value::Str(s) = job else { return fail(Kind::Attribute, "object has no attribute 'lower'") };
        s.clone()
    } else {
        p("No print")
    };
    let mut title = title;
    let lower = py::lower(&title);
    for end in [".gcode.3mf", ".3mf", ".gcode"] {
        if lower.ends_with(&p(end)) {
            title.truncate(title.len().saturating_sub(end.len()));
            break;
        }
    }
    let layers = pyv::at(st, "layers")?;
    let layer = pyv::at(st, "layer")?;
    let number = zero();
    let layer = if pyv::truthy(layers) { format!("{}/{}", pyv::text(pyv::or(layer, &number)), pyv::text(layers)) } else { String::new() };
    let time = if is(state, "printing") { left(pyv::at(st, "minutes_left")?) } else { String::new() };
    title.truncate(60);
    note.truncate(120);
    Ok(state_of(
        title,
        status,
        rounded(pyv::at(st, "progress")?)?,
        time,
        rounded(pyv::at(st, "nozzle")?)?,
        rounded(pyv::at(st, "bed")?)?,
        layer,
        note,
        icon,
        tint,
    ))
}

struct ApiError {
    http: u16,
    code: Value,
    message: Value,
}

impl ApiError {
    fn text(&self) -> String {
        format!("{} {} {}", self.http, pyv::text(&self.code), pyv::text(&self.message))
    }
}

enum CallError {
    Api(ApiError),
    /// URLError, OSError, ValueError
    Network(String),
    /// Anything else: the step ends with it.
    Other(Exc),
}

impl From<Exc> for CallError {
    fn from(e: Exc) -> Self {
        CallError::Other(e)
    }
}

/// The saved state: the dict of pill_push.json.
struct Saved(Vec<(PyStr, Value)>);

impl Saved {
    fn get(&self, key: &str) -> &Value {
        let key = py::pystr(key);
        self.0.iter().find(|e| e.0 == key).map_or(&pyv::NONE, |e| &e.1)
    }
    fn set(&mut self, key: &str, value: Value) {
        let key = py::pystr(key);
        match self.0.iter_mut().find(|e| e.0 == key) {
            Some(e) => e.1 = value,
            None => self.0.push((key, value)),
        }
    }
    fn gone(&mut self) {
        for key in ["target", "revision", "job", "last"] {
            self.set(key, Value::Null);
        }
        self.set("alerted", Value::Bool(false));
        self.set("done", Value::Bool(false));
    }
}

struct Worker {
    s: Saved,
    error: Option<String>,
    backoff_until: f64,
}

pub struct Settings {
    pub key: String,
    pub start_target: String,
    pub template: String,
    pub every: i64,
    pub max_day: i64,
}

pub struct PillPush {
    printer: Arc<Printer>,
    check: Arc<Spaghetti>,
    s: Settings,
    path: PathBuf,
    enabled: bool,
    worker: Mutex<Worker>,
    /// What /api/status shows: written after each step, so that a slow push service is never waited for.
    shown: Mutex<(Value, Value, Value, Option<String>)>,
    hooks: Arc<Hooks>,
    zones: Arc<Zones>,
}

/// uuid4() as text
fn uuid4() -> Value {
    let mut h = crate::random_hex().into_bytes();
    h[12] = b'4';
    h[16] = b"89ab"[usize::from(h[16] % 4)];
    let h = String::from_utf8(h).unwrap_or_default();
    Value::text(&format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]))
}

impl PillPush {
    pub fn new(printer: Arc<Printer>, check: Arc<Spaghetti>, mut s: Settings, data: &std::path::Path, hooks: Arc<Hooks>, zones: Arc<Zones>) -> Arc<PillPush> {
        s.every = s.every.max(15);
        let enabled = !s.key.is_empty() && !s.start_target.is_empty() && !s.template.is_empty();
        let path = data.join("pill_push.json");
        let null = |k: &str| (py::pystr(k), Value::Null);
        let mut saved = Saved(vec![
            null("target"),
            null("revision"),
            null("job"),
            null("last"),
            (py::pystr("last_push"), Value::int(0)),
            null("pending"),
            (py::pystr("day"), Value::text("")),
            (py::pystr("sent"), Value::int(0)),
            (py::pystr("alerted"), Value::Bool(false)),
            (py::pystr("done"), Value::Bool(false)),
        ]);
        let file = std::fs::read(&path).ok().filter(|b| std::str::from_utf8(b).is_ok() && !b.starts_with(&[0xef, 0xbb, 0xbf]) && !b.contains(&0));
        if let Some(Ok(Value::Dict(entries))) = file.map(|b| json::loads(&b)) {
            for (k, v) in entries {
                match saved.0.iter_mut().find(|e| e.0 == k) {
                    Some(e) => e.1 = v,
                    None => saved.0.push((k, v)),
                }
            }
        }
        let me = PillPush {
            printer,
            check,
            s,
            path,
            enabled,
            worker: Mutex::new(Worker { s: saved, error: None, backoff_until: 0.0 }),
            shown: Mutex::new((Value::Null, Value::int(0), Value::int(0), None)),
            hooks,
            zones,
        };
        me.publish(&lock(&me.worker));
        Arc::new(me)
    }

    fn publish(&self, w: &Worker) {
        *lock(&self.shown) = (w.s.get("target").clone(), w.s.get("sent").clone(), w.s.get("last_push").clone(), w.error.clone());
    }

    pub fn state(&self) -> Value {
        let (target, sent, last_push, error) = lock(&self.shown).clone();
        object([
            ("enabled", Value::Bool(self.enabled)),
            ("target", target),
            ("sent_today", sent),
            ("last_push", if pyv::truthy(&last_push) { last_push } else { Value::Null }),
            ("error", pyv::opt_text(error.as_deref())),
        ])
    }

    pub fn start(self: &Arc<Self>) {
        if !self.enabled {
            return;
        }
        let me = self.clone();
        crate::spawn(move || {
            loop {
                {
                    let mut w = lock(&me.worker);
                    if let Err(e) = me.step(&mut w) {
                        w.error = Some(e.msg);
                    }
                    me.publish(&w);
                }
                me.hooks.clock.pause("pill", TICK);
            }
        });
    }

    fn now(&self) -> f64 {
        self.hooks.clock.now()
    }

    fn save(&self, w: &Worker) -> R<()> {
        let mut tmp = self.path.clone().into_os_string();
        tmp.push(".tmp");
        std::fs::write(&tmp, json::dumps(&Value::Dict(w.s.0.clone())))?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    fn count(&self, w: &mut Worker) -> R<()> {
        let day = crate::clock::Wall::of_seconds(self.now().floor() as i64).date();
        if !pyv::eq(w.s.get("day"), &Value::text(&day)) {
            w.s.set("day", Value::text(&day));
            w.s.set("sent", Value::int(0));
        }
        let sent = match w.s.get("sent") {
            Value::Float(f) => Value::Float(f + 1.0),
            v @ (Value::Int(_) | Value::Bool(_)) => Value::int(pyv::int(v)?.saturating_add(1)),
            _ => return fail(Kind::Type, "unsupported operand type(s) for +="),
        };
        w.s.set("sent", sent);
        Ok(())
    }

    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, CallError> {
        let url = format!("{}{path}", self.hooks.push_base);
        let text = body.map(json::dumps);
        let bearer = format!("Bearer {}", self.s.key);
        let answer = client::open(Request {
            method,
            url: &url,
            headers: &[("Authorization", &bearer), ("Content-Type", "application/json"), ("User-Agent", "a1mini-pill-push/1.0")],
            body: text.as_ref().map(String::as_bytes),
            timeout: Duration::from_secs(20),
            loopback_only: self.hooks.loopback_only,
        })
        .and_then(client::Response::read_all);
        let answer = match answer {
            Ok(a) => a,
            Err(e) if e.fault == Fault::Status => {
                let body = if e.body.is_empty() { b"{}".to_vec() } else { e.body };
                let parsed = if std::str::from_utf8(&body).is_err() { Ok(object([])) } else { pyv::loads(&body) };
                let j = match parsed {
                    Ok(j) => j,
                    Err(x) if x.kind == Kind::Value => object([]),
                    Err(x) => return Err(x.into()),
                };
                let empty = Value::text("");
                let get = |k: &str| pyv::get(&j, k).map(|v| v.unwrap_or(&empty).clone());
                return Err(CallError::Api(ApiError { http: e.code, code: get("code")?, message: get("error")? }));
            }
            Err(e) if e.fault == Fault::Network => return Err(CallError::Network(e.text)),
            Err(e) => return Err(Exc::new(Kind::Other, e.text).into()),
        };
        let res = pyv::loads(&answer).map_err(|e| if e.kind == Kind::Value { CallError::Network(e.msg) } else { e.into() })?;
        if !pyv::truthy(pyv::at(&res, "ok")?) {
            let empty = Value::text("");
            let get = |k: &str| res.get(k).unwrap_or(&empty).clone();
            return Err(CallError::Api(ApiError { http: 200, code: get("code"), message: get("error") }));
        }
        let data = pyv::at(&res, "data")?;
        Ok(if pyv::truthy(data) { data.clone() } else { object([]) })
    }

    /// A state-changing request. Network trouble: keep it and send the very same request (same idempotency key)
    /// next time.
    fn send(&self, w: &mut Worker, kind: &Value, path: &Value, body: &Value) -> R<()> {
        w.s.set("pending", object([("kind", kind.clone()), ("path", path.clone()), ("body", body.clone())]));
        self.save(w)?;
        match self.call("POST", &pyv::text(path), Some(body)) {
            Ok(data) => {
                w.s.set("pending", Value::Null);
                self.count(w)?;
                w.error = None;
                self.done(w, kind, body, &data)?;
                self.save(w)
            }
            Err(CallError::Api(e)) => {
                if e.http >= 500 {
                    w.error = Some(format!("push service: {}", e.text()));
                    return Ok(());
                }
                w.s.set("pending", Value::Null);
                self.save(w)?;
                self.failed(w, kind, &e)
            }
            Err(CallError::Network(e)) => {
                w.error = Some(format!("network: {e}"));
                Ok(())
            }
            Err(CallError::Other(e)) => Err(e),
        }
    }

    fn done(&self, w: &mut Worker, kind: &Value, body: &Value, data: &Value) -> R<()> {
        let now = self.now();
        if is(kind, "start") {
            w.s.set("target", pyv::at(data, "target_id")?.clone());
            w.s.set("revision", pyv::at(data, "state_revision")?.clone());
        } else if one_of(kind, &["update", "final"]) {
            w.s.set("done", Value::Bool(is(kind, "final")));
            if let Some(r) = pyv::get(data, "state_revision")? {
                w.s.set("revision", r.clone());
            }
        } else {
            if is(kind, "end") {
                w.s.gone();
            }
            return Ok(());
        }
        w.s.set("last", pyv::index(body, "state")?.clone());
        w.s.set("last_push", Value::Float(now));
        Ok(())
    }

    fn failed(&self, w: &mut Worker, kind: &Value, e: &ApiError) -> R<()> {
        w.error = Some(format!("{} failed: {}", pyv::text(kind), e.text()));
        if e.http == 429 {
            w.backoff_until = self.now() + 600.0;
        } else if is(&e.code, "TOKEN_PENDING") {
            // the phone has not registered yet: try later
        } else if is(&e.code, "VERSION_CONFLICT") && pyv::truthy(w.s.get("target")) {
            let path = format!("/activities/{}/state", pyv::text(w.s.get("target")));
            if let Ok(snap) = self.call("GET", &path, None)
                && let Ok(revision) = pyv::at(&snap, "revision")
            {
                w.s.set("revision", revision.clone());
                let _ = self.save(w);
            }
        } else if (!is(kind, "start") && matches!(e.http, 404 | 410)) || is(kind, "end") {
            w.s.gone();
            self.save(w)?;
        }
        Ok(())
    }

    fn step(&self, w: &mut Worker) -> R<()> {
        let now = self.now();
        if now < w.backoff_until {
            return Ok(());
        }
        let pending = w.s.get("pending").clone();
        if pyv::truthy(&pending) {
            let get = |k| pyv::index(&pending, k);
            return self.send(w, get("kind")?, get("path")?, get("body")?);
        }
        let st = self.printer.status()?;
        if !pyv::truthy(pyv::at(&st, "online")?) {
            return Ok(()); // leave the pill alone while the printer is offline
        }
        let state = pyv::at(&st, "state")?;
        let pill = pill_state(&st, &self.check.state(), &self.zones)?;
        let target = w.s.get("target").clone();
        let has_target = pyv::truthy(&target);
        let act = format!("/activities/{}", pyv::text(&target));
        let end = |w: &mut Worker| {
            let body = object([("idempotency_key", uuid4()), ("dismiss_at", Value::text(&civil(now)))]);
            self.send(w, &Value::text("end"), &Value::text(&format!("{act}/end")), &body)
        };
        let update = |w: &mut Worker, kind: &str, body: &Value| self.send(w, &Value::text(kind), &Value::text(&format!("{act}/update")), body);
        let active = one_of(state, &ACTIVE);
        if has_target && pyv::truthy(w.s.get("done")) {
            // the result pill is kept to be swiped away; end it only when the next print starts
            return if active { end(w) } else { Ok(()) };
        }
        if has_target && one_of(state, &["finished", "failed"]) {
            let body = object([
                ("state", pill),
                ("expected_revision", w.s.get("revision").clone()),
                ("priority", Value::text("high")),
                ("idempotency_key", uuid4()),
                ("stale_at", Value::text(&civil(now + KEEP_HOURS * 3600.0))),
            ]);
            return update(w, "final", &body);
        }
        let job = pyv::at(&st, "job")?;
        if has_target && (!active || (pyv::truthy(job) && pyv::truthy(w.s.get("job")) && !pyv::eq(job, w.s.get("job")))) {
            return end(w);
        }
        let sent = pyv::number(w.s.get("sent"));
        let max_day = self.s.max_day as f64;
        if !has_target {
            if active && sent? < max_day {
                w.s.set("job", job.clone());
                let title = pyv::index(&pill, "title")?.clone();
                let body = object([
                    ("template_version", Value::text(&self.s.template)),
                    ("state", pill),
                    ("alert", object([("title", Value::text("3D print started")), ("body", title)])),
                    ("idempotency_key", uuid4()),
                    ("business_key", Value::text("a1mini-print")),
                    ("business_generation", Value::text(&pyv::whole(now.trunc()))),
                    ("stale_at", Value::text(&civil(now + STALE_MIN * 60.0))),
                    ("relevance_score", Value::int(1)),
                ]);
                let path = format!("/start-targets/{}/start", self.s.start_target);
                return self.send(w, &Value::text("start"), &Value::text(&path), &body);
            }
            return Ok(());
        }
        let saved = w.s.get("last");
        let last = if pyv::truthy(saved) { saved.clone() } else { object([]) };
        if pyv::eq(&pill, &last) || sent? >= max_day {
            return Ok(());
        }
        let status = pyv::index(&pill, "status")?.clone();
        let changed = !pyv::eq(&status, pyv::at(&last, "status")?);
        if !changed && now - pyv::number(w.s.get("last_push"))? < self.s.every as f64 {
            return Ok(());
        }
        let mut body = vec![
            ("state", pill.clone()),
            ("expected_revision", w.s.get("revision").clone()),
            ("idempotency_key", uuid4()),
            ("stale_at", Value::text(&civil(now + STALE_MIN * 60.0))),
        ];
        // Python's dict keeps the order of first insertion, so "priority" is before "alert"
        // only when the change of status already set it
        let urgent = changed && one_of(&status, &["Possible failure", "Paused"]);
        if urgent {
            body.push(("priority", Value::text("high")));
        }
        if is(&status, "Possible failure") && !pyv::truthy(w.s.get("alerted")) {
            let check = pyv::index(&pill, "check")?;
            let text = pyv::or(check, pyv::index(&pill, "title")?).clone();
            body.push(("alert", object([("title", Value::text("Possible print failure")), ("body", text)])));
            if !urgent {
                body.push(("priority", Value::text("high")));
            }
            w.s.set("alerted", Value::Bool(true));
        }
        let body = Value::Dict(body.into_iter().map(|(k, v)| (py::pystr(k), v)).collect());
        update(w, "update", &body)
    }
}
