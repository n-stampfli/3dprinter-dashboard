//! Settings (the k=v file, as find_serial.load_env reads it) and the few things only test programs may change.

use crate::clock::Clock;
use crate::json::Value;
use crate::py;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// A printer that is only pretended, for the HTTP and socket tests.
pub trait Stub: Send + Sync {
    /// The merged report and "online" to show instead of the real ones, read on every status().
    fn state(&self) -> Option<(Vec<(py::PyStr, Value)>, bool)>;
    fn upload(&self, remote_name: &str);
    fn start_print(&self, remote_name: &str, plate_gcode: &str, options: &crate::printer::Options);
}

/// What the finished program has fixed and the test programs set: the clock, the ports towards the devices and
/// the two internet services.
pub struct Hooks {
    pub clock: Arc<dyn Clock>,
    pub mqtt_port: u16,
    pub ftps_port: u16,
    pub camera_port: u16,
    /// The ESP32 camera's stream port.
    pub stream_port: u16,
    pub gemini_base: String,
    pub push_base: String,
    /// Test programs: refuse every address that is not loopback.
    pub loopback_only: bool,
    pub slice_timeout: Duration,
    /// Test programs only: no printer is contacted at all.
    pub stub: Option<Arc<dyn Stub>>,
    /// Set at the start: true while the send lock is taken. Read only, for the test server.
    pub sending: Arc<std::sync::OnceLock<Box<dyn Fn() -> bool + Send + Sync>>>,
}

impl Hooks {
    pub fn real() -> Self {
        Hooks {
            clock: Arc::new(crate::clock::SystemClock),
            mqtt_port: 8883,
            ftps_port: 990,
            camera_port: 6000,
            stream_port: 81,
            gemini_base: "https://generativelanguage.googleapis.com".into(),
            push_base: "https://push.scripting.fun/v1/remote-updates".into(),
            loopback_only: false,
            slice_timeout: Duration::from_secs(300),
            stub: None,
            sending: Arc::default(),
        }
    }
}

#[derive(Default, Clone)]
pub struct Env(pub HashMap<String, String>);

fn strip(s: &str) -> &str {
    s.trim_matches(|c: char| py::is_space(c.into()))
}

impl Env {
    /// load_env: UTF-8 text, universal newlines, k=v lines, "#" comments.
    pub fn parse(text: &str) -> Self {
        let mut values = HashMap::new();
        for line in text.split(['\n', '\r']) {
            let line = strip(line);
            if !line.is_empty()
                && !line.starts_with('#')
                && let Some((k, v)) = line.split_once('=')
            {
                values.insert(strip(k).to_string(), strip(v).to_string());
            }
        }
        Env(values)
    }

    pub fn load(path: &std::path::Path) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {}", path.display(), e.kind()))?;
        let text = String::from_utf8(bytes).map_err(|_| format!("{} is not UTF-8", path.display()))?;
        Ok(Self::parse(&text))
    }

    /// env.get(name, "")
    pub fn get(&self, name: &str) -> &str {
        self.0.get(name).map_or("", String::as_str)
    }

    pub fn get_or<'a>(&'a self, name: &str, default: &'a str) -> &'a str {
        self.0.get(name).map_or(default, String::as_str)
    }

    /// env[name]
    pub fn need(&self, name: &str) -> Result<&str, String> {
        self.0.get(name).map(String::as_str).ok_or_else(|| format!("setting {name} is missing"))
    }

    /// int(env.get(name, default)); the value is not repeated in the message.
    pub fn int(&self, name: &str, default: i64) -> Result<i64, String> {
        match self.0.get(name) {
            None => Ok(default),
            Some(v) => py::int(&py::pystr(v)).ok_or_else(|| format!("setting {name} is not a whole number")),
        }
    }

    pub fn float(&self, name: &str, default: f64) -> Result<f64, String> {
        match self.0.get(name) {
            None => Ok(default),
            Some(v) => py::float(&py::pystr(v)).ok_or_else(|| format!("setting {name} is not a number")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Env;

    #[test]
    fn settings_file_lines() {
        let env = Env::parse("# comment\n\nPRINTER_IP = 192.0.2.5\r\nPRINTER_SERIAL=ABC\nNOEQUALS\nURL=http://x/?a=b\n");
        assert_eq!(env.0.len(), 3);
        assert_eq!(env.get("PRINTER_IP"), "192.0.2.5");
        assert_eq!(env.get("URL"), "http://x/?a=b");
    }
}
