//! json.loads and json.dumps as Python does them: NaN and Infinity, integers of any size, lone surrogates,
//! UTF-8/16/32 input, key order, the float text of repr() and ASCII-only output with ", " and ": ".

use crate::py::{self, PyStr};
use std::collections::HashMap;
use std::fmt::Write;

#[derive(PartialEq, Debug, Clone, Default)]
pub enum Value {
    #[default]
    Null,
    Bool(bool),
    /// The digits as written (with "-"): Python integers have no size limit.
    Int(Box<str>),
    Float(f64),
    Str(PyStr),
    List(Vec<Value>),
    Dict(Vec<(PyStr, Value)>),
}

impl Value {
    pub fn int(n: i64) -> Self {
        Value::Int(n.to_string().into())
    }

    pub fn text(s: &str) -> Self {
        Value::Str(py::pystr(s))
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Dict(entries) => entries.iter().find(|(k, _)| k.iter().copied().eq(key.chars().map(u32::from))).map(|e| &e.1),
            _ => None,
        }
    }
}

/// An object in the given order.
pub fn object<const N: usize>(entries: [(&str, Value); N]) -> Value {
    Value::Dict(entries.into_iter().map(|(k, v)| (py::pystr(k), v)).collect())
}

/// Python gives up (RecursionError) at about this depth.
pub const MAX_DEPTH: usize = 9990;
/// Reading, using, printing and freeing a value all recurse. Up to this depth that is safe on the small
/// stacks of the connection threads.
pub const SHALLOW: usize = 200;

#[derive(Debug, PartialEq)]
pub enum Error {
    /// Not JSON: Python raises ValueError; the text is str() of it.
    Invalid(String),
    /// Python crashes on this.
    TooDeep,
}

/// json.detect_encoding + bytes.decode(..., "surrogatepass")
fn decode(b: &[u8]) -> Option<PyStr> {
    let wide = |b: &[u8], size: usize, little: bool| -> Option<PyStr> {
        if !b.len().is_multiple_of(size) {
            return None;
        }
        let units = b.chunks(size).map(|c| {
            let fold = |v: u32, &x: &u8| (v << 8) | u32::from(x);
            if little { c.iter().rev().fold(0, fold) } else { c.iter().fold(0, fold) }
        });
        let mut out: PyStr = Vec::with_capacity(b.len() / size);
        if size == 4 {
            for u in units {
                if u > 0x10ffff {
                    return None;
                }
                out.push(u);
            }
        } else {
            let mut units = units.peekable();
            while let Some(u) = units.next() {
                match units.peek() {
                    Some(&low) if (0xd800..0xdc00).contains(&u) && (0xdc00..0xe000).contains(&low) => {
                        units.next();
                        out.push(0x10000 + ((u - 0xd800) << 10) + (low - 0xdc00));
                    }
                    _ => out.push(u),
                }
            }
        }
        Some(out)
    };
    if let Some(rest) = b.strip_prefix(&[0, 0, 0xfe, 0xff]) {
        return wide(rest, 4, false);
    }
    if let Some(rest) = b.strip_prefix(&[0xff, 0xfe, 0, 0]) {
        return wide(rest, 4, true);
    }
    if let Some(rest) = b.strip_prefix(&[0xfe, 0xff]) {
        return wide(rest, 2, false);
    }
    if let Some(rest) = b.strip_prefix(&[0xff, 0xfe]) {
        return wide(rest, 2, true);
    }
    if let Some(rest) = b.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        return utf8(rest);
    }
    if b.len() >= 4 {
        if b[0] == 0 {
            return if b[1] != 0 { wide(b, 2, false) } else { wide(b, 4, false) };
        }
        if b[1] == 0 {
            return if b[2] != 0 || b[3] != 0 { wide(b, 2, true) } else { wide(b, 4, true) };
        }
    } else if b.len() == 2 {
        if b[0] == 0 {
            return wide(b, 2, false);
        }
        if b[1] == 0 {
            return wide(b, 2, true);
        }
    }
    utf8(b)
}

/// UTF-8 that also lets encoded surrogates through.
fn utf8(mut b: &[u8]) -> Option<PyStr> {
    let mut out: PyStr = Vec::with_capacity(b.len());
    loop {
        match std::str::from_utf8(b) {
            Ok(s) => {
                out.extend(s.chars().map(u32::from));
                return Some(out);
            }
            Err(e) => {
                let (good, rest) = b.split_at(e.valid_up_to());
                out.extend(std::str::from_utf8(good).ok()?.chars().map(u32::from));
                match rest {
                    [0xed, x @ 0xa0..=0xbf, y @ 0x80..=0xbf, ..] => {
                        out.push(0xd000 | (u32::from(x & 0x3f) << 6) | u32::from(y & 0x3f));
                        b = &rest[3..];
                    }
                    _ => return None,
                }
            }
        }
    }
}

