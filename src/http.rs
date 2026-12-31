//! What Python's BaseHTTPRequestHandler does with a connection: HTTP/1.0, one request each, its request parsing,
//! its error pages and its headers. Python waits for ever on a silent client; here a connection that sends or takes
//! nothing for `STALL` is closed.

use crate::clock::{Clock, Wall};
use crate::py;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Shutdown, TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

pub const SERVER: &str = "BaseHTTP/0.6 Python/3.13.5";
const MAX_LINE: usize = 65536;
/// http.client's limit; the blank line at the end counts.
const MAX_HEADER_LINES: usize = 100;
const MAX_CONNECTIONS: usize = 512;
const STALL: Duration = Duration::from_secs(60);
/// The whole request head has to arrive within this time.
const HEAD_DEADLINE: Duration = Duration::from_secs(120);

pub trait Stream: Read + Write + Send {
    fn set_up(&self) -> io::Result<()>;
    fn close_write(&self);
}

impl Stream for TcpStream {
    fn set_up(&self) -> io::Result<()> {
        self.set_read_timeout(Some(STALL))?;
        self.set_write_timeout(Some(STALL))
    }
    fn close_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }
}

impl Stream for UnixStream {
    fn set_up(&self) -> io::Result<()> {
        self.set_read_timeout(Some(STALL))?;
        self.set_write_timeout(Some(STALL))
    }
    fn close_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }
}

#[derive(Default, Clone)]
pub struct Peer {
    pub ip: Option<IpAddr>,
    /// SO_PEERCRED of a Unix socket.
    pub uid: Option<u32>,
}

/// Header lines as email.parser keeps them: latin-1, first of a name wins.
#[derive(Default)]
pub struct Headers(Vec<(String, String)>);

impl Headers {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.iter().find(|h| h.0.eq_ignore_ascii_case(name)).map(|h| h.1.as_str())
    }

    /// get(name, "")
    pub fn text(&self, name: &str) -> &str {
        self.get(name).unwrap_or("")
    }

    /// The different Content-Length values.
    fn lengths_differ(&self) -> bool {
        let mut all = self.0.iter().filter(|h| h.0.eq_ignore_ascii_case("Content-Length")).map(|h| h.1.trim());
        let first = all.next();
        all.any(|v| Some(v) != first)
    }

    fn parse(raw: &[u8]) -> Headers {
        let text: String = raw.iter().map(|&b| char::from(b)).collect();
        // universal newlines: \r\n, \r or \n end a line
        let mut lines = Vec::new();
        let mut rest = text.as_str();
        while !rest.is_empty() {
            let end = rest.find(['\r', '\n']).map_or(rest.len(), |i| i + if rest[i..].starts_with("\r\n") { 2 } else { 1 });
            lines.push(&rest[..end]);
            rest = &rest[end..];
        }
        let mut out: Vec<(String, String)> = Vec::new();
        let mut current: Option<(String, String)> = None;
        for line in lines {
            if line.starts_with([' ', '\t']) {
                if let Some(c) = current.as_mut() {
                    c.1.push_str(line);
                }
                continue;
            }
            let colon = line.find(|c: char| !('!'..='~').contains(&c) || c == ':').filter(|&i| line[i..].starts_with(':'));
            if colon.is_none() && !line.starts_with("From ") {
                break; // the header block ends here; what follows is body to the parser
            }
            out.extend(current.take());
            match colon {
                Some(i) if i > 0 => current = Some((line[..i].to_string(), line[i + 1..].trim_start_matches([' ', '\t']).to_string())),
                _ => {} // "From " line or a nameless header: skipped
            }
        }
        out.extend(current);
        for h in &mut out {
            let len = h.1.trim_end_matches(['\r', '\n']).len();
            h.1.truncate(len);
        }
        Headers(out)
    }
}

pub struct Exchange {
    pub method: String,
    /// self.path: latin-1 characters, a leading "//" collapsed.
    pub path: String,
    pub headers: Headers,
    pub peer: Peer,
    /// HTTP/0.9: the answer is the body alone.
    bare: bool,
    reader: BufReader<Box<dyn Stream>>,
    clock: Arc<dyn Clock>,
    pub sent: bool,
}

