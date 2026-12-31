//! history.py and store.py: the SQLite file and the library folder, with Python's schema texts, statements and
//! transactions, so that each server can continue the other's files.

use crate::config::Hooks;
use crate::exc::{Exc, Kind, R, fail};
use crate::json::{Value, object};
use crate::py;
use crate::pyv;
use md5::{Digest, Md5};
use rusqlite::types::{ToSqlOutput, ValueRef};
use rusqlite::{Connection, Params, ToSql};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl From<rusqlite::Error> for Exc {
    fn from(e: rusqlite::Error) -> Self {
        match e {
            // UnicodeEncodeError is a ValueError, and a too large int an OverflowError
            rusqlite::Error::ToSqlConversionFailure(why) => {
                let why = why.to_string();
                let kind = if why.contains("surrogates") {
                    Kind::Value
                } else if why.contains("too large") {
                    Kind::Overflow
                } else {
                    Kind::Other
                };
                Exc::new(kind, why)
            }
            other => Exc::new(Kind::Other, other.to_string()),
        }
    }
}

/// A value bound as Python's sqlite3 binds it.
pub struct Bind<'a>(pub &'a Value, pub usize);

impl ToSql for Bind<'_> {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        use rusqlite::types::Value as Sql;
        let refuse = |msg: String| Err(rusqlite::Error::ToSqlConversionFailure(msg.into()));
        let unsupported = || refuse(format!("Error binding parameter {} - probably unsupported type.", self.1));
        match self.0 {
            Value::Null => Ok(ToSqlOutput::Owned(Sql::Null)),
            Value::Bool(b) => Ok(ToSqlOutput::Owned(Sql::Integer(i64::from(*b)))),
            Value::Int(d) => match d.parse() {
                Ok(n) => Ok(ToSqlOutput::Owned(Sql::Integer(n))),
                Err(_) => refuse("Python int too large to convert to SQLite INTEGER".into()),
            },
            Value::Float(f) => Ok(ToSqlOutput::Owned(Sql::Real(*f))),
            Value::Str(s) => match py::to_string(s) {
                Some(t) => Ok(ToSqlOutput::Owned(Sql::Text(t))),
                None => refuse("surrogates not allowed".into()),
            },
            Value::List(_) | Value::Dict(_) => unsupported(),
        }
    }
}

fn from_sql(v: ValueRef) -> R<Value> {
    Ok(match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(n) => Value::int(n),
        ValueRef::Real(f) => Value::Float(f),
        ValueRef::Text(t) => Value::text(std::str::from_utf8(t).map_err(|_| Exc::new(Kind::Other, "Could not decode to UTF-8"))?),
        ValueRef::Blob(_) => return fail(Kind::Type, "Object of type bytes is not JSON serializable"),
    })
}

fn open(path: &Path) -> R<Connection> {
    Ok(Connection::open(path)?)
}

