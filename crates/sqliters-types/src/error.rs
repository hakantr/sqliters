//! Result codes and error types ported from `sqlite/src/sqlite.h.in`.
#![forbid(unsafe_code)]

use std::fmt;

/// Extracts a human-readable message from a panic payload caught via `std::panic::catch_unwind`.
pub fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "callback panicked".to_owned()
    }
}

/// Converts a user callback panic into an SQLite error before it can unwind across database state.
#[inline]
pub fn catch_callback_panic<T, F>(label: &str, f: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(result) => result,
        Err(payload) => {
            let message = panic_payload_message(payload.as_ref());
            if message == "authorizer malfunction" {
                return Err(SqliteError::new(ErrorCode::Error, message));
            }
            Err(SqliteError::new(
                ErrorCode::Error,
                format!("{label} callback panicked: {message}"),
            ))
        }
    }
}

/// Primary SQLite result codes (`SQLITE_OK`, `SQLITE_ERROR`, ..., `SQLITE_DONE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum ErrorCode {
    Ok = 0,
    Error = 1,
    Internal = 2,
    Perm = 3,
    Abort = 4,
    Busy = 5,
    Locked = 6,
    NoMem = 7,
    ReadOnly = 8,
    Interrupt = 9,
    IoErr = 10,
    Corrupt = 11,
    NotFound = 12,
    Full = 13,
    CantOpen = 14,
    Protocol = 15,
    Empty = 16,
    Schema = 17,
    TooBig = 18,
    Constraint = 19,
    Mismatch = 20,
    Misuse = 21,
    NoLfs = 22,
    Auth = 23,
    Format = 24,
    Range = 25,
    NotADb = 26,
    Notice = 27,
    Warning = 28,
    Row = 100,
    Done = 101,
}

impl ErrorCode {
    /// Returns the standard SQLite error string (`sqlite3ErrStr` in `main.c`).
    /// `sqlite3ErrStr()`: the codes without a message in C's `aMsg[]` (INTERNAL, EMPTY, NOLFS
    /// without SQLITE_DISABLE_LFS, FORMAT) are "unknown error".
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "not an error",
            Self::Error => "SQL logic error",
            Self::Internal => "unknown error",
            Self::Perm => "access permission denied",
            Self::Abort => "query aborted",
            Self::Busy => "database is locked",
            Self::Locked => "database table is locked",
            Self::NoMem => "out of memory",
            Self::ReadOnly => "attempt to write a readonly database",
            Self::Interrupt => "interrupted",
            Self::IoErr => "disk I/O error",
            Self::Corrupt => "database disk image is malformed",
            Self::NotFound => "unknown operation",
            Self::Full => "database or disk is full",
            Self::CantOpen => "unable to open database file",
            Self::Protocol => "locking protocol",
            Self::Empty => "unknown error",
            Self::Schema => "database schema has changed",
            Self::TooBig => "string or blob too big",
            Self::Constraint => "constraint failed",
            Self::Mismatch => "datatype mismatch",
            Self::Misuse => "bad parameter or other API misuse",
            Self::NoLfs => "unknown error",
            Self::Auth => "authorization denied",
            Self::Format => "unknown error",
            Self::Range => "column index out of range",
            Self::NotADb => "file is not a database",
            Self::Notice => "notification message",
            Self::Warning => "warning message",
            Self::Row => "another row available",
            Self::Done => "no more rows available",
        }
    }

    /// Converts a raw extended or primary code to its primary `ErrorCode`.
    pub const fn from_raw_primary(code: i32) -> Self {
        match code & 0xff {
            0 => Self::Ok,
            1 => Self::Error,
            2 => Self::Internal,
            3 => Self::Perm,
            4 => Self::Abort,
            5 => Self::Busy,
            6 => Self::Locked,
            7 => Self::NoMem,
            8 => Self::ReadOnly,
            9 => Self::Interrupt,
            10 => Self::IoErr,
            11 => Self::Corrupt,
            12 => Self::NotFound,
            13 => Self::Full,
            14 => Self::CantOpen,
            15 => Self::Protocol,
            16 => Self::Empty,
            17 => Self::Schema,
            18 => Self::TooBig,
            19 => Self::Constraint,
            20 => Self::Mismatch,
            21 => Self::Misuse,
            22 => Self::NoLfs,
            23 => Self::Auth,
            24 => Self::Format,
            25 => Self::Range,
            26 => Self::NotADb,
            27 => Self::Notice,
            28 => Self::Warning,
            100 => Self::Row,
            101 => Self::Done,
            _ => Self::Error,
        }
    }
}

/// Extended SQLite error codes (`sqlite.h.in` lines 500-581).
pub mod extended {
    use super::ErrorCode;

