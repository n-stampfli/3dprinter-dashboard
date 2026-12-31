//! The Python exceptions that decide what a caller does: which `except` clause catches them and their str().

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    /// threemf.NotSliced
    NotSliced,
    /// slicer.SliceError
    Slice,
    /// layout.ModelError
    Model,
    BadZip,
    Os,
    Value,
    Key,
    Type,
    Attribute,
    Runtime,
    /// ET.ParseError
    Parse,
    /// Refused for what reading it would take; the message is for the user. (Python reads on.)
    TooMuch,
    Recursion,
    Overflow,
    /// status() cannot read what the printer reported (Python raises there).
    Report,
    /// Anything else (zlib.error, EOFError, NotImplementedError, ...)
    Other,
}

#[derive(Debug, Clone)]
pub struct Exc {
    pub kind: Kind,
    pub msg: String,
}

impl Exc {
    pub fn new(kind: Kind, msg: impl Into<String>) -> Self {
        Exc { kind, msg: msg.into() }
    }
}

pub type R<T> = Result<T, Exc>;

pub fn fail<T>(kind: Kind, msg: impl Into<String>) -> R<T> {
    Err(Exc::new(kind, msg))
}

impl From<std::io::Error> for Exc {
    fn from(e: std::io::Error) -> Self {
        Exc::new(Kind::Os, crate::net::io_text(&e))
    }
}
