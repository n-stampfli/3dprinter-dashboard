//! spaghetti.py: the print-failure check with Gemini. The prompt is the Python text, byte for byte.

use crate::client::{self, Fault, Request};
use crate::clock::Zones;
use crate::config::Hooks;
use crate::exc::{Exc, Kind, R, fail};
use crate::json::{self, Value, object};
use crate::printer::Printer;
use crate::py::{self, PyStr};
use crate::pyv;
use crate::watch::push;
use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

const MIN_LAYER: i64 = 3;
const BLIND_AFTER: u32 = 3;
const BLIND_MIN_LAYER: i64 = 50;
const CTX_MIN_LAYER: i64 = 60;
const SHADOW_GAP: f64 = 12.0;
const STRIKES: usize = 2;
const WINDOW: usize = 3;
const WINDOW_SECONDS: f64 = 300.0;
const MAX_FRAME_AGE: f64 = 15.0;
const DOWN_AFTER: u32 = 3;

pub const PROMPT: &str = "This is a camera picture of a 3D printer (Bambu A1 mini) in the middle of a print. \
The camera is low at the front of the base and looks across the heated bed; the room \
and furniture in the background are irrelevant. Look only at what is on the build plate \
and the nozzle above it. \
Judge whether the print is going wrong. Signs of failure: filament spaghetti (loose \
strands hanging in the air, lying across the plate, or tangled around the part or the \
nozzle); a part that is leaning, bent, wobbling, broken off or fallen over; a part that \
has come off the bed; a big blob stuck to the nozzle; a messy stringy structure instead \
of a clean solid shape; or a part that is clearly missing. \
Be strict: a thin tall part that leans or has loose strands around it is a failure, \
even if the nozzle is still printing. Fine strings attached to the part itself (normal \
stringing) are OK, but loose strands lying on the plate or hanging free away from the part \
are a failure. If you cannot clearly see the build plate and the part, or the picture \
is dark or blurry, answer unclear (never failed). \
First say what you can actually see: the toolhead often passes right in front of the \
camera, blurred, and hides the plate. part_visible is true only if you can clearly see \
the printed part itself in this picture (not guessed, not hidden behind the toolhead). \
Answer only with JSON: {\"part_visible\": true | false, \"verdict\": \"ok\" | \"failed\" | \"unclear\", \
\"confidence\": 0-1, \"reason\": \"short\"}";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = u32::from(c[0]) << 16 | u32::from(*c.get(1).unwrap_or(&0)) << 8 | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            out.push(if i <= c.len() { char::from(T[(n >> (18 - 6 * i) & 63) as usize]) } else { '=' });
        }
    }
    out
}

fn is(v: &Value, t: &str) -> bool {
    matches!(v, Value::Str(s) if s.iter().copied().eq(t.chars().map(u32::from)))
}

fn set(dict: &mut Value, key: &str, value: Value) {
    if let Value::Dict(entries) = dict {
        let key = py::pystr(key);
        match entries.iter_mut().find(|e| e.0 == key) {
            Some(e) => e.1 = value,
            None => entries.push((key, value)),
        }
    }
}

/// 'ok' is only believed if the model says it could see the part.
pub fn grounded(mut res: Value) -> R<Value> {
    if is(pyv::at(&res, "verdict")?, "ok") && !matches!(pyv::at(&res, "part_visible")?, Value::Bool(true)) {
        let reason = pyv::at(&res, "reason")?;
        let why = if pyv::truthy(reason) { pyv::str_of(reason) } else { py::pystr("no reason") };
        let mut text = py::pystr("part not visible (model said ok: ");
        text.extend(why);
        text.push(u32::from(')'));
        set(&mut res, "verdict", Value::text("unclear"));
        set(&mut res, "raw_verdict", Value::text("ok"));
        set(&mut res, "reason", Value::Str(text));
    }
    Ok(res)
}

/// How far the print is, so an empty plate late in a print counts as a failure.
pub fn context_text(layer: i64, layers: &Value) -> R<String> {
    if layer < CTX_MIN_LAYER {
        return Ok(String::new());
    }
    let zero = Value::int(0);
    let total = match pyv::or(layers, &zero) {
        v @ (Value::Int(_) | Value::Bool(_) | Value::Float(_)) => pyv::int(v)?,
        other => return fail(Kind::Type, format!("%d format: a real number is required, not {}", pyv::type_name(other))),
    };
    Ok(format!(
        " Status from the printer: it is at layer {layer} of {total}, so a solid part that is already tall \
must be standing on the build plate by now. If you can clearly see the plate surface \
and it is empty, or the part is gone, knocked over or moved, answer failed. The nozzle \
printing in thin air with strands is also a failure."
    ))
}