/// str(json.JSONDecodeError)
fn at(s: &[u32], message: &str, pos: usize) -> Error {
    let before = &s[..pos.min(s.len())];
    let line = before.iter().filter(|&&c| c == 10).count() + 1;
    let column = before.iter().rposition(|&c| c == 10).map_or(pos + 1, |i| pos - i);
    Error::Invalid(format!("{message}: line {line} column {column} (char {pos})"))
}

/// str(UnicodeDecodeError) of bytes that decode() refused.
fn decode_message(b: &[u8]) -> String {
    let head = |i: usize| b.get(i).copied();
    // (bytes of the mark, unit size, little endian), as json.detect_encoding chooses
    let wide = if b.starts_with(&[0, 0, 0xfe, 0xff]) {
        Some((4, 4, false))
    } else if b.starts_with(&[0xff, 0xfe, 0, 0]) {
        Some((4, 4, true))
    } else if b.starts_with(&[0xfe, 0xff]) {
        Some((2, 2, false))
    } else if b.starts_with(&[0xff, 0xfe]) {
        Some((2, 2, true))
    } else if b.starts_with(&[0xef, 0xbb, 0xbf]) {
        None
    } else if b.len() >= 4 && head(0) == Some(0) {
        Some((0, if head(1) != Some(0) { 2 } else { 4 }, false))
    } else if b.len() >= 4 && head(1) == Some(0) {
        Some((0, if head(2) != Some(0) || head(3) != Some(0) { 2 } else { 4 }, true))
    } else if b.len() == 2 && (head(0) == Some(0) || head(1) == Some(0)) {
        Some((0, 2, head(1) == Some(0)))
    } else {
        None
    };
    if let Some((mark, size, little)) = wide {
        let codec = format!("utf-{}-{}", size * 8, if little { "le" } else { "be" });
        for (n, unit) in b[mark..].chunks(size).enumerate() {
            let pos = mark + n * size;
            if unit.len() < size {
                return format!("'{codec}' codec can't decode byte 0x{:02x} in position {pos}: truncated data", unit[0]);
            }
            let mut bytes = unit.to_vec();
            if little {
                bytes.reverse();
            }
            if size == 4 && bytes.iter().fold(0u32, |v, &x| v << 8 | u32::from(x)) > 0x10ffff {
                return format!("'{codec}' codec can't decode bytes in position {pos}-{}: code point not in range(0x110000)", pos + 3);
            }
        }
        return "cannot decode the body".to_string();
    }
    let start = usize::from(b.starts_with(&[0xef, 0xbb, 0xbf])) * 3;
    let text = &b[start..];
    let mut from = 0;
    while let Err(e) = std::str::from_utf8(&text[from..]) {
        let pos = from + e.valid_up_to();
        // encoded surrogates pass ("surrogatepass")
        if let [0xed, 0xa0..=0xbf, 0x80..=0xbf, ..] = text[pos..] {
            from = pos + 3;
            continue;
        }
        let why = match e.error_len() {
            None => "unexpected end of data",
            Some(_) if (0x80..0xc2).contains(&text[pos]) || text[pos] >= 0xf5 => "invalid start byte",
            Some(_) => "invalid continuation byte",
        };
        return format!("'utf-8' codec can't decode byte 0x{:02x} in position {pos}: {why}", text[pos]);
    }
    "cannot decode the body".to_string()
}

struct Parser<'a> {
    s: &'a [u32],
    i: usize,
    depth: usize,
    max_depth: usize,
}

