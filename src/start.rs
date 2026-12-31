//! What server.py does when it starts: settings, the parts, the background loops and the listeners.

use crate::app::{App, Parts};
use crate::camera::Esp32;
use crate::clock::Zones;
use crate::config::{Env, Hooks};
use crate::db::{History, Store};
use crate::http::{Exchange, serve_tcp, serve_unix};
use crate::pill::PillPush;
use crate::printer::Printer;
use crate::slicer::Slicer;
use crate::sockets::{Agent, bind_agent};
use crate::spaghetti::Spaghetti;
use crate::watch::{Notifier, RoomSensor};
use std::net::TcpListener;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

/// Where the files are and what the command line said.
pub struct Options {
    /// The dashboard's folder (web/, design/): read only.
    pub app: PathBuf,
    /// The settings file.
    pub settings: PathBuf,
    /// sys.argv[1:]
    pub args: Vec<String>,
}

fn explain<T, E: std::fmt::Display>(what: &str, r: Result<T, E>) -> Result<T, String> {
    r.map_err(|e| format!("{what}: {e}"))
}

/// glibc keeps what a thread has freed for that thread, so files read one after another, each on its own
/// connection's thread, would add up. Above this size every block goes back to the system when it is freed.
pub const MMAP_THRESHOLD: &str = "MALLOC_MMAP_THRESHOLD_";

/// First thing in main: glibc reads the setting when a program starts, so the program starts itself once more.
pub fn return_memory() {
    if std::env::var_os(MMAP_THRESHOLD).is_some() {
        return;
    }
    let mut args = std::env::args_os();
    let name = args.next().unwrap_or_default();
    let failed = match std::env::current_exe() {
        Ok(program) => Command::new(program).arg0(name).args(args).env(MMAP_THRESHOLD, "131072").exec(),
        Err(e) => e,
    };
    eprintln!("the memory setting could not be applied, the server runs without it: {failed}");
}

