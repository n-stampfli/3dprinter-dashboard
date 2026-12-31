//! layout.py: read models (.stl/.3mf), describe their footprint for the page, and write one combined .3mf with
//! every model where the user put it. The arithmetic is Python's, in the same order, so the numbers are the same.

use crate::exc::{Exc, Kind, R, fail};
use crate::json::{Value};
use crate::py;
use crate::xml::{self, Doc};
use crate::zip::{self, Archive};
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::path::Path;
use std::sync::Arc;

const GAP: f64 = 1.0;
/// Models beyond this are refused: the whole server has to stay below 512 MB (Python would need gigabytes).
const MAX_VERTICES: usize = 1_500_000;
const MAX_TRIANGLES: usize = 2_500_000;
/// All model parts of a .3mf together, unpacked.
const MAX_XML: u64 = 200 << 20;
const MAX_STL: u64 = 128 << 20;
const STL_TOO_LARGE: &str = "This STL file is too large for the layout view (the limit is 128 MB of file). Save it as a binary STL or simplify it.";
const XML_TOO_LARGE: &str = "The model data in this 3mf is too large for the layout view (the limit is 200 MB unpacked). Simplify it or split it into smaller parts.";
/// How many dropped models are remembered by name.
const MAX_DROPPED: usize = 1000;
/// The models the server holds for the page, together.
const MAX_HELD: usize = 100 << 20;
/// Part files of one .3mf: each costs memory of its own, however little it holds.
const MAX_PARTS: usize = 10_000;
/// For what is not the mesh: elements, attributes and names of all part files together.
const TOO_COMPLEX: &str = "This model is too large or too complex for the layout view. Simplify it or split it into smaller parts.";
pub const TOO_LARGE: &str = "This model is too large for the layout view (the limit is about 2 million triangles). Simplify it or split it into smaller parts.";
const PRODUCTION_PATH: &str = "{http://schemas.microsoft.com/3dmanufacturing/production/2015/06}path";

type Point = [f64; 3];
type Tri = [i32; 3];
type Matrix = [f64; 12];

fn model<T>(msg: impl Into<String>) -> R<T> {
    fail(Kind::Model, msg)
}

fn too_large<T>() -> R<T> {
    model(TOO_LARGE)
}

/// min() and max() as Python does them: the first one stays unless a later one is strictly smaller or larger.
fn py_min(it: impl Iterator<Item = f64>) -> Option<f64> {
    it.reduce(|a, b| if b < a { b } else { a })
}
fn py_max(it: impl Iterator<Item = f64>) -> Option<f64> {
    it.reduce(|a, b| if b > a { b } else { a })
}

struct Vertices {
    verts: Vec<Point>,
    index: HashMap<[u64; 3], i64>,
}

impl Vertices {
    fn id(&mut self, p: Point) -> R<i64> {
        // a dict key: 0.0 and -0.0 are one, a NaN never equals another
        let nan = p.iter().any(|c| c.is_nan());
        let key = p.map(|c| if c == 0.0 { 0 } else { c.to_bits() });
        if !nan && let Some(&i) = self.index.get(&key) {
            return Ok(i);
        }
        if self.verts.len() >= MAX_VERTICES {
            return too_large();
        }
        let i = self.verts.len() as i64;
        if !nan {
            self.index.insert(key, i);
        }
        self.verts.push(p);
        Ok(i)
    }
}

/// \s of a bytes pattern
fn space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// The next re.findall match of rb"vertex\s+(\S+)\s+(\S+)\s+(\S+)" from `from`: the three words and the end.
fn vertex_match(data: &[u8], from: usize) -> Option<([&[u8]; 3], usize)> {
    let mut at = from;
    loop {
        let start = at + data.get(at..)?.windows(6).position(|w| w == b"vertex")?;
        let mut i = start + 6;
        let mut words: [&[u8]; 3] = [&[]; 3];
        let ok = words.iter_mut().all(|w| {
            let blank = data[i..].iter().take_while(|&&b| space(b)).count();
            i += blank;
            let n = data[i..].iter().take_while(|&&b| !space(b)).count();
            *w = &data[i..i + n];
            i += n;
            blank > 0 && n > 0
        });
        if ok {
            return Some((words, i));
        }
        at = start + 1;
    }
}

/// float(bytes)
fn float_bytes(b: &[u8]) -> R<f64> {
    // the length: no number needs a thousand characters, and the converted word takes four times its size
    let s: Option<Vec<u32>> = b.iter().map(|&c| (c < 128 && b.len() <= 1000).then_some(u32::from(c))).collect();
    s.and_then(|s| py::float(&s)).ok_or_else(|| Exc::new(Kind::Value, "could not convert string to float"))
}

