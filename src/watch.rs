//! notifier.py (phone alerts on changes of the printer's state) and room_sensor.py (print room climate).

use crate::client::{self, Request};
use crate::clock::Zones;
use crate::config::Hooks;
use crate::db::Bind;
use crate::exc::{Exc, Kind, R, fail};
use crate::json::{Value, object};
use crate::py;
use crate::pyv;
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Phone alert through ntfy.
pub fn push(hooks: &Hooks, url: &str, title: &str, message: &str, priority: &str, tags: &str) -> Result<(), String> {
    let open = client::open(Request {
        method: "POST",
        url,
        headers: &[("Title", title), ("Priority", priority), ("Tags", tags)],
        body: Some(message.as_bytes()),
        timeout: Duration::from_secs(10),
        loopback_only: hooks.loopback_only,
    });
    open.map(|_| ()).map_err(|e| e.text)
}

// ---------- notifier.py ----------

fn is(v: &Value, t: &str) -> bool {
    pyv::eq(v, &Value::text(t))
}

fn active(v: &Value) -> bool {
    ["printing", "preparing", "paused", "finishing"].iter().any(|s| is(v, s))
}

#[derive(Default)]
struct Seen {
    expect: HashMap<Vec<u32>, f64>,
    last: HashMap<Vec<u32>, Value>,
    pct: HashMap<Vec<u32>, i64>,
    errs: HashMap<Vec<u32>, HashSet<Vec<u32>>>,
}

type After = Box<dyn Fn() -> R<String> + Send + Sync>;

pub struct Notifier {
    /// Where the alerts go; None off the server (Windows toasts are left out).
    ntfy_url: Option<String>,
    problems_only: bool,
    after_finish: Option<After>,
    seen: Mutex<Seen>,
    hooks: Arc<Hooks>,
}

impl Notifier {
    pub fn new(server_mode: bool, ntfy_url: &str, after_finish: After, hooks: Arc<Hooks>) -> Notifier {
        Notifier {
            ntfy_url: (server_mode && !ntfy_url.is_empty()).then(|| ntfy_url.to_string()),
            problems_only: server_mode,
            after_finish: Some(after_finish),
            seen: Mutex::default(),
            hooks,
        }
    }

    /// A pause or stop was just asked for on the dashboard: do not report it as a problem.
    pub fn expect(&self, name: &str) {
        let until = self.hooks.clock.now() + 120.0;
        lock(&self.seen).expect.insert(py::pystr(name), until);
    }

    fn send(&self, title: &str, message: &str) {
        if let Some(url) = &self.ntfy_url {
            let _ = push(&self.hooks, url, title, message, "urgent", "warning");
        }
    }

    /// Call with each printer status.
    pub fn check(&self, st: &Value) -> R<()> {
        let name = pyv::str_of(pyv::index(st, "name")?);
        let now = pyv::index(st, "state")?;
        if !pyv::truthy(pyv::index(st, "online")?) || is(now, "unknown") {
            return Ok(());
        }
        let previous = lock(&self.seen).last.insert(name.clone(), now.clone()).unwrap_or(Value::Null);
        self.extras(st, &name, &previous, now)?;
        let shown = crate::url::text(&name);
        let job = pyv::at(st, "job")?;
        let asked = self.hooks.clock.now() < lock(&self.seen).expect.get(&name).copied().unwrap_or(0.0);
        let or = |fallback: &str| if pyv::truthy(job) { pyv::str_of(job) } else { py::pystr(fallback) };
        if active(&previous) && is(now, "finished") && !self.problems_only {
            let tail = self.after_finish.as_ref().and_then(|f| f().ok()).unwrap_or_default();
            let Value::Str(mut message) = Value::Str(or("Print complete")) else { return Ok(()) };
            if pyv::truthy(job) && !matches!(job, Value::Str(_)) {
                return fail(Kind::Type, "can only concatenate str");
            }
            if !tail.is_empty() {
                message.extend(py::pystr(&format!("\n{tail}")));
            }
            self.send(&format!("{shown}: print finished"), &crate::url::text(&message));
        } else if active(&previous) && is(now, "failed") && !asked {
            self.send(&format!("{shown}: print failed"), &crate::url::text(&or("Print failed")));
        }
        Ok(())
    }

