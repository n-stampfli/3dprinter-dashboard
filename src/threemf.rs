//! threemf.py: read a sliced Bambu file (.gcode.3mf, a zip) and describe its plates. Reads only.

use crate::exc::{Exc, Kind, R, fail};
use crate::json::{Value, object};
use crate::py;
use crate::pyv;
use crate::xml;
use crate::zip::Archive;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;

const NOT_SLICED: &str = "This file has no sliced plates. In Bambu Studio use File > Export > Export plate sliced file (.gcode.3mf).";
/// The two settings files are a few hundred KB; far beyond that they are refused.
const MAX_PLATES: usize = 1000;

/// int("...") of the digits in a member name.
fn plate_number(digits: &str) -> R<i64> {
    let s = py::pystr(digits);
    if s.len() > 18 {
        return fail(Kind::Value, "plate number too large");
    }
    py::int(&s).ok_or_else(|| Exc::new(Kind::Value, "invalid literal for int() with base 10"))
}

fn number(v: Option<&str>) -> Value {
    v.and_then(|s| py::float(&py::pystr(s))).map_or(Value::Null, Value::Float)
}

/// Held while a model file is read into memory: what that takes does not add up across requests. Nothing that
/// waits for a client or a device happens under it, so it is free again after the files ahead are read.
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct Plate {
    seconds: Value,
    weight: Value,
    filaments: Value,
}

pub fn inspect(path: &Path) -> R<Value> {
    let _one = one_at_a_time();
    let mut z = Archive::open(path)?;
    let mut indexes = Vec::new();
    let mut found = BTreeSet::new();
    for name in z.names() {
        found.insert(name.to_string());
    }
    for name in &found {
        if let Some(digits) = name.strip_prefix("Metadata/plate_").and_then(|r| r.strip_suffix(".gcode"))
            && !digits.is_empty()
            && digits.chars().all(|c| py::digit(c.into()).is_some())
        {
            indexes.push(plate_number(digits)?);
        }
    }
    indexes.sort_unstable();
    if indexes.is_empty() {
        return fail(Kind::NotSliced, NOT_SLICED);
    }
    if indexes.len() > MAX_PLATES {
        return fail(Kind::Value, "too many plates");
    }
    let mut info: HashMap<i64, Plate> = HashMap::new();
    let mut model_id: Option<String> = None;
    if z.has("Metadata/slice_info.config") {
        let Some(data) = z.read("Metadata/slice_info.config", 32 << 20)? else {
            return fail(Kind::TooMuch, "This file's slice_info.config is larger than 32 MB, so it was not read. Export the file again from the slicer.");
        };
        let doc = xml::parse(&data)?;
        let mut filaments_kept = 0usize;
        for i in 0..doc.len() {
            if doc.tag(i) == "metadata" && doc.get(i, "key") == Some("printer_model_id") {
                model_id = doc.get(i, "value").map(str::to_string);
            }
        }
        for i in 0..doc.len() {
            if doc.tag(i) != "plate" {
                continue;
            }
            let mut meta: HashMap<Option<&str>, Option<&str>> = HashMap::new();
            let mut filaments = Vec::new();
            for c in doc.children(i) {
                match doc.tag(c) {
                    "metadata" => {
                        meta.insert(doc.get(c, "key"), doc.get(c, "value"));
                    }
                    "filament" => filaments.push(c),
                    _ => {}
                }
            }
            let index = match meta.get(&Some("index")) {
                None => 0,
                Some(None) => return fail(Kind::Type, "int() argument must be a string, not 'NoneType'"),
                Some(Some(text)) => match py::int(&py::pystr(text)) {
                    Some(n) => n,
                    None => continue,
                },
            };
            filaments_kept += filaments.len();
            if filaments_kept > 100_000 {
                return fail(Kind::TooMuch, "This file's slice_info.config lists more than 100,000 filaments, so it was not read.");
            }
            let filaments = filaments
                .into_iter()
                .map(|f| {
                    object([
                        ("id", pyv::opt_text(doc.get(f, "id"))),
                        ("type", pyv::opt_text(doc.get(f, "type"))),
                        ("color", pyv::opt_text(doc.get(f, "color"))),
                        ("used_g", number(doc.get(f, "used_g"))),
                    ])
                })
                .collect();
            let get = |k| meta.get(&Some(k)).copied().flatten();
            info.insert(index, Plate { seconds: number(get("prediction")), weight: number(get("weight")), filaments: Value::List(filaments) });
        }
    }
    let mut printer_model = Value::Null;
    if z.has("Metadata/project_settings.config") {
        // a few hundred KB from the slicer; read as values it takes up to 60 times its size
        let Some(data) = z.read("Metadata/project_settings.config", 4 << 20)? else {
            return fail(Kind::Value, "project_settings.config is too large");
        };
        match pyv::loads(&data) {
            Ok(cfg) => {
                let model = pyv::at(&cfg, "printer_model")?;
                if pyv::truthy(model) {
                    printer_model = model.clone();
                }
            }
            Err(e) if e.kind == Kind::Value => {}
            Err(e) => return Err(e),
        }
    }
    let plates = indexes
        .into_iter()
        .map(|i| {
            let d = info.get(&i);
            object([
                ("index", Value::int(i)),
                ("gcode", Value::text(&format!("Metadata/plate_{i}.gcode"))),
                ("has_picture", Value::Bool(found.contains(&format!("Metadata/plate_{i}.png")))),
                ("seconds", d.map_or(Value::Null, |p| p.seconds.clone())),
                ("weight_g", d.map_or(Value::Null, |p| p.weight.clone())),
                ("filaments", d.map_or_else(|| Value::List(Vec::new()), |p| p.filaments.clone())),
            ])
        })
        .collect();
    Ok(object([
        ("printer_model_id", pyv::opt_text(model_id.as_deref().filter(|s| !s.is_empty()))),
        ("printer_model", printer_model),
        ("plates", Value::List(plates)),
    ]))
}

/// info["plates"]
pub fn plates(info: &Value) -> &[Value] {
    match info.get("plates") {
        Some(Value::List(p)) => p,
        _ => &[],
    }
}

/// The plate with this index.
pub fn plate(info: &Value, index: i64) -> Option<&Value> {
    plates(info).iter().find(|p| p.get("index").is_some_and(|i| pyv::eq(i, &Value::int(index))))
}

/// z.read(f"Metadata/plate_{int(index)}.png") with the digits of a URL.
pub fn plate_picture(path: &Path, digits: &str) -> R<Vec<u8>> {
    let _one = one_at_a_time();
    let mut z = Archive::open(path)?;
    let t = py::pystr(digits);
    if t.len() > 4300 {
        return fail(Kind::Value, "Exceeds the limit (4300 digits) for integer string conversion");
    }
    let trimmed = digits.trim_start_matches('0');
    let n = if trimmed.is_empty() { "0" } else { trimmed };
    // a slicer's plate picture is well under a megabyte
    match z.read(&format!("Metadata/plate_{n}.png"), 16 << 20)? {
        Some(picture) => Ok(picture),
        None => fail(Kind::Value, "the plate picture is too large"),
    }
}