fn stl(data: &[u8]) -> R<(Vec<Point>, Vec<Tri>)> {
    let mut v = Vertices { verts: Vec::new(), index: HashMap::new() };
    let mut tris = Vec::new();
    let count = if data.len() >= 84 { i64::from(u32::from_le_bytes([data[80], data[81], data[82], data[83]])) } else { -1 };
    if data.len() as i64 == 84 + 50 * count {
        if count > MAX_TRIANGLES as i64 {
            return too_large();
        }
        let body = data.get(84..).unwrap_or(&[]);
        for t in body.as_chunks::<50>().0 {
            let float = |i: usize| f64::from(f32::from_le_bytes([t[i * 4], t[i * 4 + 1], t[i * 4 + 2], t[i * 4 + 3]]));
            let mut tri = [0; 3];
            for (k, id) in tri.iter_mut().enumerate() {
                // below MAX_VERTICES
                *id = v.id([0, 1, 2].map(|c| py::round_n(float(3 + 3 * k + c), 5)))? as i32;
            }
            tris.push(tri);
        }
    } else {
        // ascii: count the matches first, as findall does, then convert
        let mut matches = 0usize;
        let mut at = 0;
        while let Some((_, end)) = vertex_match(data, at) {
            matches += 1;
            at = end;
            if matches > MAX_TRIANGLES * 3 {
                return too_large();
            }
        }
        if matches == 0 || !matches.is_multiple_of(3) {
            return model("Not a valid STL file");
        }
        let mut ids = Vec::with_capacity(matches);
        at = 0;
        while let Some((words, end)) = vertex_match(data, at) {
            let mut p = [0.0; 3];
            for (c, w) in p.iter_mut().zip(words) {
                *c = py::round_n(float_bytes(w)?, 5);
            }
            ids.push(v.id(p)? as i32);
            at = end;
        }
        tris = ids.as_chunks::<3>().0.to_vec();
    }
    if tris.is_empty() {
        return model("The model has no triangles");
    }
    Ok((v.verts, tris))
}

fn unit(name: &str) -> f64 {
    match name {
        "micron" => 0.001,
        "millimeter" => 1.0,
        "centimeter" => 10.0,
        "inch" => 25.4,
        "foot" => 304.8,
        "meter" => 1000.0,
        _ => 1.0,
    }
}

fn float_attr(v: Option<&str>) -> R<f64> {
    let Some(v) = v else { return fail(Kind::Type, "float() argument must be a string or a real number, not 'NoneType'") };
    py::float(&py::pystr(v)).ok_or_else(|| Exc::new(Kind::Value, "could not convert string to float"))
}

fn int_attr(v: Option<&str>) -> R<i64> {
    let Some(v) = v else { return fail(Kind::Type, "int() argument must be a string, not 'NoneType'") };
    let n = py::int(&py::pystr(v)).ok_or_else(|| Exc::new(Kind::Value, "invalid literal for int()"))?;
    if !(-1_000_000_000_000..=1_000_000_000_000).contains(&n) {
        return fail(Kind::Value, "triangle index out of range");
    }
    Ok(n)
}

fn matrix(text: Option<&str>) -> R<Option<Matrix>> {
    let Some(text) = text.filter(|t| !t.is_empty()) else { return Ok(None) };
    let t = py::pystr(text);
    let mut values = Vec::new();
    for (i, word) in py::split_space(&t).enumerate() {
        let x = py::float(word).ok_or_else(|| Exc::new(Kind::Value, "could not convert string to float"))?;
        if i < 13 {
            values.push(x);
        }
    }
    Ok(values.try_into().ok())
}

fn apply(m: Option<&Matrix>, p: Point) -> Point {
    let Some(m) = m else { return p };
    let [x, y, z] = p;
    [
        x * m[0] + y * m[3] + z * m[6] + m[9],
        x * m[1] + y * m[4] + z * m[7] + m[10],
        x * m[2] + y * m[5] + z * m[8] + m[11],
    ]
}

