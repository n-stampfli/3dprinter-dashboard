//! server.py: every route and guard, in the order Python checks them.

use crate::camera::{Esp32, Frame};
use crate::clock::Zones;
use crate::config::{Env, Hooks};
use crate::db::{History, Store, file_md5, is_id};
use crate::exc::{Exc, Kind, R, fail};
use crate::http::{BodyError, Exchange, PieceError};
use crate::json::{self, Value, object};
use crate::layout;
use crate::pill::PillPush;
use crate::printer::{MODEL_NAME, NotStarted, Options, Printer, SendSlot};
use crate::py::{self, PyStr};
use crate::pyv;
use crate::slicer::{EXTENSIONS, SUFFIX, Slicer};
use crate::spaghetti::Spaghetti;
use crate::threemf;
use crate::url::{basename, query_first, splitext, urlparse};
use crate::watch::{Notifier, RoomSensor, push};
use constant_time_eq::constant_time_eq;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

pub const MAX_UPLOAD: i64 = 300 * 1024 * 1024;
/// A JSON request body beyond this is refused; Python reads any size.
pub const MAX_JSON: usize = 4 << 20;
const NEGATIVE: &str = "read length must be non-negative or -1";
const BUSY: [&str; 4] = ["printing", "preparing", "paused", "finishing"];
/// The states in which a print may be started; any other (SLICING, INIT, one not known) refuses it.
const FREE: [&str; 3] = ["idle", "finished", "failed"];

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A non-blocking lock that is given back when dropped.
pub struct Busy(Arc<AtomicBool>);

impl Busy {
    pub fn take(flag: &Arc<AtomicBool>) -> Option<Busy> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).ok()?;
        Some(Busy(flag.clone()))
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// An answer: status, body, content type, extra headers.
pub struct Reply {
    pub code: u16,
    pub body: Vec<u8>,
    pub ctype: &'static str,
    pub headers: Vec<(&'static str, String)>,
}

impl Reply {
    pub fn new(code: u16, body: impl Into<Vec<u8>>, ctype: &'static str) -> Reply {
        Reply { code, body: body.into(), ctype, headers: Vec::new() }
    }
    pub fn json(code: u16, value: &Value) -> Reply {
        Reply::new(code, json::dumps(value), "application/json")
    }
    pub fn error(code: u16, message: &str) -> Reply {
        Reply::json(code, &object([("error", Value::text(message))]))
    }
    fn plain(code: u16, message: &str) -> Reply {
        Reply::new(code, message, "text/plain")
    }
    fn ok() -> Reply {
        Reply::json(200, &object([("ok", Value::Bool(true))]))
    }

