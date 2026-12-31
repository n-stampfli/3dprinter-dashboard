//! urllib.request.urlopen as the Python server uses it: the same request lines and headers, the same redirects
//! and the same error texts. One request per connection, no proxy.

use crate::net::{self, Conn};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::time::Duration;

/// Answers larger than this are refused (Python reads without a limit).
const MAX_BODY: u64 = 32 << 20;
pub const AGENT: &str = "Python-urllib/3.13";

#[derive(Debug, Clone, PartialEq)]
pub enum Fault {
    /// urllib.error.HTTPError
    Status,
    /// URLError, OSError or ValueError: pill_push calls these "network"
    Network,
    /// http.client's own errors (bad status line, incomplete read)
    Protocol,
}

#[derive(Debug, Clone)]
pub struct Error {
    pub fault: Fault,
    /// str(exception)
    pub text: String,
    /// str(exception.reason or exception)
    pub reason: String,
    pub code: u16,
    /// The body of an HTTPError.
    pub body: Vec<u8>,
}

fn error(fault: Fault, text: impl Into<String>) -> Error {
    let text = text.into();
    Error { fault, reason: text.clone(), text, code: 0, body: Vec::new() }
}

/// URLError(reason): what failed while connecting or sending.
fn url_error(e: &io::Error) -> Error {
    let reason = net::io_text(e);
    Error { fault: Fault::Network, text: format!("<urlopen error {reason}>"), reason, code: 0, body: Vec::new() }
}

fn read_error(e: &io::Error) -> Error {
    error(Fault::Network, net::io_text(e))
}

pub struct Request<'a> {
    pub method: &'a str,
    pub url: &'a str,
    /// Caller's headers, in order. A "User-Agent" replaces urllib's own.
    pub headers: &'a [(&'a str, &'a str)],
    pub body: Option<&'a [u8]>,
    pub timeout: Duration,
    pub loopback_only: bool,
}

struct Target {
    tls: bool,
    netloc: String,
    host: String,
    port: u16,
    path: String,
}

fn target(url: &str) -> Result<Target, Error> {
    let unknown = || error(Fault::Network, format!("unknown url type: '{url}'"));
    let (scheme, rest) = url.split_once(':').ok_or_else(unknown)?;
    let tls = match scheme.to_ascii_lowercase().as_str() {
        "http" => false,
        "https" => true,
        _ => return Err(unknown()),
    };
    let no_host = || error(Fault::Network, "<urlopen error no host given>");
    let rest = rest.strip_prefix("//").ok_or_else(no_host)?;
    let rest = rest.split('#').next().unwrap_or("");
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (netloc, path) = rest.split_at(end);
    if netloc.is_empty() {
        return Err(no_host());
    }
    let (host, port) = match netloc.rfind(':') {
        Some(i) if i > netloc.rfind(']').unwrap_or(0) => (&netloc[..i], &netloc[i + 1..]),
        _ => (netloc, ""),
    };
    let port = match port {
        "" => {
            if tls {
                443
            } else {
                80
            }
        }
        p => p.parse().map_err(|_| error(Fault::Network, format!("nonnumeric port: '{p}'")))?,
    };
    let path = if path.starts_with('/') { path.to_string() } else { format!("/{path}") };
    if netloc.bytes().chain(path.bytes()).any(|b| !(33..127).contains(&b)) {
        return Err(error(Fault::Network, "URL can't contain control characters or spaces"));
    }
    Ok(Target { tls, netloc: netloc.to_string(), host: host.trim_matches(['[', ']']).to_string(), port, path })
}

#[derive(Debug)]
enum Framing {
    Length(u64),
    Chunked(u64),
    Close,
}

/// The answer's body, as http.client.HTTPResponse reads it.
pub struct Body {
    stream: BufReader<Conn>,
    framing: Framing,
    total: u64,
    done: bool,
}