/// Apply a first, then b.
fn mul(a: Option<Matrix>, b: Option<Matrix>) -> Option<Matrix> {
    let (a, b) = match (a, b) {
        (None, b) => return b,
        (a, None) => return a,
        (Some(a), Some(b)) => (a, b),
    };
    let mut out = [0.0; 12];
    for r in 0..4 {
        let row = if r < 3 { [a[3 * r], a[3 * r + 1], a[3 * r + 2]] } else { [0.0; 3] };
        for c in 0..3 {
            let mut s = py::sum((0..3).map(|k| row[k] * b[3 * k + c]));
            if r == 3 {
                s += b[9 + c];
            }
            out[3 * r + c] = s;
        }
    }
    Some(out)
}

/// The vertices and triangles of one part, as its XML is read: far smaller than elements and attributes.
#[derive(Default)]
struct Mesh {
    verts: Vec<Point>,
    tris: Vec<Tri>,
    /// Those that cannot be read; an error only if the object they belong to is used.
    bad_verts: Vec<u32>,
    bad_tris: Vec<u32>,
    max_verts: usize,
    max_tris: usize,
}

impl xml::Leaves for Mesh {
    fn counts(&self) -> [u32; 2] {
        [self.verts.len() as u32, self.tris.len() as u32]
    }

