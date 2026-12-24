use std::fmt;

/// A failed command. The variant decides the exit code, so every error is classified where it
/// arises; there is deliberately no conversion from a bare `String`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The invocation, the configuration file or an environment variable is wrong.
    Parameter(String),
    /// The profile, its daemon, its Chrome or a session cannot serve the request.
    Target(String),
    /// The daemon runs but did not answer in time. Exits like `Target`.
    Busy(String),
    /// The local system failed: files, processes or malformed answers.
    Other(String),
}

impl Error {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Parameter(_) => 252,
            Self::Target(_) | Self::Busy(_) => 254,
            Self::Other(_) => 255,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Parameter(message)
            | Self::Target(message)
            | Self::Busy(message)
            | Self::Other(message) => message,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn parameter(message: impl Into<String>) -> Error {
    Error::Parameter(message.into())
}

pub fn target(message: impl Into<String>) -> Error {
    Error::Target(message.into())
}

pub fn other(message: impl Into<String>) -> Error {
    Error::Other(message.into())
}

/// The daemon's request path reports errors as text in JSON-RPC and control responses.
impl From<Error> for String {
    fn from(error: Error) -> Self {
        match error {
            Error::Parameter(message)
            | Error::Target(message)
            | Error::Busy(message)
            | Error::Other(message) => message,
        }
    }
}