fn incomplete(read: u64, expected: Option<u64>) -> io::Error {
    let more = expected.map_or(String::new(), |n| format!(", {n} more expected"));
    io::Error::new(io::ErrorKind::UnexpectedEof, format!("IncompleteRead({read} bytes read{more})"))
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        let n = match self.framing {
            Framing::Close => self.stream.read(buf)?,
            Framing::Length(0) => 0,
            Framing::Length(left) => {
                let max = buf.len().min(left.try_into().unwrap_or(usize::MAX));
                let n = self.stream.read(&mut buf[..max])?;
                if n == 0 {
                    return Err(incomplete(self.total, Some(left)));
                }
                self.framing = Framing::Length(left - n as u64);
                n
            }
            Framing::Chunked(mut left) => {
                if left == 0 {
                    let line = read_line(&mut self.stream, 65537)?;
                    let size = line.split(|&b| b == b';').next().unwrap_or(&[]);
                    let size = std::str::from_utf8(size).ok().and_then(|s| u64::from_str_radix(s.trim(), 16).ok());
                    let Some(size) = size else { return Err(incomplete(0, None)) };
                    if size == 0 {
                        while !matches!(read_line(&mut self.stream, 65537)?.as_slice(), b"" | b"\r\n" | b"\n") {}
                        self.done = true;
                        return Ok(0);
                    }
                    left = size;
                }
                let max = buf.len().min(left.try_into().unwrap_or(usize::MAX));
                let n = self.stream.read(&mut buf[..max])?;
                if n == 0 {
                    return Err(incomplete(0, None));
                }
                left -= n as u64;
                if left == 0 {
                    let mut end = [0u8; 2];
                    self.stream.read_exact(&mut end).map_err(|_| incomplete(0, None))?;
                }
                self.framing = Framing::Chunked(left);
                n
            }
        };
        self.total += n as u64;
        self.done = n == 0;
        Ok(n)
    }
}

/// readline(limit): through the newline, or at most `limit` bytes.
pub fn read_line(r: &mut impl BufRead, limit: usize) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    r.take(limit as u64).read_until(b'\n', &mut line)?;
    Ok(line)
}

/// HTTPResponse.readline(limit) of a body.
pub struct Lines {
    body: BufReader<Body>,
}

impl Lines {
    pub fn new(body: Body) -> Self {
        Lines { body: BufReader::new(body) }
    }
    pub fn readline(&mut self, limit: usize) -> io::Result<Vec<u8>> {
        read_line(&mut self.body, limit)
    }
    /// read(n): fewer only at the end.
    pub fn read(&mut self, n: usize) -> io::Result<Vec<u8>> {
        let mut data = Vec::new();
        (&mut self.body).take(n as u64).read_to_end(&mut data)?;
        Ok(data)
    }
}

pub struct Response {
    pub code: u16,
    message: String,
    headers: Vec<(String, String)>,
    pub body: Body,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// r.read()
    pub fn read_all(mut self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        match (&mut self.body).take(MAX_BODY + 1).read_to_end(&mut out) {
            Ok(_) if out.len() as u64 > MAX_BODY => Err(error(Fault::Protocol, "answer larger than 32 MB")),
            Ok(_) => Ok(out),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Err(error(Fault::Protocol, e.to_string())),
            Err(e) => Err(read_error(&e)),
        }
    }
}