impl Parser<'_> {
    fn peek(&self) -> u32 {
        self.s.get(self.i).copied().unwrap_or(0)
    }

    fn is(&self, c: u8) -> bool {
        self.peek() == u32::from(c)
    }

    fn eat(&mut self, c: u8) -> bool {
        let found = self.is(c);
        self.i += usize::from(found);
        found
    }

    fn fail<T>(&self, message: &str) -> Result<T, Error> {
        Err(at(self.s, message, self.i))
    }

    fn space(&mut self) {
        while matches!(self.peek(), 9 | 10 | 13 | 32) {
            self.i += 1;
        }
    }

    fn word(&mut self, w: &str) -> bool {
        let found = self.s[self.i..].len() >= w.len() && w.bytes().zip(&self.s[self.i..]).all(|(a, &b)| u32::from(a) == b);
        if found {
            self.i += w.len();
        }
        found
    }

    fn value(&mut self) -> Result<Value, Error> {
        match char::from_u32(self.peek()).unwrap_or('\0') {
            '"' => Ok(Value::Str(self.string()?)),
            '{' => self.nested(Self::dict),
            '[' => self.nested(Self::list),
            _ if self.word("null") => Ok(Value::Null),
            _ if self.word("true") => Ok(Value::Bool(true)),
            _ if self.word("false") => Ok(Value::Bool(false)),
            _ if self.word("NaN") => Ok(Value::Float(f64::NAN)),
            _ if self.word("Infinity") => Ok(Value::Float(f64::INFINITY)),
            _ if self.word("-Infinity") => Ok(Value::Float(f64::NEG_INFINITY)),
            _ => self.number(),
        }
    }

    fn nested(&mut self, read: fn(&mut Self) -> Result<Value, Error>) -> Result<Value, Error> {
        self.depth += 1;
        if self.depth > self.max_depth {
            return Err(Error::TooDeep);
        }
        self.i += 1;
        let value = read(self);
        self.depth -= 1;
        value
    }

    fn list(&mut self) -> Result<Value, Error> {
        let mut items = Vec::new();
        self.space();
        if self.eat(b']') {
            return Ok(Value::List(items));
        }
        loop {
            self.space();
            items.push(self.value()?);
            self.space();
            if self.eat(b']') {
                // A body holds up to 180,000 small lists and objects: spare room in each would add up.
                items.shrink_to_fit();
                return Ok(Value::List(items));
            }
            if !self.is(b',') {
                return self.fail("Expecting ',' delimiter");
            }
            self.comma_before(b']', "Illegal trailing comma before end of array")?;
        }
    }

    fn comma_before(&mut self, close: u8, message: &str) -> Result<(), Error> {
        let comma = self.i;
        self.i += 1;
        self.space();
        if self.is(close) {
            return Err(at(self.s, message, comma));
        }
        Ok(())
    }

    /// A repeated key keeps its first position and takes the last value.
    fn dict(&mut self) -> Result<Value, Error> {
        let mut entries: Vec<(PyStr, Value)> = Vec::new();
        let mut seen: HashMap<PyStr, usize> = HashMap::new();
        self.space();
        if self.eat(b'}') {
            return Ok(Value::Dict(entries));
        }
        loop {
            self.space();
            if !self.is(b'"') {
                return self.fail("Expecting property name enclosed in double quotes");
            }
            let key = self.string()?;
            self.space();
            if !self.eat(b':') {
                return self.fail("Expecting ':' delimiter");
            }
            self.space();
            let value = self.value()?;
            match seen.get(&key) {
                Some(&at) => entries[at].1 = value,
                None => {
                    seen.insert(key.clone(), entries.len());
                    entries.push((key, value));
                }
            }
            self.space();
            if self.eat(b'}') {
                entries.shrink_to_fit();
                return Ok(Value::Dict(entries));
            }
            if !self.is(b',') {
                return self.fail("Expecting ',' delimiter");
            }
            self.comma_before(b'}', "Illegal trailing comma before end of object")?;
        }
    }

    fn hex4(&self, at: usize) -> Option<u32> {
        let part = self.s.get(at..at + 4)?;
        part.iter().try_fold(0, |v, &c| Some(v * 16 + char::from_u32(c)?.to_digit(16)?))
    }

    fn string(&mut self) -> Result<PyStr, Error> {
        let open = self.i;
        self.i += 1;
        let mut out = Vec::new();
        loop {
            let Some(&c) = self.s.get(self.i) else { return Err(at(self.s, "Unterminated string starting at", open)) };
            self.i += 1;
            match c {
                34 => {
                    out.shrink_to_fit();
                    return Ok(out);
                }
                0..32 => return Err(at(self.s, "Invalid control character at", self.i - 1)),
                92 => {
                    let Some(&e) = self.s.get(self.i) else { return Err(at(self.s, "Unterminated string starting at", open)) };
                    self.i += 1;
                    out.push(match char::from_u32(e) {
                        Some('"') => 34,
                        Some('\\') => 92,
                        Some('/') => 47,
                        Some('b') => 8,
                        Some('f') => 12,
                        Some('n') => 10,
                        Some('r') => 13,
                        Some('t') => 9,
                        Some('u') => {
                            let bad = |s: &[u32], i: usize| at(s, "Invalid \\uXXXX escape", i);
                            let mut u = self.hex4(self.i).ok_or_else(|| bad(self.s, self.i - 1))?;
                            self.i += 4;
                            if (0xd800..0xdc00).contains(&u) && self.s.get(self.i..self.i + 2) == Some(&[92, 117]) {
                                let low = self.hex4(self.i + 2).ok_or_else(|| bad(self.s, self.i + 1))?;
                                if (0xdc00..0xe000).contains(&low) {
                                    u = 0x10000 + ((u - 0xd800) << 10) + (low - 0xdc00);
                                    self.i += 6;
                                }
                            }
                            u
                        }
                        _ => return Err(at(self.s, "Invalid \\escape", self.i - 2)),
                    });
                }
                c => out.push(c),
            }
        }
    }

    fn digits(&mut self) -> usize {
        let start = self.i;
        while (48..=57).contains(&self.peek()) {
            self.i += 1;
        }
        self.i - start
    }

    fn number(&mut self) -> Result<Value, Error> {
        let start = self.i;
        self.eat(b'-');
        if !self.eat(b'0') && self.digits() == 0 {
            return Err(at(self.s, "Expecting value", start));
        }
        let mut float = false;
        let mark = self.i;
        if self.eat(b'.') {
            if self.digits() > 0 {
                float = true;
            } else {
                self.i = mark;
            }
        }
        let mark = self.i;
        if self.eat(b'e') || self.eat(b'E') {
            if !self.eat(b'-') {
                self.eat(b'+');
            }
            if self.digits() > 0 {
                float = true;
            } else {
                self.i = mark;
            }
        }
        let text: String = self.s[start..self.i].iter().map(|&c| c as u8 as char).collect();
        if float {
            text.parse().map(Value::Float).map_err(|_| at(self.s, "Expecting value", start))
        } else if text.trim_start_matches('-').len() > 4300 {
            // Python's limit for int from text: a ValueError
            Err(Error::Invalid(format!(
                "Exceeds the limit (4300 digits) for integer string conversion: value has {} digits; use sys.set_int_max_str_digits() to increase the limit",
                text.trim_start_matches('-').len()
            )))
        } else {
            Ok(Value::Int(text.into()))
        }
    }
}

