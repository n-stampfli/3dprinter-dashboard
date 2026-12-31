//! The MQTT 3.1.1 client the printer needs, behaving like paho-mqtt 2.2.0 as printers/bambu.py uses it.
//! Why its own and not a crate: what happens to a command around a lost connection has to be exactly paho's
//! (rumqttc and others keep requests and send them again after a reconnect, which would repeat a print command).
//!
//! The rules taken from paho (checked by running it against the pretend printer):
//! - publish while there is no connection: fails at once, nothing is kept;
//! - publish just before a break is noticed: the message waits; if it was not written it is dropped at the next
//!   reconnect (2 s or more later) and the caller gets "The connection was lost." It is never sent later;
//! - wait_for_publish(10) running out is not an error; the message stays queued for this connection only;
//! - reconnect delay 2 s doubling to 30 s, back to 2 s after an accepted CONNECT; keepalive 30 s with ping.
//!
//! On purpose unlike paho: every connection has a number, and a command names the connection its checks were made on.
//! It is queued for that connection only, or not at all.

use crate::net;
use rustls::{ClientConnection, pki_types::ServerName};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const KEEPALIVE: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// A printer report is some 20 KB; anything beyond this is not one.
const MAX_PACKET: usize = 8 << 20;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The outcome of one publish: None while it waits.
#[derive(Default)]
struct Token {
    done: Mutex<Option<Result<(), &'static str>>>,
    cond: Condvar,
}

impl Token {
    fn finish(&self, result: Result<(), &'static str>) {
        lock(&self.done).get_or_insert(result);
        self.cond.notify_all();
    }
}

struct Packet {
    bytes: Vec<u8>,
    token: Option<Arc<Token>>,
}

/// One TCP connection with its TLS state.
struct Link {
    sock: TcpStream,
    tls: Mutex<ClientConnection>,
}