    /// Progress milestones, new printer errors, and a print that paused by itself.
    fn extras(&self, st: &Value, name: &[u32], previous: &Value, now: &Value) -> R<()> {
        let shown = crate::url::text(name);
        if !active(now) {
            let mut seen = lock(&self.seen);
            seen.pct.remove(name);
            seen.errs.remove(name);
            return Ok(());
        }
        let pct = pyv::at(st, "progress")?;
        let job = pyv::at(st, "job")?;
        let title_of = |fallback: &str| -> R<String> {
            if !pyv::truthy(job) {
                return Ok(fallback.into());
            }
            match job {
                Value::Str(s) => Ok(crate::url::text(s)),
                _ => fail(Kind::Type, "can only concatenate str"),
            }
        };
        if !active(previous) {
            let zero = Value::int(0);
            let done = pyv::number(pyv::or(pct, &zero))?;
            let milestone = if done >= 90.0 { 100 } else if done >= 50.0 { 50 } else { 0 };
            lock(&self.seen).pct.insert(name.to_vec(), milestone);
        } else if matches!(pct, Value::Int(_) | Value::Bool(_)) && !self.problems_only {
            let done = pyv::int(pct)?;
            for milestone in [50, 90] {
                let mut seen = lock(&self.seen);
                if done >= milestone && milestone > seen.pct.get(name).copied().unwrap_or(0) {
                    seen.pct.insert(name.to_vec(), milestone);
                    drop(seen);
                    let left = pyv::at(st, "minutes_left")?;
                    let tail = if pyv::truthy(left) { format!(" - about {} min left", pyv::text(left)) } else { String::new() };
                    self.send(&format!("{shown}: {milestone}% done"), &(title_of("Print")? + &tail));
                }
            }
        }
        let listed = pyv::at(st, "errors")?;
        let errors: HashSet<Vec<u32>> = match listed {
            Value::List(items) => items.iter().map(pyv::str_of).collect(),
            _ => HashSet::new(),
        };
        let before = lock(&self.seen).errs.insert(name.to_vec(), errors.clone()).unwrap_or_default();
        let mut new: Vec<&Vec<u32>> = errors.difference(&before).collect();
        new.sort();
        let asked = self.hooks.clock.now() < lock(&self.seen).expect.get(name).copied().unwrap_or(0.0);
        if !new.is_empty() && active(previous) {
            let list: Vec<String> = new.into_iter().map(|c| crate::url::text(c)).collect();
            self.send(&format!("{shown}: printer reports a problem"), &list.join(", "));
        } else if is(now, "paused") && is(previous, "printing") && errors.is_empty() && !asked {
            self.send(&format!("{shown}: print paused"), &title_of("Print paused")?);
        }
        Ok(())
    }
}

// ---------- room_sensor.py ----------

const ALERT_AFTER: f64 = 30.0 * 60.0;
const KEEP_DAYS: f64 = 400.0;
const QUIET: (i64, i64) = (21, 8);
const POLL_EVERY: f64 = 60.0;

#[derive(Default)]
struct Room {
    last: Option<Value>,
    error: Option<String>,
    sensor_error: Option<Value>,
    damp_since: Option<f64>,
    alerted: bool,
    alert_sent: Option<f64>,
}

pub struct RoomSensor {
    url: String,
    db: PathBuf,
    ntfy_url: String,
    damp: f64,
    offset: f64,
    state: Mutex<Room>,
    hooks: Arc<Hooks>,
    zones: Arc<Zones>,
}

fn compare_error(v: &Value, op: &str) -> Exc {
    Exc::new(Kind::Type, format!("'{op}' not supported between instances of '{}' and 'float'", pyv::type_name(v)))
}

impl RoomSensor {
    pub fn new(url: &str, db: &Path, ntfy_url: &str, damp: f64, offset: f64, hooks: Arc<Hooks>, zones: Arc<Zones>) -> R<Arc<RoomSensor>> {
        let sensor = RoomSensor {
            url: format!("{}/status", url.trim_end_matches('/')),
            db: db.into(),
            ntfy_url: ntfy_url.into(),
            damp,
            offset,
            state: Mutex::default(),
            hooks,
            zones,
        };
        let db = sensor.open()?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS room(ts REAL, temp REAL, hum REAL, pres REAL)")?;
        db.execute_batch("CREATE INDEX IF NOT EXISTS room_ts ON room(ts)")?;
        Ok(Arc::new(sensor))
    }

    fn open(&self) -> R<Connection> {
        Ok(Connection::open(&self.db)?)
    }

    fn now(&self) -> f64 {
        self.hooks.clock.now()
    }

    fn fetch(&self) -> Result<Value, String> {
        let why = |e: client::Error| e.reason;
        let body = client::open(Request {
            method: "GET",
            url: &self.url,
            headers: &[],
            body: None,
            timeout: Duration::from_secs(8),
            loopback_only: self.hooks.loopback_only,
        })
        .and_then(client::Response::read_all)
        .map_err(why)?;
        pyv::loads(&body).map_err(|e| e.msg)
    }