/// json.loads(str)
pub fn loads_str(s: &[u32]) -> Result<Value, Error> {
    if s.first() == Some(&0xfeff) {
        return Err(at(s, "Unexpected UTF-8 BOM (decode using utf-8-sig)", 0));
    }
    parse(s, MAX_DEPTH)
}

/// json.loads(bytes)
pub fn loads(bytes: &[u8]) -> Result<Value, Error> {
    loads_within(bytes, MAX_DEPTH)
}

/// json.loads(bytes), giving up (TooDeep) beyond `max_depth` levels of lists and objects. The parser itself
/// counts them, so nothing in a text or an encoding can make the value deeper than the limit.
pub fn loads_within(bytes: &[u8], max_depth: usize) -> Result<Value, Error> {
    let s = decode(bytes).ok_or_else(|| Error::Invalid(decode_message(bytes)))?;
    parse(&s, max_depth)
}

fn parse(s: &[u32], max_depth: usize) -> Result<Value, Error> {
    let mut p = Parser { s, i: 0, depth: 0, max_depth };
    p.space();
    let value = p.value()?;
    p.space();
    if p.i == s.len() { Ok(value) } else { p.fail("Extra data") }
}

fn write_str(s: &[u32], out: &mut String) {
    out.push('"');
    for &c in s {
        match c {
            34 => out.push_str("\\\""),
            92 => out.push_str("\\\\"),
            8 => out.push_str("\\b"),
            12 => out.push_str("\\f"),
            10 => out.push_str("\\n"),
            13 => out.push_str("\\r"),
            9 => out.push_str("\\t"),
            32..127 => out.push(c as u8 as char),
            0x10000.. => {
                let v = c - 0x10000;
                let _ = write!(out, "\\u{:04x}\\u{:04x}", 0xd800 + (v >> 10), 0xdc00 + (v & 0x3ff));
            }
            _ => {
                let _ = write!(out, "\\u{c:04x}");
            }
        }
    }
    out.push('"');
}

fn write(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Int(digits) => out.push_str(digits),
        Value::Float(f) if f.is_nan() => out.push_str("NaN"),
        Value::Float(f) if f.is_infinite() => out.push_str(if *f > 0.0 { "Infinity" } else { "-Infinity" }),
        Value::Float(f) => out.push_str(&py::float_repr(*f)),
        Value::Str(s) => write_str(s, out),
        Value::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write(item, out);
            }
            out.push(']');
        }
        Value::Dict(entries) => {
            out.push('{');
            for (i, (key, item)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_str(key, out);
                out.push_str(": ");
                write(item, out);
            }
            out.push('}');
        }
    }
}

/// json.dumps(value)
pub fn dumps(v: &Value) -> String {
    let mut out = String::new();
    write(v, &mut out);
    out
}
