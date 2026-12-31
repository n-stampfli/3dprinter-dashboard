//! printers/bambu_ftps.py on top of what ftplib does: implicit TLS from the first byte, protected data channel,
//! the data socket closed without waiting for TLS to end, and the size checked on a second connection.
//! The errors are str(exception) or, where that is empty, the exception's name, as the send status shows it.

use crate::client::read_line;
use crate::net::{self, Tls, io_text};
use std::io::{BufReader, Read, Write};
use std::path::Path;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_LINE: usize = 8192;

struct Ftp {
    control: BufReader<Tls>,
    loopback_only: bool,
}

type R<T> = Result<T, String>;

fn io(e: std::io::Error) -> String {
    io_text(&e)
}

impl Ftp {
    fn connect(ip: &str, port: u16, loopback_only: bool) -> R<Ftp> {
        let stream = net::connect(ip, port, TIMEOUT, loopback_only).map_err(io)?;
        let mut config = (*net::printer_tls()).clone();
        config.enable_sni = false;
        let tls = net::tls_connect(stream, ip, std::sync::Arc::new(config)).map_err(io)?;
        let mut ftp = Ftp { control: BufReader::new(tls), loopback_only };
        ftp.response()?;
        Ok(ftp)
    }

    fn line(&mut self) -> R<String> {
        let mut line = match read_line(&mut self.control, MAX_LINE + 1) {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Err("EOFError".into()),
            Err(e) => return Err(io(e)),
        };
        if line.len() > MAX_LINE {
            return Err(format!("got more than {MAX_LINE} bytes"));
        }
        if line.is_empty() {
            return Err("EOFError".into());
        }
        if line.ends_with(b"\r\n") {
            line.truncate(line.len() - 2);
        } else if line.ends_with(b"\r") || line.ends_with(b"\n") {
            line.pop();
        }
        String::from_utf8(line).map_err(|_| "'utf-8' codec can't decode the answer".into())
    }

    /// getresp(): 1xx to 3xx are answers, the rest are errors with the line as text.
    fn response(&mut self) -> R<String> {
        let mut text = self.line()?;
        if text.chars().nth(3) == Some('-') {
            let code: String = text.chars().take(3).collect();
            loop {
                let next = self.line()?;
                text.push('\n');
                text.push_str(&next);
                if text.len() > 64 * 1024 {
                    return Err("answer too long".into());
                }
                if next.starts_with(&code) && next.chars().nth(3) != Some('-') {
                    break;
                }
            }
        }
        if matches!(text.chars().next(), Some('1'..='3')) { Ok(text) } else { Err(text) }
    }

    fn command(&mut self, command: &str) -> R<String> {
        if command.contains(['\r', '\n']) {
            return Err("an illegal newline character should not be contained".into());
        }
        let tls = self.control.get_mut();
        tls.write_all(format!("{command}\r\n").as_bytes()).and_then(|()| tls.flush()).map_err(io)?;
        self.response()
    }

    /// voidcmd: only 2xx will do.
    fn void(&mut self, command: &str) -> R<()> {
        let answer = self.command(command)?;
        if answer.starts_with('2') { Ok(()) } else { Err(answer) }
    }

    fn login(ip: &str, port: u16, code: &str, loopback_only: bool) -> R<Ftp> {
        let mut ftp = Ftp::connect(ip, port, loopback_only)?;
        let mut answer = ftp.command("USER bblp")?;
        if answer.starts_with('3') {
            answer = ftp.command(&format!("PASS {code}"))?;
        }
        if answer.starts_with('3') {
            answer = ftp.command("ACCT ")?;
        }
        if !answer.starts_with('2') {
            return Err(answer);
        }
        ftp.void("PBSZ 0")?;
        ftp.void("PROT P")?;
        Ok(ftp)
    }

    /// transfercmd: passive mode, the data connection to the control connection's address, TLS once the server
    /// has said it starts.
    fn transfer(&mut self, ip: &str, command: &str) -> R<Tls> {
        let answer = self.command("PASV")?;
        if !answer.starts_with("227") {
            return Err(answer);
        }
        let port = passive_port(&answer).ok_or_else(|| answer.clone())?;
        let peer = self.control.get_ref().sock.peer_addr().map_err(io)?.ip().to_string();
        let data = net::connect(&peer, port, TIMEOUT, self.loopback_only).map_err(io)?;
        let mut answer = self.command(command)?;
        if answer.starts_with('2') {
            answer = self.response()?;
        }
        if !answer.starts_with('1') {
            return Err(answer);
        }
        net::tls_connect(data, ip, net::printer_tls()).map_err(io)
    }
}

/// The port in "... (h1,h2,h3,h4,p1,p2)": the first six comma-separated numbers in the line.
fn passive_port(answer: &str) -> Option<u16> {
    let b = answer.as_bytes();
    (0..b.len()).find_map(|start| {
        let mut at = start;
        let mut numbers = [0u64; 6];
        for (i, n) in numbers.iter_mut().enumerate() {
            let digits = b[at..].iter().take_while(|c| c.is_ascii_digit()).count();
            if digits == 0 {
                return None;
            }
            *n = answer[at..at + digits].parse().unwrap_or(u64::MAX);
            at += digits;
            if i < 5 {
                if b.get(at) != Some(&b',') {
                    return None;
                }
                at += 1;
            }
        }
        u16::try_from(numbers[4].checked_mul(256)?.checked_add(numbers[5])?).ok()
    })
}

fn send_file(data: &mut Tls, path: &Path) -> R<()> {
    let mut file = std::fs::File::open(path).map_err(io)?;
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut chunk).map_err(io)?;
        if n == 0 {
            return Ok(());
        }
        data.write_all(&chunk[..n]).and_then(|()| data.flush()).map_err(io)?;
    }
}

/// Upload, then check the printer really holds the whole file. The printer never answers the TLS "close" that
/// ftplib waits for, so the socket is closed plainly and the size verified instead.
pub fn upload(ip: &str, port: u16, code: &str, path: &Path, remote_name: &str, loopback_only: bool) -> R<()> {
    {
        let mut ftp = Ftp::login(ip, port, code, loopback_only)?;
        ftp.void("TYPE I")?;
        let mut data = ftp.transfer(ip, &format!("STOR {remote_name}"))?;
        let sent = send_file(&mut data, path);
        drop(data); // plain close, no TLS end
        sent?;
        let _ = ftp.response(); // "226 transfer complete" (may never come)
    }
    // verify on a fresh connection
    let size = {
        let mut ftp = Ftp::login(ip, port, code, loopback_only)?;
        ftp.void("TYPE I")?;
        let answer = ftp.command(&format!("SIZE {remote_name}"))?;
        match answer.strip_prefix("213") {
            Some(rest) => Some(crate::py::int(&crate::py::pystr(rest)).ok_or("invalid literal for int() with base 10")?),
            None => None,
        }
    };
    let own = std::fs::metadata(path).map_err(io)?.len();
    if size != i64::try_from(own).ok() {
        let has = size.map_or_else(|| "None".to_string(), |n| n.to_string());
        return Err(format!("Upload incomplete: printer has {has} of {own} bytes"));
    }
    Ok(())
}