    pub const SQLITE_ERROR_MISSING_COLLSEQ: i32 = (ErrorCode::Error as i32) | (1 << 8);
    pub const SQLITE_ERROR_RETRY: i32 = (ErrorCode::Error as i32) | (2 << 8);
    pub const SQLITE_ERROR_SNAPSHOT: i32 = (ErrorCode::Error as i32) | (3 << 8);

    pub const SQLITE_IOERR_READ: i32 = (ErrorCode::IoErr as i32) | (1 << 8);
    pub const SQLITE_IOERR_SHORT_READ: i32 = (ErrorCode::IoErr as i32) | (2 << 8);
    pub const SQLITE_IOERR_WRITE: i32 = (ErrorCode::IoErr as i32) | (3 << 8);
    pub const SQLITE_IOERR_FSYNC: i32 = (ErrorCode::IoErr as i32) | (4 << 8);
    pub const SQLITE_IOERR_DIR_FSYNC: i32 = (ErrorCode::IoErr as i32) | (5 << 8);
    pub const SQLITE_IOERR_TRUNCATE: i32 = (ErrorCode::IoErr as i32) | (6 << 8);
    pub const SQLITE_IOERR_FSTAT: i32 = (ErrorCode::IoErr as i32) | (7 << 8);
    pub const SQLITE_IOERR_UNLOCK: i32 = (ErrorCode::IoErr as i32) | (8 << 8);
    pub const SQLITE_IOERR_RDLOCK: i32 = (ErrorCode::IoErr as i32) | (9 << 8);
    pub const SQLITE_IOERR_DELETE: i32 = (ErrorCode::IoErr as i32) | (10 << 8);
    pub const SQLITE_IOERR_BLOCKED: i32 = (ErrorCode::IoErr as i32) | (11 << 8);
    pub const SQLITE_IOERR_NOMEM: i32 = (ErrorCode::IoErr as i32) | (12 << 8);
    pub const SQLITE_IOERR_ACCESS: i32 = (ErrorCode::IoErr as i32) | (13 << 8);
    pub const SQLITE_IOERR_CHECKRESERVEDLOCK: i32 = (ErrorCode::IoErr as i32) | (14 << 8);
    pub const SQLITE_IOERR_LOCK: i32 = (ErrorCode::IoErr as i32) | (15 << 8);
    pub const SQLITE_IOERR_CLOSE: i32 = (ErrorCode::IoErr as i32) | (16 << 8);
    pub const SQLITE_IOERR_DIR_CLOSE: i32 = (ErrorCode::IoErr as i32) | (17 << 8);
    pub const SQLITE_IOERR_SHMOPEN: i32 = (ErrorCode::IoErr as i32) | (18 << 8);
    pub const SQLITE_IOERR_SHMSIZE: i32 = (ErrorCode::IoErr as i32) | (19 << 8);
    pub const SQLITE_IOERR_SHMLOCK: i32 = (ErrorCode::IoErr as i32) | (20 << 8);
    pub const SQLITE_IOERR_SHMMAP: i32 = (ErrorCode::IoErr as i32) | (21 << 8);
    pub const SQLITE_IOERR_SEEK: i32 = (ErrorCode::IoErr as i32) | (22 << 8);
    pub const SQLITE_IOERR_DELETE_NOENT: i32 = (ErrorCode::IoErr as i32) | (23 << 8);
    pub const SQLITE_IOERR_MMAP: i32 = (ErrorCode::IoErr as i32) | (24 << 8);
    pub const SQLITE_IOERR_GETTEMPPATH: i32 = (ErrorCode::IoErr as i32) | (25 << 8);
    pub const SQLITE_IOERR_CONVPATH: i32 = (ErrorCode::IoErr as i32) | (26 << 8);
    pub const SQLITE_IOERR_DATA: i32 = (ErrorCode::IoErr as i32) | (32 << 8);
    pub const SQLITE_IOERR_IN_PAGE: i32 = (ErrorCode::IoErr as i32) | (34 << 8);

    pub const SQLITE_BUSY_RECOVERY: i32 = (ErrorCode::Busy as i32) | (1 << 8);
    pub const SQLITE_BUSY_SNAPSHOT: i32 = (ErrorCode::Busy as i32) | (2 << 8);
    pub const SQLITE_BUSY_TIMEOUT: i32 = (ErrorCode::Busy as i32) | (3 << 8);

    pub const SQLITE_CANTOPEN_NOTEMPDIR: i32 = (ErrorCode::CantOpen as i32) | (1 << 8);
    pub const SQLITE_CANTOPEN_ISDIR: i32 = (ErrorCode::CantOpen as i32) | (2 << 8);
    pub const SQLITE_CANTOPEN_FULLPATH: i32 = (ErrorCode::CantOpen as i32) | (3 << 8);
    pub const SQLITE_CANTOPEN_CONVPATH: i32 = (ErrorCode::CantOpen as i32) | (4 << 8);
    pub const SQLITE_CANTOPEN_SYMLINK: i32 = (ErrorCode::CantOpen as i32) | (6 << 8);