/// Why a body could not be read.
pub enum BodyError {
    /// The client sent nothing more for a long time.
    Stalled,
    TooLarge,
    Io,
    /// rfile.read(n) raises: ValueError below -1, OverflowError above sys.maxsize.
    Negative,
    Huge,
}

impl Exchange {
    /// rfile.read(length) in pieces: until `length` bytes or the end of the stream. A negative length reads to the
    /// end, as Python does. Each piece goes to `take`.
    pub fn read_pieces(&mut self, length: i64, mut take: impl FnMut(&[u8]) -> io::Result<()>) -> Result<(), PieceError> {
        let mut left = u64::try_from(length).unwrap_or(u64::MAX);
        let mut chunk = vec![0u8; 64 * 1024];
        while left > 0 {
            let want = usize::try_from(left.min(chunk.len() as u64)).unwrap_or(chunk.len());
            match self.reader.read(&mut chunk[..want]) {
                Ok(0) => break,
                Ok(n) => {
                    take(&chunk[..n]).map_err(PieceError::Sink)?;
                    left -= n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    return Err(PieceError::Source(BodyError::Stalled));
                }
                Err(_) => return Err(PieceError::Source(BodyError::Io)),
            }
        }
        Ok(())
    }

    /// The whole body of a small request.
    pub fn read_body(&mut self, length: i64, limit: usize) -> Result<Vec<u8>, BodyError> {
        if length < -1 {
            return Err(BodyError::Negative);
        }
        if length == i64::MAX {
            return Err(BodyError::Huge);
        }
        let mut out = Vec::new();
        let result = self.read_pieces(length, |piece| {
            if out.len() + piece.len() > limit {
                return Err(io::Error::other("too large"));
            }
            out.extend_from_slice(piece);
            Ok(())
        });
        match result {
            Ok(()) => Ok(out),
            Err(PieceError::Sink(_)) => Err(BodyError::TooLarge),
            Err(PieceError::Source(e)) => Err(e),
        }
    }

