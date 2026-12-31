//! ET.fromstring: an XML reader that accepts what expat (with namespaces) accepts for elements and attributes,
//! into one flat list in document order. Nothing recurses, so nesting depth is no limit, as in Python.
//! Refused although Python reads them: encodings other than UTF-8, UTF-16, ASCII and Latin-1; a DTD with
//! attribute defaults; entities whose text contains markup.

use crate::exc::{Exc, Kind, R, fail};
use std::collections::HashMap;

/// The bounds of `parse`, whose one user is slice_info.config. Python reads more; a slicer writes a few thousand
/// elements and attributes, some tens of KB of values and some twenty names, without namespaces.
const PARSE_NODES: usize = 1_000_000;
/// Bytes of attribute values: they are copied into the answer to an upload, which outlives the reading.
const PARSE_VALUES: usize = 4 << 20;
/// Bytes of all distinct names together, namespace included (64 more per name): each is held twice.
const PARSE_NAMES: usize = 1 << 20;
const TOO_MUCH: &str = "This file's slice_info.config holds far more than a slicer writes, so it was not read. Export the file again from the slicer.";
const MAX_EXPANSION: usize = 8 << 20;
const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";

#[derive(Clone, Copy)]
struct Node {
    tag: u32,
    attrs: u32,
    n_attrs: u32,
    /// The index after the last descendant.
    end: u32,
}

#[derive(Default)]
pub struct Doc {
    nodes: Vec<Node>,
    attrs: Vec<(u32, u32, u32)>, // name, start and length in `values`
    values: String,
    names: Vec<String>,
    /// With `parse_compact`, per node: what had been kept when it opened and when it closed.
    marks: Vec<[[u32; 2]; 2]>,
}

/// The elements `parse_compact` hands over instead of keeping them in the document.
pub trait Leaves {
    /// How many of each of two kinds are kept so far.
    fn counts(&self) -> [u32; 2];
    /// True: the element with this local name is kept here, and needs no node if it is empty.
    fn take<'a>(&mut self, local: &str, get: &dyn Fn(&str) -> Option<&'a str>) -> R<bool>;
    /// The error for a document that would take too much memory.
    fn full(&self) -> Exc;
}

/// What `parse_compact` keeps of everything else, over all the documents that share one `Kept`: elements and
/// attributes together, and the bytes of attribute values and names.
const MAX_KEPT: usize = 500_000;
const MAX_KEPT_TEXT: usize = 16 << 20;
/// Namespace bindings and entities of one document and the length of a namespace, and, in a compact document,
/// distinct names and the length of each.
const MAX_NAMES: usize = 1000;
const MAX_NAME: usize = 1024;
/// UTF-16 and Latin-1 grow when converted: only small documents in them.
const MAX_CONVERTED: usize = 32 << 20;

/// What the documents read so far have kept.
#[derive(Default)]
pub struct Kept {
    nodes: usize,
    text: usize,
}

/// The bounds of one document.
struct Limit {
    /// Elements and attributes that are still free.
    nodes: usize,
    /// Bytes of values, of names, and of both together.
    values_max: usize,
    names_max: usize,
    text: usize,
    /// The bytes of the names and of the entity texts held so far.
    names: usize,
    entities: usize,
    full: (Kind, String),
}

impl Doc {
    /// What was kept while this element was open: a range of each kind.
    pub fn kept(&self, i: usize) -> [std::ops::Range<usize>; 2] {
        let [open, close] = self.marks[i];
        [open[0] as usize..close[0] as usize, open[1] as usize..close[1] as usize]
    }
    pub fn len(&self) -> usize {
        self.nodes.len()
    }
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
    /// "local" or "{uri}local"
    pub fn tag(&self, i: usize) -> &str {
        &self.names[self.nodes[i].tag as usize]
    }
    pub fn local(&self, i: usize) -> &str {
        let t = self.tag(i);
        t.rsplit_once('}').map_or(t, |p| p.1)
    }
    pub fn get(&self, i: usize, name: &str) -> Option<&str> {
        let n = self.nodes[i];
        self.attrs[n.attrs as usize..(n.attrs + n.n_attrs) as usize]
            .iter()
            .find(|a| self.names[a.0 as usize] == name)
            .map(|a| &self.values[a.1 as usize..(a.1 + a.2) as usize])
    }
    /// element.iter(): the element and everything below it, in document order.
    pub fn iter(&self, i: usize) -> std::ops::Range<usize> {
        i..self.nodes[i].end as usize
    }
    pub fn children(&self, i: usize) -> impl Iterator<Item = usize> + '_ {
        let end = self.nodes[i].end as usize;
        let mut next = i + 1;
        std::iter::from_fn(move || {
            (next < end).then(|| {
                let this = next;
                next = self.nodes[this].end as usize;
                this
            })
        })
    }
}

