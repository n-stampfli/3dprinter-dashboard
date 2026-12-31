//! The two cameras: printers/bambu_camera.py (TLS, port 6000) and printers/esp32_camera.py (the ESP32-CAM above
//! the plate, MJPEG stream and light ring). A stream only runs while somebody is looking.

use crate::exc::{Kind, R, fail};
use crate::client::{self, Lines, Request};
use crate::config::Hooks;
use crate::json::{self, Value, object};
use crate::net;
use crate::printer::Printer;
use crate::py;
use crate::pyv;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

const IDLE_STOP: f64 = 20.0;
const STATUS_EVERY: f64 = 15.0;
const MAX_FRAME: usize = 5 * 1024 * 1024;
pub const MODES: [&str; 3] = ["auto", "on", "off"];

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub type Frame = Arc<Vec<u8>>;

#[derive(Default)]
struct Pictures {
    frame: Option<Frame>,
    ts: f64,
    last_request: f64,
    running: bool,
    error: Option<String>,
}

#[derive(Default)]
struct Shared {
    pictures: Mutex<Pictures>,
    newer: Condvar,
}

impl Shared {
    fn put(&self, data: Vec<u8>, now: f64) {
        let mut p = lock(&self.pictures);
        p.frame = Some(Arc::new(data));
        p.ts = now;
        drop(p);
        self.newer.notify_all();
    }

    fn latest(&self, now: f64) -> Option<(Frame, f64)> {
        let p = lock(&self.pictures);
        p.frame.clone().map(|f| (f, now - p.ts))
    }

    fn idle(&self, now: f64) -> bool {
        now - lock(&self.pictures).last_request > IDLE_STOP
    }

    /// ensure_running(): notes the request and starts the thread if none runs.
    fn ensure(self: &Arc<Self>, now: f64, run: impl FnOnce(Arc<Self>) + Send + 'static) {
        let mut p = lock(&self.pictures);
        p.last_request = now;
        if !p.running {
            p.running = true;
            let me = self.clone();
            crate::spawn(move || run(me));
        }
    }

    /// The end of a stream thread. False if somebody asked meanwhile: keep going.
    fn stop(&self, now: f64) -> bool {
        let mut p = lock(&self.pictures);
        if now - p.last_request <= IDLE_STOP {
            return false;
        }
        p.frame = None; // do not show a stale picture next time
        p.running = false;
        true
    }
}

pub struct Camera {
    ip: String,
    code: String,
    hooks: Arc<Hooks>,
    shared: Arc<Shared>,
}

impl Camera {
    pub fn new(ip: &str, code: &str, hooks: Arc<Hooks>) -> Arc<Camera> {
        Arc::new(Camera { ip: ip.into(), code: code.into(), hooks, shared: Arc::default() })
    }

    fn now(&self) -> f64 {
        self.hooks.clock.now()
    }

    pub fn ensure_running(self: &Arc<Self>) {
        let me = self.clone();
        self.shared.ensure(self.now(), move |shared| {
            loop {
                while !shared.idle(me.now()) {
                    match me.stream_once() {
                        Ok(()) => lock(&shared.pictures).error = None,
                        Err(e) => {
                            lock(&shared.pictures).error = Some(e);
                            std::thread::sleep(Duration::from_secs(3));
                        }
                    }
                }
                if shared.stop(me.now()) {
                    break;
                }
            }
        });
    }

    /// (jpeg, age in seconds)
    pub fn latest(&self) -> Option<(Frame, f64)> {
        self.shared.latest(self.now())
    }

    pub fn error(&self) -> Option<String> {
        lock(&self.shared.pictures).error.clone()
    }