    fn date(&self) -> String {
        let now = self.clock.now().floor() as i64;
        let w = Wall::of_seconds(now);
        let day = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][usize::try_from(now.div_euclid(86400).rem_euclid(7)).unwrap_or(0)];
        let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
            [usize::try_from(w.mo - 1).unwrap_or(0).min(11)];
        format!("{day}, {:02} {month} {:04} {} GMT", w.d, w.y, w.hms())
    }

    fn head(&self, code: u16, message: &str, headers: &[(&str, &str)]) -> Vec<u8> {
        if self.bare {
            return Vec::new();
        }
        let mut out = format!("HTTP/1.0 {code} {message}\r\nServer: {SERVER}\r\nDate: {}\r\n", self.date());
        for (name, value) in headers {
            out.push_str(name);
            out.push_str(": ");
            out.push_str(value);
            out.push_str("\r\n");
        }
        out.push_str("\r\n");
        // latin-1, as Python encodes header lines
        out.chars().map(|c| u8::try_from(u32::from(c)).unwrap_or(b'?')).collect()
    }

    /// Status line and headers; the body follows with `write`.
    pub fn start(&mut self, code: u16, headers: &[(&str, &str)]) -> io::Result<()> {
        let head = self.head(code, reason(code), headers);
        self.sent = true;
        self.write(&head)
    }

    pub fn write(&mut self, data: &[u8]) -> io::Result<()> {
        let stream = self.reader.get_mut();
        stream.write_all(data)?;
        stream.flush()
    }

    /// BaseHTTPRequestHandler.send_error
    fn send_error(&mut self, code: u16, message: Option<&str>, explain: Option<&str>) {
        let message = message.unwrap_or_else(|| reason(code)).to_string();
        let explain = explain.map_or_else(|| long_reason(code).to_string(), str::to_string);
        let escape = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        let body = format!(
            "<!DOCTYPE HTML>\n<html lang=\"en\">\n    <head>\n        <meta charset=\"utf-8\">\n        <title>Error response</title>\n    </head>\n    <body>\n        <h1>Error response</h1>\n        <p>Error code: {code}</p>\n        <p>Message: {}.</p>\n        <p>Error code explanation: {code} - {}.</p>\n    </body>\n</html>\n",
            escape(&message),
            escape(&explain)
        );
        let length = body.len().to_string();
        let headers = [("Connection", "close"), ("Content-Type", "text/html;charset=utf-8"), ("Content-Length", length.as_str())];
        let mut out = self.head(code, &message, &headers);
        if self.method != "HEAD" {
            out.extend_from_slice(body.as_bytes());
        }
        self.sent = true;
        let _ = self.write(&out);
    }

    /// One line including its end, at most `limit` bytes.
    fn line(&mut self, limit: usize, deadline: Instant) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        while out.len() < limit {
            if Instant::now() > deadline {
                return None;
            }
            let buf = match self.reader.fill_buf() {
                Ok(b) => b,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
            };
            if buf.is_empty() {
                break;
            }
            let room = buf.len().min(limit - out.len());
            let (n, done) = match buf[..room].iter().position(|&b| b == b'\n') {
                Some(i) => (i + 1, true),
                None => (room, false),
            };
            out.extend_from_slice(&buf[..n]);
            self.reader.consume(n);
            if done {
                break;
            }
        }
        Some(out)
    }

    /// parse_request; false when the request was answered or dropped here.
    fn parse(&mut self, methods: &[&str]) -> bool {
        let deadline = Instant::now() + HEAD_DEADLINE;
        self.bare = false;
        let Some(raw) = self.line(MAX_LINE + 1, deadline) else { return false };
        if raw.len() > MAX_LINE {
            self.send_error(414, None, None);
            return false;
        }
        if raw.is_empty() {
            return false;
        }
        self.bare = true; // until a version is read
        let line: String = raw.iter().map(|&b| char::from(b)).collect();
        let line = line.trim_end_matches(['\r', '\n']);
        let words: Vec<&str> = line.split(|c: char| py::is_space(c.into())).filter(|w| !w.is_empty()).collect();
        let repr = |s: &str| crate::url::text(&py::repr(&crate::json::Value::text(s)));
        if words.is_empty() {
            return false;
        }
        if words.len() >= 3 {
            let version = words[words.len() - 1];
            let parsed = version.strip_prefix("HTTP/").and_then(|v| {
                let (major, minor) = v.split_once('.')?;
                let ok = |s: &str| !s.is_empty() && s.len() <= 10 && s.bytes().all(|b| b.is_ascii_digit());
                (ok(major) && ok(minor)).then(|| major.parse::<u64>().unwrap_or(0))
            });
            let Some(major) = parsed else {
                self.send_error(400, Some(&format!("Bad request version ({})", repr(version))), None);
                return false;
            };
            if major >= 2 {
                self.send_error(505, Some(&format!("Invalid HTTP version ({})", &version[5..])), None);
                return false;
            }
            // send_response writes no header lines for this exact word
            self.bare = version == "HTTP/0.9";
        }
        if words.len() < 2 || words.len() > 3 {
            self.send_error(400, Some(&format!("Bad request syntax ({})", repr(line))), None);
            return false;
        }
        if words.len() == 2 && words[0] != "GET" {
            self.send_error(400, Some(&format!("Bad HTTP/0.9 request type ({})", repr(words[0]))), None);
            return false;
        }
        self.method = words[0].to_string();
        self.path = words[1].to_string();
        if self.path.starts_with("//") {
            self.path = format!("/{}", self.path.trim_start_matches('/'));
        }
        let mut block = Vec::new();
        for count in 1.. {
            let Some(line) = self.line(MAX_LINE + 1, deadline) else { return false };
            if line.len() > MAX_LINE {
                self.send_error(431, Some("Line too long"), Some(&format!("got more than {MAX_LINE} bytes when reading header line")));
                return false;
            }
            if count > MAX_HEADER_LINES {
                self.send_error(431, Some("Too many headers"), Some(&format!("got more than {MAX_HEADER_LINES} headers")));
                return false;
            }
            if matches!(line.as_slice(), b"\r\n" | b"\n" | b"") {
                break;
            }
            block.extend_from_slice(&line);
        }
        self.headers = Headers::parse(&block);
        if !methods.contains(&self.method.as_str()) {
            self.send_error(501, Some(&format!("Unsupported method ({})", repr(&self.method))), None);
            return false;
        }
        // Python takes the first of two different lengths; here the request is refused.
        if self.headers.lengths_differ() {
            self.send_error(400, Some("Conflicting Content-Length headers"), None);
            return false;
        }
        true
    }
}

