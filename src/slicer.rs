//! slicer.py: slice a model with the installed slicer (command line), always forcing the A1 mini 0.4 nozzle
//! machine profile and the textured PEI plate.

use crate::exc::{Exc, Kind, R, fail};
use crate::json::{self, Value};
use crate::py;
use crate::pyv;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const MACHINE: &str = "Bambu Lab A1 mini 0.4 nozzle";
pub const SUFFIX: &str = " @BBL A1M";
const BED_TYPE: &str = "Textured PEI Plate";
pub const EXTENSIONS: [&str; 2] = [".stl", ".3mf"];
const MAX_PROFILE: u64 = 4 << 20;

pub struct Slicer {
    pub studio: String,
    pub profiles: PathBuf,
    pub timeout: Duration,
}

/// json.load(open(path, encoding="utf-8")): no byte order mark, no other encodings.
fn load_json(path: &Path) -> R<Value> {
    use std::io::Read;
    let mut data = Vec::new();
    std::fs::File::open(path)?.take(MAX_PROFILE + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_PROFILE || data.starts_with(&[0xef, 0xbb, 0xbf]) || data.contains(&0) || std::str::from_utf8(&data).is_err() {
        return fail(Kind::Value, "not a JSON text");
    }
    pyv::loads(&data)
}

fn slice_error<T>(msg: impl Into<String>) -> R<T> {
    fail(Kind::Slice, msg)
}

impl Slicer {
    pub fn from_env(timeout: Duration) -> Slicer {
        let studio = std::env::var("SLICER_BIN").unwrap_or_else(|_| r"C:\Program Files\Bambu Studio\bambu-studio.exe".into());
        let profiles = std::env::var("SLICER_PROFILES").ok().filter(|p| !p.is_empty()).unwrap_or_else(|| {
            let dir = studio.rsplit_once('/').map_or("", |p| p.0);
            Path::new(dir).join("resources/profiles/BBL").to_string_lossy().into_owned()
        });
        Slicer { studio, profiles: profiles.into(), timeout }
    }

    pub fn available(&self) -> bool {
        Path::new(&self.studio).is_file()
    }

    fn names(&self, folder: &str) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.profiles.join(folder)) else { return Vec::new() };
        let ending = format!("{SUFFIX}.json");
        let mut out: Vec<String> = entries
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.ends_with(&ending))
            .map(|n| n[..n.len() - 5].to_string())
            .collect();
        out.sort();
        out
    }

    /// Process (quality) and filament names offered for the A1 mini 0.4 nozzle.
    pub fn process_names(&self) -> Vec<String> {
        self.names("process")
    }
    pub fn filament_names(&self) -> Vec<String> {
        self.names("filament")
    }

    /// profile "name" -> file path, for every profile in a folder.
    fn index(&self, folder: &str) -> R<HashMap<Vec<u32>, PathBuf>> {
        let mut idx = HashMap::new();
        for entry in std::fs::read_dir(self.profiles.join(folder))? {
            let path = entry?.path();
            if path.extension().is_none_or(|e| e != "json") && !path.to_string_lossy().ends_with(".json") {
                continue;
            }
            match load_json(&path) {
                Ok(data) => match &data {
                    Value::Dict(_) => match data.get("name") {
                        Some(Value::Str(name)) => {
                            idx.insert(name.clone(), path);
                        }
                        Some(Value::List(_) | Value::Dict(_)) => return fail(Kind::Type, "unhashable type"),
                        _ => {}
                    },
                    other => return fail(Kind::Type, format!("'{}' object has no key 'name'", pyv::type_name(other))),
                },
                Err(e) if matches!(e.kind, Kind::Value | Kind::Os) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(idx)
    }

    /// The "inherits" chain of a profile resolved into one complete settings object.
    fn flatten(&self, folder: &str, name: &Value, index: &HashMap<Vec<u32>, PathBuf>, depth: u32) -> R<Vec<(Vec<u32>, Value)>> {
        let shown = || pyv::text(name);
        if depth > 8 {
            return slice_error(format!("Profile inheritance too deep: {}", shown()));
        }
        let path = match name {
            Value::Str(s) => index.get(s),
            Value::List(_) | Value::Dict(_) => return fail(Kind::Type, "unhashable type"),
            _ => None,
        };
        let Some(path) = path else { return slice_error(format!("Missing profile: {}", shown())) };
        let Value::Dict(data) = load_json(path)? else { return fail(Kind::Attribute, "a profile is not a JSON object") };
        let inherits = py::pystr("inherits");
        let parent = data.iter().find(|e| e.0 == inherits).map(|e| &e.1);
        let mut merged = match parent.filter(|p| pyv::truthy(p)) {
            Some(parent) => self.flatten(folder, parent, index, depth + 1)?,
            None => Vec::new(),
        };
        let mut at: HashMap<Vec<u32>, usize> = merged.iter().enumerate().map(|(i, e)| (e.0.clone(), i)).collect();
        for (k, v) in data {
            match at.get(&k) {
                Some(&i) => merged[i].1 = v,
                None => {
                    at.insert(k.clone(), merged.len());
                    merged.push((k, v));
                }
            }
        }
        if merged.len() > 20_000 {
            return slice_error("Profile too large");
        }
        merged.retain(|e| e.0 != inherits);
        if matches!(folder, "machine" | "process") {
            // Textured PEI plate (bed 65 C for PLA); the default cool plate let a print come loose.
            let key = py::pystr("curr_bed_type");
            match merged.iter_mut().find(|e| e.0 == key) {
                Some(e) => e.1 = Value::text(BED_TYPE),
                None => merged.push((key, Value::text(BED_TYPE))),
            }
        }
        Ok(merged)
    }

    fn flat(&self, folder: &str, name: &str) -> R<Vec<(Vec<u32>, Value)>> {
        let index = self.index(folder)?;
        self.flatten(folder, &Value::text(name), &index, 0)
    }

    fn write_flat(&self, folder: &str, name: &str, work: &Path) -> R<PathBuf> {
        let path = work.join(format!("{folder}.json"));
        std::fs::write(&path, "")?;
        let merged = self.flat(folder, name)?;
        std::fs::write(&path, json::dumps(&Value::Dict(merged)))?;
        Ok(path)
    }

    /// (width, depth) in mm from the machine profile; 180x180 if unreadable.
    pub fn bed_size(&self) -> R<(f64, f64)> {
        let read = || -> R<(f64, f64)> {
            let profile = self.flat("machine", MACHINE)?;
            let key = py::pystr("printable_area");
            let Some(area) = profile.iter().find(|e| e.0 == key).map(|e| &e.1) else { return fail(Kind::Key, "printable_area") };
            let points: Vec<Vec<u32>> = match area {
                Value::List(items) => items
                    .iter()
                    .map(|p| match p {
                        Value::Str(s) => Ok(s.clone()),
                        other => fail(Kind::Attribute, format!("'{}' object has no attribute 'split'", pyv::type_name(other))),
                    })
                    .collect::<R<_>>()?,
                Value::Str(s) => s.iter().map(|&c| vec![c]).collect(),
                Value::Dict(d) => d.iter().map(|e| e.0.clone()).collect(),
                _ => return fail(Kind::Type, "printable_area is not iterable"),
            };
            let points = points
                .iter()
                .map(|p| {
                    p.split(|&c| c == u32::from('x'))
                        .map(|c| py::float(c).ok_or_else(|| Exc::new(Kind::Value, "could not convert string to float")))
                        .collect::<R<Vec<f64>>>()
                })
                .collect::<R<Vec<_>>>()?;
            let span = |i: usize| -> R<f64> {
                let values: R<Vec<f64>> = points.iter().map(|p| p.get(i).copied().ok_or_else(|| Exc::new(Kind::Other, "tuple index out of range"))).collect();
                let values = values?;
                let max = values.iter().copied().reduce(|a, b| if b > a { b } else { a });
                let min = values.iter().copied().reduce(|a, b| if b < a { b } else { a });
                match (max, min) {
                    (Some(max), Some(min)) => Ok(max - min),
                    _ => fail(Kind::Value, "max() iterable argument is empty"),
                }
            };
            Ok((span(0)?, span(1)?))
        };
        match read() {
            Err(e) if matches!(e.kind, Kind::Slice | Kind::Key | Kind::Value | Kind::Os) => Ok((180.0, 180.0)),
            other => other,
        }
    }

    /// Slice src to out_path. arrange=false keeps the positions inside the file (the layouter).
    pub fn slice(&self, src: &Path, out_path: &Path, process: &str, filament: &str, arrange: bool) -> R<()> {
        if !self.available() {
            return slice_error(format!("Bambu Studio is not installed at {}", self.studio));
        }
        if !self.process_names().iter().any(|n| n == process) || !self.filament_names().iter().any(|n| n == filament) {
            return slice_error("Unknown quality or filament profile");
        }
        let work = temp_dir("slice-")?;
        let result = self.run(&work, src, out_path, process, filament, arrange);
        let _ = std::fs::remove_dir_all(&work);
        result
    }

    fn run(&self, work: &Path, src: &Path, out_path: &Path, process: &str, filament: &str, arrange: bool) -> R<()> {
        let machine = self.write_flat("machine", MACHINE, work)?;
        let process = self.write_flat("process", process, work)?;
        let filament = self.write_flat("filament", filament, work)?;
        // the slicer picks the format from the extension, so keep it
        let extension = src.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default();
        let local = work.join(format!("model{extension}"));
        std::fs::copy(src, &local)?;
        let mut settings = machine.into_os_string();
        settings.push(";");
        settings.push(process);
        let mut command = Command::new("xvfb-run");
        command
            .env_remove(crate::start::MMAP_THRESHOLD) // the server's own setting
            .arg("-a")
            .arg(&self.studio)
            .args(["--arrange", if arrange { "1" } else { "0" }, "--slice", "1", "--load-settings"])
            .arg(settings)
            .arg("--load-filaments")
            .arg(filament)
            .args(["--export-3mf", "sliced.gcode.3mf", "--outputdir"])
            .arg(work.join("out"))
            .arg(local)
            .current_dir(work)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let timed_out = !run_with_timeout(command, self.timeout)?;
        if timed_out {
            return slice_error(format!("Slicing took longer than {} seconds", self.timeout.as_secs()));
        }
        let result_file = work.join("out/result.json");
        let made = work.join("out/sliced.gcode.3mf");
        let mut reason = "Slicing failed".to_string();
        if result_file.is_file() {
            match load_json(&result_file) {
                Ok(r) => {
                    if !pyv::eq(pyv::at(&r, "return_code")?, &Value::int(0)) {
                        let why: String = pyv::text(pyv::at(&r, "error_string")?).chars().take(2000).collect();
                        reason = format!("Slicing failed: {why}");
                    }
                }
                Err(e) if e.kind == Kind::Value => {}
                Err(e) => return Err(e),
            }
        }
        if !made.is_file() {
            return slice_error(reason);
        }
        std::fs::copy(&made, out_path)?;
        Ok(())
    }
}

/// subprocess.run(..., timeout, capture_output=True): false when it took too long. Like Python, it also waits for
/// the program's output to close. The output itself is not kept.
fn run_with_timeout(mut command: Command, timeout: Duration) -> R<bool> {
    let started = Instant::now();
    let mut child = command.spawn()?;
    let (tx, rx) = std::sync::mpsc::channel();
    let pipes: [Option<Box<dyn std::io::Read + Send>>; 2] =
        [child.stdout.take().map(|p| Box::new(p) as _), child.stderr.take().map(|p| Box::new(p) as _)];
    let mut open = 0;
    for mut pipe in pipes.into_iter().flatten() {
        let tx = tx.clone();
        open += 1;
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut pipe, &mut std::io::sink());
            let _ = tx.send(());
        });
    }
    let left = || timeout.saturating_sub(started.elapsed());
    while open > 0 && rx.recv_timeout(left()).is_ok() {
        open -= 1;
    }
    loop {
        if open == 0 && child.try_wait()?.is_some() {
            return Ok(true);
        }
        if left().is_zero() {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// tempfile.mkdtemp(prefix=...)
pub fn temp_dir(prefix: &str) -> R<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    for _ in 0..100 {
        let path = std::env::temp_dir().join(format!("{prefix}{}", &crate::random_hex()[..8]));
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    fail(Kind::Os, "no temporary folder")
}