pub fn run(options: Options, hooks: Hooks) -> Result<(), String> {
    let hooks = Arc::new(hooks);
    let zones = Arc::new(Zones::new());
    let data = std::env::var_os("DASH_DATA").map_or_else(|| options.app.clone(), PathBuf::from);
    let mut port: u16 = 8770;
    let mut db = data.join("history.db");
    for a in &options.args {
        if let Some(v) = a.strip_prefix("--port=") {
            let number = crate::py::int(&crate::py::pystr(v)).and_then(|n| u16::try_from(n).ok());
            port = number.ok_or("--port= needs a port number")?;
        } else if let Some(v) = a.strip_prefix("--db=") {
            db = PathBuf::from(v);
        }
    }
    let sql = |e: crate::exc::Exc| e.msg;
    let history = Arc::new(explain("database", History::new(&db, hooks.clone()).map_err(sql))?);
    let store = Arc::new(explain("database", Store::new(&db, &data.join("archive"), hooks.clone()).map_err(sql))?);

    let env = Env::load(&options.settings)?;
    let server_mode = std::env::var("DASH_SERVER").is_ok_and(|v| v == "1");
    let token = env.get("DASH_TOKEN").to_string();
    if server_mode && !token.is_empty() && token.chars().count() < 16 {
        return Err("DASH_TOKEN must be 16+ chars (or leave it out: no login, VPN only)".into());
    }
    let ip = env.need("PRINTER_IP")?;
    let serial = env.need("PRINTER_SERIAL")?;
    let code = env.need("PRINTER_ACCESS_CODE")?;
    let printer = Printer::new("A1 mini", ip, serial, code, hooks.clone());
    let observed = printer.clone();
    let _ = hooks.sending.set(Box::new(move || observed.sending()));

    let spaghetti_settings = crate::spaghetti::Settings {
        key: env.get("GEMINI_API_KEY").into(),
        model: env.get_or("GEMINI_MODEL", "gemini-3.5-flash-lite").into(),
        autopause: env.get("SPAGHETTI_AUTOPAUSE") == "1",
        ntfy_url: env.get("NTFY_URL").into(),
        every: env.int("SPAGHETTI_EVERY", 240)?,
        fast: env.int("SPAGHETTI_FAST", 30)?,
        shadow_model: env.get("GEMINI_MODEL2").into(),
        shadow_max: env.int("SHADOW_MAX", 18)?,
        save_dir: data.join("spaghetti"),
        shadow_every_n: env.int("SHADOW_EVERY_N", 5)?,
    };
    let spaghetti = Spaghetti::new(printer.clone(), spaghetti_settings, hooks.clone(), zones.clone());
    let extra = env.get("EXTRA_CAMERA_URL");
    let camera2 = (!extra.is_empty()).then(|| Esp32::new(extra, printer.clone(), &data, hooks.clone()));
    let room = if env.get("ROOM_SENSOR_URL").is_empty() {
        None
    } else {
        let alerts = server_mode && env.get_or("ROOM_ALERTS", "1") != "0";
        let ntfy = if alerts { env.get("NTFY_URL") } else { "" };
        let damp = env.float("ROOM_HUMIDITY_ALERT", 60.0)?;
        let offset = env.float("ROOM_TEMP_OFFSET", 0.0)?;
        let sensor = RoomSensor::new(env.get("ROOM_SENSOR_URL"), &db, ntfy, damp, offset, hooks.clone(), zones.clone());
        Some(explain("room sensor", sensor.map_err(sql))?)
    };
    let queue = store.clone();
    let after_finish = Box::new(move || -> crate::exc::R<String> {
        let mut bits = Vec::new();
        if let crate::json::Value::List(q) = queue.queue()?
            && let Some(first) = q.first()
        {
            let name = crate::pyv::index(first, "name")?;
            bits.push(format!("Next in queue: {}", crate::pyv::text(name)));
        }
        let due = queue.due()?;
        if !due.is_empty() {
            bits.push(format!("Maintenance due: {}", due.iter().map(crate::pyv::text).collect::<Vec<_>>().join(", ")));
        }
        Ok(bits.join("\n"))
    });
    let notifier = Arc::new(Notifier::new(server_mode, env.get("NTFY_URL"), after_finish, hooks.clone()));
    let pill_settings = crate::pill::Settings {
        key: env.get("PILL_PUSH_KEY").into(),
        start_target: env.get("PILL_PUSH_START_TARGET").into(),
        template: env.get("PILL_PUSH_TEMPLATE").into(),
        every: env.int("PILL_PUSH_EVERY", 300)?,
        max_day: env.int("PILL_PUSH_MAX_DAY", 800)?,
    };
    let pill_push = PillPush::new(printer.clone(), spaghetti.clone(), pill_settings, &data, hooks.clone(), zones.clone());
    let uploads = data.join("uploads");
    explain("uploads folder", std::fs::create_dir_all(&uploads))?;

    let app = Arc::new(App::assemble(Parts {
        hooks: hooks.clone(),
        zones,
        here: options.app,
        uploads,
        env,
        server_mode,
        token,
        printer,
        spaghetti,
        camera2,
        room,
        notifier,
        pill_push,
        history,
        store,
        slicer: Slicer::from_env(hooks.slice_timeout),
    }));

    app.printer.start();
    watch(&app, "notifier", |app, st| app.notifier.check(st));
    watch(&app, "history", |app, st| app.history.check(st));
    app.spaghetti.start();
    if let Some(camera) = &app.camera2 {
        camera.start();
    }
    if let Some(room) = &app.room {
        room.start();
    }
    let pill_token = app.env.get("PILL_TOKEN").to_string();
    if pill_token.chars().count() >= 16 {
        let number = u16::try_from(app.env.int("PILL_PORT", 8772)?).map_err(|_| "PILL_PORT is not a port number")?;
        let host = if hooks.loopback_only { "127.0.0.1" } else { "0.0.0.0" };
        let listener = explain("pill port", TcpListener::bind((host, number)))?;
        let (app, clock) = (app.clone(), hooks.clock.clone());
        let handler = Arc::new(move |x: &mut Exchange| crate::sockets::pill(&app, &pill_token, x));
        crate::spawn(move || serve_tcp(listener, clock, &["GET"], handler));
    }
    let from_environment = std::env::var("AGENT_SOCKET").ok().filter(|p| !p.is_empty());
    let socket = from_environment.unwrap_or_else(|| app.env.get("AGENT_SOCKET").to_string());
    if !socket.is_empty() {
        let listener = explain("agent socket", bind_agent(socket.as_ref()))?;
        let agent = Agent::new(app.clone(), &data);
        let clock = hooks.clock.clone();
        let handler = Arc::new(move |x: &mut Exchange| agent.handle(x));
        crate::spawn(move || serve_unix(listener, clock, &["GET", "POST"], handler));
    }
    app.pill_push.start();

    let host = if app.server_mode && !hooks.loopback_only { "0.0.0.0" } else { "127.0.0.1" };
    let listener = explain("port", TcpListener::bind((host, port)))?;
    let handler = Arc::new(move |x: &mut Exchange| if x.method == "GET" { app.get(x) } else { app.post(x) });
    serve_tcp(listener, hooks.clock.clone(), &["GET", "POST"], handler);
    Ok(())
}

/// The loop of notifier.py and history.py: every 3 s, a failing check is skipped.
fn watch(app: &Arc<App>, name: &'static str, check: fn(&App, &crate::json::Value) -> crate::exc::R<()>) {
    let app = app.clone();
    crate::spawn(move || {
        loop {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if let Ok(st) = app.printer.status() {
                    let _ = check(&app, &st);
                }
            }));
            app.hooks.clock.pause(name, 3.0);
        }
    });
}
