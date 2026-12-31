//! The finished program: the system clock, the devices' own ports, the real services. No switch changes these.

use printer_dashboard::config::Hooks;
use printer_dashboard::start::{Options, return_memory, run};
use std::path::PathBuf;

/// The dashboard's folder, holding web/ and design/: DASH_APP, else the first folder above the program that
/// has web/index.html, else the current folder.
fn app_folder() -> PathBuf {
    if let Some(dir) = std::env::var_os("DASH_APP") {
        return dir.into();
    }
    let program = std::env::current_exe().ok();
    let above = program.as_ref().into_iter().flat_map(|p| p.ancestors().skip(1));
    let found = above.into_iter().find(|d| d.join("web/index.html").is_file()).map(PathBuf::from);
    found.unwrap_or_else(|| PathBuf::from("."))
}

fn main() {
    return_memory();
    let app = app_folder();
    let settings = app.join(".env");
    let options = Options { app, settings, args: std::env::args().skip(1).collect() };
    if let Err(e) = run(options, Hooks::real()) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