struct State {
    link: Option<Arc<Link>>,
    /// Counts the connections: the number of the latest one.
    connection: u64,
    queue: VecDeque<Packet>,
    mid: u16,
    /// The reader got bytes that rustls wants to answer.
    flush_tls: bool,
    last_out: Instant,
    ping_sent: Option<Instant>,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

pub trait Events: Send + Sync {
    /// The broker accepted the connection.
    fn connected(&self);
    fn disconnected(&self);
    fn message(&self, payload: &[u8]);
}

pub struct Client {
    shared: Arc<Shared>,
}

/// Why a publish was not queued.
pub enum Refused {
    NotConnected,
    /// There is a connection, but not the one the caller named.
    OtherConnection,
}

/// A publish that was queued.
pub struct Handed(Arc<Token>);

impl Handed {
    /// wait_for_publish(10): running out is not an error.
    pub fn wait(self) -> Result<(), String> {
        let done = lock(&self.0.done);
        let (done, _) = self
            .0
            .cond
            .wait_timeout_while(done, Duration::from_secs(10), |d| d.is_none())
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match *done {
            Some(Err(why)) => Err(format!("Message publish failed: {why}")),
            _ => Ok(()),
        }
    }
}

fn remaining(mut n: usize, out: &mut Vec<u8>) {
    loop {
        let mut b = (n % 128) as u8;
        n /= 128;
        if n > 0 {
            b |= 128;
        }
        out.push(b);
        if n == 0 {
            break;
        }
    }
}

fn packet(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![kind];
    remaining(body.len(), &mut out);
    out.extend_from_slice(body);
    out
}

fn text(s: &str, out: &mut Vec<u8>) {
    out.extend_from_slice(&u16::try_from(s.len()).unwrap_or(u16::MAX).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
}

impl Client {
    fn next_mid(state: &mut State) -> u16 {
        state.mid = if state.mid == u16::MAX { 1 } else { state.mid + 1 };
        state.mid
    }

    /// The number of the current connection (of the latest one while there is none).
    pub fn connection(&self) -> u64 {
        lock(&self.shared.state).connection
    }

    /// Queues one publish with QoS 0 for the given connection (None: whichever there is). Nothing is kept if that
    /// connection is not the current one.
    pub fn hand(&self, on: Option<u64>, topic: &str, payload: &str) -> Result<Handed, Refused> {
        let token = Arc::new(Token::default());
        {
            let mut state = lock(&self.shared.state);
            Self::next_mid(&mut state);
            if state.link.is_none() {
                return Err(Refused::NotConnected);
            }
            if on.is_some_and(|n| n != state.connection) {
                return Err(Refused::OtherConnection);
            }
            let mut body = Vec::new();
            text(topic, &mut body);
            body.extend_from_slice(payload.as_bytes());
            state.queue.push_back(Packet { bytes: packet(0x30, &body), token: Some(token.clone()) });
        }
        self.shared.wake.notify_all();
        Ok(Handed(token))
    }

    /// publish() without waiting (the pushall).
    pub fn publish_nowait(&self, topic: &str, payload: &str) {
        let _ = self.hand(None, topic, payload);
    }

    pub fn subscribe(&self, topic: &str) {
        let mut state = lock(&self.shared.state);
        let mid = Self::next_mid(&mut state);
        let mut body = mid.to_be_bytes().to_vec();
        text(topic, &mut body);
        body.push(0);
        if state.link.is_some() {
            state.queue.push_back(Packet { bytes: packet(0x82, &body), token: None });
        }
        drop(state);
        self.shared.wake.notify_all();
    }

    /// connect_async + loop_start: a thread that connects, reads, pings and reconnects for good.
    pub fn start(host: String, port: u16, username: &str, password: String, loopback_only: bool, events: impl FnOnce(Client) -> Arc<dyn Events>) {
        let shared = Arc::new(Shared {
            state: Mutex::new(State { link: None, connection: 0, queue: VecDeque::new(), mid: 0, flush_tls: false, last_out: Instant::now(), ping_sent: None }),
            wake: Condvar::new(),
        });
        let events = events(Client { shared: shared.clone() });
        let mut body = Vec::new();
        text("MQTT", &mut body);
        body.extend_from_slice(&[4, 0xc2]); // 3.1.1; user name, password, clean session
        body.extend_from_slice(&(KEEPALIVE.as_secs() as u16).to_be_bytes());
        text("", &mut body);
        text(username, &mut body);
        text(&password, &mut body);
        let connect = packet(0x10, &body);
        std::thread::Builder::new().stack_size(crate::STACK)
            .name("mqtt".into())
            .stack_size(16 << 20)
            .spawn(move || run(&shared, &*events, &host, port, &connect, loopback_only))
            .expect("start the MQTT thread");
    }
}

fn open(host: &str, port: u16, loopback_only: bool) -> std::io::Result<Arc<Link>> {
    let mut sock = net::connect(host, port, CONNECT_TIMEOUT, loopback_only)?;
    let name = ServerName::try_from(host.to_string()).map_err(|_| std::io::Error::other("bad host name"))?;
    let mut tls = ClientConnection::new(net::printer_tls(), name).map_err(std::io::Error::other)?;
    while tls.is_handshaking() {
        tls.complete_io(&mut sock)?;
    }
    tls.set_buffer_limit(None);
    sock.set_read_timeout(Some(Duration::from_millis(250)))?;
    sock.set_write_timeout(None)?;
    Ok(Arc::new(Link { sock, tls: Mutex::new(tls) }))
}

/// Writes the queue of one connection, in order. It alone takes TLS records out of rustls.
fn writer(shared: &Shared, link: &Arc<Link>) {
    loop {
        let item = {
            let mut state = lock(&shared.state);
            loop {
                if !state.link.as_ref().is_some_and(|l| Arc::ptr_eq(l, link)) {
                    return;
                }
                if let Some(p) = state.queue.pop_front() {
                    break Some(p);
                }
                if state.flush_tls {
                    state.flush_tls = false;
                    break None;
                }
                state = shared.wake.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let mut wire = Vec::new();
        let encrypted = {
            let mut tls = lock(&link.tls);
            let ok = item.as_ref().is_none_or(|p| tls.writer().write_all(&p.bytes).is_ok());
            while ok && tls.wants_write() {
                if tls.write_tls(&mut wire).is_err() {
                    break;
                }
            }
            ok
        };
        let written = encrypted && (&link.sock).write_all(&wire).is_ok();
        let mut state = lock(&shared.state);
        if written {
            state.last_out = Instant::now();
            drop(state);
            if let Some(token) = item.and_then(|p| p.token) {
                token.finish(Ok(()));
            }
        } else {
            // paho keeps it at the head of the queue until the reconnect drops it
            if let Some(p) = item {
                state.queue.push_front(p);
            }
            drop(state);
            let _ = link.sock.shutdown(Shutdown::Both);
            return;
        }
    }
}

fn send(shared: &Shared, bytes: Vec<u8>) {
    lock(&shared.state).queue.push_back(Packet { bytes, token: None });
    shared.wake.notify_all();
}

/// Reads one connection until it ends. Returns whether the broker had accepted it.
fn read(shared: &Shared, events: &dyn Events, link: &Link) -> bool {
    let mut accepted = false;
    let mut plain: Vec<u8> = Vec::new();
    let mut wire = vec![0u8; 16 * 1024];
    let mut held: Vec<(u16, Vec<u8>)> = Vec::new(); // QoS 2 messages until released
    let mut last_in = Instant::now();
    loop {
        let mut closed = false; // the other side ended TLS (close_notify)
        match (&link.sock).read(&mut wire) {
            Ok(0) => return accepted,
            Ok(n) => {
                let mut rest = &wire[..n];
                while !rest.is_empty() {
                    let mut tls = lock(&link.tls);
                    if tls.read_tls(&mut rest).is_err() {
                        return accepted;
                    }
                    let Ok(state) = tls.process_new_packets() else { return accepted };
                    let ready = state.plaintext_bytes_to_read();
                    let at = plain.len();
                    plain.resize(at + ready, 0);
                    if tls.reader().read_exact(&mut plain[at..]).is_err() {
                        return accepted;
                    }
                    let answer = tls.wants_write();
                    closed = state.peer_has_closed();
                    drop(tls);
                    if answer {
                        lock(&shared.state).flush_tls = true;
                        shared.wake.notify_all();
                    }
                    // after it read_tls() takes nothing any more: what is left in `rest` would never go away
                    if closed {
                        break;
                    }
                }
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted) => {}
            Err(_) => return accepted,
        }
        // every complete packet
        let mut at = 0;
        while at < plain.len() {
            let mut length = 0usize;
            let mut used = 1;
            let complete = loop {
                let Some(&b) = plain.get(at + used) else { break false };
                length += usize::from(b & 127) << (7 * (used - 1));
                used += 1;
                if b & 128 == 0 {
                    break true;
                }
                if used > 4 {
                    return accepted;
                }
            };
            if complete && length > MAX_PACKET {
                return accepted;
            }
            if !complete || plain.len() - at - used < length {
                break;
            }
            let first = plain[at];
            let body = &plain[at + used..at + used + length];
            at += used + length;
            last_in = Instant::now();
            match first >> 4 {
                2 if body.len() >= 2 && body[1] == 0 => {
                    accepted = true;
                    events.connected();
                }
                3 => {
                    if body.len() < 2 {
                        return accepted;
                    }
                    let topic = usize::from(u16::from_be_bytes([body[0], body[1]]));
                    let qos = (first >> 1) & 3;
                    let start = 2 + topic + if qos > 0 { 2 } else { 0 };
                    if start > body.len() {
                        return accepted;
                    }
                    let mid = if qos > 0 { [body[2 + topic], body[3 + topic]] } else { [0, 0] };
                    match qos {
                        0 => events.message(&body[start..]),
                        1 => {
                            events.message(&body[start..]);
                            send(shared, packet(0x40, &mid));
                        }
                        _ => {
                            if held.len() < 20 {
                                held.push((u16::from_be_bytes(mid), body[start..].to_vec()));
                            }
                            send(shared, packet(0x50, &mid));
                        }
                    }
                }
                6 if body.len() >= 2 => {
                    let mid = u16::from_be_bytes([body[0], body[1]]);
                    if let Some(i) = held.iter().position(|(m, _)| *m == mid) {
                        let (_, payload) = held.remove(i);
                        events.message(&payload);
                    }
                    send(shared, packet(0x70, &body[..2]));
                }
                12 => send(shared, vec![0xd0, 0]),
                13 => lock(&shared.state).ping_sent = None,
                _ => {}
            }
        }
        if closed {
            return accepted; // the packets that came before the end have been handled
        }
        plain.drain(..at);
        if plain.is_empty() && plain.capacity() > 256 * 1024 {
            plain = Vec::new();
        }
        // keepalive
        let now = Instant::now();
        let mut state = lock(&shared.state);
        if now - state.last_out >= KEEPALIVE || now - last_in >= KEEPALIVE {
            if accepted && (state.ping_sent.is_none() || now - last_in < KEEPALIVE) {
                if state.ping_sent.is_none_or(|t| now - t >= KEEPALIVE) {
                    state.ping_sent = Some(now);
                    state.queue.push_back(Packet { bytes: vec![0xc0, 0], token: None });
                    shared.wake.notify_all();
                }
                state.last_out = now;
                last_in = now;
            } else {
                return accepted;
            }
        }
        if state.ping_sent.is_some_and(|t| now - t >= KEEPALIVE) {
            return accepted;
        }
    }
}

fn run(shared: &Arc<Shared>, events: &dyn Events, host: &str, port: u16, connect: &[u8], loopback_only: bool) {
    let mut delay: Option<u64> = None;
    loop {
        // reconnect(): whatever still waits from the old connection is lost, never sent
        {
            let lost: Vec<Packet> = lock(&shared.state).queue.drain(..).collect();
            for token in lost.into_iter().filter_map(|p| p.token) {
                token.finish(Err("The connection was lost."));
            }
        }
        if let Ok(link) = open(host, port, loopback_only) {
            {
                let mut state = lock(&shared.state);
                state.link = Some(link.clone());
                state.connection += 1;
                state.ping_sent = None;
                state.flush_tls = false;
                state.last_out = Instant::now();
                state.queue.push_back(Packet { bytes: connect.to_vec(), token: None });
            }
            let (s, l) = (shared.clone(), link.clone());
            let thread = std::thread::Builder::new().stack_size(crate::STACK).name("mqtt-write".into()).spawn(move || writer(&s, &l));
            let accepted = thread.is_ok() && read(shared, events, &link);
            lock(&shared.state).link = None;
            let _ = link.sock.shutdown(Shutdown::Both);
            shared.wake.notify_all();
            if let Ok(thread) = thread {
                let _ = thread.join();
            }
            events.disconnected();
            if accepted {
                delay = None;
            }
        }
        let wait = delay.map_or(2, |d| (d * 2).min(30));
        delay = Some(wait);
        std::thread::sleep(Duration::from_secs(wait));
    }
}
