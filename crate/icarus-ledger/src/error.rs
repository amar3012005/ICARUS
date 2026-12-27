//! Errors, each starting with a stable code that callers can match on.

use std::fmt;

use icarus_crypto::vault;
use mseg::MsegError;

#[derive(Debug)]
pub enum Error {
    /// A store that is not encrypted: readable, not writable until it is migrated.
    NeedsMigration,
    /// The key at hand is not the one this store was encrypted with.
    WrongKey(String),
    /// The ledger or the write log does not agree with itself or with the store.
    StoreTampered(String),
    /// The store is older than, or not the one, its rollback anchor saw.
    RolledBack(String),
    /// A record is not what was signed.
    RecordTampered(String),
    /// A value that is not accepted.
    Invalid(String),
    Io(String),
    Vault(vault::Error),
    Engine(MsegError),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NeedsMigration => "ICARUS_STORE_NEEDS_MIGRATION",
            Self::WrongKey(_) => "ICARUS_STORE_WRONG_KEY",
            Self::StoreTampered(_) => "ICARUS_STORE_TAMPERED",
            Self::RolledBack(_) => "ICARUS_STORE_ROLLED_BACK",
            Self::RecordTampered(_) => "ICARUS_RECORD_TAMPERED",
            Self::Invalid(_) => "ICARUS_RECORD_INVALID",
            Self::Io(_) => "ICARUS_STORE_IO",
            Self::Vault(e) => e.code(),
            Self::Engine(_) => "ICARUS_STORE_ENGINE",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // The vault and the engine word their own errors.
            Self::Vault(e) => e.fmt(f),
            Self::Engine(e) => e.fmt(f),
            Self::NeedsMigration => write!(
                f,
                "{}: this store is not encrypted: an earlier ICARUS wrote it. It can be read; \
                 before it can be written, run: icarus migrate store --org <name>",
                self.code()
            ),
            Self::StoreTampered(m)
            | Self::WrongKey(m)
            | Self::RolledBack(m)
            | Self::RecordTampered(m)
            | Self::Invalid(m)
            | Self::Io(m) => write!(f, "{}: {m}", self.code()),
        }
    }
}

impl std::error::Error for Error {}

impl From<vault::Error> for Error {
    fn from(e: vault::Error) -> Self {
        Self::Vault(e)
    }
}

impl From<MsegError> for Error {
    fn from(e: MsegError) -> Self {
        match e {
            MsegError::WrongKey(m) => Self::WrongKey(m),
            // What the engine cannot read back as it wrote it was altered or damaged. Either
            // way it is refused and reported as that.
            MsegError::Corrupt(m) => Self::StoreTampered(format!("corrupt segment: {m}")),
            other => Self::Engine(other),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}
