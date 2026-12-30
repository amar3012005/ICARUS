//! Errors, each with a stable code that callers can match on.

use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// No vault yet: `icarus init` creates one.
    NotInitialised,
    AlreadyInitialised,
    /// No secret is available to open the vault.
    Locked(String),
    /// The passphrase, key file or keychain entry does not open this vault.
    WrongSecret,
    /// The vault file does not match its own signature, its pin or its keys.
    Tampered(String),
    /// A value that is not accepted (weak parameters, unsafe key file, ...).
    Invalid(String),
    Unsupported(String),
    /// The tenant was erased: its keys are destroyed and it cannot be made again.
    Erased(String),
    Io(std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotInitialised => "ICARUS_VAULT_NOT_INITIALISED",
            Self::AlreadyInitialised => "ICARUS_VAULT_ALREADY_INITIALISED",
            Self::Locked(_) => "ICARUS_VAULT_LOCKED",
            Self::WrongSecret => "ICARUS_VAULT_WRONG_SECRET",
            Self::Tampered(_) => "ICARUS_VAULT_TAMPERED",
            Self::Invalid(_) => "ICARUS_VAULT_INVALID",
            Self::Unsupported(_) => "ICARUS_VAULT_UNSUPPORTED",
            Self::Erased(_) => "ICARUS_VAULT_ERASED",
            Self::Io(_) => "ICARUS_VAULT_IO",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: ", self.code())?;
        match self {
            Self::NotInitialised => f.write_str("no key vault yet. Run: icarus init"),
            Self::AlreadyInitialised => f.write_str("a key vault already exists here"),
            Self::WrongSecret => f.write_str(
                "this passphrase or key does not open the key vault; nothing was changed",
            ),
            Self::Locked(m)
            | Self::Tampered(m)
            | Self::Invalid(m)
            | Self::Unsupported(m)
            | Self::Erased(m) => f.write_str(m),
            Self::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