/// `with db:`, the transaction Python opens before the first change and commits at the end. IMMEDIATE: a transaction
/// that reads first and then writes is refused at once when another writer is there, without the busy timeout.
fn change<T>(path: &Path, work: impl FnOnce(&Connection) -> R<T>) -> R<T> {
    let db = open(path)?;
    db.execute_batch("BEGIN IMMEDIATE")?;
    let out = work(&db);
    match out {
        Ok(v) => {
            db.execute_batch("COMMIT")?;
            Ok(v)
        }
        Err(e) => {
            let _ = db.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// (print hours, [(task, every, left)])
type Tasks = (f64, Vec<(Value, Value, f64)>);

/// The rows of a query as JSON values; a large table is refused beyond `MAX_ROWS`.
fn rows(db: &Connection, sql: &str, params: impl Params) -> R<Vec<Vec<Value>>> {
    const MAX_ROWS: usize = 200_000;
    let mut statement = db.prepare(sql)?;
    let columns = statement.column_count();
    let mut found = statement.query(params)?;
    let mut out = Vec::new();
    while let Some(row) = found.next()? {
        if out.len() >= MAX_ROWS {
            break;
        }
        out.push((0..columns).map(|i| from_sql(row.get_ref(i)?)).collect::<R<Vec<_>>>()?);
    }
    Ok(out)
}

fn named<const N: usize>(row: Vec<Value>, keys: [&str; N]) -> Value {
    Value::Dict(keys.iter().zip(row).map(|(k, v)| (py::pystr(k), v)).collect())
}

const JOBS: &str = "CREATE TABLE IF NOT EXISTS jobs(
                    id INTEGER PRIMARY KEY, printer TEXT, name TEXT,
                    started REAL, ended REAL, result TEXT);";

// ---------- history.py ----------

pub struct History {
    path: PathBuf,
    last_sample: Mutex<HashMap<Vec<u32>, f64>>,
    hooks: Arc<Hooks>,
}

fn active(state: &Value) -> bool {
    ["printing", "preparing", "paused", "finishing"].iter().any(|s| pyv::eq(state, &Value::text(s)))
}

impl History {
    pub fn new(path: &Path, hooks: Arc<Hooks>) -> R<History> {
        let db = open(path)?;
        db.execute_batch(&format!(
            "
                {JOBS}
                CREATE TABLE IF NOT EXISTS samples(
                    job_id INTEGER, ts REAL, nozzle REAL, bed REAL, progress REAL);
            "
        ))?;
        Ok(History { path: path.into(), last_sample: Mutex::default(), hooks })
    }

    /// Call with each printer status.
    pub fn check(&self, st: &Value) -> R<()> {
        if !pyv::truthy(pyv::index(st, "online")?) || pyv::eq(pyv::index(st, "state")?, &Value::text("unknown")) {
            return Ok(());
        }
        let now = self.hooks.clock.now();
        let (name, state) = (pyv::index(st, "name")?, pyv::index(st, "state")?);
        let job = pyv::at(st, "job")?;
        let mut last = lock(&self.last_sample);
        let db = open(&self.path)?;
        let row: Vec<Vec<Value>> = rows(&db, "SELECT id FROM jobs WHERE printer=? AND ended IS NULL", [Bind(name, 1)])?;
        let row = row.into_iter().next().and_then(|r| r.into_iter().next());
        db.execute_batch("BEGIN")?;
        let work = || -> R<()> {
            if active(state) {
                let id = match row {
                    None => {
                        db.execute("INSERT INTO jobs(printer,name,started) VALUES(?,?,?)", rusqlite::params![Bind(name, 1), Bind(job, 2), now])?;
                        Value::int(db.last_insert_rowid())
                    }
                    Some(id) => {
                        if pyv::truthy(job) {
                            db.execute("UPDATE jobs SET name=? WHERE id=?", [Bind(job, 1), Bind(&id, 2)])?;
                        }
                        id
                    }
                };
                let key = pyv::str_of(name);
                if now - last.get(&key).copied().unwrap_or(0.0) >= 10.0 {
                    last.insert(key, now);
                    let (nozzle, bed, progress) = (pyv::at(st, "nozzle")?, pyv::at(st, "bed")?, pyv::at(st, "progress")?);
                    db.execute(
                        "INSERT INTO samples VALUES(?,?,?,?,?)",
                        rusqlite::params![Bind(&id, 1), now, Bind(nozzle, 3), Bind(bed, 4), Bind(progress, 5)],
                    )?;
                }
            } else if let Some(id) = row {
                let result = ["finished", "failed"].into_iter().find(|s| pyv::eq(state, &Value::text(s))).unwrap_or("stopped");
                db.execute("UPDATE jobs SET ended=?, result=? WHERE id=?", rusqlite::params![now, result, Bind(&id, 3)])?;
            }
            Ok(())
        };
        match work() {
            Ok(()) => Ok(db.execute_batch("COMMIT")?),
            Err(e) => {
                let _ = db.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    pub fn jobs(&self) -> R<Value> {
        let db = open(&self.path)?;
        let found = rows(&db, "SELECT id,printer,name,started,ended,result FROM jobs ORDER BY started DESC LIMIT ?", [20])?;
        Ok(Value::List(found.into_iter().map(|r| named(r, ["id", "printer", "name", "started", "ended", "result"])).collect()))
    }

    pub fn samples(&self, job_id: i64) -> R<Value> {
        let db = open(&self.path)?;
        let found = rows(&db, "SELECT ts,nozzle,bed,progress FROM samples WHERE job_id=? ORDER BY ts", [job_id])?;
        Ok(Value::List(found.into_iter().map(|r| named(r, ["ts", "nozzle", "bed", "progress"])).collect()))
    }
}

// ---------- store.py ----------

const DEFAULT_TASKS: [(&str, i64); 4] = [
    ("Wash build plate (water or IPA)", 10),
    ("Clean nozzle tip and purge area", 20),
    ("Lubricate rods and Z lead screw", 100),
    ("Check belts and screws", 100),
];
const DEFAULT_PRICE_PER_KG: f64 = 25.0;

pub fn file_md5(path: &Path) -> R<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hash = Md5::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut chunk)?;
        if n == 0 {
            return Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect());
        }
        hash.update(&chunk[..n]);
    }
}

pub fn is_id(s: &[u32]) -> bool {
    s.len() == 32 && s.iter().all(|&c| (48..=57).contains(&c) || (97..=102).contains(&c))
}

pub struct Store {
    path: PathBuf,
    dir: PathBuf,
    lock: Mutex<()>,
    hooks: Arc<Hooks>,
}

impl Store {
    pub fn new(path: &Path, dir: &Path, hooks: Arc<Hooks>) -> R<Store> {
        std::fs::create_dir_all(dir)?;
        let db = open(path)?;
        db.execute_batch(&format!(
            "
                {JOBS}
                CREATE TABLE IF NOT EXISTS archive(
                    id TEXT PRIMARY KEY, name TEXT, plate INTEGER, seconds REAL,
                    weight_g REAL, added REAL, last_printed REAL, prints INTEGER DEFAULT 0);
                CREATE TABLE IF NOT EXISTS queue(
                    qid INTEGER PRIMARY KEY AUTOINCREMENT, aid TEXT, plate INTEGER, added REAL, pos REAL);
                CREATE TABLE IF NOT EXISTS settings(k TEXT PRIMARY KEY, v TEXT);
                CREATE TABLE IF NOT EXISTS maint(
                    task TEXT PRIMARY KEY, every REAL, done_at REAL);
            "
        ))?;
        change(path, |db| {
            for (task, every) in DEFAULT_TASKS {
                db.execute("INSERT OR IGNORE INTO maint VALUES(?,?,0)", rusqlite::params![task, every])?;
            }
            Ok(())
        })?;
        Ok(Store { path: path.into(), dir: dir.into(), lock: Mutex::new(()), hooks })
    }

    pub fn archive_path(&self, aid: &str) -> Option<PathBuf> {
        if !is_id(&py::pystr(aid)) {
            return None;
        }
        Some(self.dir.join(format!("{aid}.3mf"))).filter(|p| p.is_file())
    }

    /// Copy a sliced file into the library (same content = same entry).
    pub fn add_archive(&self, src: &Path, name: &str, plate: i64, info: &Value) -> R<String> {
        let aid = file_md5(src)?;
        let dst = self.dir.join(format!("{aid}.3mf"));
        if !dst.is_file() {
            std::fs::copy(src, &dst)?;
        }
        let p = crate::threemf::plate(info, plate);
        let of = |k: &str| p.and_then(|p| p.get(k)).cloned().unwrap_or(Value::Null);
        let (seconds, weight) = (of("seconds"), of("weight_g"));
        let _guard = lock(&self.lock);
        change(&self.path, |db| {
            db.execute(
                "INSERT OR IGNORE INTO archive(id,name,plate,seconds,weight_g,added,prints) VALUES(?,?,?,?,?,?,0)",
                rusqlite::params![aid, name, plate, Bind(&seconds, 4), Bind(&weight, 5), self.hooks.clock.now()],
            )?;
            Ok(())
        })?;
        Ok(aid)
    }

    fn execute(&self, sql: &str, params: impl Params) -> R<()> {
        let _guard = lock(&self.lock);
        change(&self.path, |db| {
            db.execute(sql, params)?;
            Ok(())
        })
    }

    pub fn mark_printed(&self, aid: &str) -> R<()> {
        self.execute("UPDATE archive SET prints=prints+1, last_printed=? WHERE id=?", rusqlite::params![self.hooks.clock.now(), aid])
    }

    pub fn library(&self) -> R<Vec<Value>> {
        let db = open(&self.path)?;
        let found = rows(
            &db,
            "SELECT id,name,plate,seconds,weight_g,added,last_printed,prints FROM archive ORDER BY COALESCE(last_printed,added) DESC",
            [],
        )?;
        let keys = ["id", "name", "plate", "seconds", "weight_g", "added", "last_printed", "prints"];
        Ok(found.into_iter().map(|r| named(r, keys)).collect())
    }

    pub fn delete_archive(&self, aid: &Value) -> R<()> {
        let text = pyv::str_of(aid);
        let file = self.archive_path(&crate::url::text(&text));
        let value = Value::Str(text);
        {
            let _guard = lock(&self.lock);
            change(&self.path, |db| {
                db.execute("DELETE FROM queue WHERE aid=?", [Bind(&value, 1)])?;
                db.execute("DELETE FROM archive WHERE id=?", [Bind(&value, 1)])?;
                Ok(())
            })?;
        }
        if let Some(file) = file {
            std::fs::remove_file(file)?;
        }
        Ok(())
    }

    // ---- queue (never starts by itself: the page asks you) ----

    pub fn queue_add(&self, aid: &str, plate: i64) -> R<i64> {
        let _guard = lock(&self.lock);
        let db = open(&self.path)?;
        let top = rows(&db, "SELECT COALESCE(MAX(pos),0) FROM queue", [])?;
        let top = top.first().and_then(|r| r.first()).map_or(Ok(0.0), pyv::number)?;
        db.execute("INSERT INTO queue(aid,plate,added,pos) VALUES(?,?,?,?)", rusqlite::params![aid, plate, self.hooks.clock.now(), top + 1.0])?;
        Ok(db.last_insert_rowid())
    }

    pub fn queue(&self) -> R<Value> {
        let db = open(&self.path)?;
        let found = rows(
            &db,
            "SELECT q.qid,q.aid,q.plate,a.name,a.seconds,a.weight_g FROM queue q JOIN archive a ON a.id=q.aid ORDER BY q.pos",
            [],
        )?;
        Ok(Value::List(found.into_iter().map(|r| named(r, ["qid", "aid", "plate", "name", "seconds", "weight_g"])).collect()))
    }

    pub fn queue_remove(&self, qid: i64) -> R<()> {
        self.execute("DELETE FROM queue WHERE qid=?", [qid])
    }

    /// Swap with the entry before it.
    pub fn queue_up(&self, qid: i64) -> R<()> {
        let _guard = lock(&self.lock);
        change(&self.path, |db| {
            let found = rows(db, "SELECT qid,pos FROM queue ORDER BY pos", [])?;
            for i in 1..found.len() {
                if pyv::eq(&found[i][0], &Value::int(qid)) {
                    let (before, mine) = (&found[i - 1], &found[i]);
                    db.execute("UPDATE queue SET pos=? WHERE qid=?", [Bind(&before[1], 1), Bind(&mine[0], 2)])?;
                    db.execute("UPDATE queue SET pos=? WHERE qid=?", [Bind(&mine[1], 1), Bind(&before[0], 2)])?;
                }
            }
            Ok(())
        })
    }

    // ---- settings, statistics ----

    fn price_per_kg(&self) -> R<f64> {
        let db = open(&self.path)?;
        let found = rows(&db, "SELECT v FROM settings WHERE k='price_per_kg'", [])?;
        match found.first().and_then(|r| r.first()) {
            None => Ok(DEFAULT_PRICE_PER_KG),
            Some(v) => match pyv::float(v) {
                Ok(f) => Ok(f),
                Err(e) if e.kind == Kind::Value => Ok(DEFAULT_PRICE_PER_KG),
                Err(e) => Err(e),
            },
        }
    }

    pub fn set_price(&self, price: f64) -> R<()> {
        self.execute("INSERT OR REPLACE INTO settings VALUES('price_per_kg',?)", [py::float_repr(price)])
    }

    pub fn stats(&self) -> R<Value> {
        let (jobs, archive) = {
            let db = open(&self.path)?;
            (
                rows(&db, "SELECT name,started,ended,result FROM jobs WHERE ended IS NOT NULL", [])?,
                rows(&db, "SELECT name,weight_g FROM archive ORDER BY COALESCE(last_printed,added)", [])?,
            )
        };
        let mut grams_by_stem: HashMap<Vec<u32>, Value> = HashMap::new();
        for r in &archive {
            let (name, weight) = (&r[0], &r[1]);
            if pyv::truthy(weight) {
                let Value::Str(name) = name else { return fail(Kind::Type, "expected string or bytes-like object") };
                let newline = name.last() == Some(&10);
                let body = &name[..name.len() - usize::from(newline)];
                let ending = py::pystr(".gcode.3mf");
                let mut stem = body.strip_suffix(ending.as_slice()).map_or_else(|| body.to_vec(), <[u32]>::to_vec);
                if newline {
                    stem.push(10);
                }
                grams_by_stem.insert(stem, weight.clone());
            }
        }
        let mut counts: Vec<(Value, i64)> = ["finished", "failed", "stopped"].iter().map(|s| (Value::text(s), 0)).collect();
        let (mut hours, mut grams) = (0.0f64, 0.0f64);
        for r in &jobs {
            let (name, started, ended, result) = (&r[0], &r[1], &r[2], &r[3]);
            match counts.iter_mut().find(|c| pyv::eq(&c.0, result)) {
                Some(c) => c.1 += 1,
                None => counts.push((result.clone(), 1)),
            }
            let took = pyv::number(ended)? - pyv::number(started)?;
            hours += if took > 0.0 { took } else { 0.0 } / 3600.0;
            if pyv::eq(result, &Value::text("finished")) {
                let key = if pyv::truthy(name) { pyv::str_of(name) } else { Vec::new() };
                if let Some(w) = grams_by_stem.get(&key).filter(|w| pyv::truthy(w)) {
                    grams += pyv::number(w)?;
                }
            }
        }
        let n: i64 = counts.iter().map(|c| c.1).sum();
        let price = self.price_per_kg()?;
        let of = |i: usize| Value::int(counts[i].1);
        let whole = |x: f64| py::whole_text(py::round(x)).map(|t| Value::Int(t.into())).ok_or_else(|| Exc::new(Kind::Value, "cannot convert to integer"));
        Ok(object([
            ("prints", Value::int(n)),
            ("finished", of(0)),
            ("failed", of(1)),
            ("stopped", of(2)),
            ("success_pct", if n != 0 { whole(100.0 * counts[0].1 as f64 / n as f64)? } else { Value::Null }),
            ("hours", Value::Float(py::round_n(hours, 1))),
            ("grams", whole(grams)?),
            ("price_per_kg", Value::Float(price)),
            ("cost", Value::Float(py::round_n(grams / 1000.0 * price, 2))),
        ]))
    }

    fn print_hours(&self) -> R<f64> {
        let db = open(&self.path)?;
        let found = rows(&db, "SELECT COALESCE(SUM(MAX(0,ended-started)),0) FROM jobs WHERE ended IS NOT NULL", [])?;
        let total = found.first().and_then(|r| r.first()).map_or(Ok(0.0), pyv::number)?;
        Ok(total / 3600.0)
    }

    // ---- maintenance ----

    /// (hours, [(task, every, left)])
    fn tasks(&self) -> R<Tasks> {
        let hours = self.print_hours()?;
        let db = open(&self.path)?;
        let found = rows(&db, "SELECT task,every,done_at FROM maint ORDER BY every,task", [])?;
        let tasks = found
            .into_iter()
            .map(|r| {
                let left = pyv::number(&r[1])? - (hours - pyv::number(&r[2])?);
                Ok((r[0].clone(), r[1].clone(), py::round_n(left, 1)))
            })
            .collect::<R<_>>()?;
        Ok((hours, tasks))
    }

    pub fn maintenance(&self) -> R<Value> {
        let (hours, tasks) = self.tasks()?;
        let tasks = tasks.into_iter().map(|(t, e, left)| object([("task", t), ("every", e), ("left", Value::Float(left))])).collect();
        Ok(object([("hours", Value::Float(py::round_n(hours, 1))), ("tasks", Value::List(tasks))]))
    }

    pub fn maint_done(&self, task: &Value) -> R<()> {
        let task = Value::Str(pyv::str_of(task));
        let _guard = lock(&self.lock);
        change(&self.path, |db| {
            let hours = self.print_hours()?;
            db.execute("UPDATE maint SET done_at=? WHERE task=?", rusqlite::params![hours, Bind(&task, 2)])?;
            Ok(())
        })
    }

    pub fn maint_every(&self, task: &Value, every: f64) -> R<()> {
        if every <= 0.0 {
            return fail(Kind::Value, "interval must be positive");
        }
        let task = Value::Str(pyv::str_of(task));
        self.execute("UPDATE maint SET every=? WHERE task=?", rusqlite::params![every, Bind(&task, 2)])
    }

    pub fn due(&self) -> R<Vec<Value>> {
        Ok(self.tasks()?.1.into_iter().filter(|t| t.2 <= 0.0).map(|t| t.0).collect())
    }
}