    pub const SQLITE_CORRUPT_VTAB: i32 = (ErrorCode::Corrupt as i32) | (1 << 8);
    pub const SQLITE_CORRUPT_SEQUENCE: i32 = (ErrorCode::Corrupt as i32) | (2 << 8);
    pub const SQLITE_CORRUPT_INDEX: i32 = (ErrorCode::Corrupt as i32) | (3 << 8);

    pub const SQLITE_READONLY_RECOVERY: i32 = (ErrorCode::ReadOnly as i32) | (1 << 8);
    pub const SQLITE_READONLY_CANTLOCK: i32 = (ErrorCode::ReadOnly as i32) | (2 << 8);
    pub const SQLITE_READONLY_ROLLBACK: i32 = (ErrorCode::ReadOnly as i32) | (3 << 8);
    pub const SQLITE_READONLY_DBMOVED: i32 = (ErrorCode::ReadOnly as i32) | (4 << 8);
    pub const SQLITE_READONLY_CANTINIT: i32 = (ErrorCode::ReadOnly as i32) | (5 << 8);
    pub const SQLITE_READONLY_DIRECTORY: i32 = (ErrorCode::ReadOnly as i32) | (6 << 8);

    pub const SQLITE_ABORT_ROLLBACK: i32 = (ErrorCode::Abort as i32) | (2 << 8);

    pub const SQLITE_CONSTRAINT_CHECK: i32 = (ErrorCode::Constraint as i32) | (1 << 8);
    pub const SQLITE_CONSTRAINT_COMMITHOOK: i32 = (ErrorCode::Constraint as i32) | (2 << 8);
    pub const SQLITE_CONSTRAINT_FOREIGNKEY: i32 = (ErrorCode::Constraint as i32) | (3 << 8);
    pub const SQLITE_CONSTRAINT_NOTNULL: i32 = (ErrorCode::Constraint as i32) | (5 << 8);
    pub const SQLITE_CONSTRAINT_PRIMARYKEY: i32 = (ErrorCode::Constraint as i32) | (6 << 8);
    pub const SQLITE_CONSTRAINT_TRIGGER: i32 = (ErrorCode::Constraint as i32) | (7 << 8);
    pub const SQLITE_CONSTRAINT_UNIQUE: i32 = (ErrorCode::Constraint as i32) | (8 << 8);
    pub const SQLITE_CONSTRAINT_ROWID: i32 = (ErrorCode::Constraint as i32) | (10 << 8);
    pub const SQLITE_CONSTRAINT_PINNED: i32 = (ErrorCode::Constraint as i32) | (11 << 8);
    pub const SQLITE_CONSTRAINT_DATATYPE: i32 = (ErrorCode::Constraint as i32) | (12 << 8);

    pub const SQLITE_NOTICE_RECOVER_WAL: i32 = (ErrorCode::Notice as i32) | (1 << 8);
    pub const SQLITE_NOTICE_RECOVER_ROLLBACK: i32 = (ErrorCode::Notice as i32) | (2 << 8);
    pub const SQLITE_NOTICE_RBU: i32 = (ErrorCode::Notice as i32) | (3 << 8);
}

/// Transaction/statement rollback behavior attached to a constraint error (`OE_Abort`, `OE_Fail`, `OE_Rollback`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ConflictResolutionEffect {
    /// Roll back only the current SQL statement's savepoint (`OR ABORT`, SQLite's default).
    #[default]
    Abort,
    /// Stop the current statement immediately **without** rolling back prior row changes made by it (`OR FAIL`).
    Fail,
    /// Roll back the entire enclosing transaction and return the connection to autocommit mode (`OR ROLLBACK`).
    Rollback,
}

/// Rich error returned across all `sqliters` subsystems.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteError {
    pub code: ErrorCode,
    pub extended_code: i32,
    pub message: String,
    pub offset: Option<usize>,
    /// `*pzTail` of a failed `sqlite3_prepare()`: the byte offset in the SQL text where C's
    /// parser stopped (tokenize.c sqlite3RunParser `pParse->zTail = zSql`, prepare.c
    /// sqlite3Prepare `*pzTail`), set only by the prepare path.
    pub tail: Option<usize>,
    pub conflict_effect: ConflictResolutionEffect,
}

impl SqliteError {
    #[cold]
    #[inline(never)]
    fn new_owned(code: ErrorCode, message: String) -> Self {
        // sqlite3_errmsg(): "if( db->mallocFailed ) return sqlite3ErrStr(SQLITE_NOMEM)" — an
        // out-of-memory error reads "out of memory" whatever message the failing layer gave
        // (e.g. "vtable constructor failed: x" of a module whose constructor ran out of memory)
        let message = if code == ErrorCode::NoMem { String::from("out of memory") } else { message };
        Self {
            code,
            extended_code: code as i32,
            message,
            offset: None,
            tail: None,
            conflict_effect: ConflictResolutionEffect::Abort,
        }
    }

