//! The error type of lamellar-lseda.

use std::fmt;

/// Errors of lamellar-lseda.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum LsedaError {
    /// An I/O error (the message names the file).
    Io(String),
    /// A file whose format or contents are not what was expected.
    Format(String),
    /// An argument outside its domain.
    InvalidArgument(String),
    /// A collective or runtime operation failed (`lamellar_solvers` communication or layout errors).
    Comm(String),
    /// The operation failed on another PE (errors are agreed collectively).
    Remote,
}

impl fmt::Display for LsedaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LsedaError::Io(s) => write!(f, "I/O: {s}"),
            LsedaError::Format(s) => write!(f, "format: {s}"),
            LsedaError::InvalidArgument(s) => write!(f, "invalid argument: {s}"),
            LsedaError::Comm(s) => write!(f, "communication: {s}"),
            LsedaError::Remote => write!(f, "failed on another PE"),
        }
    }
}

impl std::error::Error for LsedaError {}

impl From<lamellar_solvers::comm::CommError> for LsedaError {
    fn from(e: lamellar_solvers::comm::CommError) -> Self {
        LsedaError::Comm(e.to_string())
    }
}

impl From<lamellar_solvers::layout::LayoutError> for LsedaError {
    fn from(e: lamellar_solvers::layout::LayoutError) -> Self {
        LsedaError::Comm(e.to_string())
    }
}

/// `io::Error` with the path it concerns.
pub(crate) fn io_err(path: &std::path::Path, e: std::io::Error) -> LsedaError {
    LsedaError::Io(format!("{}: {e}", path.display()))
}
