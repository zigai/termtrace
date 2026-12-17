use std::{error::Error as StdError, io, path::PathBuf, result::Result as StdResult};
use termtrace_model::error::JsonError;

/// Failure while parsing, validating, executing, or reporting scenarios.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A filesystem operation failed.
    #[error("filesystem operation failed for `{}`", path.display())]
    Filesystem {
        /// Path involved in the failed operation.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: io::Error,
    },

    /// A strict scenario or snapshot JSON document was invalid.
    #[error("invalid JSON in `{}` at `{json_path}`", path.display())]
    InvalidJson {
        /// Path of the invalid document.
        path: PathBuf,
        /// JSON path at which decoding failed.
        json_path: String,
        /// Underlying JSON decoding failure.
        #[source]
        source: JsonError,
    },

    /// A scenario contract invariant was violated.
    #[error("invalid scenario: {reason}")]
    InvalidScenario {
        /// Scenario contract violation.
        reason: String,
        /// Lower-level validation failure when one exists.
        #[source]
        source: Option<Box<dyn StdError + Send + Sync>>,
    },

    /// A lower-layer operation failed.
    #[error("scenario {operation} failed")]
    Operation {
        /// Stable lower-layer operation name.
        operation: &'static str,
        /// Lower-layer failure.
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
}

/// Result returned by scenario operations.
pub type Result<T, E = Error> = StdResult<T, E>;

pub(crate) fn invalid(reason: impl Into<String>) -> Error {
    return Error::InvalidScenario {
        reason: reason.into(),
        source: None,
    };
}

pub(crate) fn invalid_with_source(
    reason: impl Into<String>,
    source: impl StdError + Send + Sync + 'static,
) -> Error {
    return Error::InvalidScenario {
        reason: reason.into(),
        source: Some(Box::new(source)),
    };
}

pub(crate) fn operation(
    operation: &'static str,
    source: impl StdError + Send + Sync + 'static,
) -> Error {
    return Error::Operation {
        operation,
        source: Box::new(source),
    };
}