pub enum PieceError {
    Source(BodyError),
    Sink(io::Error),
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Content Too Large",
        414 => "URI Too Long",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "",
    }
}

fn long_reason(code: u16) -> &'static str {
    match code {
        400 => "Bad request syntax or unsupported method",
        414 => "URI is too long",
        501 => "Server does not support this operation",
        505 => "Cannot fulfill request",
        _ => "",
    }
}

/// How many connections are being served.
#[derive(Default)]
struct Slots {
    used: Mutex<usize>,
    freed: Condvar,
}

impl Slots {
    fn take(&self) {
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        while *used >= MAX_CONNECTIONS {
            used = self.freed.wait(used).unwrap_or_else(PoisonError::into_inner);
        }
        *used += 1;
    }
    fn give(&self) {
        *self.used.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        self.freed.notify_one();
    }
}

struct Slot(Arc<Slots>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.give();
    }
}

pub type Handler = Arc<dyn Fn(&mut Exchange) + Send + Sync>;

fn serve_one(stream: Box<dyn Stream>, peer: Peer, clock: Arc<dyn Clock>, methods: &[&str], handler: &Handler) {
    let mut x = Exchange {
        method: String::new(),
        path: String::new(),
        headers: Headers::default(),
        peer,
        bare: false,
        reader: BufReader::with_capacity(8192, stream),
        clock,
        sent: false,
    };
    if x.parse(methods) {
        // a panic in a handler must not take the server with it
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(&mut x)));
        if done.is_err() && !x.sent {
            let body = br#"{"error": "internal error"}"#;
            let length = body.len().to_string();
            if x.start(500, &[("Content-Type", "application/json"), ("Content-Length", &length)]).is_ok() {
                let _ = x.write(body);
            }
        }
    }
    x.reader.get_ref().close_write();
}

/// Request threads need room for deeply nested JSON.
fn spawn(slots: &Arc<Slots>, work: impl FnOnce() + Send + 'static) {
    slots.take();
    let slot = Slot(slots.clone());
    let started = std::thread::Builder::new().stack_size(crate::STACK).spawn(move || {
        let _slot = slot;
        work();
    });
    drop(started); // no thread: the connection is dropped, and its slot with it
}

pub fn serve_tcp(listener: TcpListener, clock: Arc<dyn Clock>, methods: &'static [&'static str], handler: Handler) {
    let slots = Arc::new(Slots::default());
    loop {
        let Ok((stream, address)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        let (clock, handler) = (clock.clone(), handler.clone());
        spawn(&slots, move || {
            if stream.set_up().is_ok() {
                let peer = Peer { ip: Some(address.ip()), uid: None };
                serve_one(Box::new(stream), peer, clock, methods, &handler);
            }
        });
    }
}

pub fn serve_unix(listener: UnixListener, clock: Arc<dyn Clock>, methods: &'static [&'static str], handler: Handler) {
    let slots = Arc::new(Slots::default());
    loop {
        let Ok((stream, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        let (clock, handler) = (clock.clone(), handler.clone());
        spawn(&slots, move || {
            if stream.set_up().is_ok() {
                let uid = rustix::net::sockopt::socket_peercred(&stream).ok().map(|c| c.uid.as_raw());
                serve_one(Box::new(stream), Peer { ip: None, uid }, clock, methods, &handler);
            }
        });
    }
}