/// What a check that got no answer says.
enum Failed {
    Http(u16),
    Other(String),
}

fn ask(hooks: &Hooks, jpeg: &[u8], key: &str, model: &str, context: &str) -> Result<Value, Failed> {
    let body = format!(
        "{{\"contents\": [{{\"parts\": [{{\"text\": {}}}, {{\"inline_data\": {{\"mime_type\": \"image/jpeg\", \"data\": \"{}\"}}}}]}}], \
         \"generationConfig\": {{\"responseMimeType\": \"application/json\", \"temperature\": 0}}}}",
        json::dumps(&Value::text(&format!("{PROMPT}{context}"))),
        base64(jpeg)
    );
    let url = format!("{}/v1beta/models/{model}:generateContent", hooks.gemini_base);
    let answer = client::open(Request {
        method: "POST",
        url: &url,
        headers: &[("Content-Type", "application/json"), ("X-Goog-Api-Key", key)],
        body: Some(body.as_bytes()),
        timeout: Duration::from_secs(30),
        loopback_only: hooks.loopback_only,
    })
    .and_then(client::Response::read_all)
    .map_err(|e| if e.fault == Fault::Status { Failed::Http(e.code) } else { Failed::Other(e.text) })?;
    let read = || -> R<Value> {
        let data = pyv::loads(&answer)?;
        let item = |v: &Value| -> R<Value> {
            match v {
                Value::List(l) => l.first().cloned().ok_or_else(|| Exc::new(Kind::Other, "list index out of range")),
                Value::Dict(_) => fail(Kind::Key, "0"),
                other => fail(Kind::Type, format!("'{}' object is not subscriptable", pyv::type_name(other))),
            }
        };
        let first = item(pyv::index(&data, "candidates")?)?;
        let Value::List(all) = pyv::index(pyv::index(&first, "content")?, "parts")? else {
            return fail(Kind::Type, "parts is not a list");
        };
        let mut parts = Vec::new();
        for p in all {
            if !pyv::truthy(pyv::at(p, "thought")?) && p.get("text").is_some() {
                parts.push(p);
            }
        }
        let last = parts.last().ok_or_else(|| Exc::new(Kind::Other, "list index out of range"))?;
        let Value::Str(text) = pyv::index(last, "text")? else {
            return fail(Kind::Type, "the JSON object must be str, bytes or bytearray");
        };
        let mut result = json::loads_str(text).map_err(|e| match e {
            json::Error::Invalid(msg) => Exc::new(Kind::Value, msg),
            json::Error::TooDeep => Exc::new(Kind::Recursion, "maximum recursion depth exceeded while decoding a JSON array from a unicode string"),
        })?;
        if let Value::List(_) = result {
            result = item(&result)?;
        }
        let verdict = pyv::at(&result, "verdict")?;
        if !["ok", "failed", "unclear"].iter().any(|v| is(verdict, v)) {
            let mut message = "unexpected answer: ".to_string();
            message.push_str(&crate::url::text(&text[..text.len().min(100)]));
            return fail(Kind::Value, message);
        }
        grounded(result)
    };
    read().map_err(|e| Failed::Other(e.msg))
}

#[derive(Default)]
struct Watch {
    /// The printer's print_mark() at the last check.
    print: Option<u64>,
    n: u64,
    shadow_suspect: bool,
    shadow_recent: VecDeque<(f64, bool)>,
    log: VecDeque<(u64, Value)>,
    entries: u64,
    shadow_day: String,
    shadow_n: i64,
    shadow_last: f64,
    suspect: bool,
    alerted: bool,
    last_sent: Option<Arc<Vec<u8>>>,
    recent: VecDeque<(f64, bool)>,
    unclear: u32,
    blind_alerted: bool,
    errors: u32,
    down_alerted: bool,
    verdict: Option<Value>,
    confidence: Option<f64>,
    reason: Value,
    checked: Option<f64>,
    alert: bool,
    error: Option<String>,
    paused_by_check: bool,
    blind: bool,
    shadow: Option<Value>,
    alert_by: Option<String>,
    down: bool,
}