fn bad<T>(what: &str) -> R<T> {
    fail(Kind::Parse, what)
}

fn is_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..)
}

fn name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || c == ':'
        || (!c.is_ascii() && matches!(c, '\u{c0}'..='\u{d6}' | '\u{d8}'..='\u{f6}' | '\u{f8}'..='\u{2ff}' | '\u{370}'..='\u{37d}'
            | '\u{37f}'..='\u{1fff}' | '\u{200c}'..='\u{200d}' | '\u{2070}'..='\u{218f}' | '\u{2c00}'..='\u{2fef}'
            | '\u{3001}'..='\u{d7ff}' | '\u{f900}'..='\u{fdcf}' | '\u{fdf0}'..='\u{fffd}'))
}

fn name_char(c: char) -> bool {
    name_start(c) || c.is_ascii_digit() || c == '-' || c == '.' || c == '\u{b7}' || matches!(c, '\u{300}'..='\u{36f}' | '\u{203f}'..='\u{2040}')
}

/// None: a document that would have to be converted and is longer than `max_converted`.
fn decode(mut data: Vec<u8>, max_converted: usize) -> R<Option<String>> {
    let utf16 = |b: &[u8], little: bool| -> R<String> {
        if !b.len().is_multiple_of(2) {
            return bad("partial character");
        }
        let units = b.chunks(2).map(|c| if little { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) });
        char::decode_utf16(units).collect::<Result<String, _>>().or_else(|_| bad("not well-formed (invalid token)"))
    };
    let wide = if let Some(rest) = data.strip_prefix(&[0xff, 0xfe]) {
        Some((rest, true))
    } else if let Some(rest) = data.strip_prefix(&[0xfe, 0xff]) {
        Some((rest, false))
    } else if data.starts_with(&[b'<', 0]) {
        Some((&data[..], true))
    } else if data.starts_with(&[0, b'<']) {
        Some((&data[..], false))
    } else {
        None
    };
    if let Some((rest, little)) = wide {
        return if data.len() > max_converted { Ok(None) } else { utf16(rest, little).map(Some) };
    }
    let body = data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&data);
    let mut latin = false;
    let mut ascii = false;
    if body.starts_with(b"<?xml") {
        let end = body.windows(2).position(|w| w == b"?>").unwrap_or(0);
        let head = String::from_utf8_lossy(&body[..end.min(4096)]);
        if let Some(rest) = head.split_once("encoding").map(|p| p.1) {
            let rest = rest.trim_start().strip_prefix('=').unwrap_or("").trim_start();
            let mut parts = rest.splitn(3, ['"', '\'']);
            let name = parts.nth(1).unwrap_or("").to_ascii_lowercase();
            match name.as_str() {
                "utf-8" | "utf8" => {}
                "us-ascii" | "ascii" => ascii = true,
                "iso-8859-1" | "latin-1" | "latin1" | "iso_8859-1" => latin = body.len() == data.len(),
                _ => return bad("unknown encoding"),
            }
        }
    }
    if latin {
        return Ok((body.len() <= max_converted).then(|| body.iter().map(|&b| char::from(b)).collect()));
    }
    if ascii && !body.is_ascii() {
        return bad("not well-formed (invalid token)");
    }
    // without the byte order mark, and without a second copy of the document
    let skip = data.len() - body.len();
    data.drain(..skip);
    String::from_utf8(data).map(Some).or_else(|_| bad("not well-formed (invalid token)"))
}

struct Parser<'a> {
    s: &'a str,
    i: usize,
    doc: Doc,
    interned: HashMap<String, u32>,
    entities: HashMap<String, Option<String>>,
    expanded: usize,
    limit: Limit,
}