    /// _send
    pub fn send(&self, x: &mut Exchange) {
        let length = self.body.len().to_string();
        let mut headers = vec![("Content-Type", self.ctype), ("Content-Length", length.as_str()), ("Cache-Control", "no-store")];
        headers.extend(self.headers.iter().map(|h| (h.0, h.1.as_str())));
        if x.start(self.code, &headers).is_ok() {
            let _ = x.write(&self.body);
        }
    }
}

/// Where Python drops the connection: a clear answer instead.
pub fn crashed(e: &Exc) -> Reply {
    match e.kind {
        Kind::Type | Kind::Attribute | Kind::Value | Kind::Key | Kind::Overflow | Kind::Recursion => Reply::error(400, "bad request"),
        Kind::Report => Reply::error(500, "the printer's report cannot be read"),
        _ => Reply::error(500, "internal error"),
    }
}

pub fn body_error(e: &BodyError) -> Reply {
    match e {
        BodyError::Stalled => Reply::error(408, "the request body did not arrive"),
        BodyError::TooLarge => Reply::error(413, "the request body is too large"),
        BodyError::Io => Reply::error(400, "the request body could not be read"),
        BodyError::Negative => Reply::error(400, NEGATIVE),
        BodyError::Huge => Reply::error(400, "bad Content-Length"),
    }
}

/// int(self.headers.get("Content-Length") or 0); None where int() raises.
pub fn content_length(x: &Exchange) -> Option<i64> {
    match x.headers.get("Content-Length") {
        None | Some("") => Some(0),
        Some(v) => py::int(&py::pystr(v)),
    }
}

/// Write the next `length` bytes of the body to a file.
pub fn receive(x: &mut Exchange, length: i64, path: &Path) -> Result<(), Reply> {
    let mut file = std::fs::File::create(path).map_err(|_| Reply::error(500, "could not store the file"))?;
    let done = x.read_pieces(length, |piece| file.write_all(piece));
    if let Err(e) = done {
        let _ = std::fs::remove_file(path);
        return Err(match e {
            PieceError::Source(e) => body_error(&e),
            PieceError::Sink(_) => Reply::error(500, "could not store the file"),
        });
    }
    Ok(())
}

/// The keys of the Python dict `info.update(...)`: existing ones keep their place.
fn update(dict: &mut Value, more: Vec<(&str, Value)>) {
    if let Value::Dict(entries) = dict {
        for (key, value) in more {
            let key = py::pystr(key);
            match entries.iter_mut().find(|e| e.0 == key) {
                Some(e) => e.1 = value,
                None => entries.push((key, value)),
            }
        }
    }
}

/// safe_name: a file name of ASCII letters, digits, "._-" only, ending in .gcode.3mf.
pub fn safe_name(name: &[u32]) -> String {
    let base: String = basename(name)
        .iter()
        .map(|&c| char::from_u32(c).filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')).unwrap_or('_'))
        .collect();
    let lower = base.to_ascii_lowercase();
    let cut = if lower.ends_with(".gcode.3mf") {
        10
    } else if lower.ends_with(".3mf") {
        4
    } else {
        0
    };
    let base: String = base[..base.len() - cut].chars().take(60).collect();
    let base = if base.is_empty() { "print".into() } else { base };
    format!("{base}.gcode.3mf")
}

/// os.path.basename of a value that may be anything.
fn name_of(value: &Value) -> R<PyStr> {
    match value {
        Value::Str(s) => Ok(s.clone()),
        other => fail(Kind::Type, format!("expected str, bytes or os.PathLike object, not {}", pyv::type_name(other))),
    }
}

/// parse_qs(query).get(name, [default])[0]
fn query_or(query: &[char], name: &str, default: &str) -> PyStr {
    query_first(query, name).unwrap_or_else(|| py::pystr(default))
}

/// os.path.splitext(name)[1].lower()
pub fn extension(name: &[u32]) -> String {
    crate::url::text(&py::lower(splitext(name).1))
}

pub fn random_id() -> String {
    crate::random_hex()
}

struct Send {
    stage: &'static str,
    error: Option<String>,
}

pub struct Job {
    pub token: String,
    pub path: PathBuf,
    pub name: String,
    pub plate: i64,
    pub options: Options,
    pub queue_id: Option<i64>,
    /// Run once the printer has the start command.
    pub after: Option<Box<dyn FnOnce() + std::marker::Send>>,
    /// Told why when the guards stop the print as the command is about to go out (the agent's log).
    pub refused: Option<Refused>,
}

pub type Refused = Box<dyn FnOnce(&str) + std::marker::Send>;

pub struct App {
    pub hooks: Arc<Hooks>,
    pub zones: Arc<Zones>,
    pub here: PathBuf,
    pub uploads: PathBuf,
    pub env: Env,
    pub server_mode: bool,
    pub token: String,
    pub printer: Arc<Printer>,
    pub spaghetti: Arc<Spaghetti>,
    pub camera2: Option<Arc<Esp32>>,
    pub room: Option<Arc<RoomSensor>>,
    pub notifier: Arc<Notifier>,
    pub pill_push: Arc<PillPush>,
    pub history: Arc<History>,
    pub store: Arc<Store>,
    pub slicer: Slicer,
    sends: Mutex<HashMap<String, Send>>,
    pub slice_lock: Arc<AtomicBool>,
    models: Mutex<layout::Held>,
}

/// The page's guards for starting a print.
pub fn print_refusal(st: &Value, info: Option<&Value>) -> R<Option<(u16, String)>> {
    if !pyv::truthy(pyv::index(st, "online")?) {
        return Ok(Some((409, "Printer is offline".into())));
    }
    let state = pyv::index(st, "state")?;
    if BUSY.iter().any(|s| pyv::eq(state, &Value::text(s))) {
        return Ok(Some((409, "Printer is busy with another print".into())));
    }
    if !FREE.iter().any(|s| pyv::eq(state, &Value::text(s))) {
        return Ok(Some((409, "Printer state is unknown (no report that says it is free)".into())));
    }
    if let Some(info) = info
        && !Printer::accepts(info)?
    {
        let empty = Value::text("an unknown printer");
        let what = pyv::or(pyv::or(pyv::index(info, "printer_model")?, pyv::index(info, "printer_model_id")?), &empty);
        let what = pyv::text(what);
        return Ok(Some((409, format!("This file was sliced for {what}, not the {MODEL_NAME}. Slice it again for this printer."))));
    }
    Ok(None)
}

/// The page's guards plus the agent's own.
pub fn agent_refusal(st: &Value, info: Option<&Value>, plate_clear: bool) -> R<Option<(u16, String)>> {
    if let Some(r) = print_refusal(st, info)? {
        return Ok(Some(r));
    }
    let state = pyv::index(st, "state")?;
    if ["failed", "finished"].iter().any(|s| pyv::eq(state, &Value::text(s))) && !plate_clear {
        return Ok(Some((
            409,
            format!(
                "The last print is {}: the plate may not be empty. Clear it, then call again with plate_clear true",
                pyv::text(state)
            ),
        )));
    }
    Ok(None)
}

fn plate_indexes_contain(info: &Value, plate: i64) -> bool {
    threemf::plate(info, plate).is_some()
}

/// CORS_ORIGINS: the origins (comma separated) that may read /launcher-status; none by default.
fn status_cors(allowed: &str, origin: &str) -> Vec<(&'static str, String)> {
    let mut headers = vec![("Vary", "Origin".to_string())];
    if !origin.is_empty() && allowed.split(',').any(|a| a.trim() == origin) {
        headers.push(("Access-Control-Allow-Origin", origin.to_string()));
    }
    headers
}

fn public_file(path: &[char]) -> Option<(&'static str, &'static str)> {
    let path: String = path.iter().collect();
    Some(match path.as_str() {
        "/apple-touch-icon.png" | "/icons/apple-touch-icon.png" => ("icons/apple-touch-icon.png", "image/png"),
        "/icons/app-256.png" => ("icons/app-256.png", "image/png"),
        "/manifest.webmanifest" | "/manifest.json" => ("manifest.webmanifest", "application/manifest+json"),
        _ => return None,
    })
}

/// "/design/(tokens\.css|fonts/[A-Za-z0-9-]+\.(otf|ttf))"
fn design_file(path: &str) -> Option<(&str, &'static str)> {
    let file = path.strip_prefix("/design/")?;
    if file == "tokens.css" {
        return Some((file, "text/css; charset=utf-8"));
    }
    let (stem, ext) = file.strip_prefix("fonts/")?.rsplit_once('.')?;
    let ctype = match ext {
        "otf" => "font/otf",
        "ttf" => "font/ttf",
        _ => return None,
    };
    (!stem.is_empty() && stem.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')).then_some((file, ctype))
}

/// path == prefix, or prefix followed by "?..."
fn with_query(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix).is_some_and(|rest| rest.is_empty() || rest.starts_with('?'))
}

fn frame_name(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 19 && b[..8].iter().all(u8::is_ascii_digit) && b[8] == b'-' && b[9..15].iter().all(u8::is_ascii_digit) && &b[15..] == b".jpg"
}

fn id_of(s: &str) -> Option<&str> {
    is_id(&py::pystr(s)).then_some(s)
}

/// "<prefix><id>/plate/<digits>.png"
fn plate_url<'a>(path: &'a str, prefix: &str) -> Option<(&'a str, &'a str)> {
    let (id, rest) = path.strip_prefix(prefix)?.split_once("/plate/")?;
    let digits = rest.strip_suffix(".png")?;
    (id_of(id).is_some() && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some((id, digits))
}

impl App {
    pub fn assemble(parts: Parts) -> App {
        App {
            hooks: parts.hooks,
            zones: parts.zones,
            here: parts.here,
            uploads: parts.uploads,
            env: parts.env,
            server_mode: parts.server_mode,
            token: parts.token,
            printer: parts.printer,
            spaghetti: parts.spaghetti,
            camera2: parts.camera2,
            room: parts.room,
            notifier: parts.notifier,
            pill_push: parts.pill_push,
            history: parts.history,
            store: parts.store,
            slicer: parts.slicer,
            sends: Mutex::default(),
            slice_lock: Arc::default(),
            models: Mutex::default(),
        }
    }

    pub fn upload_path(&self, id: &[u32]) -> Option<PathBuf> {
        if !is_id(id) {
            return None;
        }
        Some(self.uploads.join(format!("{}.3mf", crate::url::text(id)))).filter(|p| p.is_file())
    }

    pub fn send_state(&self, token: &str) -> Value {
        let sends = lock(&self.sends);
        let (stage, error) = sends.get(token).map_or(("unknown", None), |s| (s.stage, s.error.clone()));
        object([("stage", Value::text(stage)), ("error", pyv::opt_text(error.as_deref()))])
    }

    pub fn forget_send(&self, token: &str) {
        lock(&self.sends).remove(token);
    }

    fn stage(&self, token: &str, stage: &'static str, error: Option<String>) {
        lock(&self.sends).insert(token.to_string(), Send { stage, error });
    }

    /// Register a send and do it on its own thread. `slot` is the one send lock.
    pub fn send(self: &Arc<Self>, job: Job, slot: SendSlot) {
        self.stage(&job.token, "queued", None);
        let me = self.clone();
        crate::spawn(move || {
            me.run_send(job, slot);
        });
    }

    fn run_send(&self, job: Job, slot: SendSlot) {
        let token = job.token.clone();
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.try_send(job, &slot)));
        match done {
            Ok(Ok(())) => {}
            Ok(Err(e)) => self.stage(&token, "error", Some(e)),
            Err(_) => self.stage(&token, "error", Some("internal error".into())),
        }
    }