pub struct Settings {
    pub key: String,
    pub model: String,
    pub autopause: bool,
    pub ntfy_url: String,
    pub every: i64,
    pub fast: i64,
    pub shadow_model: String,
    pub shadow_max: i64,
    pub save_dir: PathBuf,
    pub shadow_every_n: i64,
}

pub struct Spaghetti {
    printer: Arc<Printer>,
    s: Settings,
    watch: Mutex<Watch>,
    hooks: Arc<Hooks>,
    zones: Arc<Zones>,
}

fn push_recent(q: &mut VecDeque<(f64, bool)>, item: (f64, bool)) {
    q.push_back(item);
    while q.len() > WINDOW {
        q.pop_front();
    }
}

impl Watch {
    /// Forget what was seen of the print before.
    fn new_print(&mut self) {
        self.recent.clear();
        self.alerted = false;
        self.unclear = 0;
        self.blind_alerted = false;
        self.errors = 0;
        self.down_alerted = false;
        self.suspect = false;
        self.shadow_suspect = false;
        self.shadow_recent.clear();
        self.n = 0;
        self.verdict = None;
        self.alert = false;
        self.alert_by = None;
        self.blind = false;
        self.paused_by_check = false;
        self.shadow = None;
        self.error = None;
        self.down = false;
    }
}

impl Spaghetti {
    pub fn new(printer: Arc<Printer>, mut s: Settings, hooks: Arc<Hooks>, zones: Arc<Zones>) -> Arc<Spaghetti> {
        s.every = s.every.max(30);
        s.fast = s.fast.max(15);
        s.shadow_every_n = s.shadow_every_n.max(1);
        Arc::new(Spaghetti { printer, s, watch: Mutex::default(), hooks, zones })
    }

    fn now(&self) -> f64 {
        self.hooks.clock.now()
    }

    fn enabled(&self) -> bool {
        !self.s.key.is_empty()
    }

    pub fn state(&self) -> Value {
        let w = lock(&self.watch);
        object([
            ("enabled", Value::Bool(self.enabled())),
            ("verdict", w.verdict.clone().unwrap_or(Value::Null)),
            ("confidence", pyv::opt_float(w.confidence)),
            ("reason", w.reason.clone()),
            ("checked", pyv::opt_float(w.checked)),
            ("alert", Value::Bool(w.alert)),
            ("error", pyv::opt_text(w.error.as_deref())),
            ("paused_by_check", Value::Bool(w.paused_by_check)),
            ("blind", Value::Bool(w.blind)),
            ("shadow", w.shadow.clone().unwrap_or(Value::Null)),
            ("alert_by", pyv::opt_text(w.alert_by.as_deref())),
            ("down", Value::Bool(w.down)),
        ])
    }

    pub fn log(&self) -> Value {
        Value::List(lock(&self.watch).log.iter().map(|e| e.1.clone()).collect())
    }

    pub fn last_sent(&self) -> Option<Arc<Vec<u8>>> {
        lock(&self.watch).last_sent.clone()
    }

    pub fn start(self: &Arc<Self>) {
        if !self.enabled() {
            return;
        }
        let me = self.clone();
        crate::spawn(move || {
            let mut last = 0.0;
            loop {
                me.hooks.clock.pause("spaghetti", 5.0);
                if let Err(e) = me.step(&mut last) {
                    me.failed_check(&e.msg);
                }
            }
        });
    }

    /// One turn of the loop.
    fn step(self: &Arc<Self>, last: &mut f64) -> R<()> {
        let st = self.printer.status()?;
        let state = pyv::index(&st, "state")?;
        let zero = Value::int(0);
        if !is(state, "printing") || pyv::int(pyv::or(pyv::at(&st, "layer")?, &zero))? < MIN_LAYER {
            if is(state, "preparing") {
                // a new print: start fresh
                let mut w = lock(&self.watch);
                w.new_print();
                *last = 0.0;
            }
            return Ok(()); // keep the last verdict visible after a print
        }
        let wait = {
            let w = lock(&self.watch);
            if w.suspect || w.shadow_suspect { self.s.fast } else { self.s.every }
        };
        if self.now() - *last < wait as f64 {
            return Ok(());
        }
        *last = self.now();
        self.check_now()
    }

