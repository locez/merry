use std::{error::Error, fmt, io};

/// Error returned by Merry's TUI and terminal product surfaces.
#[derive(Debug)]
pub enum CliError {
    /// Output stream closed while writing (POSIX `EPIPE`).
    BrokenPipe,
    /// Invalid configuration, argument, or unsupported runtime option.
    Usage(String),
    /// Unexpected IO, runtime, or internal failure.
    Unexpected(String),
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BrokenPipe => f.write_str("broken pipe"),
            Self::Usage(message) | Self::Unexpected(message) => f.write_str(message),
        }
    }
}

impl Error for CliError {}

pub fn unexpected(err: impl fmt::Display) -> CliError {
    CliError::Unexpected(err.to_string())
}

pub fn usage_error(err: impl fmt::Display) -> CliError {
    CliError::Usage(err.to_string())
}

pub fn stdout_error(err: io::Error) -> CliError {
    if err.kind() == io::ErrorKind::BrokenPipe {
        CliError::BrokenPipe
    } else {
        CliError::Unexpected(err.to_string())
    }
}