    /// One read of the sensor.
    pub fn poll(&self) -> R<()> {
        let now = self.now();
        let data = match self.fetch() {
            Ok(d) => d,
            Err(why) => {
                let why: String = why.chars().take(80).collect();
                lock(&self.state).error = Some(format!("not answering: {why}"));
                return Ok(());
            }
        };
        let empty = Value::Str(Vec::new());
        let sensor_error = pyv::or(pyv::at(&data, "error")?, &empty).clone();
        lock(&self.state).sensor_error = Some(sensor_error.clone());
        let temp = pyv::at(&data, "temp_c")?;
        if !pyv::truthy(pyv::at(&data, "ok")?) || matches!(temp, Value::Null) {
            let why = if pyv::truthy(&sensor_error) {
                match &sensor_error {
                    Value::Str(s) => crate::url::text(s),
                    other => return fail(Kind::Type, format!("can only concatenate str (not \"{}\") to str", pyv::type_name(other))),
                }
            } else {
                "no reading".into()
            };
            lock(&self.state).error = Some(format!("sensor problem: {why}"));
            return Ok(());
        }
        let mut t = pyv::float(temp)?;
        let mut humidity = pyv::at(&data, "humidity")?.clone();
        if self.offset != 0.0 && !matches!(humidity, Value::Null) {
            let rh = pyv::number(&humidity).map_err(|_| compare_error(&humidity, "<="))?;
            if rh > 0.0 || rh.is_nan() {
                #[allow(clippy::approx_constant)] // room_sensor.py's short constant: the same digits, the same result
                let es = |x: f64| 6.112 * 2.718281828f64.powf(17.62 * x / (243.12 + x));
                let moved = t + self.offset;
                let value = rh * es(t) / es(moved);
                let low = if value < 100.0 { value } else { 100.0 };
                humidity = Value::Float(if low > 0.0 { low } else { 0.0 });
                t = moved;
            }
        }
        let pressure = pyv::at(&data, "pressure_hpa")?.clone();
        lock(&self.state).error = None;
        let hum = match &humidity {
            Value::Null => Value::Null,
            Value::Float(f) => Value::Float(py::round_n(*f, 1)),
            Value::Int(d) => Value::Int(d.clone()),
            Value::Bool(b) => Value::int(i64::from(*b)),
            other => return fail(Kind::Type, format!("type {} doesn't define __round__ method", pyv::type_name(other))),
        };
        let temp = py::round_n(t, 2);
        let rssi = pyv::at(&data, "rssi")?.clone();
        lock(&self.state).last = Some(object([
            ("ts", Value::Float(now)),
            ("temp", Value::Float(temp)),
            ("hum", hum.clone()),
            ("pres", pressure.clone()),
            ("rssi", rssi),
        ]));
        self.open()?.execute("INSERT INTO room VALUES(?,?,?,?)", rusqlite::params![now, temp, Bind(&hum, 3), Bind(&pressure, 4)])?;
        self.check_damp(&hum, now)
    }

    fn check_damp(&self, hum: &Value, now: f64) -> R<()> {
        if matches!(hum, Value::Null) {
            return Ok(());
        }
        let h = pyv::number(hum).map_err(|_| compare_error(hum, "<"))?;
        let mut s = lock(&self.state);
        if h < self.damp - 5.0 {
            (s.damp_since, s.alerted) = (None, false);
            return Ok(());
        }
        if h < self.damp {
            s.damp_since = None;
            return Ok(());
        }
        let since = *s.damp_since.get_or_insert(now);
        let hour = self.zones.local(self.now()).h;
        let quiet = hour >= QUIET.0 || hour < QUIET.1;
        if !s.alerted && !quiet && now - since >= ALERT_AFTER {
            s.alerted = true;
            s.alert_sent = Some(now);
            drop(s);
            let text = |x: f64| py::whole_text(py::round(x));
            if !self.ntfy_url.is_empty()
                && let (Some(hum), Some(limit), Some(minutes)) = (text(h), text(self.damp), text((now - since) / 60.0))
            {
                let message = format!("Humidity {hum} % (limit {limit} %) for {minutes} min. Keep the filament in a dry box.");
                let _ = push(&self.hooks, &self.ntfy_url, "Print room is damp", &message, "default", "droplet");
            }
        }
        Ok(())
    }

    pub fn start(self: &Arc<Self>) {
        let me = self.clone();
        crate::spawn(move || {
            let mut n = 0u64;
            loop {
                let done = me.poll().and_then(|()| {
                    if n.is_multiple_of(1440) {
                        me.open()?.execute("DELETE FROM room WHERE ts < ?", [me.now() - KEEP_DAYS * 86400.0])?;
                    }
                    Ok(())
                });
                if let Err(e) = done {
                    lock(&me.state).error = Some(format!("read loop: {}", e.msg));
                }
                n += 1;
                me.hooks.clock.pause("room", POLL_EVERY);
            }
        });
    }