    fn try_send(&self, mut job: Job, slot: &SendSlot) -> Result<(), String> {
        let why = |e: Exc| if e.msg.is_empty() { "Exception".to_string() } else { e.msg };
        let info = threemf::inspect(&job.path).map_err(why)?;
        let plate = threemf::plate(&info, job.plate).ok_or("StopIteration")?;
        let gcode = pyv::text(pyv::index(plate, "gcode").map_err(why)?);
        let md5 = file_md5(&job.path).map_err(why)?;
        self.stage(&job.token, "uploading", None);
        self.printer.upload_file(&job.path, &job.name)?;
        self.stage(&job.token, "starting", None);
        match self.printer.start_print(slot, &job.name, &gcode, &md5, &job.options) {
            Ok(()) => {}
            Err(NotStarted::Refused(why)) => {
                if let Some(refused) = job.refused.take() {
                    refused(&why);
                }
                return Err(why);
            }
            Err(NotStarted::Failed(why)) => return Err(why),
        }
        // the print already started; the library is a bonus
        let _ = self.store.add_archive(&job.path, &job.name, job.plate, &info).and_then(|aid| {
            self.store.mark_printed(&aid)?;
            match job.queue_id {
                Some(qid) => self.store.queue_remove(qid),
                None => Ok(()),
            }
        });
        self.stage(&job.token, "started", None);
        if let Some(after) = job.after {
            after();
        }
        Ok(())
    }

    /// datetime.now() + timedelta(seconds=...), as "HH:MM"; None where Python overflows.
    pub fn clock_in(&self, seconds: f64) -> Option<String> {
        let now = self.hooks.clock.now();
        let wall = self.zones.local_wall(now)? as f64 + (now - now.floor()) + seconds;
        if !(-60_000_000_000.0..=250_000_000_000.0).contains(&wall) {
            return None;
        }
        Some(crate::clock::Wall::of_seconds(wall.floor() as i64).hm())
    }

    /// Server mode: printer problems and agent prints go to the phone through ntfy.
    pub fn phone_alert(&self, title: &str, message: &str, priority: &str, tags: &str) {
        let url = self.env.get("NTFY_URL");
        if !url.is_empty() {
            let _ = push(&self.hooks, url, title, message, priority, tags);
        }
    }