    /// The job name for a phone alert. None where status() raises: Python then sends no alert, only notes why.
    fn job(&self) -> Option<String> {
        match self.printer.status() {
            Ok(status) => {
                let job = status.get("job").cloned().unwrap_or(Value::Null);
                Some(if pyv::truthy(&job) { pyv::text(&job) } else { "Print".into() })
            }
            Err(e) => {
                lock(&self.watch).error = Some(format!("phone alert failed: {}", e.msg));
                None
            }
        }
    }

    fn alert_phone(&self, title: &str, message: &str) {
        if let Err(e) = push(&self.hooks, &self.s.ntfy_url, title, message, "urgent", "warning") {
            lock(&self.watch).error = Some(format!("phone alert failed: {e}"));
        }
    }

    /// A check got no answer. After DOWN_AFTER in a row, tell the phone once per print.
    fn failed_check(&self, message: &str) {
        let (errors, tell) = {
            let mut w = lock(&self.watch);
            w.errors = w.errors.saturating_add(1);
            let down = w.errors >= DOWN_AFTER;
            w.error = Some(message.to_string());
            w.down = down;
            let tell = down && !w.down_alerted && !self.s.ntfy_url.is_empty();
            w.down_alerted |= tell;
            (w.errors, tell)
        };
        if tell && let Some(job) = self.job() {
            let text = format!("{job}: {errors} checks in a row got no answer ({message}). Nothing is being watched.");
            self.alert_phone("Camera AI is not working", &text);
        }
    }