    fn stream_once(&self) -> Result<(), String> {
        let io = |e: std::io::Error| net::io_text(&e);
        let mut auth = Vec::with_capacity(80);
        for word in [0x40u32, 0x3000, 0, 0] {
            auth.extend_from_slice(&word.to_le_bytes());
        }
        for field in ["bblp", &self.code] {
            let mut bytes = field.as_bytes().to_vec();
            bytes.resize(bytes.len().max(32), 0);
            auth.extend_from_slice(&bytes);
        }
        let stream = net::connect(&self.ip, self.hooks.camera_port, Duration::from_secs(10), self.hooks.loopback_only).map_err(io)?;
        let mut tls = net::tls_connect(stream, &self.ip, net::printer_tls()).map_err(io)?;
        tls.sock.set_read_timeout(Some(Duration::from_secs(5))).map_err(io)?;
        tls.write_all(&auth).and_then(|()| tls.flush()).map_err(io)?;
        let mut read = |buf: &mut [u8]| {
            tls.read_exact(buf).map_err(|e| match e.kind() {
                std::io::ErrorKind::UnexpectedEof => "camera closed the connection".to_string(),
                _ => net::io_text(&e),
            })
        };
        while !self.shared.idle(self.now()) {
            let mut head = [0u8; 16];
            read(&mut head)?;
            let size = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
            if size == 0 || size > MAX_FRAME {
                return Err("bad frame size".into());
            }
            let mut data = vec![0u8; size];
            read(&mut data)?;
            if data.starts_with(b"\xff\xd8") && data.ends_with(b"\xff\xd9") {
                self.shared.put(data, self.now());
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Light {
    /// The last /status answer from the camera.
    status: Option<Value>,
    status_ts: f64,
    status_error: Option<String>,
    light_error: Option<String>,
    stream_error: Option<String>,
    mode: &'static str,
}

pub struct Esp32 {
    base: String,
    stream_url: String,
    printer: Arc<Printer>,
    mode_file: PathBuf,
    hooks: Arc<Hooks>,
    shared: Arc<Shared>,
    light: Mutex<Light>,
}

/// urlparse(base): (scheme or "http", hostname as urllib gives it: lower case, no brackets, or "None").
fn scheme_host(base: &str) -> (String, String) {
    let (scheme, rest) = base.split_once("://").map_or(("", base.strip_prefix("//").unwrap_or("")), |(s, r)| (s, r));
    let netloc = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = netloc.rsplit('@').next().unwrap_or("");
    let host = match host_port.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => host_port.split(':').next().unwrap_or(""),
    };
    let scheme = if scheme.is_empty() { "http".into() } else { scheme.to_ascii_lowercase() };
    (scheme, if host.is_empty() { "None".into() } else { host.to_lowercase() })
}

impl Esp32 {
    pub fn new(base_url: &str, printer: Arc<Printer>, data: &std::path::Path, hooks: Arc<Hooks>) -> Arc<Esp32> {
        let base = base_url.trim_end_matches('/').to_string();
        let (scheme, host) = scheme_host(&base);
        let stream_url = format!("{scheme}://{host}:{}/stream", hooks.stream_port);
        let mode_file = data.join("camera2.json");
        let mode = std::fs::read(&mode_file)
            .ok()
            .and_then(|b| json::loads(&b).ok())
            .and_then(|v| v.get("mode").and_then(|m| MODES.into_iter().find(|n| pyv::eq(m, &Value::text(n)))))
            .unwrap_or("auto");
        Arc::new(Esp32 { base, stream_url, printer, mode_file, hooks, shared: Arc::default(), light: Mutex::new(Light { mode, ..Light::default() }) })
    }

    fn now(&self) -> f64 {
        self.hooks.clock.now()
    }

    // ---------- light ----------

    /// Err: not one of the three modes, or (the mode is then already saved) an unreadable printer report.
    pub fn set_mode(&self, mode: &Value) -> R<()> {
        let Some(mode) = MODES.into_iter().find(|m| pyv::eq(mode, &Value::text(m))) else {
            return fail(Kind::Value, "mode must be auto, on or off");
        };
        lock(&self.light).mode = mode;
        let _ = std::fs::write(&self.mode_file, json::dumps(&object([("mode", Value::text(mode))])));
        self.apply_light() // react at once, not at the next status read
    }

    pub fn wanted_light(&self) -> R<bool> {
        let mode = lock(&self.light).mode;
        if mode != "auto" {
            return Ok(mode == "on");
        }
        let st = self.printer.read_status()?;
        let online = st.get("online").is_some_and(pyv::truthy);
        Ok(online && ["printing", "paused", "preparing", "finishing"].iter().any(|s| st.get("state").is_some_and(|v| pyv::eq(v, &Value::text(s)))))
    }

    fn get(&self, path: &str, timeout: u64) -> Result<client::Response, client::Error> {
        client::open(Request {
            method: "GET",
            url: &format!("{}{path}", self.base),
            headers: &[],
            body: None,
            timeout: Duration::from_secs(timeout),
            loopback_only: self.hooks.loopback_only,
        })
    }

    /// The answer as an object (or something empty); anything else would crash Python later on.
    fn get_object(&self, path: &str) -> Result<Value, String> {
        let body = self.get(path, 6).and_then(client::Response::read_all).map_err(|e| e.text)?;
        let value = pyv::loads(&body).map_err(|e| e.msg)?;
        match value {
            Value::Dict(_) => Ok(value),
            other if !pyv::truthy(&other) => Ok(other),
            _ => Err("the camera's answer is not a JSON object".into()),
        }
    }

    fn read_status(&self) {
        let answer = self.get_object("/status");
        let now = self.now();
        let mut light = lock(&self.light);
        match answer {
            Ok(v) => {
                light.status = (!matches!(v, Value::Null)).then_some(v);
                light.status_ts = now;
                light.status_error = None;
            }
            Err(e) => light.status_error = Some(e),
        }
    }

    fn apply_light(&self) -> R<()> {
        let want = self.wanted_light()?;
        {
            let now = self.now();
            let mut light = lock(&self.light);
            let fresh = light.status.as_ref().is_some_and(pyv::truthy) && now - light.status_ts < STATUS_EVERY * 3.0;
            let have = light.status.as_ref().and_then(|s| s.get("light"));
            if fresh && pyv::eq(have.unwrap_or(&pyv::NONE), &Value::Bool(want)) {
                light.light_error = None;
                return Ok(());
            }
        }
        let answer = self.get_object(&format!("/light?on={}&level=100", u8::from(want)));
        let now = self.now();
        let mut light = lock(&self.light);
        match answer {
            Ok(v) => {
                light.status = (!matches!(v, Value::Null)).then_some(v);
                light.status_ts = now;
                light.status_error = None;
                light.light_error = None;
            }
            Err(e) => light.light_error = Some(e),
        }
        Ok(())
    }

    pub fn start(self: &Arc<Self>) {
        let me = self.clone();
        crate::spawn(move || {
            loop {
                me.read_status();
                if lock(&me.light).status_error.is_none() {
                    // Python's thread ends here on a report it cannot read; this one tries again next time
                    let _ = me.apply_light();
                }
                me.hooks.clock.pause("cam2", STATUS_EVERY);
            }
        });
    }

    pub fn light_error(&self) -> Option<String> {
        lock(&self.light).light_error.clone()
    }

    /// For /api/status. online = the last /status read worked (and is under 45 s old).
    pub fn state(&self) -> Value {
        let now = self.now();
        let (age, streaming) = {
            let p = lock(&self.shared.pictures);
            (p.frame.as_ref().map(|_| now - p.ts), p.running)
        };
        let wanted = self.wanted_light().unwrap_or(false);
        let l = lock(&self.light);
        let online = l.status.is_some() && l.status_error.is_none() && now - l.status_ts < STATUS_EVERY * 3.0;
        let field = |k: &str| l.status.as_ref().and_then(|s| s.get(k)).cloned().unwrap_or(Value::Null);
        let error = if online { None } else { Some(l.status_error.clone().filter(|e| !e.is_empty()).unwrap_or_else(|| "no answer yet".into())) };
        object([
            ("online", Value::Bool(online)),
            ("error", pyv::opt_text(error.as_deref())),
            ("rssi", if online { field("rssi") } else { Value::Null }),
            ("light", if online { field("light") } else { Value::Null }),
            ("light_mode", Value::text(l.mode)),
            ("light_wanted", Value::Bool(wanted)),
            ("light_error", pyv::opt_text(l.light_error.as_deref())),
            ("streaming", Value::Bool(streaming)),
            ("frame_age", pyv::opt_float(age.map(|a| py::round_n(a, 1)))),
            ("stream_error", pyv::opt_text(l.stream_error.as_deref())),
            ("size", field("size")),
        ])
    }

    // ---------- pictures ----------

    pub fn ensure_running(self: &Arc<Self>) {
        let me = self.clone();
        self.shared.ensure(self.now(), move |shared| {
            let mut backoff = 2;
            loop {
                while !shared.idle(me.now()) {
                    match me.stream_once() {
                        Ok(()) => {
                            lock(&me.light).stream_error = None;
                            backoff = 2;
                        }
                        Err(e) => {
                            lock(&me.light).stream_error = Some(e);
                            std::thread::sleep(Duration::from_secs(backoff));
                            backoff = (backoff * 2).min(30);
                        }
                    }
                }
                if shared.stop(me.now()) {
                    break;
                }
            }
        });
    }

    pub fn latest(&self) -> Option<(Frame, f64)> {
        self.shared.latest(self.now())
    }

    /// Waits for a frame newer than ts.
    pub fn wait_newer(&self, ts: f64, timeout: Duration) -> Option<(Frame, f64)> {
        let mut p = lock(&self.shared.pictures);
        if p.ts <= ts {
            p = self.shared.newer.wait_timeout(p, timeout).unwrap_or_else(std::sync::PoisonError::into_inner).0;
        }
        p.frame.clone().filter(|_| p.ts > ts).map(|f| (f, p.ts))
    }

    /// One fresh picture straight from the camera.
    pub fn capture(&self) -> Result<Vec<u8>, String> {
        self.get("/capture", 12).and_then(client::Response::read_all).map_err(|e| e.text)
    }

    fn stream_once(&self) -> Result<(), String> {
        let answer = client::open(Request {
            method: "GET",
            url: &self.stream_url,
            headers: &[],
            body: None,
            timeout: Duration::from_secs(10),
            loopback_only: self.hooks.loopback_only,
        })
        .map_err(|e| e.text)?;
        let mut lines = Lines::new(answer.body);
        let io = |e: std::io::Error| net::io_text(&e);
        let closed = || "camera closed the stream".to_string();
        while !self.shared.idle(self.now()) {
            let line = lines.readline(200).map_err(io)?;
            if line.is_empty() {
                return Err(closed());
            }
            if !line.starts_with(b"--") {
                continue;
            }
            let mut size: Option<i64> = None;
            for _ in 0..1000 {
                // part headers up to the blank line
                let h = lines.readline(200).map_err(io)?;
                if h.is_empty() {
                    return Err(closed());
                }
                if h == b"\r\n" || h == b"\n" {
                    break;
                }
                let h: Vec<u32> = h.iter().map(|&b| u32::from(b)).collect();
                let colon = h.iter().position(|&c| c == 58).unwrap_or(h.len());
                if py::lower(py::strip(&h[..colon])) == py::pystr("content-length") {
                    let value = h.get(colon + 1..).unwrap_or(&[]);
                    size = Some(py::int(py::strip(value)).ok_or("invalid literal for int() with base 10")?);
                }
            }
            let size = size.and_then(|n| usize::try_from(n).ok()).filter(|&n| n > 0 && n <= MAX_FRAME).ok_or("bad frame size")?;
            let data = lines.read(size).map_err(io)?;
            if data.len() == size && data.starts_with(b"\xff\xd8") {
                self.shared.put(data, self.now());
            }
        }
        Ok(())
    }
}
