//! The 3D printer dashboard's server. It is a rewrite of an earlier Python program and keeps that program's
//! behaviour on purpose, which is why many comments name Python functions.

pub mod app;
pub mod camera;
pub mod client;
pub mod clock;
pub mod config;
pub mod db;
pub mod exc;
pub mod ftps;
pub mod http;
pub mod json;
pub mod layout;
pub mod mqtt;
pub mod net;
pub mod pill;
pub mod printer;
pub mod py;
pub mod pyv;
pub mod slicer;
pub mod sockets;
pub mod spaghetti;
pub mod start;
pub mod threemf;
pub mod unicode;
pub mod url;
pub mod watch;
pub mod xml;
pub mod zip;

/// uuid.uuid4().hex: 32 hex digits. /dev/urandom does not fail on Linux; without it nothing here may go on.
pub fn random_hex() -> String {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).is_err() {
        std::process::abort();
    }
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Room for the recursion over deeply nested JSON (reading, comparing, writing, dropping), on every thread.
pub const STACK: usize = 16 << 20;

/// thread::spawn with that room.
pub fn spawn<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> std::thread::JoinHandle<T> {
    match std::thread::Builder::new().stack_size(STACK).spawn(work) {
        Ok(handle) => handle,
        // as thread::spawn does when the system has no thread left
        Err(e) => panic!("cannot start a thread: {e}"),
    }
}