    #[cold]
    #[inline(never)]
    fn with_extended_owned(extended_code: i32, message: String) -> Self {
        Self {
            code: ErrorCode::from_raw_primary(extended_code),
            extended_code,
            message,
            offset: None,
            tail: None,
            conflict_effect: ConflictResolutionEffect::Abort,
        }
    }

    #[cold]
    #[inline(never)]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::new_owned(code, message.into())
    }

    #[cold]
    #[inline(never)]
    pub fn with_extended(extended_code: i32, message: impl Into<String>) -> Self {
        Self::with_extended_owned(extended_code, message.into())
    }

    /// Value of [`SqliteError::offset`] for an error of C's code generator (the port) that has
    /// no byte offset: `sqlite3_error_offset()` is -1 and nothing may be guessed for it.
    pub const NO_OFFSET: usize = usize::MAX;

    /// `sqlite3_error_offset()`: the byte offset of the error in the statement text, -1 if none.
    pub fn c_offset(&self) -> i64 {
        match self.offset {
            Some(o) if o != Self::NO_OFFSET => o as i64,
            _ => -1,
        }
    }

    #[cold]
    #[inline(never)]
    pub fn with_offset(mut self, offset: usize) -> Self {
        self.offset = Some(offset);
        self
    }

    /// The `pzTail` of the failed prepare (see [`SqliteError::tail`]).
    #[cold]
    #[inline(never)]
    pub fn with_tail(mut self, tail: usize) -> Self {
        self.tail = Some(tail);
        self
    }

    #[cold]
    #[inline(never)]
    pub fn with_conflict_effect(mut self, effect: ConflictResolutionEffect) -> Self {
        self.conflict_effect = effect;
        self
    }

    #[cold]
    #[inline(never)]
    pub fn syntax(message: impl Into<String>, offset: usize) -> Self {
        Self::new_owned(ErrorCode::Error, message.into()).with_offset(offset)
    }

    #[cold]
    #[inline(never)]
    pub fn corrupt(message: impl Into<String>) -> Self {
        Self::new_owned(ErrorCode::Corrupt, message.into())
    }

    /// `SQLITE_CORRUPT_BKPT`: a storage layer returns only the code, so the connection's
    /// message is sqlite3ErrStr()'s "database disk image is malformed"; `_why` names the failed
    /// check for the reader.
    #[cold]
    #[inline(never)]
    pub fn corrupt_bkpt(_why: impl Into<String>) -> Self {
        Self::new_owned(ErrorCode::Corrupt, ErrorCode::Corrupt.as_str().to_owned())
    }

    /// `SQLITE_CORRUPT_PGNO(pgno)` (`main.c:4075`, `sqliteInt.h:4863`):
    /// under `SQLITE_ENABLE_CORRUPT_PGNO` (or `SQLITE_DEBUG`), logs
    /// `"database corruption page <pgno> of <why>"` via `sqlite3_log` before returning
    /// `SQLITE_CORRUPT`.
    #[cold]
    #[inline(never)]
    pub fn corrupt_pgno(pgno: u32, why: impl Into<String>) -> Self {
        let why_str = why.into();
        if cfg!(feature = "corrupt-pgno") || crate::compile_options::debug_enabled() {
            crate::log::log(ErrorCode::Corrupt as i32, || {
                format!("database corruption page {pgno} of {why_str}")
            });
        }
        Self::new_owned(ErrorCode::Corrupt, ErrorCode::Corrupt.as_str().to_owned())
    }

    #[cold]
    #[inline(never)]
    pub fn constraint(extended_code: i32, message: impl Into<String>) -> Self {
        Self::with_extended_owned(extended_code, message.into())
    }

    #[cold]
    #[inline(never)]
    pub fn misuse(message: impl Into<String>) -> Self {
        Self::new_owned(ErrorCode::Misuse, message.into())
    }

    #[cold]
    #[inline(never)]
    pub fn readonly(message: impl Into<String>) -> Self {
        Self::new_owned(ErrorCode::ReadOnly, message.into())
    }
}

impl fmt::Display for SqliteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.message.is_empty() {
            write!(f, "{}", self.code.as_str())
        } else {
            write!(f, "{}", self.message)
        }
    }
}

impl std::error::Error for SqliteError {}

impl From<std::io::Error> for SqliteError {
    #[cold]
    #[inline(never)]
    fn from(err: std::io::Error) -> Self {
        Self::new_owned(ErrorCode::IoErr, err.to_string())
    }
}

/// Alias for `std::result::Result<T, SqliteError>`.
pub type Result<T> = std::result::Result<T, SqliteError>;
