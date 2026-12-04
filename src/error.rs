//! The one error type used everywhere in minidb.
//!
//! Errors are split the same way the sqlite3 shell splits them: a *parse*
//! error is anything found before a statement starts running (bad syntax,
//! unknown table or column), a *runtime* error is anything found while it
//! runs (a constraint failing, an integer overflowing).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Parse,
    Runtime,
    /// The database file could not be written. What is in memory no longer
    /// matches what is on disk, so the program must stop.
    Fatal,
}

#[derive(Debug, Clone)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
    /// Byte offset into the SQL text of the token the error is about, when
    /// there is one. The shell uses it to draw the `^--- error here` marker.
    pub offset: Option<usize>,
    /// sqlite3 result code, printed after runtime errors as ` (19)`.
    pub code: Option<u32>,
}

pub type Result<T> = std::result::Result<T, Error>;

/// sqlite3 result codes that the shell prints.
pub const CONSTRAINT: u32 = 19;
pub const MISMATCH: u32 = 20;
pub const FULL: u32 = 13;
pub const BUSY: u32 = 5;

impl Error {
    pub fn parse(message: impl Into<String>) -> Error {
        Error { kind: ErrorKind::Parse, message: message.into(), offset: None, code: None }
    }

    pub fn parse_at(message: impl Into<String>, offset: usize) -> Error {
        Error { kind: ErrorKind::Parse, message: message.into(), offset: Some(offset), code: None }
    }

    pub fn runtime(message: impl Into<String>) -> Error {
        Error { kind: ErrorKind::Runtime, message: message.into(), offset: None, code: None }
    }

    pub fn runtime_code(message: impl Into<String>, code: u32) -> Error {
        Error { kind: ErrorKind::Runtime, message: message.into(), offset: None, code: Some(code) }
    }

    pub fn fatal(message: impl Into<String>) -> Error {
        Error { kind: ErrorKind::Fatal, message: message.into(), offset: None, code: None }
    }

    /// The message as the shell prints it: runtime errors carry their code.
    pub fn display_message(&self) -> String {
        match self.code {
            Some(code) => format!("{} ({})", self.message, code),
            None => self.message.clone(),
        }
    }
}