    fn check_now(self: &Arc<Self>) -> R<()> {
        // a pause that follows from this check goes to the connection it was made on, or not at all
        let connection = self.printer.connection();
        let seen = self.printer.print_mark(); // before the picture: what follows is about this print and no other
        let cam = &self.printer.camera;
        cam.ensure_running();
        let mut frame = None;
        for _ in 0..20 {
            // wait up to ~20 s for a fresh picture
            frame = cam.latest().filter(|(_, age)| *age <= MAX_FRAME_AGE).map(|f| f.0);
            if frame.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        let Some(frame) = frame else {
            self.failed_check("no camera picture");
            return Ok(());
        };
        lock(&self.watch).last_sent = Some(frame.clone());
        let st = self.printer.status()?;
        let zero = Value::int(0);
        let layer = pyv::int(pyv::or(pyv::at(&st, "layer")?, &zero))?;
        let context = context_text(layer, pyv::at(&st, "layers")?)?;
        let was_suspect = {
            let mut w = lock(&self.watch);
            if w.print.is_some_and(|p| p != seen) {
                w.new_print();
            }
            w.print = Some(seen);
            let was = w.suspect || w.shadow_suspect;
            w.shadow_suspect = false; // lasts one cycle unless the second opinion says failed again
            w.n += 1;
            was
        };
        let res = match ask(&self.hooks, &frame, &self.s.key, &self.s.model, &context) {
            Ok(r) => r,
            Err(Failed::Http(code)) => {
                self.failed_check(&format!("Gemini HTTP {code}")); // 429 = free-tier limit; just try later
                return Ok(());
            }
            Err(Failed::Other(message)) => {
                self.failed_check(&message);
                return Ok(());
            }
        };
        lock(&self.watch).errors = 0;
        if self.printer.print_mark() != seen {
            return Ok(()); // the next check looks at the new print
        }
        self.record((connection, seen), &frame, &res, &context, layer, was_suspect)?;
        let zero = Value::Float(0.0);
        let confidence = pyv::float(pyv::or(pyv::at(&res, "confidence")?, &zero))?;
        let verdict = pyv::index(&res, "verdict")?;
        let failed = is(verdict, "failed") && confidence >= 0.6;
        let now = self.now();
        let (alert, blind_tell) = {
            let mut w = lock(&self.watch);
            push_recent(&mut w.recent, (now, failed));
            let strikes = self.count(&w.recent);
            let alert = strikes >= STRIKES;
            w.suspect = strikes >= 1 && !alert; // look again soon, until the last answers are clean
            if !is(verdict, "unclear") {
                w.unclear = 0;
            } else if layer >= BLIND_MIN_LAYER {
                w.unclear = w.unclear.saturating_add(1);
            }
            let tell = w.unclear >= BLIND_AFTER && !w.blind_alerted && !self.s.ntfy_url.is_empty();
            w.blind_alerted |= tell;
            (alert, tell.then_some(w.unclear))
        };
        let reason = pyv::at(&res, "reason")?.clone();
        if let Some(unclear) = blind_tell {
            let why = if pyv::truthy(&reason) { pyv::text(&reason) } else { "no reason".into() };
            if let Some(job) = self.job() {
                let text = format!("{job}: {unclear} checks in a row were unclear ({why}). Nothing is being watched.");
                self.alert_phone("Camera AI cannot see the print", &text);
            }
        }
        {
            let mut w = lock(&self.watch);
            w.verdict = Some(verdict.clone());
            w.confidence = Some(confidence);
            w.reason = reason.clone();
            w.checked = Some(self.now());
            w.blind = w.unclear >= BLIND_AFTER;
            w.error = None;
            w.down = false;
        }
        if alert {
            self.fire((connection, seen), &reason, "main");
        }
        Ok(())
    }

    /// Failed answers among the recent ones that are not too old.
    fn count(&self, recent: &VecDeque<(f64, bool)>) -> usize {
        let now = self.now();
        recent.iter().filter(|(t, failed)| *failed && now - t <= WINDOW_SECONDS).count()
    }

    /// Failure confirmed. As in Python, a pause that is still on its way does not stop a second one from another
    /// thread.
    fn fire(&self, (connection, seen): (u64, u64), reason: &Value, who: &str) {
        let tell = {
            let mut w = lock(&self.watch);
            if !w.alert {
                w.alert = true;
                w.alert_by = Some(who.to_string()); // the first source stays on the card
            }
            w.suspect = false;
            let tell = !w.alerted && !self.s.ntfy_url.is_empty();
            w.alerted |= tell;
            tell
        };
        if tell && let Some(job) = self.job() {
            let why = if pyv::truthy(reason) { pyv::text(reason) } else { "looks failed".into() };
            let text = format!("{job}: {why} ({who})");
            self.alert_phone("Possible print failure", &text);
        }
        let pause = self.s.autopause && !lock(&self.watch).paused_by_check;
        if pause {
            match self.printer.pause_print(connection, seen) {
                Ok(true) => lock(&self.watch).paused_by_check = true,
                Ok(false) => {} // another print by now: judged from its own pictures
                Err(e) => {
                    let mut w = lock(&self.watch);
                    w.error = Some(format!("pause failed: {e}"));
                    w.suspect = true; // the print still runs: check again after the short interval
                }
            }
        }
    }

    // ---- picture archive and second opinion (never raises an alert) ----

    fn record(self: &Arc<Self>, checked: (u64, u64), frame: &Arc<Vec<u8>>, res: &Value, context: &str, layer: i64, was_suspect: bool) -> R<()> {
        let ts = self.now();
        let t = self.zones.local(ts);
        let name = format!("{:04}{:02}{:02}-{:02}{:02}{:02}.jpg", t.y, t.mo, t.d, t.h, t.mi, t.s);
        let get = |k: &str| res.get(k).cloned().unwrap_or(Value::Null);
        let entry = object([
            ("t", Value::Float(ts)),
            ("frame", Value::text(&name)),
            (
                "main",
                object([
                    ("model", Value::text(&self.s.model)),
                    ("verdict", get("verdict")),
                    ("confidence", get("confidence")),
                    ("reason", get("reason")),
                    ("part_visible", get("part_visible")),
                ]),
            ),
        ]);
        let id = {
            let mut w = lock(&self.watch);
            w.entries += 1;
            let id = w.entries;
            w.log.push_back((id, entry.clone()));
            while w.log.len() > 100 {
                w.log.pop_front();
            }
            id
        };
        let save = || -> std::io::Result<()> {
            std::fs::create_dir_all(&self.s.save_dir)?;
            std::fs::write(self.s.save_dir.join(&name), &**frame)?;
            let mut pictures: Vec<_> = std::fs::read_dir(&self.s.save_dir)?
                .filter_map(|e| Some(e.ok()?.file_name()))
                .filter(|n| n.as_encoded_bytes().ends_with(b".jpg"))
                .collect();
            pictures.sort();
            let old = pictures.len().saturating_sub(300);
            for n in &pictures[..old] {
                std::fs::remove_file(self.s.save_dir.join(n))?;
            }
            Ok(())
        };
        let _ = save();
        let verdict = pyv::index(res, "verdict")?;
        let doubtful = is(verdict, "failed") || (is(verdict, "unclear") && layer >= BLIND_MIN_LAYER);
        let wanted = lock(&self.watch).n.is_multiple_of(self.s.shadow_every_n as u64) || doubtful || was_suspect;
        if self.shadow_allowed(wanted) {
            let me = self.clone();
            let (frame, context) = (frame.clone(), context.to_string());
            crate::spawn(move || {
                let _ = me.shadow(checked, &frame, id, entry, &context);
            });
        } else {
            self.write_line(&entry);
        }
        Ok(())
    }

    fn shadow_allowed(&self, wanted: bool) -> bool {
        if self.s.shadow_model.is_empty() || !wanted {
            return false;
        }
        let day = self.zones.local(self.now()).date();
        let now = self.now();
        let mut w = lock(&self.watch);
        if day != w.shadow_day {
            (w.shadow_day, w.shadow_n) = (day, 0);
        }
        if w.shadow_n >= self.s.shadow_max || now - w.shadow_last < SHADOW_GAP {
            return false;
        }
        w.shadow_n += 1;
        w.shadow_last = now;
        true
    }

    fn shadow(&self, checked: (u64, u64), frame: &[u8], id: u64, mut entry: Value, context: &str) -> R<()> {
        let model = Value::text(&self.s.shadow_model);
        let answer = ask(&self.hooks, frame, &self.s.key, &self.s.shadow_model, context);
        let (opinion, result) = match answer {
            Ok(r) => {
                let get = |k: &str| r.get(k).cloned().unwrap_or(Value::Null);
                let sh = object([
                    ("model", model),
                    ("verdict", get("verdict")),
                    ("confidence", get("confidence")),
                    ("reason", get("reason")),
                    ("part_visible", get("part_visible")),
                ]);
                (sh, Some(r))
            }
            Err(Failed::Http(code)) => (object([("model", model), ("error", Value::text(&format!("HTTP {code}")))]), None),
            Err(Failed::Other(e)) => {
                let short: PyStr = py::pystr(&e).into_iter().take(80).collect();
                (object([("model", model), ("error", Value::Str(short))]), None)
            }
        };
        set(&mut entry, "shadow", opinion.clone());
        let moved_on = self.printer.print_mark() != checked.1;
        {
            let mut w = lock(&self.watch);
            if let Some(e) = w.log.iter_mut().find(|e| e.0 == id) {
                e.1 = entry.clone();
            }
            if !moved_on {
                w.shadow = Some(opinion);
            }
        }
        self.write_line(&entry);
        if moved_on {
            return Ok(());
        }
        let Some(r) = result else { return Ok(()) };
        let zero = Value::Float(0.0);
        let confidence = pyv::float(pyv::or(pyv::at(&r, "confidence")?, &zero))?;
        let failed_word = is(pyv::index(&r, "verdict")?, "failed");
        let second = failed_word && confidence >= 0.6;
        let now = self.now();
        {
            let mut w = lock(&self.watch);
            push_recent(&mut w.shadow_recent, (now, second));
            if failed_word {
                w.shadow_suspect = true; // look again soon, with both models
            }
        }
        let main = pyv::index(&entry, "main")?;
        let main_failed = is(pyv::index(main, "verdict")?, "failed") && pyv::float(pyv::or(pyv::at(main, "confidence")?, &zero))? >= 0.6;
        let reason = pyv::at(&r, "reason")?;
        if second && main_failed {
            self.fire(checked, reason, "both models");
        } else if self.count(&lock(&self.watch).shadow_recent.clone()) >= STRIKES {
            self.fire(checked, reason, "second opinion");
        }
        Ok(())
    }

    fn write_line(&self, entry: &Value) {
        let file = std::fs::OpenOptions::new().append(true).create(true).open(self.s.save_dir.join("log.jsonl"));
        if let Ok(mut f) = file {
            let _ = f.write_all(format!("{}\n", json::dumps(entry)).as_bytes());
        }
    }

    /// A saved picture by name (YYYYMMDD-HHMMSS.jpg).
    pub fn frame_bytes(&self, name: &str) -> Option<Vec<u8>> {
        std::fs::read(self.s.save_dir.join(name)).ok()
    }
}