fn once(t: &Target, method: &str, headers: &[(&str, &str)], body: Option<&[u8]>, timeout: Duration, loopback: bool) -> Result<Response, Error> {
    let stream = net::connect(&t.host, t.port, timeout, loopback).map_err(|e| url_error(&e))?;
    let mut conn = if t.tls {
        Conn::Tls(Box::new(net::tls_connect(stream, &t.host, net::checked_tls()).map_err(|e| url_error(&e))?))
    } else {
        Conn::Plain(stream)
    };
    let own = |name: &str| headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name));
    let mut head = format!("{method} {} HTTP/1.1\r\nAccept-Encoding: identity\r\n", t.path);
    if let Some(body) = body {
        if !own("Content-Type") {
            head.push_str("Content-Type: application/x-www-form-urlencoded\r\n");
        }
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    } else if method == "POST" {
        head.push_str("Content-Length: 0\r\n");
    }
    head.push_str(&format!("Host: {}\r\n", t.netloc));
    if !own("User-Agent") {
        head.push_str(&format!("User-Agent: {AGENT}\r\n"));
    }
    let mut head = head.into_bytes();
    for (name, value) in headers {
        if value.contains(['\r', '\n']) {
            return Err(error(Fault::Network, "Invalid header value"));
        }
        // http.client sends header values as latin-1
        let value: Option<Vec<u8>> = value.chars().map(|c| u8::try_from(u32::from(c)).ok()).collect();
        let Some(value) = value else { return Err(error(Fault::Network, "'latin-1' codec can't encode a header value")) };
        head.extend_from_slice(name.as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(&value);
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"Connection: close\r\n\r\n");
    conn.write_all(&head).and_then(|()| conn.write_all(body.unwrap_or(&[]))).and_then(|()| conn.flush()).map_err(|e| url_error(&e))?;

    let mut stream = BufReader::new(conn);
    let line_of = |stream: &mut BufReader<Conn>| -> Result<String, Error> {
        let line = read_line(stream, 65537).map_err(|e| read_error(&e))?;
        if line.len() > 65536 {
            return Err(error(Fault::Protocol, "got more than 65536 bytes when reading header line"));
        }
        Ok(line.iter().map(|&b| char::from(b)).collect())
    };
    let (code, message, version) = loop {
        let line = line_of(&mut stream)?;
        if line.is_empty() {
            return Err(error(Fault::Network, "Remote end closed connection without response"));
        }
        let mut words = line.split_whitespace();
        let (version, status) = (words.next().unwrap_or(""), words.next());
        let message = words.collect::<Vec<_>>().join(" ");
        let code = status.and_then(|s| s.parse::<u16>().ok()).filter(|c| (100..1000).contains(c));
        let (Some(code), true) = (code, version.starts_with("HTTP/")) else { return Err(error(Fault::Protocol, line)) };
        if code != 100 {
            break (code, message, version.to_string());
        }
        while !matches!(line_of(&mut stream)?.as_str(), "" | "\r\n" | "\n") {}
    };
    if !(version == "HTTP/0.9" || version.starts_with("HTTP/1.")) {
        return Err(error(Fault::Protocol, version));
    }
    let mut got: Vec<(String, String)> = Vec::new();
    for count in 0.. {
        let line = line_of(&mut stream)?;
        if matches!(line.as_str(), "" | "\r\n" | "\n") {
            break;
        }
        if count >= 100 {
            return Err(error(Fault::Protocol, "got more than 100 headers"));
        }
        if line.starts_with([' ', '\t']) {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            got.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let find = |name: &str| got.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
    let framing = if find("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        Framing::Chunked(0)
    } else if method == "HEAD" || matches!(code, 204 | 304) || (100..200).contains(&code) {
        Framing::Length(0)
    } else {
        find("content-length").and_then(|v| v.parse().ok()).map_or(Framing::Close, Framing::Length)
    };
    Ok(Response { code, message, headers: got, body: Body { stream, framing, total: 0, done: false } })
}

/// urlopen(request, timeout=...): the open response, or what urllib raises.
pub fn open(r: Request) -> Result<Response, Error> {
    let mut url = r.url.to_string();
    let mut method = r.method.to_string();
    let mut body = r.body;
    let mut headers: Vec<(&str, &str)> = r.headers.to_vec();
    let mut visited: Vec<String> = Vec::new();
    loop {
        let t = target(&url)?;
        let response = once(&t, &method, &headers, body, r.timeout, r.loopback_only)?;
        let code = response.code;
        if (200..300).contains(&code) {
            return Ok(response);
        }
        let http_error = |response: Response, extra: &str| {
            let text = format!("HTTP Error {}: {}{extra}", response.code, response.message);
            let reason = format!("{}{extra}", response.message);
            let body = response.read_all().unwrap_or_default();
            Error { fault: Fault::Status, text, reason, code, body }
        };
        let get_like = matches!(method.as_str(), "GET" | "HEAD");
        let follow = matches!(code, 301..=303) && (get_like || method == "POST") || matches!(code, 307 | 308) && get_like;
        let location = response.header("location").or_else(|| response.header("uri")).map(str::to_string);
        let (true, Some(location)) = (follow, location) else { return Err(http_error(response, "")) };
        let next = if location.contains("://") {
            location
        } else if let Some(rest) = location.strip_prefix("//") {
            format!("{}://{rest}", if t.tls { "https" } else { "http" })
        } else {
            let base = format!("{}://{}", if t.tls { "https" } else { "http" }, t.netloc);
            if location.starts_with('/') {
                format!("{base}{location}")
            } else {
                let folder = t.path.split('?').next().unwrap_or("/").rsplit_once('/').map_or("", |p| p.0);
                format!("{base}{folder}/{location}")
            }
        };
        let lower = next.to_ascii_lowercase();
        if !["http:", "https:"].iter().any(|s| lower.starts_with(s)) {
            return Err(http_error(response, &format!(" - Redirection to url '{next}' is not allowed")));
        }
        if visited.iter().filter(|v| **v == next).count() >= 4 || visited.len() >= 10 {
            return Err(http_error(response, ""));
        }
        visited.push(next.clone());
        url = next;
        if method == "POST" {
            method = "GET".into();
        }
        body = None;
        headers.retain(|(k, _)| !k.eq_ignore_ascii_case("content-length") && !k.eq_ignore_ascii_case("content-type"));
    }
}