impl<'a> Parser<'a> {
    /// The error for a document that would take too much memory.
    fn full(&self) -> Exc {
        Exc::new(self.limit.full.0, self.limit.full.1.clone())
    }
    /// Values and names together are over what is left, also when every value is empty.
    fn over_text(&self) -> bool {
        let (l, values) = (&self.limit, self.doc.values.len());
        values > l.values_max || l.names > l.names_max || values + l.names > l.text
    }
    /// How long `values` may get.
    fn values_room(&self) -> usize {
        self.limit.values_max.min(self.limit.text.saturating_sub(self.limit.names))
    }
    fn rest(&self) -> &'a str {
        &self.s[self.i..]
    }
    fn eat(&mut self, t: &str) -> bool {
        let found = self.rest().starts_with(t);
        if found {
            self.i += t.len();
        }
        found
    }
    fn space(&mut self) -> bool {
        let n = self.rest().len() - self.rest().trim_start_matches([' ', '\t', '\r', '\n']).len();
        self.i += n;
        n > 0
    }
    fn name(&mut self) -> R<&'a str> {
        let rest = self.rest();
        if !rest.chars().next().is_some_and(name_start) {
            return bad("not well-formed (invalid token)");
        }
        let n = rest.find(|c: char| !name_char(c)).unwrap_or(rest.len());
        self.i += n;
        Ok(&rest[..n])
    }
    fn until(&mut self, end: &str) -> R<&'a str> {
        let rest = self.rest();
        let Some(n) = rest.find(end) else { return bad("unclosed token") };
        self.i += n + end.len();
        Ok(&rest[..n])
    }
    fn quoted(&mut self) -> R<&'a str> {
        let q = if self.eat("\"") {
            "\""
        } else if self.eat("'") {
            "'"
        } else {
            return bad("not well-formed (invalid token)");
        };
        self.until(q)
    }
    fn comment(&mut self) -> R<()> {
        let body = self.until("--")?;
        let _ = body;
        if !self.eat(">") {
            return bad("not well-formed (invalid token)");
        }
        Ok(())
    }
    fn pi(&mut self) -> R<()> {
        let target = self.name()?;
        if target.eq_ignore_ascii_case("xml") {
            return bad("XML or text declaration not at start of entity");
        }
        if !self.eat("?>") {
            if !self.space() {
                return bad("not well-formed (invalid token)");
            }
            self.until("?>")?;
        }
        Ok(())
    }
    fn declaration(&mut self) -> R<()> {
        if !(self.rest().starts_with("<?xml") && self.rest()[5..].starts_with([' ', '\t', '\r', '\n'])) {
            return Ok(());
        }
        self.i += 5;
        let mut seen = 0;
        loop {
            let spaced = self.space();
            if self.eat("?>") {
                break;
            }
            if !spaced {
                return bad("XML declaration not well-formed");
            }
            let key = self.name()?;
            self.space();
            if !self.eat("=") {
                return bad("XML declaration not well-formed");
            }
            self.space();
            let value = self.quoted()?;
            let order = match key {
                "version" if value.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b)) => 1,
                "encoding" => 2,
                "standalone" if matches!(value, "yes" | "no") => 3,
                _ => return bad("XML declaration not well-formed"),
            };
            if order <= seen || (seen == 0 && order != 1) {
                return bad("XML declaration not well-formed");
            }
            seen = order;
        }
        if seen == 0 {
            return bad("XML declaration not well-formed");
        }
        Ok(())
    }

    fn character(&self, body: &str) -> R<char> {
        let value = if let Some(hex) = body.strip_prefix("#x") {
            (!hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| u32::from_str_radix(hex, 16).ok()).flatten()
        } else {
            let dec = &body[1..];
            (!dec.is_empty() && dec.bytes().all(|b| b.is_ascii_digit())).then(|| dec.parse().ok()).flatten()
        };
        match value.and_then(char::from_u32).filter(|&c| is_char(c)) {
            Some(c) => Ok(c),
            None => bad("reference to invalid character number"),
        }
    }

    /// Appends the text of "&...;" (the "&" already taken) to `out`.
    fn reference(&mut self, out: &mut String) -> R<()> {
        let rest = self.rest();
        let Some(n) = rest.bytes().take(1024).position(|b| b == b';') else { return bad("not well-formed (invalid token)") };
        let body = &rest[..n];
        self.i += n + 1;
        if body.starts_with('#') {
            out.push(self.character(body)?);
            return Ok(());
        }
        match body {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            name => match self.entities.get(name) {
                Some(Some(text)) => {
                    self.expanded += text.len();
                    if self.expanded > MAX_EXPANSION {
                        return bad("limit on input amplification factor breached");
                    }
                    out.push_str(text);
                }
                _ => return bad("undefined entity"),
            },
        }
        Ok(())
    }

    fn doctype(&mut self) -> R<()> {
        if !self.space() {
            return bad("syntax error");
        }
        self.name()?;
        let spaced = self.space();
        if spaced && self.eat("SYSTEM") {
            self.space();
            self.quoted()?;
        } else if spaced && self.eat("PUBLIC") {
            self.space();
            self.quoted()?;
            self.space();
            self.quoted()?;
        }
        self.space();
        if self.eat("[") {
            loop {
                self.space();
                if self.eat("]") {
                    break;
                }
                if self.eat("<!--") {
                    self.comment()?;
                } else if self.eat("<?") {
                    self.pi()?;
                } else if self.eat("<!ENTITY") {
                    self.entity()?;
                } else if self.eat("<!ATTLIST") || self.eat("<!ELEMENT") || self.eat("<!NOTATION") {
                    let attlist = self.s[..self.i].ends_with("ATTLIST");
                    loop {
                        match self.rest().chars().next() {
                            Some('>') => break,
                            Some('"' | '\'') => {
                                self.quoted()?;
                                if attlist {
                                    return bad("attribute defaults are not supported");
                                }
                            }
                            Some(c) => self.i += c.len_utf8(),
                            None => return bad("unclosed token"),
                        }
                    }
                    self.i += 1;
                } else {
                    return bad("syntax error");
                }
            }
            self.space();
        }
        if !self.eat(">") {
            return bad("syntax error");
        }
        Ok(())
    }

    fn entity(&mut self) -> R<()> {
        if !self.space() {
            return bad("syntax error");
        }
        let parameter = self.eat("%");
        if parameter {
            self.space();
        }
        let name = self.name()?;
        if !self.space() {
            return bad("syntax error");
        }
        let value = if self.rest().starts_with(['"', '\'']) {
            let raw = self.quoted()?;
            if raw.contains(['<', '&', '%']) {
                return bad("entities with markup are not supported");
            }
            Some(raw)
        } else {
            self.until(">")?;
            self.i -= 1;
            None
        };
        self.space();
        if !self.eat(">") {
            return bad("syntax error");
        }
        if !parameter && !self.entities.contains_key(name) {
            // counted as they are read: a DTD can declare millions before the first element
            let held = self.entities.len();
            self.limit.entities += value.map_or(0, str::len);
            if held >= MAX_NAMES || name.len() > MAX_NAME || self.limit.entities > self.limit.values_max.min(self.limit.text) {
                return Err(self.full());
            }
            self.entities.insert(name.to_string(), value.map(str::to_string));
        }
        Ok(())
    }

    fn misc(&mut self) -> R<bool> {
        self.space();
        if self.eat("<!--") {
            self.comment()?;
        } else if self.eat("<?") {
            self.pi()?;
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    fn intern(&mut self, name: String) -> u32 {
        if let Some(&id) = self.interned.get(&name) {
            return id;
        }
        let id = self.doc.names.len() as u32;
        // held twice, here and in the map, while the document is read
        self.limit.names += name.len() + 64;
        self.doc.names.push(name.clone());
        self.interned.insert(name, id);
        id
    }

    /// An attribute value: references replaced, white space normalised. `out` grows to `most` bytes at most.
    fn value(&mut self, out: &mut String, most: usize) -> R<()> {
        let quote = match self.rest().chars().next() {
            Some(q @ ('"' | '\'')) => q,
            _ => return bad("not well-formed (invalid token)"),
        };
        self.i += 1;
        loop {
            let rest = self.rest();
            let Some(n) = rest.find([quote, '&', '<', '\t', '\r', '\n']) else { return bad("unclosed token") };
            // before it is copied: one value can be as long as the document
            if n > most.saturating_sub(out.len()) {
                return Err(self.full());
            }
            out.push_str(&rest[..n]);
            self.i += n + 1;
            match rest.as_bytes()[n] {
                b'&' => {
                    self.reference(out)?;
                    if out.len() > most {
                        return Err(self.full());
                    }
                }
                b'<' => return bad("not well-formed (invalid token)"),
                b'\r' => {
                    self.eat("\n");
                    out.push(' ');
                }
                b'\t' | b'\n' => out.push(' '),
                _ => return Ok(()),
            }
        }
    }
}

pub fn parse(data: &[u8]) -> R<Doc> {
    let Some(text) = decode(data.to_vec(), usize::MAX)? else { return bad("document too large") };
    parse_text(text, None, &mut Kept::default())
}

/// As `parse`, but the elements `leaves` takes are not kept in the document, and what is kept is bounded:
/// `kept` is what the other documents of the same file hold already, and this one is added to it.
pub fn parse_compact(data: Vec<u8>, leaves: &mut dyn Leaves, kept: &mut Kept) -> R<Doc> {
    let Some(text) = decode(data, MAX_CONVERTED)? else { return Err(leaves.full()) };
    parse_text(text, Some(leaves), kept)
}

fn parse_text(text: String, mut leaves: Option<&mut dyn Leaves>, kept: &mut Kept) -> R<Doc> {
    let limit = match leaves.as_ref().map(|l| l.full()) {
        // saturating: a case the checks miss leaves nothing for the next document, not everything
        Some(full) => Limit {
            nodes: MAX_KEPT.saturating_sub(kept.nodes),
            values_max: usize::MAX,
            names_max: usize::MAX,
            text: MAX_KEPT_TEXT.saturating_sub(kept.text),
            names: 0,
            entities: 0,
            full: (full.kind, full.msg),
        },
        None => Limit {
            nodes: PARSE_NODES,
            values_max: PARSE_VALUES,
            names_max: PARSE_NAMES,
            text: usize::MAX,
            names: 0,
            entities: 0,
            full: (Kind::TooMuch, TOO_MUCH.into()),
        },
    };
    let most = limit.nodes;
    if !text.chars().all(is_char) {
        return bad("not well-formed (invalid token)");
    }
    if text.len() > u32::MAX as usize {
        return bad("document too large");
    }
    let mut p = Parser { s: &text, i: 0, doc: Doc::default(), interned: HashMap::new(), entities: HashMap::new(), expanded: 0, limit };
    p.declaration()?;
    let mut seen_doctype = false;
    loop {
        if p.misc()? {
            continue;
        }
        if !seen_doctype && p.eat("<!DOCTYPE") {
            seen_doctype = true;
            p.doctype()?;
            continue;
        }
        break;
    }
    // open elements: (node index, name as written, namespace bindings before it)
    let mut open: Vec<(usize, &str, usize)> = Vec::new();
    let mut spaces: Vec<(&str, String)> = vec![("xml", XML_NS.to_string())];
    let mut scratch = String::new();
    loop {
        if !p.eat("<") {
            return bad("no element found");
        }
        // a start tag
        if p.doc.nodes.len() + p.doc.attrs.len() >= most {
            return Err(p.full());
        }
        let raw = p.name()?;
        let bindings = spaces.len();
        let mut plain: Vec<(&str, usize, usize)> = Vec::new();
        let first_value = p.doc.values.len();
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let empty = loop {
            let spaced = p.space();
            if p.eat("/>") {
                break true;
            }
            if p.eat(">") {
                break false;
            }
            if !spaced {
                return bad("not well-formed (invalid token)");
            }
            let key = p.name()?;
            p.space();
            if !p.eat("=") {
                return bad("not well-formed (invalid token)");
            }
            p.space();
            if !seen.insert(key) {
                return bad("duplicate attribute");
            }
            if key == "xmlns" || key.starts_with("xmlns:") {
                scratch.clear();
                p.value(&mut scratch, MAX_NAME)?;
                let prefix = key.strip_prefix("xmlns:").unwrap_or("");
                if key != "xmlns" && (scratch.is_empty() || prefix.is_empty() || prefix.contains(':') || prefix == "xmlns") {
                    return bad("must not undeclare prefix");
                }
                if spaces.len() >= MAX_NAMES {
                    return Err(p.full());
                }
                spaces.push((prefix, scratch.clone()));
            } else {
                let mut values = std::mem::take(&mut p.doc.values);
                let from = values.len();
                let done = p.value(&mut values, p.values_room());
                let n = values.len() - from;
                p.doc.values = values;
                done?;
                // the nodes too, and the one this tag is about to become
                if p.doc.nodes.len() + p.doc.attrs.len() + plain.len() + 1 >= most {
                    return Err(p.full());
                }
                plain.push((key, from, n));
            }
        };
        // names, now that this element's namespaces are known
        let expand = |name: &str, spaces: &[(&str, String)], element: bool| -> R<String> {
            let (prefix, local) = match name.split_once(':') {
                Some((p, l)) => (p, l),
                None => ("", name),
            };
            if (name.contains(':') && (prefix.is_empty() || local.is_empty())) || local.contains(':') || !local.chars().next().is_some_and(name_start) {
                return bad("not well-formed (invalid token)");
            }
            if prefix.is_empty() && !element {
                return Ok(local.to_string());
            }
            match spaces.iter().rev().find(|s| s.0 == prefix) {
                Some((_, uri)) if !uri.is_empty() => Ok(format!("{{{uri}}}{local}")),
                _ if prefix.is_empty() => Ok(local.to_string()),
                _ => fail(Kind::Parse, "unbound prefix"),
            }
        };
        if let Some(l) = &leaves
            && (p.doc.names.len() >= MAX_NAMES || raw.len() > MAX_NAME || p.entities.len() > MAX_NAMES || plain.iter().any(|a| a.0.len() > MAX_NAME))
        {
            return Err(l.full());
        }
        let tag = expand(raw, &spaces, true)?;
        let tag = p.intern(tag);
        let attrs = p.doc.attrs.len() as u32;
        let mut expanded = std::collections::HashSet::new();
        for (key, from, n) in &plain {
            let name = expand(key, &spaces, false)?;
            let id = p.intern(name);
            // one tag can name thousands, each as long as its namespace
            if p.over_text() {
                return Err(p.full());
            }
            if !expanded.insert(id) {
                return bad("duplicate attribute");
            }
            p.doc.attrs.push((id, *from as u32, *n as u32));
        }
        if p.over_text() {
            return Err(p.full());
        }
        let node = p.doc.nodes.len();
        let n_attrs = plain.len() as u32;
        let mut before = [0, 0];
        let mut taken = false;
        if let Some(l) = leaves.as_deref_mut() {
            before = l.counts();
            // the root is always a node
            if node > 0 {
                let name = p.doc.names[tag as usize].as_str();
                let local = name.rsplit_once('}').map_or(name, |n| n.1);
                let doc = &p.doc;
                taken = l.take(local, &|key| {
                    doc.attrs[attrs as usize..]
                        .iter()
                        .find(|a| doc.names[a.0 as usize] == key)
                        .map(|a| &doc.values[a.1 as usize..(a.1 + a.2) as usize])
                })?;
            }
        }
        if taken && empty {
            p.doc.attrs.truncate(attrs as usize);
            p.doc.values.truncate(first_value);
        } else {
            p.doc.nodes.push(Node { tag, attrs, n_attrs, end: node as u32 + 1 });
            if let Some(l) = &leaves {
                p.doc.marks.push([before, l.counts()]);
            }
        }
        if empty {
            spaces.truncate(bindings);
        } else {
            open.push((node, raw, bindings));
        }
        // content up to the next start tag
        loop {
            if open.is_empty() {
                while p.misc()? {}
                if p.i == p.s.len() {
                    if leaves.is_some() {
                        let l = &p.limit;
                        kept.nodes += p.doc.nodes.len() + p.doc.attrs.len();
                        kept.text += p.doc.values.len() + l.names;
                        p.doc.nodes.shrink_to_fit();
                        p.doc.attrs.shrink_to_fit();
                        p.doc.values.shrink_to_fit();
                        p.doc.marks.shrink_to_fit();
                    }
                    return Ok(p.doc);
                }
                return bad("junk after document element");
            }
            let rest = p.rest();
            let Some(n) = rest.find(['<', '&']) else { return bad("no element found") };
            if rest[..n].contains("]]>") {
                return bad("not well-formed (invalid token)");
            }
            p.i += n;
            if p.eat("&") {
                scratch.clear();
                p.reference(&mut scratch)?;
            } else if p.eat("<!--") {
                p.comment()?;
            } else if p.eat("<![CDATA[") {
                p.until("]]>")?;
            } else if p.eat("<?") {
                p.pi()?;
            } else if p.eat("</") {
                let name = p.name()?;
                p.space();
                if !p.eat(">") {
                    return bad("not well-formed (invalid token)");
                }
                let Some((node, raw, bindings)) = open.pop() else { return bad("not well-formed (invalid token)") };
                if raw != name {
                    return bad("mismatched tag");
                }
                p.doc.nodes[node].end = p.doc.nodes.len() as u32;
                if let Some(l) = &leaves {
                    p.doc.marks[node][1] = l.counts();
                }
                spaces.truncate(bindings);
            } else {
                break;
            }
        }
    }
}