    fn take<'a>(&mut self, local: &str, get: &dyn Fn(&str) -> Option<&'a str>) -> R<bool> {
        match local {
            "vertex" => {
                if self.verts.len() >= self.max_verts {
                    return too_large();
                }
                let p = || -> R<Point> { Ok([float_attr(get("x"))?, float_attr(get("y"))?, float_attr(get("z"))?]) };
                let p = p().unwrap_or_else(|_| {
                    self.bad_verts.push(self.verts.len() as u32);
                    [0.0; 3]
                });
                self.verts.push(p);
            }
            "triangle" => {
                if self.tris.len() >= self.max_tris {
                    return too_large();
                }
                let t = || -> R<Tri> {
                    let mut tri = [0; 3];
                    for (i, key) in ["v1", "v2", "v3"].into_iter().enumerate() {
                        tri[i] = index(int_attr(get(key))?)?;
                    }
                    Ok(tri)
                };
                let t = t().unwrap_or_else(|_| {
                    self.bad_tris.push(self.tris.len() as u32);
                    [0; 3]
                });
                self.tris.push(t);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn full(&self) -> Exc {
        Exc::new(Kind::Model, TOO_COMPLEX)
    }
}

fn index(i: i64) -> R<i32> {
    i32::try_from(i).map_err(|_| Exc::new(Kind::Value, "triangle index out of range"))
}

struct Part {
    doc: Doc,
    mesh: Mesh,
}

struct Parts {
    zip: Archive,
    cache: HashMap<String, std::rc::Rc<Part>>,
    loaded: u64,
    /// In the parts read so far.
    kept: xml::Kept,
    read_verts: usize,
    read_tris: usize,
    verts: Vec<Point>,
    tris: Vec<Tri>,
    work: usize,
}

impl Parts {
    fn objects(&mut self, part: &str) -> R<std::rc::Rc<Part>> {
        let part = part.trim_start_matches('/');
        if let Some(d) = self.cache.get(part) {
            return Ok(d.clone());
        }
        if self.cache.len() >= MAX_PARTS {
            return model(TOO_COMPLEX);
        }
        let unreadable = || Exc::new(Kind::Model, format!("Could not read {part} in the 3mf"));
        let left = MAX_XML.saturating_sub(self.loaded);
        let Some(data) = self.zip.read(part, left).map_err(|e| if e.kind == Kind::Key { unreadable() } else { e })? else {
            return model(XML_TOO_LARGE);
        };
        self.loaded += data.len() as u64;
        let mut mesh = Mesh { max_verts: MAX_VERTICES - self.read_verts, max_tris: MAX_TRIANGLES - self.read_tris, ..Mesh::default() };
        let doc = xml::parse_compact(data, &mut mesh, &mut self.kept).map_err(|e| if e.kind == Kind::Parse { unreadable() } else { e })?;
        // the room a list grows into adds up over many parts
        mesh.verts.shrink_to_fit();
        mesh.tris.shrink_to_fit();
        self.read_verts += mesh.verts.len();
        self.read_tris += mesh.tris.len();
        let read = std::rc::Rc::new(Part { doc, mesh });
        self.cache.insert(part.to_string(), read.clone());
        Ok(read)
    }

    fn find(&mut self, part: &str, oid: Option<&str>) -> R<(std::rc::Rc<Part>, usize)> {
        let read = self.objects(part)?;
        let doc = &read.doc;
        self.spend(doc.len() / 64 + 1)?;
        match (0..doc.len()).find(|&i| doc.local(i) == "object" && doc.get(i, "id") == oid) {
            Some(i) => Ok((read, i)),
            None => model(format!("Broken 3mf: object {} missing", oid.unwrap_or("None"))),
        }
    }

    /// Components can multiply without end (9 levels of many): Python would run for ever.
    fn spend(&mut self, n: usize) -> R<()> {
        self.work += n;
        if self.work > 60_000_000 {
            return too_large();
        }
        Ok(())
    }

    fn emit(&mut self, part: &str, read: &Part, obj: usize, m: Option<Matrix>, depth: usize) -> R<()> {
        if depth > 8 {
            return model("3mf nests too deeply");
        }
        let doc = &read.doc;
        for child in doc.children(obj) {
            self.spend(1)?;
            match doc.local(child) {
                "mesh" => {
                    let base = self.verts.len() as i64;
                    let [verts, tris] = doc.kept(child);
                    self.spend(verts.len() + tris.len())?;
                    let bad = |list: &[u32], range: &std::ops::Range<usize>| {
                        list.get(list.partition_point(|&i| (i as usize) < range.start)).is_some_and(|&i| (i as usize) < range.end)
                    };
                    if bad(&read.mesh.bad_verts, &verts) || bad(&read.mesh.bad_tris, &tris) {
                        return fail(Kind::Value, "a vertex or triangle cannot be read");
                    }
                    if self.verts.len() + verts.len() > MAX_VERTICES || self.tris.len() + tris.len() > MAX_TRIANGLES {
                        return too_large();
                    }
                    self.verts.extend(read.mesh.verts[verts].iter().map(|&p| apply(m.as_ref(), p)));
                    self.tris.reserve(tris.len());
                    for t in &read.mesh.tris[tris] {
                        let mut tri = [0; 3];
                        for (out, &i) in tri.iter_mut().zip(t) {
                            *out = index(base + i64::from(i))?;
                        }
                        self.tris.push(tri);
                    }
                }
                "components" => {
                    for c in doc.children(child) {
                        let sub = doc.get(c, PRODUCTION_PATH).filter(|p| !p.is_empty()).unwrap_or(part);
                        let (sub_doc, found) = self.find(sub, doc.get(c, "objectid"))?;
                        let together = mul(matrix(doc.get(c, "transform"))?, m);
                        self.emit(sub.trim_start_matches('/'), &sub_doc, found, together, depth + 1)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

fn threemf(path: &Path) -> R<(Vec<Point>, Vec<Tri>)> {
    let mut parts = Parts {
        zip: Archive::open(path)?,
        cache: HashMap::new(),
        loaded: 0,
        kept: xml::Kept::default(),
        read_verts: 0,
        read_tris: 0,
        verts: Vec::new(),
        tris: Vec::new(),
        work: 0,
    };
    let main = "3D/3dmodel.model";
    let read = parts.objects(main)?;
    let root = &read.doc;
    let scale = unit(root.get(0, "unit").unwrap_or("millimeter"));
    let Some(build) = (0..root.len()).find(|&i| root.local(i) == "build") else { return model("3mf has no build section") };
    for item in root.children(build) {
        if root.get(item, "printable") == Some("0") {
            continue;
        }
        let (doc, obj) = parts.find(main, root.get(item, "objectid"))?;
        let m = matrix(root.get(item, "transform"))?;
        parts.emit(main, &doc, obj, m, 0)?;
    }
    let mut verts = parts.verts;
    if scale != 1.0 {
        for p in &mut verts {
            *p = p.map(|c| c * scale);
        }
    }
    if parts.tris.is_empty() {
        return model("The 3mf has no printable mesh");
    }
    Ok((verts, parts.tris))
}

/// Convex hull (monotone chain), counter-clockwise.
pub fn hull(points: impl Iterator<Item = [f64; 2]>) -> Vec<[f64; 2]> {
    let mut seen = HashSet::new();
    let mut pts: Vec<[f64; 2]> = points
        .filter(|p| p.iter().any(|c| c.is_nan()) || seen.insert(p.map(|c| if c == 0.0 { 0 } else { c.to_bits() })))
        .collect();
    pts.sort_by(|a, b| {
        use std::cmp::Ordering::Equal;
        a[0].partial_cmp(&b[0]).unwrap_or(Equal).then_with(|| a[1].partial_cmp(&b[1]).unwrap_or(Equal))
    });
    if pts.len() < 3 {
        return pts;
    }
    let cross = |o: [f64; 2], a: [f64; 2], b: [f64; 2]| (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0]);
    let half = |it: &mut dyn Iterator<Item = &[f64; 2]>| {
        let mut out: Vec<[f64; 2]> = Vec::new();
        for &p in it {
            while out.len() >= 2 && cross(out[out.len() - 2], out[out.len() - 1], p) <= 0.0 {
                out.pop();
            }
            out.push(p);
        }
        out.pop();
        out
    };
    let mut lower = half(&mut pts.iter());
    lower.extend(half(&mut pts.iter().rev()));
    lower
}

/// Drop points on straight-ish edges until the outline is light.
fn simplify(poly: &[[f64; 2]]) -> Vec<[f64; 2]> {
    let mut poly = poly.to_vec();
    let n = poly.len();
    // Python looks at every corner again for every one dropped; that is quadratic in the hull's size.
    if n <= 60 {
        return poly;
    }
    let mut prev: Vec<usize> = (0..n).map(|i| (i + n - 1) % n).collect();
    let mut next: Vec<usize> = (0..n).map(|i| (i + 1) % n).collect();
    let area = |a: [f64; 2], b: [f64; 2], c: [f64; 2]| ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])).abs();
    let finite = poly.iter().all(|p| p.iter().all(|c| c.abs() < 1e150));
    if !finite {
        while poly.len() > 60 && poly.len() < 4000 {
            let len = poly.len();
            let mut best: Option<(f64, usize)> = None;
            for i in 0..len {
                let a = area(poly[(i + len - 1) % len], poly[i], poly[(i + 1) % len]);
                if best.is_none_or(|b| a < b.0) {
                    best = Some((a, i));
                }
            }
            poly.remove(best.map_or(0, |b| b.1));
        }
        return poly;
    }
    // the same choice (smallest area, then the earliest point) from an ordered set
    let key = |i: usize, a: f64| (a.to_bits(), i);
    let mut areas: Vec<f64> = (0..n).map(|i| area(poly[prev[i]], poly[i], poly[next[i]])).collect();
    let mut set: std::collections::BTreeSet<(u64, usize)> = (0..n).map(|i| key(i, areas[i])).collect();
    let mut alive = vec![true; n];
    for _ in 60..n {
        let Some(&(_, i)) = set.first() else { break };
        set.remove(&key(i, areas[i]));
        alive[i] = false;
        let (p, q) = (prev[i], next[i]);
        next[p] = q;
        prev[q] = p;
        for j in [p, q] {
            set.remove(&key(j, areas[j]));
            areas[j] = area(poly[prev[j]], poly[j], poly[next[j]]);
            set.insert(key(j, areas[j]));
        }
    }
    let mut i = 0;
    poly.retain(|_| {
        i += 1;
        alive[i - 1]
    });
    poly
}

pub struct Model {
    pub name: String,
    verts: Vec<Point>,
    tris: Vec<Tri>,
    height: f64,
    hull: Vec<[f64; 2]>,
}

impl Model {
    fn new(name: String, mut verts: Vec<Point>, mut tris: Vec<Tri>) -> R<Model> {
        let bounds = |i: usize| Some((py_min(verts.iter().map(|v| v[i]))?, py_max(verts.iter().map(|v| v[i]))?));
        let (Some(x), Some(y), Some(z)) = (bounds(0), bounds(1), bounds(2)) else { return model("Could not read this file as a model") };
        let (cx, cy, z0) = ((x.0 + x.1) / 2.0, (y.0 + y.1) / 2.0, z.0);
        for v in &mut verts {
            *v = [v[0] - cx, v[1] - cy, v[2] - z0];
        }
        let mut hull = hull(verts.iter().map(|v| [v[0], v[1]]));
        // bytes() counts what is used: the model must not hold more than that
        verts.shrink_to_fit();
        tris.shrink_to_fit();
        hull.shrink_to_fit();
        Ok(Model { name, verts, tris, height: z.1 - z0, hull })
    }

    /// How much memory the model holds; the server keeps every uploaded one, as Python does.
    pub fn bytes(&self) -> usize {
        self.verts.len() * 24 + self.tris.len() * 12 + self.hull.len() * 16 + self.name.len() + 256
    }

    /// A list index: negative counts from the end.
    fn corner(&self, i: i32) -> Option<&Point> {
        let n = self.verts.len() as i64;
        let at = if i < 0 { i64::from(i) + n } else { i64::from(i) };
        usize::try_from(at).ok().and_then(|i| self.verts.get(i))
    }

    /// The length of what `mesh` writes; an error before anything is sent if a triangle points nowhere.
    pub fn mesh_length(&self) -> R<usize> {
        if self.tris.iter().flatten().any(|&i| self.corner(i).is_none()) {
            return fail(Kind::Other, "list index out of range");
        }
        Ok(self.tris.len() * 36)
    }

    /// Triangles as little-endian float32 x,y,z (centred model), for the 3D view, in pieces.
    pub fn mesh(&self, mut send: impl FnMut(&[u8]) -> std::io::Result<()>) -> std::io::Result<()> {
        let mut out = Vec::with_capacity(1800 * 36);
        for piece in self.tris.chunks(1800) {
            out.clear();
            for &i in piece.iter().flatten() {
                for &c in self.corner(i).into_iter().flatten() {
                    out.extend_from_slice(&(c as f32).to_le_bytes());
                }
            }
            send(&out)?;
        }
        Ok(())
    }

    pub fn info(&self) -> Vec<(&'static str, Value)> {
        let span = |i: usize| {
            py_max(self.hull.iter().map(|p| p[i])).unwrap_or(0.0) - py_min(self.hull.iter().map(|p| p[i])).unwrap_or(0.0)
        };
        let two = |x: f64| Value::Float(py::round_n(x, 2));
        vec![
            ("name", Value::text(&self.name)),
            ("w", two(span(0))),
            ("d", two(span(1))),
            ("h", two(self.height)),
            ("tris", Value::int(self.tris.len() as i64)),
            ("hull", Value::List(simplify(&self.hull).into_iter().map(|p| Value::List(vec![two(p[0]), two(p[1])])).collect())),
        ]
    }
}

/// re.sub(r"\.(stl|3mf)$", "", name, flags=re.I) or "model"
fn model_name(name: &str) -> String {
    let (body, newline) = name.strip_suffix('\n').map_or((name, ""), |b| (b, "\n"));
    let cut = body.len().checked_sub(4).filter(|&i| body.is_char_boundary(i)).filter(|&i| {
        let end = &body[i..];
        end.eq_ignore_ascii_case(".stl") || end.eq_ignore_ascii_case(".3mf")
    });
    let out = format!("{}{newline}", cut.map_or(body, |i| &body[..i]));
    if out.is_empty() { "model".into() } else { out }
}

/// layout.load: Kind::Model is the error the page shows; other kinds are where Python crashes.
pub fn load(path: &Path, name: &str) -> R<Model> {
    let lower = name.to_lowercase();
    let ext = lower.rsplit('.').next().unwrap_or("");
    let read = match ext {
        "stl" if std::fs::metadata(path)?.len() > MAX_STL => model(STL_TOO_LARGE),
        "stl" => std::fs::read(path).map_err(Exc::from).and_then(|data| stl(&data)),
        "3mf" => threemf(path),
        _ => model("Use an .stl or .3mf model"),
    };
    let (verts, tris) = read.map_err(|e| match e.kind {
        Kind::BadZip | Kind::Value | Kind::Parse | Kind::Type => Exc::new(Kind::Model, "Could not read this file as a model"),
        _ => e,
    })?;
    Model::new(model_name(name), verts, tris)
}

// ---------- the models held for the page ----------

/// The models the page can use, together at most MAX_HELD bytes. A new one that does not fit takes the place of
/// those used longest ago; one that a running request holds (a second Arc) is never dropped.
#[derive(Default)]
pub struct Held {
    /// The model and when it was last used.
    models: HashMap<String, (Arc<Model>, u64)>,
    uses: u64,
    /// Names of dropped models, for the answer to a page that still asks for one.
    dropped: HashMap<String, String>,
}

impl Held {
    pub fn get(&mut self, id: &str) -> Option<Arc<Model>> {
        self.uses += 1;
        let found = self.models.get_mut(id)?;
        found.1 = self.uses;
        Some(found.0.clone())
    }

    /// What to tell a page about a model that was here; None: it never was, or too long ago.
    pub fn gone(&self, id: &str) -> Option<String> {
        self.dropped.get(id).map(|name| format!("{name} is no longer loaded: load the file again"))
    }

    /// False, and nothing is dropped: the models in use leave no room.
    pub fn insert(&mut self, id: String, model: Arc<Model>) -> bool {
        let mut total: usize = self.models.values().map(|m| m.0.bytes()).sum::<usize>() + model.bytes();
        let mut free: Vec<(u64, String, usize)> = self
            .models
            .iter()
            .filter(|(_, (m, _))| Arc::strong_count(m) == 1)
            .map(|(id, (m, used))| (*used, id.clone(), m.bytes()))
            .collect();
        if total - free.iter().map(|f| f.2).sum::<usize>() > MAX_HELD {
            return false;
        }
        free.sort_unstable();
        for (_, old, bytes) in free {
            if total <= MAX_HELD {
                break;
            }
            if let Some((gone, _)) = self.models.remove(&old) {
                if self.dropped.len() >= MAX_DROPPED {
                    self.dropped.clear();
                }
                self.dropped.insert(old, gone.name.chars().take(80).collect());
            }
            total -= bytes;
        }
        self.uses += 1;
        self.models.insert(id, (model, self.uses));
        true
    }
}

// ---------- placing ----------

fn rotation(rot: f64) -> R<(f64, f64)> {
    let r = rot.to_radians();
    if r.is_infinite() {
        return fail(Kind::Value, "math domain error");
    }
    Ok((r.cos(), r.sin()))
}

/// math.hypot(x, y) as CPython computes it (vector_norm): a corrected square root, not the C library's.
pub fn hypot(x: f64, y: f64) -> f64 {
    let (a, b) = (x.abs(), y.abs());
    let max = if b > a { b } else { a };
    if a.is_infinite() || b.is_infinite() {
        return f64::INFINITY;
    }
    if a.is_nan() || b.is_nan() {
        return f64::NAN;
    }
    if max == 0.0 {
        return max;
    }
    // frexp exponent of max
    let bits = max.to_bits();
    let raw = ((bits >> 52) & 0x7ff) as i32;
    if raw == 0 {
        return f64::MIN_POSITIVE * hypot(x / f64::MIN_POSITIVE, y / f64::MIN_POSITIVE);
    }
    let max_e = raw - 1022;
    if max_e < -1023 {
        return f64::MIN_POSITIVE * hypot(x / f64::MIN_POSITIVE, y / f64::MIN_POSITIVE);
    }
    let scale = 2f64.powi(-max_e);
    let (mut csum, mut frac1, mut frac2) = (1.0f64, 0.0f64, 0.0f64);
    let fast_sum = |a: f64, b: f64| {
        let hi = a + b;
        (hi, b - (hi - a))
    };
    let mul = |a: f64, b: f64| {
        let z = a * b;
        (z, a.mul_add(b, -z))
    };
    for v in [a * scale, b * scale] {
        let pr = mul(v, v);
        let sm = fast_sum(csum, pr.0);
        csum = sm.0;
        frac1 += pr.1;
        frac2 += sm.1;
    }
    let mut h = (csum - 1.0 + (frac1 + frac2)).sqrt();
    let pr = mul(-h, h);
    let sm = fast_sum(csum, pr.0);
    csum = sm.0;
    frac1 += pr.1;
    frac2 += sm.1;
    let rest = csum - 1.0 + (frac1 + frac2);
    h += rest / (2.0 * h);
    h / scale
}

pub type Placement = (Arc<Model>, f64, f64, f64);

fn placed_hull(m: &Model, x: f64, y: f64, rot: f64) -> R<Vec<[f64; 2]>> {
    let (c, s) = rotation(rot)?;
    Ok(m.hull.iter().map(|&[px, py]| [px * c - py * s + x, px * s + py * c + y]).collect())
}

fn separated(a: &[[f64; 2]], b: &[[f64; 2]]) -> R<bool> {
    for poly in [a, b] {
        for i in 0..poly.len() {
            let (p, q) = (poly[i], poly[(i + 1) % poly.len()]);
            let (nx, ny) = (q[1] - p[1], p[0] - q[0]);
            let n = hypot(nx, ny);
            if n == 0.0 {
                continue;
            }
            let (nx, ny) = (nx / n, ny / n);
            let range = |pts: &[[f64; 2]]| {
                let dot = || pts.iter().map(|&[u, v]| nx * u + ny * v);
                Some((py_min(dot())?, py_max(dot())?))
            };
            let (Some(pa), Some(pb)) = (range(a), range(b)) else { return fail(Kind::Value, "empty outline") };
            if pa.1 + GAP <= pb.0 || pb.1 + GAP <= pa.0 {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The problems of a plate (empty = fine).
pub fn check(placements: &[Placement], bed: (f64, f64)) -> R<Vec<String>> {
    let size: usize = placements.iter().map(|p| p.0.hull.len()).sum();
    if placements.len() > 200 || size > 200_000 || size.saturating_mul(size) > 100_000_000 && placements.len() > 1 {
        return fail(Kind::Value, "too many models on the plate");
    }
    let hulls = placements.iter().map(|(m, x, y, r)| placed_hull(m, *x, *y, *r)).collect::<R<Vec<_>>>()?;
    let mut problems = Vec::new();
    for (i, h) in hulls.iter().enumerate() {
        let (Some(x0), Some(y0), Some(x1), Some(y1)) =
            (py_min(h.iter().map(|p| p[0])), py_min(h.iter().map(|p| p[1])), py_max(h.iter().map(|p| p[0])), py_max(h.iter().map(|p| p[1])))
        else {
            return fail(Kind::Value, "empty outline");
        };
        if x0 < -0.01 || y0 < -0.01 || x1 > bed.0 + 0.01 || y1 > bed.1 + 0.01 {
            problems.push(format!("{} is outside the plate", placements[i].0.name));
        }
    }
    for (i, a) in hulls.iter().enumerate() {
        for (j, b) in hulls.iter().enumerate().skip(i + 1) {
            if !separated(a, b)? {
                problems.push(format!("{} and {} touch or overlap", placements[i].0.name, placements[j].0.name));
            }
        }
    }
    Ok(problems)
}

// ---------- writing ----------

/// "%.4f"
fn four(out: &mut String, x: f64) {
    if x.is_nan() {
        out.push_str("nan");
    } else {
        let _ = write!(out, "{x:.4}");
    }
}

/// One .3mf, one object per placement, vertices already in plate coordinates (mm).
pub fn write_3mf(placements: &[Placement], out_path: &Path) -> R<()> {
    let total: usize = placements.iter().map(|p| p.0.verts.len() + p.0.tris.len()).sum();
    if total > 6_000_000 {
        return fail(Kind::Other, "the layout is too large");
    }
    let mut turned = Vec::new();
    for (_, _, _, rot) in placements {
        turned.push(rotation(*rot)?);
    }
    let types = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"model\" ContentType=\"application/vnd.ms-package.3dmanufacturing-3dmodel+xml\"/></Types>";
    let rels = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Target=\"/3D/3dmodel.model\" Id=\"rel0\" Type=\"http://schemas.microsoft.com/3dmanufacturing/2013/01/3dmodel\"/></Relationships>";
    let members = [("[Content_Types].xml", types.as_bytes()), ("_rels/.rels", rels.as_bytes())];
    zip::write(out_path, &members, "3D/3dmodel.model", |out| {
        let mut xml = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><model unit=\"millimeter\" xml:lang=\"en-US\" \
             xmlns=\"http://schemas.microsoft.com/3dmanufacturing/core/2015/02\"><resources>",
        );
        // the XML goes to the zip a piece at a time: whole, it takes hundreds of megabytes
        let mut pass = |xml: &mut String, at_least: usize| {
            if xml.len() >= at_least {
                out.write_all(xml.as_bytes())?;
                xml.clear();
            }
            std::io::Result::Ok(())
        };
        for (n, ((m, x, y, _), &(c, s))) in placements.iter().zip(&turned).enumerate() {
            let name: String = m.name.chars().map(|c| if c.is_ascii_alphanumeric() || "._ -".contains(c) { c } else { '_' }).collect();
            let _ = write!(xml, "<object id=\"{}\" name=\"{name}\" type=\"model\"><mesh><vertices>", n + 1);
            for &[px, py, pz] in &m.verts {
                xml.push_str("<vertex x=\"");
                four(&mut xml, px * c - py * s + x);
                xml.push_str("\" y=\"");
                four(&mut xml, px * s + py * c + y);
                xml.push_str("\" z=\"");
                four(&mut xml, pz);
                xml.push_str("\"/>");
                pass(&mut xml, 64 * 1024)?;
            }
            xml.push_str("</vertices><triangles>");
            for t in &m.tris {
                let _ = write!(xml, "<triangle v1=\"{}\" v2=\"{}\" v3=\"{}\"/>", t[0], t[1], t[2]);
                pass(&mut xml, 64 * 1024)?;
            }
            xml.push_str("</triangles></mesh></object>");
        }
        xml.push_str("</resources><build>");
        for n in 1..=placements.len() {
            let _ = write!(xml, "<item objectid=\"{n}\"/>");
        }
        xml.push_str("</build></model>");
        pass(&mut xml, 0)
    })
}

pub fn info_value(id: &str, m: &Model) -> Value {
    let mut entries = vec![("id", Value::text(id))];
    entries.extend(m.info());
    Value::Dict(entries.into_iter().map(|(k, v)| (py::pystr(k), v)).collect())
}
