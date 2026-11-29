use std::{fmt, io};

#[derive(Debug)]
pub(crate) enum CliError {
    BrokenPipe,
    Usage(String),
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

pub(crate) fn unexpected(err: impl fmt::Display) -> CliError {
    CliError::Unexpected(err.to_string())
}

pub(crate) fn usage_error(err: impl fmt::Display) -> CliError {
    CliError::Usage(err.to_string())
}

pub(crate) fn stdout_error(err: io::Error) -> CliError {
    if err.kind() == io::ErrorKind::BrokenPipe {
        CliError::BrokenPipe
    } else {
        CliError::Unexpected(err.to_string())
    }
}
