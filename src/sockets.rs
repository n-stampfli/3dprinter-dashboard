//! agent_api.py (print on command over a Unix socket) and pill_api.py (read-only status for the phone).

use crate::app::{App, Busy, Job, Reply, agent_refusal, body_error, content_length, crashed, extension, random_id, receive, safe_name};
use crate::app::{MAX_JSON, MAX_UPLOAD};
use crate::exc::{Exc, Kind, R};
use crate::http::{BodyError, Exchange};
use crate::json::{self, Value, object};
use crate::printer::Options;
use crate::py::{self, PyStr};
use crate::pyv;
use crate::threemf;
use crate::url::{basename, query_first, splitext, urlparse};
use constant_time_eq::constant_time_eq;
use std::collections::HashMap;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

const AGENT_PROCESS: &str = "0.20mm Standard";
const AGENT_FILAMENT: &str = "Generic PLA @";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn who(s: &[u32]) -> bool {
    (1..=32).contains(&s.len())
        && s.iter().all(|&c| char::from_u32(c).is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
}

/// "1 h 05 min"; an error where round() raises.
fn minutes(seconds: &Value) -> R<String> {
    let zero = Value::int(0);
    let m = py::round(pyv::number(pyv::or(seconds, &zero))? / 60.0);
    if !m.is_finite() {
        return Err(Exc::new(Kind::Value, "cannot convert float NaN to integer"));
    }
    let h = (m / 60.0).floor();
    let rest = m - h * 60.0;
    Ok(if m >= 60.0 { format!("{} h {:02} min", pyv::whole(h), rest as i64) } else { format!("{} min", pyv::whole(m)) })
}

/// One JSON line per agent action in <data>/agent-prints.jsonl (append only).
struct Log {
    path: PathBuf,
    lock: Mutex<()>,
}

impl Log {
    fn write(&self, app: &App, entry: Vec<(&str, Value)>) -> R<()> {
        let now = app.zones.local(app.hooks.clock.now());
        let mut all = vec![("time", Value::text(&format!("{} {}", now.date(), now.hms())))];
        all.extend(entry);
        let line = json::dumps(&Value::Dict(all.into_iter().map(|(k, v)| (py::pystr(k), v)).collect()));
        let _guard = lock(&self.lock);
        let mut file = std::fs::OpenOptions::new().append(true).create(true).open(&self.path)?;
        file.write_all(format!("{line}\n").as_bytes())?;
        Ok(())
    }

    fn tail(&self) -> R<Value> {
        const LINES: usize = 50;
        let Ok(bytes) = std::fs::read(&self.path) else { return Ok(Value::List(Vec::new())) };
        let text = String::from_utf8(bytes).map_err(|_| Exc::new(Kind::Value, "the log is not UTF-8"))?;
        let lines: Vec<&str> = text.split_inclusive(['\n', '\r']).filter(|l| *l != "\n" || !text.contains("\r\n")).collect();
        let mut out = Vec::new();
        for line in &lines[lines.len().saturating_sub(LINES)..] {
            match json::loads(line.as_bytes()) {
                Ok(v) => out.push(v),
                Err(json::Error::Invalid(_)) => {}
                Err(json::Error::TooDeep) => return Err(Exc::new(Kind::Recursion, "nested too deeply")),
            }
        }
        Ok(Value::List(out))
    }
}

pub struct Agent {
    app: Arc<App>,
    log: Log,
    /// upload id -> model name; only files sliced through this path may be printed.
    sliced: Mutex<HashMap<Vec<u32>, PyStr>>,
}

impl Agent {
    pub fn new(app: Arc<App>, data: &Path) -> Arc<Agent> {
        let log = Log { path: data.join("agent-prints.jsonl"), lock: Mutex::new(()) };
        Arc::new(Agent { app, log, sliced: Mutex::default() })
    }

    pub fn handle(&self, x: &mut Exchange) {
        let Some(url) = urlparse(&x.path) else { return answer(x, &Reply::error(400, "bad request")) };
        let path: String = url.path.iter().collect();
        let reply = if x.method == "GET" { self.get(&path) } else { self.post(x, &path, &url.query) };
        answer(x, &reply.unwrap_or_else(|e| crashed(&e)));
    }

    fn get(&self, path: &str) -> R<Reply> {
        let app = &self.app;
        if path == "/status" {
            let st = app.printer.status()?;
            let refused = |plate_clear| -> R<Value> {
                let why = agent_refusal(&app.printer.status()?, None, plate_clear)?.map(|w| w.1);
                let why = why.or_else(|| app.printer.held_now().map(String::from));
                Ok(why.map_or(Value::Null, |w| Value::text(&w)))
            };
            let out = object([("printer", st), ("refused_now", refused(false)?), ("refused_now_if_plate_clear", refused(true)?)]);
            return Ok(Reply::json(200, &out));
        }
        if let Some(token) = path.strip_prefix("/send/")
            && crate::db::is_id(&py::pystr(token))
        {
            return Ok(Reply::json(200, &app.send_state(token)));
        }
        if path == "/log" {
            return Ok(Reply::json(200, &self.log.tail()?));
        }
        Ok(Reply::error(404, "not found"))
    }

    fn post(&self, x: &mut Exchange, path: &str, query: &[char]) -> R<Reply> {
        let uid = x.peer.uid.map_or(Value::Null, |u| Value::int(i64::from(u)));
        let Some(length) = content_length(x) else { return Ok(Reply::error(400, "bad Content-Length")) };
        match path {
            "/slice" => self.slice_request(x, query, length, uid),
            "/print" => self.print_request(x, length, uid),
            _ => Ok(Reply::error(404, "not found")),
        }
    }

    fn slice_request(&self, x: &mut Exchange, query: &[char], length: i64, uid: Value) -> R<Reply> {
        let given = query_first(query, "name").unwrap_or_default();
        let name = basename(&given).to_vec();
        let by = query_first(query, "by").unwrap_or_default();
        if !who(&by) {
            return Ok(Reply::error(400, "say who you are: by=<name> (letters, digits, . _ -)"));
        }
        let ext = extension(&name);
        if !crate::slicer::EXTENSIONS.contains(&ext.as_str()) {
            return Ok(Reply::error(400, "Use an .stl or .3mf model (name=...)"));
        }
        if length <= 0 || length > MAX_UPLOAD {
            return Ok(Reply::error(400, "File missing or larger than 300 MB"));
        }
        let src = self.app.uploads.join(format!("agent-{}-{}{ext}", std::process::id(), &random_id()[..12]));
        if let Err(reply) = receive(x, length, &src) {
            return Ok(reply);
        }
        let result = self.slice(&src, &name);
        if src.exists() {
            std::fs::remove_file(&src)?;
        }
        let (code, out) = result?;
        let mut entry = vec![
            ("action", Value::text("slice")),
            ("by", Value::Str(by)),
            ("uid", uid),
            ("file", Value::Str(name)),
            ("ok", Value::Bool(code == 200)),
        ];
        let of = |k: &str| out.get(k).cloned().unwrap_or(Value::Null);
        if code == 200 {
            entry.extend([("id", of("id")), ("seconds", of("seconds")), ("grams", of("grams"))]);
        } else {
            entry.push(("error", of("error")));
        }
        self.log.write(&self.app, entry)?;
        Ok(Reply::json(code, &out))
    }

    fn slice(&self, src: &Path, name: &[u32]) -> R<(u16, Value)> {
        let app = &self.app;
        let error = |code, why: &str| Ok((code, object([("error", Value::text(why))])));
        let process = App::pick(&app.slicer.process_names(), AGENT_PROCESS);
        let filament = App::pick(&app.slicer.filament_names(), AGENT_FILAMENT);
        let (Some(process), Some(filament)) = (process, filament) else {
            return error(500, "Profiles missing on this server (0.20mm Standard / Generic PLA for the A1 mini)");
        };
        let Some(busy) = Busy::take(&app.slice_lock) else { return error(409, "Another slice is running") };
        let id = random_id();
        let path = app.uploads.join(format!("{id}.3mf"));
        let sliced = app.slicer.slice(src, &path, &process, &filament, true).and_then(|()| threemf::inspect(&path));
        drop(busy);
        let info = match sliced {
            Ok(info) => info,
            Err(e) if matches!(e.kind, Kind::Slice | Kind::NotSliced) => return error(500, &e.msg),
            Err(e) if e.kind == Kind::TooMuch => {
                std::fs::remove_file(&path)?;
                return error(400, &e.msg);
            }
            Err(e) => return Err(Exc::new(Kind::Other, e.msg)),
        };
        let mut plates = Vec::new();
        for p in threemf::plates(&info) {
            plates.push(object([
                ("plate", pyv::index(p, "index")?.clone()),
                ("seconds", pyv::index(p, "seconds")?.clone()),
                ("grams", pyv::index(p, "weight_g")?.clone()),
            ]));
        }
        lock(&self.sliced).insert(py::pystr(&id), name.to_vec());
        let Some(first) = plates.first().cloned() else { return Err(Exc::new(Kind::Other, "list index out of range")) };
        let seconds = pyv::index(&first, "seconds")?.clone();
        let model = pyv::or(pyv::index(&info, "printer_model")?, pyv::index(&info, "printer_model_id")?).clone();
        Ok((
            200,
            object([
                ("id", Value::text(&id)),
                ("name", Value::text(&safe_name(splitext(name).0))),
                ("model", Value::Str(name.to_vec())),
                ("printer_model", model),
                ("process", Value::text(&process)),
                ("filament", Value::text(&filament)),
                ("plates", Value::List(plates)),
                ("seconds", seconds.clone()),
                ("grams", pyv::index(&first, "grams")?.clone()),
                ("time", Value::text(&minutes(&seconds)?)),
            ]),
        ))
    }

    fn print_request(&self, x: &mut Exchange, length: i64, uid: Value) -> R<Reply> {
        const BAD: &str = "bad request: send JSON {id, by, plate_clear}";
        let body = match x.read_body(length, MAX_JSON) {
            Ok(b) => b,
            Err(BodyError::Negative) => return Ok(Reply::error(400, BAD)),
            Err(e) => return Ok(body_error(&e)),
        };
        let req = if body.is_empty() { Ok(object([])) } else { json::loads(&body) };
        let req = match req {
            Ok(v @ Value::Dict(_)) => v,
            Ok(_) | Err(json::Error::Invalid(_)) => return Ok(Reply::error(400, BAD)),
            Err(json::Error::TooDeep) => return Ok(Reply::error(400, "bad request: nested too deeply")),
        };
        let empty = Value::text("");
        let by = pyv::str_of(req.get("by").unwrap_or(&empty));
        if !who(&by) {
            return Ok(Reply::error(400, "say who you are: \"by\" (letters, digits, . _ -)"));
        }
        let id = pyv::str_of(req.get("id").unwrap_or(&empty));
        let plate_clear = matches!(req.get("plate_clear"), Some(Value::Bool(true)));
        self.print(id, by, plate_clear, uid)
    }

    /// print_: the page's guards, the agent's own, and only what was sliced here.
    fn print(&self, id: PyStr, by: PyStr, plate_clear: bool, uid: Value) -> R<Reply> {
        const PLATE: i64 = 1;
        let app = &self.app;
        let model = lock(&self.sliced).get(&id).cloned();
        let path = if model.as_ref().is_some_and(|m| !m.is_empty()) { app.upload_path(&id) } else { None };
        let file = model.clone().map_or(Value::Null, Value::Str);
        let by_value = Value::Str(by.clone());
        let id_value = Value::Str(id.clone());
        let refuse = |code: u16, why: &str| -> R<Reply> {
            self.log.write(
                app,
                vec![
                    ("action", Value::text("print")),
                    ("by", by_value.clone()),
                    ("uid", uid.clone()),
                    ("file", file.clone()),
                    ("id", id_value.clone()),
                    ("plate_clear", Value::Bool(plate_clear)),
                    ("ok", Value::Bool(false)),
                    ("error", Value::text(why)),
                ],
            )?;
            Ok(Reply::error(code, why))
        };
        let (Some(path), Some(model)) = (path, model) else {
            return refuse(400, "Unknown id: slice the model through this API first (POST /slice)");
        };
        let (connection, seen) = (app.printer.connection(), app.printer.print_mark()); // before the checks
        let st = app.printer.status()?;
        let info = match threemf::inspect(&path) {
            Ok(info) => info,
            Err(e) if matches!(e.kind, Kind::NotSliced | Kind::Os | Kind::BadZip) => return refuse(400, "Bad file or plate"),
            Err(e) if e.kind == Kind::TooMuch => return refuse(400, &e.msg),
            Err(e) => return Err(e),
        };
        let Some(p) = threemf::plate(&info, PLATE) else { return refuse(400, "Bad file or plate") };
        if let Some((code, why)) = agent_refusal(&st, Some(&info), plate_clear)? {
            return refuse(code, &why);
        }
        let guard = {
            let info = info.clone();
            Box::new(move |now: &Value| agent_refusal(now, Some(&info), plate_clear))
        };
        let slot = match app.printer.claim(connection, seen, guard)? {
            Ok(slot) => slot,
            Err((code, why)) => return refuse(code, &why),
        };
        let token = random_id();
        let name = safe_name(splitext(&model).0);
        let seconds = pyv::index(p, "seconds")?.clone();
        let grams = pyv::index(p, "weight_g")?.clone();
        let entry = vec![
            ("by", by_value.clone()),
            ("uid", uid.clone()),
            ("file", file.clone()),
            ("id", id_value.clone()),
            ("plate_clear", Value::Bool(plate_clear)),
            ("seconds", seconds.clone()),
            ("grams", grams.clone()),
            ("state_before", pyv::index(&st, "state")?.clone()),
        ];
        let line = |first: Vec<(&'static str, Value)>| first.into_iter().chain(entry.clone()).collect::<Vec<_>>();
        self.log.write(app, line(vec![("action", Value::text("print")), ("ok", Value::Bool(true)), ("token", Value::text(&token))]))?;
        let started = line(vec![("action", Value::text("started")), ("token", Value::text(&token))]);
        let after = {
            let (app, log_path) = (app.clone(), self.log.path.clone());
            let (by, model, seconds, grams) = (crate::url::text(&by), crate::url::text(&model), seconds.clone(), grams.clone());
            Box::new(move || {
                let log = Log { path: log_path, lock: Mutex::new(()) };
                if log.write(&app, started).is_err() {
                    return;
                }
                let tell = || -> R<()> {
                    let zero = Value::int(0);
                    let Some(end) = app.clock_in(pyv::number(pyv::or(&seconds, &zero))?) else {
                        return Err(Exc::new(Kind::Overflow, "date value out of range"));
                    };
                    let weight = if pyv::truthy(&grams) {
                        let g = pyv::number(&grams)?;
                        if g.is_finite() { format!(", {g:.0} g") } else { format!(", {} g", py::float_repr(g)) }
                    } else {
                        String::new()
                    };
                    let message = format!("{model}: {}{weight}, done about {end}", minutes(&seconds)?);
                    app.phone_alert(&format!("{}: print started by {by}", app.printer.name), &message, "default", "printer");
                    Ok(())
                };
                let _ = tell();
            }) as Box<dyn FnOnce() + Send>
        };
        let stopped = line(vec![("action", Value::text("print")), ("ok", Value::Bool(false)), ("token", Value::text(&token))]);
        let refused = {
            let (app, log_path) = (app.clone(), self.log.path.clone());
            Box::new(move |why: &str| {
                let log = Log { path: log_path, lock: Mutex::new(()) };
                let mut stopped = stopped;
                stopped.insert(2, ("error", Value::text(why)));
                let _ = log.write(&app, stopped);
            }) as Box<dyn FnOnce(&str) + Send>
        };
        // the page's default ticks
        let options = Options { bed_levelling: true, flow_cali: true, vibration_cali: true, layer_inspect: false, timelapse: false };
        app.send(Job { token: token.clone(), path, name, plate: PLATE, options, queue_id: None, after: Some(after), refused: Some(refused) }, slot);
        let out = object([("token", Value::text(&token)), ("file", file), ("seconds", seconds), ("grams", grams)]);
        Ok(Reply::json(200, &out))
    }
}

/// The agent's and the pill's _json: no Cache-Control on the agent socket.
fn answer(x: &mut Exchange, reply: &Reply) {
    let length = reply.body.len().to_string();
    if x.start(reply.code, &[("Content-Type", reply.ctype), ("Content-Length", &length)]).is_ok() {
        let _ = x.write(&reply.body);
    }
}

/// Listen on the Unix socket at path (replaces a stale socket file, never any other file). Mode 0660.
pub fn bind_agent(path: &Path) -> std::io::Result<UnixListener> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_socket() => std::fs::remove_file(path)?,
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
    Ok(listener)
}

// ---------- pill_api.py ----------

const PILL_KEYS: [&str; 12] =
    ["name", "online", "state", "job", "progress", "minutes_left", "nozzle", "nozzle_target", "bed", "bed_target", "layer", "layers"];
const CHECK_KEYS: [&str; 7] = ["enabled", "verdict", "confidence", "reason", "checked", "alert", "error"];

/// ipaddress.ip_address(ip).is_private for IPv4 (the server listens on IPv4 only).
fn private(ip: IpAddr) -> bool {
    let IpAddr::V4(ip) = ip else { return ip.is_loopback() };
    let within = |net: [u8; 4], bits: u32| {
        let mask = u32::MAX << (32 - bits);
        u32::from(ip) & mask == u32::from(Ipv4Addr::from(net)) & mask
    };
    let listed = [
        ([0, 0, 0, 0], 8),
        ([10, 0, 0, 0], 8),
        ([127, 0, 0, 0], 8),
        ([169, 254, 0, 0], 16),
        ([172, 16, 0, 0], 12),
        ([192, 0, 0, 0], 24),
        ([192, 0, 0, 170], 31),
        ([192, 0, 2, 0], 24),
        ([192, 168, 0, 0], 16),
        ([198, 18, 0, 0], 15),
        ([198, 51, 100, 0], 24),
        ([203, 0, 113, 0], 24),
        ([240, 0, 0, 0], 4),
        ([255, 255, 255, 255], 32),
    ];
    let excepted = within([192, 0, 0, 9], 32) || within([192, 0, 0, 10], 32);
    !excepted && listed.iter().any(|(net, bits)| within(*net, *bits))
}

pub fn pill(app: &Arc<App>, token: &str, x: &mut Exchange) {
    if !x.peer.ip.is_some_and(private) {
        return Reply::error(403, "forbidden").send(x);
    }
    let Some(url) = urlparse(&x.path) else { return Reply::error(400, "bad request").send(x) };
    let given = crate::url::text(&query_first(&url.query, "token").unwrap_or_default());
    if url.path.iter().collect::<String>() != "/pill" || !constant_time_eq(given.as_bytes(), token.as_bytes()) {
        return Reply::error(404, "not found").send(x);
    }
    let reply = || -> R<Reply> {
        let st = app.printer.status()?;
        let mut out: Vec<(PyStr, Value)> = Vec::new();
        for k in PILL_KEYS {
            out.push((py::pystr(k), pyv::at(&st, k)?.clone()));
        }
        let check = app.spaghetti.state();
        let check = CHECK_KEYS.iter().map(|k| (py::pystr(k), check.get(k).cloned().unwrap_or(Value::Null))).collect();
        out.push((py::pystr("check"), Value::Dict(check)));
        Ok(Reply::json(200, &Value::Dict(out)))
    };
    reply().unwrap_or_else(|e| crashed(&e)).send(x);
}
