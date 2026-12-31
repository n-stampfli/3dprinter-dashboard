//! os.path.basename/splitext and urllib.parse (urlparse, unquote, parse_qs) as the Python servers use them.

use crate::py::PyStr;

/// os.path.basename (posix): what follows the last "/".
pub fn basename(p: &[u32]) -> &[u32] {
    p.rsplit(|&c| c == 47).next().unwrap_or(p)
}

/// os.path.splitext (posix): a name of only dots before the last dot has no extension.
pub fn splitext(p: &[u32]) -> (&[u32], &[u32]) {
    let start = p.iter().rposition(|&c| c == 47).map_or(0, |i| i + 1);
    if let Some(dot) = p.iter().rposition(|&c| c == 46)
        && dot >= start
        && p[start..dot].iter().any(|&c| c != 46)
    {
        return (&p[..dot], &p[dot..]);
    }
    (p, &[])
}

pub struct Url {
    pub path: Vec<char>,
    pub query: Vec<char>,
}

/// urllib.parse.urlparse, as far as the servers use it (path and query). None where Python raises ValueError.
pub fn urlparse(url: &str) -> Option<Url> {
    let url: String = url.trim_start_matches(|c: char| c <= ' ').chars().filter(|&c| !matches!(c, '\t' | '\r' | '\n')).collect();
    let mut rest: &str = &url;
    let mut scheme = String::new();
    if let Some(i) = url.find(':')
        && i > 0
        && url.as_bytes()[0].is_ascii_alphabetic()
        && url[..i].bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        scheme = url[..i].to_ascii_lowercase();
        rest = &url[i + 1..];
    }
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        let netloc = &after[..end];
        rest = &after[end..];
        if netloc.contains('[') != netloc.contains(']') || (netloc.contains('[') && !bracket_ok(netloc)) {
            return None;
        }
    }
    let rest = rest.split('#').next().unwrap_or("");
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let mut path = path.to_string();
    // urlparse (not urlsplit) also cuts ";params" off the last segment, for schemes that have them.
    const PARAMS: [&str; 15] =
        ["", "ftp", "hdl", "prospero", "http", "imap", "https", "shttp", "rtsp", "rtspu", "sip", "sips", "mms", "sftp", "tel"];
    if PARAMS.contains(&scheme.as_str()) && path.contains(';') {
        let from = path.rfind('/').unwrap_or(0);
        if let Some(i) = path[from..].find(';') {
            path.truncate(from + i);
        }
    }
    Some(Url { path: path.chars().collect(), query: query.chars().collect() })
}

/// urllib's check of a "[...]" host: an IPv6 address (or a future form "v1.x").
fn bracket_ok(netloc: &str) -> bool {
    let host_port = netloc.rsplit('@').next().unwrap_or("");
    let Some((before, rest)) = host_port.split_once('[') else { return false };
    let Some((host, after)) = rest.split_once(']') else { return false };
    if !before.is_empty() || !(after.is_empty() || after.starts_with(':')) {
        return false;
    }
    if let Some(v) = host.strip_prefix('v') {
        return v.split_once('.').is_some_and(|(a, b)| !a.is_empty() && a.bytes().all(|c| c.is_ascii_hexdigit()) && !b.is_empty());
    }
    let (address, zone) = host.split_once('%').map_or((host, None), |(a, z)| (a, Some(z)));
    address.parse::<std::net::Ipv6Addr>().is_ok() && zone.is_none_or(|z| !z.is_empty() && !z.contains('%'))
}

/// urllib.parse.unquote with errors="replace"
pub fn unquote(s: &[char]) -> PyStr {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if !s[i].is_ascii() {
            out.push(u32::from(s[i]));
            i += 1;
            continue;
        }
        // a run of ASCII: percent-decode into bytes, then UTF-8 with replacement
        let mut bytes = Vec::new();
        while i < s.len() && s[i].is_ascii() {
            if s[i] == '%'
                && i + 2 < s.len()
                && let (Some(a), Some(b)) = (s[i + 1].to_digit(16), s[i + 2].to_digit(16))
            {
                bytes.push((a * 16 + b) as u8);
                i += 3;
            } else {
                bytes.push(s[i] as u8);
                i += 1;
            }
        }
        out.extend(String::from_utf8_lossy(&bytes).chars().map(u32::from));
    }
    out
}

/// parse_qs(query).get(name)[0]: the first non-empty value of that name.
pub fn query_first(query: &[char], name: &str) -> Option<PyStr> {
    let plus = |s: &[char]| s.iter().map(|&c| if c == '+' { ' ' } else { c }).collect::<Vec<_>>();
    query.split(|&c| c == '&').find_map(|pair| {
        let at = pair.iter().position(|&c| c == '=')?;
        let value = &pair[at + 1..];
        if value.is_empty() {
            return None;
        }
        unquote(&plus(&pair[..at])).into_iter().eq(name.chars().map(u32::from)).then(|| unquote(&plus(value)))
    })
}

/// A str as UTF-8 text; lone surrogates cannot be written.
pub fn text(s: &[u32]) -> String {
    s.iter().map(|&c| char::from_u32(c).unwrap_or('\u{fffd}')).collect()
}
