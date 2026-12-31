//! Outgoing connections. Two TLS rules only: the printer's (no certificate check, as Python's CERT_NONE) and the
//! checked one for internet services. Error texts are the ones Python's str(exception) gives.

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, SignatureScheme, StreamOwned};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    #[allow(deprecated)] // ring, as the pattern: the printer speaks TLS 1.2
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Accepts whatever the printer shows: its certificate is self-made (also X.509 version 1, which the usual
/// checking code cannot even read), and Python's server does not check it either.
#[derive(Debug)]
struct NoCheck;

impl ServerCertVerifier for NoCheck {
    fn verify_server_cert(&self, _: &CertificateDer, _: &[CertificateDer], _: &ServerName, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, _: &[u8], _: &CertificateDer, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(&self, _: &[u8], _: &CertificateDer, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        use SignatureScheme::*;
        vec![ECDSA_NISTP256_SHA256, ECDSA_NISTP384_SHA384, ECDSA_NISTP521_SHA512, ED25519, RSA_PSS_SHA256, RSA_PSS_SHA384,
             RSA_PSS_SHA512, RSA_PKCS1_SHA256, RSA_PKCS1_SHA384, RSA_PKCS1_SHA512, ECDSA_SHA1_Legacy, RSA_PKCS1_SHA1]
    }
}

/// For the printer only (MQTT, FTPS, camera).
pub fn printer_tls() -> Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut config = ClientConfig::builder_with_provider(provider())
                .with_safe_default_protocol_versions()
                .expect("ring supports TLS 1.2 and 1.3")
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoCheck))
                .with_no_client_auth();
            config.resumption = rustls::client::Resumption::disabled();
            Arc::new(config)
        })
        .clone()
}

/// For HTTPS: the system's certificate store, as Python uses it (SSL_CERT_FILE names another).
pub fn checked_tls() -> Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let file = std::env::var("SSL_CERT_FILE").unwrap_or_else(|_| "/etc/ssl/certs/ca-certificates.crt".into());
            let mut roots = RootCertStore::empty();
            if let Ok(certs) = CertificateDer::pem_file_iter(file) {
                roots.add_parsable_certificates(certs.filter_map(Result::ok));
            }
            let config = ClientConfig::builder_with_provider(provider())
                .with_safe_default_protocol_versions()
                .expect("ring supports TLS 1.2 and 1.3")
                .with_root_certificates(roots)
                .with_no_client_auth();
            Arc::new(config)
        })
        .clone()
}

/// str(OSError)
pub fn io_text(e: &io::Error) -> String {
    if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) && e.raw_os_error() != Some(110) {
        return "timed out".into();
    }
    if let Some(tls) = e.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>()) {
        return format!("[SSL] {tls}");
    }
    match e.raw_os_error() {
        Some(n) => {
            let text = e.to_string();
            let text = text.split(" (os error").next().unwrap_or("");
            format!("[Errno {n}] {text}")
        }
        None => e.to_string(),
    }
}

/// socket.create_connection: every address of the name in turn.
pub fn connect(host: &str, port: u16, timeout: Duration, loopback_only: bool) -> io::Result<TcpStream> {
    let addresses = (host, port).to_socket_addrs().map_err(|_| io::Error::other("[Errno -2] Name or service not known"))?;
    let mut last = io::Error::other("getaddrinfo returns an empty list");
    for address in addresses {
        if loopback_only && !address.ip().is_loopback() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "test program: only loopback addresses"));
        }
        match TcpStream::connect_timeout(&address, timeout) {
            Ok(stream) => {
                stream.set_read_timeout(Some(timeout))?;
                stream.set_write_timeout(Some(timeout))?;
                return Ok(stream);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

pub type Tls = StreamOwned<ClientConnection, TcpStream>;

/// The handshake, done at once. No server name is sent for an IP address.
pub fn tls_connect(mut stream: TcpStream, host: &str, config: Arc<ClientConfig>) -> io::Result<Tls> {
    let name = ServerName::try_from(host.to_string()).map_err(|_| io::Error::other("bad host name"))?;
    let mut tls = ClientConnection::new(config, name).map_err(io::Error::other)?;
    while tls.is_handshaking() {
        tls.complete_io(&mut stream).map_err(handshake_error)?;
    }
    Ok(StreamOwned::new(tls, stream))
}

pub fn handshake_error(e: io::Error) -> io::Error {
    if e.kind() == io::ErrorKind::UnexpectedEof {
        return io::Error::other("[SSL: UNEXPECTED_EOF_WHILE_READING] EOF occurred in violation of protocol (_ssl.c:1029)");
    }
    e
}

pub enum Conn {
    Plain(TcpStream),
    Tls(Box<Tls>),
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.read(buf),
            // A TLS end without "close notify" is an end, as Python takes it.
            Conn::Tls(s) => match s.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
                other => other,
            },
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.write(buf),
            Conn::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Conn::Plain(s) => s.flush(),
            Conn::Tls(s) => s.flush(),
        }
    }
}