    fn level(&self, hum: f64) -> &'static str {
        if hum < 40.0 {
            "dry"
        } else if hum < 50.0 {
            "ok"
        } else if hum < self.damp {
            "getting damp"
        } else if hum >= self.damp + 10.0 {
            "very damp"
        } else {
            "damp"
        }
    }

    pub fn state(&self) -> R<Value> {
        let (last, error, sensor_error, alert_sent) = {
            let s = lock(&self.state);
            (s.last.clone(), s.error.clone(), s.sensor_error.clone(), s.alert_sent)
        };
        let now = self.now();
        let age = match &last {
            Some(l) => Some(now - pyv::float(pyv::at(l, "ts")?)?),
            None => None,
        };
        let online = age.is_some_and(|a| a < 5.0 * POLL_EVERY) && error.is_none();
        let age_s = match age {
            Some(a) => Value::Int(py::whole_text(py::round(a)).unwrap_or_default().into()),
            None => Value::Null,
        };
        let mut out = vec![
            ("online", Value::Bool(online)),
            ("error", pyv::opt_text(error.as_deref())),
            ("sensor_error", sensor_error.unwrap_or_else(|| Value::text(""))),
            ("damp_limit", Value::Float(self.damp)),
            ("temp_offset", Value::Float(self.offset)),
            ("alert_sent", pyv::opt_float(alert_sent)),
            ("last", last.clone().unwrap_or(Value::Null)),
            ("age_s", age_s),
        ];
        if let Some(last) = &last {
            let hum = pyv::at(last, "hum")?;
            let level = match hum {
                Value::Null => Value::Null,
                v => Value::text(self.level(pyv::round(v)?)),
            };
            out.push(("temp", pyv::at(last, "temp")?.clone()));
            out.push(("hum", hum.clone()));
            out.push(("pres", pyv::at(last, "pres")?.clone()));
            out.push(("level", level));
            out.push(("cold", Value::Bool(pyv::float(pyv::at(last, "temp")?)? < 15.0)));
        }
        let db = self.open()?;
        let real = |x: Option<f64>| pyv::opt_float(x);
        let day = db.query_row("SELECT MIN(temp),MAX(temp),MIN(hum),MAX(hum) FROM room WHERE ts>=?", [now - 86400.0], |r| {
            let v = |i: usize| -> rusqlite::Result<Value> {
                Ok(match r.get_ref(i)? {
                    rusqlite::types::ValueRef::Integer(n) => Value::int(n),
                    rusqlite::types::ValueRef::Real(f) => Value::Float(f),
                    rusqlite::types::ValueRef::Text(t) => Value::text(&String::from_utf8_lossy(t)),
                    _ => Value::Null,
                })
            };
            Ok(object([("temp_min", v(0)?), ("temp_max", v(1)?), ("hum_min", v(2)?), ("hum_max", v(3)?)]))
        })?;
        let p3: Option<f64> = db.query_row(
            "SELECT AVG(pres) FROM room WHERE ts BETWEEN ? AND ?",
            [now - 3.0 * 3600.0 - 900.0, now - 3.0 * 3600.0 + 900.0],
            |r| r.get(0),
        )?;
        out.push(("day", day));
        let pressure = last.as_ref().map(|l| pyv::at(l, "pres")).transpose()?.filter(|p| pyv::truthy(p));
        let trend = match (pressure, p3.filter(|p| *p != 0.0)) {
            (Some(p), Some(p3)) => real(Some(py::round_n(pyv::number(p)? - p3, 1))),
            _ => Value::Null,
        };
        out.push(("pres_3h", trend));
        Ok(Value::Dict(out.into_iter().map(|(k, v)| (py::pystr(k), v)).collect()))
    }

    /// Averaged into at most 288 buckets for the graph.
    pub fn samples(&self, hours: i64) -> R<Value> {
        let points = 288.0;
        let hours = hours.clamp(1, 24 * 400) as f64;
        let t0 = self.now() - hours * 3600.0;
        let step = hours * 3600.0 / points;
        let db = self.open()?;
        let mut q = db.prepare("SELECT CAST((ts-?)/? AS INTEGER) b, AVG(ts), AVG(temp), AVG(hum), AVG(pres) FROM room WHERE ts>=? GROUP BY b ORDER BY b")?;
        let mut found = q.query([t0, step, t0])?;
        let mut out = Vec::new();
        while let Some(r) = found.next()? {
            if out.len() > 100_000 {
                break;
            }
            let get = |i: usize, digits: usize| -> R<Value> {
                Ok(r.get::<_, Option<f64>>(i)?.map_or(Value::Null, |x| Value::Float(py::round_n(x, digits))))
            };
            let ts = r.get::<_, Option<f64>>(1)?.and_then(|x| py::whole_text(py::round(x)));
            out.push(object([
                ("ts", ts.map_or(Value::Null, |t| Value::Int(t.into()))),
                ("temp", get(2, 2)?),
                ("hum", get(3, 1)?),
                ("pres", get(4, 1)?),
            ]));
        }
        Ok(Value::List(out))
    }
}