    fn launcher_status(&self) -> R<Value> {
        let p = self.printer.status()?;
        let empty = Value::text("");
        let job = pyv::str_of(pyv::or(pyv::at(&p, "job")?, &empty));
        let job: PyStr = job.iter().map(|&c| if c == 95 { 32 } else { c }).collect();
        let job = py::strip(&job).to_vec();
        let st = pyv::at(&p, "state")?;
        let name = pyv::index(&p, "name")?;
        let text = Value::text;
        if !pyv::truthy(pyv::at(&p, "online")?) {
            return Ok(object([
                ("value", text("Offline")),
                ("caption", text(&format!("{} is not answering", pyv::text(name)))),
                ("pill", text("Offline")),
                ("state", text("offline")),
            ]));
        }
        let mut out = vec![("state", st.clone())];
        fn set(out: &mut Vec<(&'static str, Value)>, key: &'static str, value: Value) {
            match out.iter_mut().find(|e| e.0 == key) {
                Some(e) => e.1 = value,
                None => out.push((key, value)),
            }
        }
        let join = |bits: &[PyStr]| {
            let kept: Vec<&PyStr> = bits.iter().filter(|b| !b.is_empty()).collect();
            Value::Str(kept.into_iter().cloned().collect::<Vec<_>>().join(py::pystr(" · ").as_slice()))
        };
        let is = |s: &str| pyv::eq(st, &Value::text(s));
        let words = [("printing", "Printing"), ("paused", "Paused"), ("preparing", "Preparing"), ("finishing", "Finishing")];
        if let Some((_, word)) = words.iter().find(|w| is(w.0)) {
            let progress = pyv::at(&p, "progress")?;
            let mut bits = vec![job.clone()];
            if !matches!(progress, Value::Null) {
                bits.push(py::pystr(&format!("{}%", pyv::whole(pyv::round(progress)?))));
            }
            let layers = pyv::at(&p, "layers")?;
            if pyv::truthy(layers) {
                let zero = Value::int(0);
                let layer = pyv::or(pyv::at(&p, "layer")?, &zero);
                bits.push(py::pystr(&format!("layer {} of {}", pyv::text(layer), pyv::text(layers))));
            }
            set(&mut out, "caption", join(&bits));
            set(&mut out, "pill", text(word));
            if !matches!(progress, Value::Null) {
                set(&mut out, "progress", progress.clone());
            }
            let left = pyv::at(&p, "minutes_left")?;
            let number = matches!(left, Value::Int(_) | Value::Float(_) | Value::Bool(_));
            if is("printing") && number && pyv::number(left)? > 0.0 {
                let end = self.clock_in(pyv::number(left)? * 60.0).ok_or_else(|| Exc::new(Kind::Overflow, "date value out of range"))?;
                set(&mut out, "value", text(&end));
                set(&mut out, "unit", text("finishes"));
            } else if is("printing") {
                set(&mut out, "value", text("Printing"));
            } else {
                let value = if is("paused") {
                    "Paused"
                } else if is("preparing") {
                    "Preparing"
                } else {
                    "Cooling"
                };
                set(&mut out, "value", text(value));
                let stage = pyv::at(&p, "stage")?;
                if is("preparing") && pyv::truthy(stage) {
                    set(&mut out, "caption", join(&[job.clone(), name_of(stage)?]));
                }
            }
        } else if is("finished") || is("failed") {
            let (value, pill) = if is("finished") { ("Done", "Finished") } else { ("Failed", "Failed") };
            set(&mut out, "value", text(value));
            set(&mut out, "caption", Value::Str(job));
            set(&mut out, "pill", text(pill));
        } else {
            set(&mut out, "value", text("Idle"));
            set(&mut out, "caption", name.clone());
            set(&mut out, "pill", text("Idle"));
        }
        if pyv::truthy(pyv::at(&self.spaghetti.state(), "alert")?) {
            set(&mut out, "pill", text("Check print"));
            let mut caption = py::pystr("Camera AI: possible failure · ");
            if let Some(c) = out.iter().find(|e| e.0 == "caption") {
                caption.extend(name_of(&c.1)?);
            }
            set(&mut out, "caption", Value::Str(caption));
        }
        Ok(Value::Dict(out.into_iter().map(|(k, v)| (py::pystr(k), v)).collect()))
    }

    // ---------- who gets in ----------

    fn authed(&self, x: &Exchange) -> bool {
        if self.token.is_empty() {
            return true; // no token set: no login (home server, VPN only)
        }
        let strip = |s: &str| s.trim_matches(|c: char| py::is_space(c.into())).to_string();
        let mut got = String::new();
        for part in x.headers.text("Cookie").split(';') {
            let part = strip(part);
            let (k, v) = part.split_once('=').unwrap_or((&part, ""));
            if k == "dash" {
                got = v.to_string();
            }
        }
        constant_time_eq(got.as_bytes(), self.token.as_bytes())
    }

    /// Only our own page may POST: right Host, same Origin, custom header.
    fn post_ok(&self, x: &Exchange) -> bool {
        let host = x.headers.text("Host");
        let origin = x.headers.text("Origin");
        if !self.server_mode && !matches!(host.split(':').next(), Some("127.0.0.1" | "localhost")) {
            return false;
        }
        if self.server_mode && !self.authed(x) {
            return false;
        }
        if !origin.is_empty() && origin != format!("http://{host}") && origin != format!("https://{host}") {
            return false;
        }
        x.headers.get("X-Dashboard") == Some("1")
    }

    // ---------- GET ----------

    /// A model for the 3D view, sent as it is made: a second copy of a large one would be tens of megabytes.
    fn mesh(&self, x: &mut Exchange, id: &str) {
        let found = {
            let mut models = lock(&self.models);
            models.get(id).ok_or_else(|| models.gone(id))
        };
        let model = match found {
            Ok(model) => model,
            Err(gone) => return Reply::plain(404, gone.as_deref().unwrap_or("unknown model")).send(x),
        };
        let length = match model.mesh_length() {
            Ok(n) => n.to_string(),
            Err(e) => return crashed(&e).send(x),
        };
        let headers = [("Content-Type", "application/octet-stream"), ("Content-Length", length.as_str()), ("Cache-Control", "no-store")];
        if x.start(200, &headers).is_ok() {
            let _ = model.mesh(|piece| x.write(piece));
        }
    }

    pub fn get(self: &Arc<Self>, x: &mut Exchange) {
        let path = x.path.clone();
        let Some(parsed) = urlparse(&path) else { return Reply::error(400, "bad request").send(x) };
        let host = x.headers.text("Host").split(':').next().unwrap_or("").to_string();
        if let Some((file, ctype)) = public_file(&parsed.path) {
            return match std::fs::read(self.here.join("web").join(file)) {
                Ok(body) => Reply::new(200, body, ctype).send(x),
                Err(_) => Reply::plain(404, "not found").send(x),
            };
        }
        if self.server_mode && !self.token.is_empty() {
            let given = crate::url::text(&query_first(&parsed.query, "token").unwrap_or_default());
            if !given.is_empty() && constant_time_eq(given.as_bytes(), self.token.as_bytes()) {
                let cookie = format!("dash={}; Max-Age=31536000; Path=/; HttpOnly; SameSite=Strict", self.token);
                let _ = x.start(302, &[("Set-Cookie", &cookie), ("Location", "/"), ("Content-Length", "0")]);
                return;
            }
            if !self.authed(x) {
                let page = "<!doctype html><meta name=viewport content='width=device-width'>\
<form method=get style='font:16px sans-serif;margin:2em'>\
Token: <input name=token type=password autofocus> <button>Open</button></form>";
                let length = page.len().to_string();
                if x.start(401, &[("Content-Type", "text/html"), ("Content-Length", &length)]).is_ok() {
                    let _ = x.write(page.as_bytes());
                }
                return;
            }
        } else if !self.server_mode && !matches!(host.as_str(), "127.0.0.1" | "localhost") {
            return Reply::plain(403, "forbidden").send(x);
        }
        if with_query(&path, "/api/camera/0.jpg") {
            return self.camera0(x);
        }
        if let Some(camera) = &self.camera2
            && with_query(&path, "/api/camera/1/stream")
        {
            return mjpeg(x, camera, &self.hooks);
        }
        if let Some(id) = path.strip_prefix("/api/layout/mesh/").and_then(id_of) {
            return self.mesh(x, id);
        }
        match self.route(x, &path, &parsed.query) {
            Ok(reply) => reply.send(x),
            Err(e) => crashed(&e).send(x),
        }
    }

    fn route(self: &Arc<Self>, x: &Exchange, path: &str, query: &[char]) -> R<Reply> {
        let not_found = || Ok(Reply::plain(404, "not found"));
        let page = |file: &str| -> R<Reply> {
            Ok(Reply::new(200, std::fs::read(self.here.join("web").join(file))?, "text/html; charset=utf-8"))
        };
        let json = |v: Value| Ok(Reply::json(200, &v));
        if path == "/launcher-status" {
            let out = self.launcher_status().unwrap_or_else(|_| object([]));
            let mut reply = Reply::json(200, &out);
            reply.headers = status_cors(self.env.get("CORS_ORIGINS"), x.headers.text("Origin"));
            return Ok(reply);
        }
        if let Some((file, ctype)) = design_file(path) {
            return match std::fs::read(self.here.join("design").join(file)) {
                Ok(body) => Ok(Reply::new(200, body, ctype)),
                Err(_) => not_found(),
            };
        }
        if path == "/api/status" {
            let mut status = self.printer.status()?;
            update(
                &mut status,
                vec![
                    ("spaghetti", self.spaghetti.state()),
                    ("pill_push", self.pill_push.state()),
                    ("camera2", self.camera2.as_ref().map_or(Value::Null, |c| c.state())),
                ],
            );
            return json(Value::List(vec![status]));
        }
        if with_query(path, "/api/room") {
            let Some(room) = &self.room else { return json(object([("state", Value::Null), ("samples", Value::List(Vec::new()))])) };
            let hours = py::int(&query_or(query, "hours", "24")).unwrap_or(24);
            return json(object([("state", room.state()?), ("samples", room.samples(hours)?)]));
        }
        if let Some(camera) = &self.camera2
            && with_query(path, "/api/camera/1.jpg")
        {
            let fresh = camera.latest().filter(|(_, age)| *age <= 5.0);
            let (frame, age): (Frame, f64) = match fresh {
                Some(f) => f,
                None => match camera.capture() {
                    Ok(f) => (Arc::new(f), 0.0),
                    Err(e) => return Ok(Reply::plain(503, &format!("camera above the plate is not answering: {e}"))),
                },
            };
            let mut reply = Reply::new(200, frame.to_vec(), "image/jpeg");
            reply.headers = vec![("X-Frame-Age", format!("{age:.1}"))];
            return Ok(reply);
        }
        if path == "/api/spaghetti/log" {
            return json(self.spaghetti.log());
        }
        if let Some(name) = path.strip_prefix("/api/spaghetti/frame/").filter(|n| frame_name(n)) {
            return Ok(match self.spaghetti.frame_bytes(name) {
                Some(picture) => Reply::new(200, picture, "image/jpeg"),
                None => Reply::plain(404, "no such picture"),
            });
        }
        if with_query(path, "/api/spaghetti/last.jpg") {
            return Ok(match self.spaghetti.last_sent() {
                Some(picture) => Reply::new(200, picture.to_vec(), "image/jpeg"),
                None => {
                    let now = self.hooks.clock.now();
                    let time = self.zones.local(now).hms();
                    Reply::plain(404, &format!("no picture checked yet (last update {time})"))
                }
            });
        }
        if path == "/api/profiles" {
            let names = |n: Vec<String>| Value::List(n.iter().map(|n| Value::text(n)).collect());
            let bed = self.slicer.bed_size()?;
            return json(object([
                ("process", names(self.slicer.process_names())),
                ("filament", names(self.slicer.filament_names())),
                ("available", Value::Bool(self.slicer.available())),
                ("bed", Value::List(vec![Value::Float(bed.0), Value::Float(bed.1)])),
            ]));
        }
        match path {
            "/api/archive" => return json(Value::List(self.store.library()?)),
            "/api/queue" => return json(self.store.queue()?),
            "/api/stats" => return json(self.store.stats()?),
            "/api/maintenance" => return json(self.store.maintenance()?),
            "/api/history" => return json(self.history.jobs()?),
            _ => {}
        }
        if let Some((id, digits)) = plate_url(path, "/api/archive/") {
            let picture = self.store.archive_path(id).and_then(|p| threemf::plate_picture(&p, digits).ok());
            return Ok(picture.map_or_else(|| Reply::plain(404, "not found"), |p| Reply::new(200, p, "image/png")));
        }
        if path.starts_with("/api/job/") {
            let last = path.rsplit('/').next().unwrap_or("");
            return match py::int(&py::pystr(last)) {
                Some(id) if id != i64::MAX && id != i64::MIN => json(self.history.samples(id)?),
                _ => not_found(),
            };
        }
        if let Some((id, digits)) = plate_url(path, "/api/upload/") {
            let picture = self.upload_path(&py::pystr(id)).and_then(|p| threemf::plate_picture(&p, digits).ok());
            return Ok(picture.map_or_else(|| Reply::plain(404, "not found"), |p| Reply::new(200, p, "image/png")));
        }
        if let Some(token) = path.strip_prefix("/api/send/").and_then(id_of) {
            return json(self.send_state(token));
        }
        match path {
            "/" | "/index.html" => page("index.html"),
            "/spaghetti" | "/spaghetti/" => page("spaghetti.html"),
            _ => not_found(),
        }
    }

    fn camera0(&self, x: &mut Exchange) {
        let camera = &self.printer.camera;
        camera.ensure_running();
        let Some((frame, age)) = camera.latest() else {
            let why = camera.error().filter(|e| !e.is_empty()).unwrap_or_else(|| "waiting for first picture".into());
            return Reply::plain(503, &why).send(x);
        };
        let (length, age) = (frame.len().to_string(), format!("{age:.1}"));
        let headers = [("Content-Type", "image/jpeg"), ("Content-Length", &length), ("Cache-Control", "no-store"), ("X-Frame-Age", &age)];
        if x.start(200, &headers).is_ok() {
            let _ = x.write(&frame);
        }
    }

    // ---------- POST ----------

    pub fn post(self: &Arc<Self>, x: &mut Exchange) {
        if !self.post_ok(x) {
            return Reply::error(403, "forbidden").send(x);
        }
        let Some(length) = content_length(x) else { return Reply::error(400, "bad Content-Length").send(x) };
        let Some(url) = urlparse(&x.path) else { return Reply::error(400, "bad request").send(x) };
        let path: String = url.path.iter().collect();
        let reply = self.post_route(x, &path, &url.query, length).unwrap_or_else(|e| crashed(&e));
        reply.send(x);
    }

    fn post_route(self: &Arc<Self>, x: &mut Exchange, path: &str, query: &[char], length: i64) -> R<Reply> {
        match path {
            "/api/upload" => self.upload(x, query, length),
            "/api/control" => self.control(x, length),
            "/api/speed" => self.speed(x, length),
            "/api/light" => self.light(x, length),
            "/api/camera/1/light" => self.camera_light(x, length),
            "/api/queue/add" => self.queue_add(x, length),
            "/api/queue/remove" | "/api/queue/up" | "/api/archive/delete" | "/api/archive/load" | "/api/maintenance/done"
            | "/api/maintenance/every" | "/api/settings/price" => self.library_action(x, path, length),
            "/api/slice" => self.slice(x, query, length),
            "/api/layout/add" => self.layout_add(x, query, length),
            "/api/layout/slice" => self.layout_slice(x, length),
            "/api/print" => self.print(x, length),
            _ => Ok(Reply::error(404, "not found")),
        }
    }

    /// json.loads(self.rfile.read(length) or b"{}"). Err: the body or the JSON was refused, with the answer.
    fn json_body(x: &mut Exchange, length: i64, bad: &str) -> Result<Value, Reply> {
        let body = x.read_body(length, MAX_JSON).map_err(|e| match e {
            // a ValueError, so each route's own answer for one
            BodyError::Negative => Reply::error(400, if bad.is_empty() { NEGATIVE } else { bad }),
            other => body_error(&other),
        })?;
        if body.is_empty() {
            return Ok(object([]));
        }
        json::loads(&body).map_err(|e| match e {
            json::Error::Invalid(msg) => Reply::error(400, if bad.is_empty() { &msg } else { bad }),
            json::Error::TooDeep => Reply::error(400, "bad request: nested too deeply"),
        })
    }

    fn upload(&self, x: &mut Exchange, query: &[char], length: i64) -> R<Reply> {
        if length <= 0 || length > MAX_UPLOAD {
            return Ok(Reply::error(400, "File missing or larger than 300 MB"));
        }
        let name = query_or(query, "name", "print.gcode.3mf");
        let id = random_id();
        let path = self.uploads.join(format!("{id}.3mf"));
        if let Err(reply) = receive(x, length, &path) {
            return Ok(reply);
        }
        match threemf::inspect(&path) {
            Ok(mut info) => {
                update(&mut info, vec![("id", Value::text(&id)), ("name", Value::text(&safe_name(&name))), ("size", Value::int(length))]);
                Ok(Reply::json(200, &info))
            }
            Err(e) => {
                std::fs::remove_file(&path)?;
                let why = if matches!(e.kind, Kind::NotSliced | Kind::TooMuch) { e.msg.as_str() } else { "Could not read this file as a Bambu .3mf" };
                Ok(Reply::error(400, why))
            }
        }
    }

    fn control(&self, x: &mut Exchange, length: i64) -> R<Reply> {
        let req = match Self::json_body(x, length, "bad request") {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        let action = pyv::at(&req, "action")?;
        if matches!(action, Value::List(_) | Value::Dict(_)) {
            return fail(Kind::Type, "unhashable type");
        }
        let allowed: [(&str, &[&str]); 3] =
            [("pause", &["printing"]), ("resume", &["paused"]), ("stop", &["printing", "paused", "preparing"])];
        let found = allowed.iter().find(|a| pyv::eq(action, &Value::text(a.0)));
        let confirmed = matches!(pyv::at(&req, "confirm")?, Value::Bool(true));
        let Some((action, states)) = found.filter(|_| confirmed) else {
            return Ok(Reply::error(400, "Missing action or confirmation"));
        };
        let connection = self.printer.connection(); // before the checks
        let st = self.printer.status()?;
        if !pyv::truthy(pyv::index(&st, "online")?) {
            return Ok(Reply::error(409, "Printer is offline"));
        }
        let state = pyv::index(&st, "state")?;
        if !states.iter().any(|s| pyv::eq(state, &Value::text(s))) {
            return Ok(Reply::error(409, &format!("Cannot {action} while the printer is {}", pyv::text(state))));
        }
        if matches!(*action, "pause" | "stop") {
            self.notifier.expect(self.printer.name); // asked for here: no "paused/failed" alert
        }
        Ok(match self.printer.control(connection, action) {
            Ok(()) => Reply::ok(),
            Err(e) => Reply::error(500, &e),
        })
    }

    fn speed(&self, x: &mut Exchange, length: i64) -> R<Reply> {
        let req = match Self::json_body(x, length, "bad request") {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        let connection = self.printer.connection(); // before the checks
        let st = self.printer.status()?;
        let speed = pyv::at(&req, "speed")?;
        if matches!(speed, Value::List(_) | Value::Dict(_)) {
            return fail(Kind::Type, "unhashable type");
        }
        if !Printer::has_speed(speed) {
            return Ok(Reply::error(400, "Unknown speed"));
        }
        let state = pyv::index(&st, "state")?;
        let printing = ["printing", "paused"].iter().any(|s| pyv::eq(state, &Value::text(s)));
        if !pyv::truthy(pyv::index(&st, "online")?) || !printing {
            return Ok(Reply::error(409, "Speed can only be changed during a print"));
        }
        Ok(match self.printer.set_speed(connection, speed) {
            Ok(()) => Reply::ok(),
            Err(e) => Reply::error(500, &e),
        })
    }

    fn light(&self, x: &mut Exchange, length: i64) -> R<Reply> {
        let req = match Self::json_body(x, length, "bad request") {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        let Value::Bool(on) = *pyv::at(&req, "on")? else { return Ok(Reply::error(400, "Missing on/off")) };
        let connection = self.printer.connection(); // before the checks
        let st = self.printer.status()?;
        if !pyv::truthy(pyv::index(&st, "online")?) {
            return Ok(Reply::error(409, "Printer is offline"));
        }
        Ok(match self.printer.set_light(connection, on) {
            Ok(()) => Reply::ok(),
            Err(e) => Reply::error(500, &e),
        })
    }

    fn camera_light(&self, x: &mut Exchange, length: i64) -> R<Reply> {
        let Some(camera) = &self.camera2 else { return Ok(Reply::error(404, "No second camera set up (EXTRA_CAMERA_URL)")) };
        // the JSON error's own text is what the page gets
        let req = match Self::json_body(x, length, "") {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        match camera.set_mode(pyv::at(&req, "mode")?) {
            Ok(()) => {}
            Err(e) if e.kind == Kind::Value => return Ok(Reply::error(400, &e.msg)),
            Err(e) => return Err(e),
        }
        let state = camera.state();
        Ok(match camera.light_error().filter(|e| !e.is_empty()) {
            Some(e) => {
                let error = Value::text(&format!("Camera light did not answer: {e}"));
                Reply::json(502, &object([("error", error), ("camera2", state)]))
            }
            None => Reply::json(200, &object([("ok", Value::Bool(true)), ("camera2", state)])),
        })
    }

    fn queue_add(&self, x: &mut Exchange, length: i64) -> R<Reply> {
        let bad = || Ok(Reply::error(400, "Bad file or plate"));
        let req = match Self::json_body(x, length, "Bad file or plate") {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        let empty = Value::text("");
        let path = self.upload_path(&pyv::str_of(pyv::get(&req, "id")?.unwrap_or(&empty)));
        let checked = || -> R<Option<(String, i64)>> {
            let one = Value::int(1);
            let plate = pyv::int(pyv::get(&req, "plate")?.unwrap_or(&one))?;
            let Some(path) = &path else { return fail(Kind::Value, "no such upload") };
            let info = threemf::inspect(path)?;
            let given = pyv::at(&req, "name")?;
            let name = if pyv::truthy(given) { safe_name(&name_of(given)?) } else { safe_name(&py::pystr(&file_name(path))) };
            if !plate_indexes_contain(&info, plate) || !Printer::accepts(&info)? {
                return Ok(None);
            }
            Ok(Some((self.store.add_archive(path, &name, plate, &info)?, plate)))
        };
        match checked() {
            Ok(Some((aid, plate))) => {
                let qid = self.store.queue_add(&aid, plate)?;
                Ok(Reply::json(200, &object([("qid", Value::int(qid))])))
            }
            Ok(None) => bad(),
            Err(e) if matches!(e.kind, Kind::Other) => Err(e),
            Err(_) => bad(),
        }
    }

    fn library_action(&self, x: &mut Exchange, path: &str, length: i64) -> R<Reply> {
        let req = match Self::json_body(x, length, "bad request") {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        match self.library_step(path, &req) {
            Err(e) if matches!(e.kind, Kind::Key | Kind::Value | Kind::Type | Kind::Attribute | Kind::Overflow) => {
                Ok(Reply::error(400, "bad request"))
            }
            other => other,
        }
    }

    fn library_step(&self, path: &str, req: &Value) -> R<Reply> {
        let field = |k: &str| pyv::index(req, k);
        let row = |k: &str| -> R<i64> {
            match pyv::int(field(k)?)? {
                i64::MIN | i64::MAX => fail(Kind::Overflow, "Python int too large to convert to SQLite INTEGER"),
                n => Ok(n),
            }
        };
        match path {
            "/api/queue/remove" => self.store.queue_remove(row("qid")?)?,
            // only compared with the ids, never bound: any size is fine
            "/api/queue/up" => self.store.queue_up(pyv::int(field("qid")?)?)?,
            "/api/archive/delete" => self.store.delete_archive(field("id")?)?,
            "/api/maintenance/done" => self.store.maint_done(field("task")?)?,
            "/api/maintenance/every" => {
                let task = field("task")?;
                self.store.maint_every(task, pyv::float(field("every")?)?)?;
            }
            "/api/settings/price" => {
                let price = pyv::float(field("price")?)?;
                if !(0.0..=10000.0).contains(&price) {
                    return fail(Kind::Value, "price out of range");
                }
                self.store.set_price(price)?;
            }
            _ => {
                // load a library entry back as a fresh upload, ready for the Print card
                let wanted = field("id")?;
                let Some(src) = self.store.archive_path(&crate::url::text(&pyv::str_of(wanted))) else {
                    return Ok(Reply::error(404, "That file is no longer in the library"));
                };
                let id = random_id();
                let dst = self.uploads.join(format!("{id}.3mf"));
                std::fs::copy(src, &dst)?;
                let mut info = threemf::inspect(&dst)?;
                let library = self.store.library()?;
                let entry = library.iter().find(|a| a.get("id").is_some_and(|i| pyv::eq(i, wanted)));
                let name = entry
                    .and_then(|a| a.get("name"))
                    .filter(|n| pyv::truthy(n))
                    .cloned()
                    .unwrap_or_else(|| Value::text("print.gcode.3mf"));
                let size = std::fs::metadata(&dst)?.len();
                update(&mut info, vec![("id", Value::text(&id)), ("name", name), ("size", Value::int(size as i64))]);
                return Ok(Reply::json(200, &info));
            }
        }
        Ok(Reply::ok())
    }

    /// The checks before a model file is read, then the file itself. Ok: (name, its extension).
    fn model_upload(x: &mut Exchange, query: &[char], length: i64, dir: &Path, id: &str) -> Result<(PyStr, PathBuf), Reply> {
        let name = query_or(query, "name", "model.stl");
        let ext = extension(&name);
        if !EXTENSIONS.contains(&ext.as_str()) {
            return Err(Reply::error(400, "Use an .stl or .3mf model"));
        }
        if length <= 0 || length > MAX_UPLOAD {
            return Err(Reply::error(400, "File missing or larger than 300 MB"));
        }
        let src = dir.join(format!("{id}{ext}"));
        receive(x, length, &src)?;
        Ok((name, src))
    }

    fn slice(&self, x: &mut Exchange, query: &[char], length: i64) -> R<Reply> {
        let (name, src) = match Self::model_upload(x, query, length, &self.uploads, &random_id()) {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        let Some(busy) = Busy::take(&self.slice_lock) else {
            std::fs::remove_file(&src)?;
            return Ok(Reply::error(409, "Another slice is running"));
        };
        let id = random_id();
        let path = self.uploads.join(format!("{id}.3mf"));
        let choice = |key: &str| crate::url::text(&query_or(query, key, ""));
        let sliced = self.slicer.slice(&src, &path, &choice("process"), &choice("filament"), true).and_then(|()| threemf::inspect(&path));
        drop(busy);
        std::fs::remove_file(&src)?;
        let stem = safe_name(splitext(&name).0);
        self.sliced(sliced, &id, &path, &stem)
    }

    fn sliced(&self, sliced: R<Value>, id: &str, path: &Path, name: &str) -> R<Reply> {
        let mut info = match sliced {
            Ok(info) => info,
            Err(e) if matches!(e.kind, Kind::Slice | Kind::NotSliced) => return Ok(Reply::error(500, &e.msg)),
            Err(e) if e.kind == Kind::TooMuch => {
                std::fs::remove_file(path)?;
                return Ok(Reply::error(400, &e.msg));
            }
            Err(e) => return Err(Exc::new(Kind::Other, e.msg)),
        };
        if !Printer::accepts(&info)? {
            // should never happen: the profile is forced
            std::fs::remove_file(path)?;
            return Ok(Reply::error(500, "Sliced file is not for this printer"));
        }
        let size = std::fs::metadata(path)?.len();
        update(&mut info, vec![("id", Value::text(id)), ("name", Value::text(name)), ("size", Value::int(size as i64))]);
        Ok(Reply::json(200, &info))
    }

    fn layout_add(&self, x: &mut Exchange, query: &[char], length: i64) -> R<Reply> {
        let id = random_id();
        let (name, src) = match Self::model_upload(x, query, length, &self.uploads, &id) {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        // one at a time, until the model is stored: two would take twice the memory
        let _one = threemf::one_at_a_time();
        let loaded = layout::load(&src, &crate::url::text(basename(&name)));
        std::fs::remove_file(&src)?;
        match loaded {
            Ok(model) => {
                let info = layout::info_value(&id, &model);
                // Python keeps every model until it is restarted; here the memory for them is bounded.
                if !lock(&self.models).insert(id, Arc::new(model)) {
                    return Ok(Reply::error(409, "Every loaded model is in use right now: try again in a moment"));
                }
                Ok(Reply::json(200, &info))
            }
            Err(e) if e.kind == Kind::Model => Ok(Reply::error(400, &e.msg)),
            Err(e) => Err(e),
        }
    }

    fn placements(&self, req: &Value) -> R<Vec<layout::Placement>> {
        let items: Vec<&Value> = match pyv::index(req, "items")? {
            Value::List(items) => items.iter().collect(),
            Value::Str(s) if s.is_empty() => Vec::new(),
            Value::Dict(d) if d.is_empty() => Vec::new(),
            _ => return fail(Kind::Type, "items must be a list"),
        };
        if items.len() > 1000 {
            return fail(Kind::Value, "too many items");
        }
        let mut models = lock(&self.models);
        items
            .into_iter()
            .map(|i| {
                let id = crate::url::text(&pyv::str_of(pyv::index(i, "id")?));
                let model = models.get(&id).ok_or_else(|| match models.gone(&id) {
                    Some(why) => Exc::new(Kind::Model, why),
                    None => Exc::new(Kind::Key, "model"),
                })?;
                let x = pyv::float(pyv::index(i, "x")?)?;
                let y = pyv::float(pyv::index(i, "y")?)?;
                let zero = Value::int(0);
                let rot = pyv::float(pyv::get(i, "rot")?.unwrap_or(&zero))?;
                Ok((model, x, y, rot))
            })
            .collect()
    }

    fn layout_slice(&self, x: &mut Exchange, length: i64) -> R<Reply> {
        const UNKNOWN: &str = "Unknown model: add it to the layout again";
        let req = match Self::json_body(x, length, UNKNOWN) {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        let placements = match self.placements(&req) {
            Ok(p) => p,
            Err(e) if matches!(e.kind, Kind::Value | Kind::Key | Kind::Type) => return Ok(Reply::error(400, UNKNOWN)),
            Err(e) if e.kind == Kind::Model => return Ok(Reply::error(400, &e.msg)),
            Err(e) => return Err(e),
        };
        if placements.is_empty() {
            return Ok(Reply::error(400, "The plate is empty"));
        }
        let problems = layout::check(&placements, self.slicer.bed_size()?)?;
        if !problems.is_empty() {
            return Ok(Reply::error(400, &problems[..problems.len().min(3)].join("; ")));
        }
        let Some(busy) = Busy::take(&self.slice_lock) else { return Ok(Reply::error(409, "Another slice is running")) };
        let id = random_id();
        let src = self.uploads.join(format!("{id}-layout.3mf"));
        let path = self.uploads.join(format!("{id}.3mf"));
        let empty = Value::text("");
        let choice = |key: &str| -> R<String> { Ok(crate::url::text(&pyv::str_of(pyv::get(&req, key)?.unwrap_or(&empty)))) };
        let sliced = layout::write_3mf(&placements, &src)
            .and_then(|()| self.slicer.slice(&src, &path, &choice("process")?, &choice("filament")?, false))
            .and_then(|()| threemf::inspect(&path));
        drop(busy);
        if src.exists() {
            std::fs::remove_file(&src)?;
        }
        let mut names: Vec<&str> = placements.iter().map(|p| p.0.name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        let label = if names.len() == 1 { names[0] } else { "layout" };
        let label = if placements.len() > 1 { format!("{label}_x{}", placements.len()) } else { label.to_string() };
        self.sliced(sliced, &id, &path, &safe_name(&py::pystr(&label)))
    }

    fn print(self: &Arc<Self>, x: &mut Exchange, length: i64) -> R<Reply> {
        let req = match Self::json_body(x, length, "bad request") {
            Ok(v) => v,
            Err(reply) => return Ok(reply),
        };
        let empty = Value::text("");
        let path = self.upload_path(&pyv::str_of(pyv::get(&req, "id")?.unwrap_or(&empty)));
        let confirmed = matches!(pyv::at(&req, "confirm")?, Value::Bool(true));
        let Some(path) = path.filter(|_| confirmed) else { return Ok(Reply::error(400, "Missing file or confirmation")) };
        let (connection, seen) = (self.printer.connection(), self.printer.print_mark()); // before the checks
        let st = self.printer.status()?;
        if let Some((code, why)) = print_refusal(&st, None)? {
            return Ok(Reply::error(code, &why));
        }
        let read = || -> R<(Value, i64)> {
            let info = threemf::inspect(&path)?;
            let one = Value::int(1);
            Ok((info, pyv::int(pyv::get(&req, "plate")?.unwrap_or(&one))?))
        };
        let (info, plate) = match read() {
            Ok(v) => v,
            Err(e) if matches!(e.kind, Kind::NotSliced | Kind::Value | Kind::Os) => return Ok(Reply::error(400, "Bad file or plate")),
            Err(e) if e.kind == Kind::TooMuch => return Ok(Reply::error(400, &e.msg)),
            Err(e) => return Err(e),
        };
        if !plate_indexes_contain(&info, plate) {
            return Ok(Reply::error(400, "No such plate"));
        }
        if let Some((code, why)) = print_refusal(&st, Some(&info))? {
            return Ok(Reply::error(code, &why));
        }
        let guard = {
            let info = info.clone();
            Box::new(move |now: &Value| print_refusal(now, Some(&info)))
        };
        let slot = match self.printer.claim(connection, seen, guard)? {
            Ok(slot) => slot,
            Err((code, why)) => return Ok(Reply::error(code, &why)),
        };
        let option = |k: &str| -> R<bool> { Ok(pyv::truthy(pyv::at(&req, k)?)) };
        let options = Options {
            bed_levelling: option("bed_levelling")?,
            flow_cali: option("flow_cali")?,
            vibration_cali: option("vibration_cali")?,
            layer_inspect: option("layer_inspect")?,
            timelapse: option("timelapse")?,
        };
        let given = pyv::at(&req, "name")?;
        let name = if pyv::truthy(given) { safe_name(&name_of(given)?) } else { safe_name(&py::pystr(&file_name(&path))) };
        let queue_id = match pyv::at(&req, "queue_id")? {
            v @ (Value::Int(_) | Value::Bool(_)) => Some(pyv::int(v)?).filter(|&n| n != i64::MAX && n != i64::MIN),
            _ => None,
        };
        let token = random_id();
        let job = Job { token: token.clone(), path, name, plate, options, queue_id, after: None, refused: None };
        self.send(job, slot);
        Ok(Reply::json(200, &object([("token", Value::text(&token))])))
    }

    /// slicer.profiles() picks of the agent.
    pub fn pick(names: &[String], prefix: &str) -> Option<String> {
        let exact = format!("{prefix}{SUFFIX}");
        names.iter().find(|n| **n == exact).or_else(|| names.iter().find(|n| n.starts_with(prefix))).cloned()
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Everything `App` is made of.
pub struct Parts {
    pub hooks: Arc<Hooks>,
    pub zones: Arc<Zones>,
    pub here: PathBuf,
    pub uploads: PathBuf,
    pub env: Env,
    pub server_mode: bool,
    pub token: String,
    pub printer: Arc<Printer>,
    pub spaghetti: Arc<Spaghetti>,
    pub camera2: Option<Arc<Esp32>>,
    pub room: Option<Arc<RoomSensor>>,
    pub notifier: Arc<Notifier>,
    pub pill_push: Arc<PillPush>,
    pub history: Arc<History>,
    pub store: Arc<Store>,
    pub slicer: Slicer,
}

/// Hand the one camera stream to this browser. Ends when the browser goes away or no new picture came for 30 s.
fn mjpeg(x: &mut Exchange, camera: &Arc<Esp32>, hooks: &Arc<Hooks>) {
    let headers =
        [("Content-Type", "multipart/x-mixed-replace; boundary=frame"), ("Cache-Control", "no-store"), ("X-Accel-Buffering", "no")];
    if x.start(200, &headers).is_err() {
        return;
    }
    let (mut ts, mut quiet_since) = (0.0, hooks.clock.now());
    loop {
        camera.ensure_running();
        let Some((frame, newer)) = camera.wait_newer(ts, Duration::from_secs(5)) else {
            if hooks.clock.now() - quiet_since > 30.0 {
                return;
            }
            continue;
        };
        ts = newer;
        quiet_since = hooks.clock.now();
        let head = format!("--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", frame.len());
        if x.write(head.as_bytes()).and_then(|()| x.write(&frame)).and_then(|()| x.write(b"\r\n")).is_err() {
            return;
        }
    }
}
