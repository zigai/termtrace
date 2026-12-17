//! Failures produced by semantic and native media operations.

use std::{
    error::Error as StdError, io, path::PathBuf, result::Result as StdResult, time::SystemTimeError,
};
use termtrace_engine::Error as EngineError;
use termtrace_evidence::Error as EvidenceError;
use termtrace_model::{
    artifact::{original::OriginalCaptureFailure, presentation::EditFailure},
    error::{format_error_chain, JsonError, ThreadPanicError},
};
use termtrace_render::Error as RenderError;
use termtrace_terminal::Error as TerminalError;

/// Failure while planning, capturing, rendering, playing, or publishing media.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A filesystem path could not be read, written, or published.
    #[error("filesystem operation failed for `{}`", path.display())]
    Filesystem {
        /// Path involved in the failed operation.
        path: PathBuf,
        /// Underlying operating-system error.
        source: io::Error,
    },
    /// A media JSON document could not be decoded.
    #[error("invalid JSON in `{}` at `{json_path}`", path.display())]
    InvalidJson {
        /// Path of the invalid JSON document.
        path: PathBuf,
        /// JSONPath identifying the invalid value when available.
        json_path: String,
        /// Underlying JSON decoding error.
        source: JsonError,
    },
    /// Recorded evidence or requested media parameters violate the media contract.
    #[error("invalid media input: {reason}")]
    InvalidReplay {
        /// Actionable reason the input was rejected.
        reason: String,
        /// Lower-level failure that exposed the violation, when one exists.
        source: Option<Box<dyn StdError + Send + Sync>>,
    },
    /// An edit plan was rejected; the failure carries a stable code and its location.
    #[error(transparent)]
    Edit(EditFailure),
    /// A media operation requires a completed recording.
    #[error("session `{}` is incomplete", session.display())]
    SessionIncomplete {
        /// Incomplete session directory.
        session: PathBuf,
    },
    /// Atomic publication refused to replace an existing artifact.
    #[error("media artifact already exists at `{}`", path.display())]
    ArtifactExists {
        /// Existing artifact path.
        path: PathBuf,
    },
    /// Ghostty terminal setup or interaction failed.
    #[error("terminal operation `{operation}` failed: {reason}")]
    TerminalOperation {
        /// Terminal operation that failed.
        operation: &'static str,
        /// Actionable failure reason.
        reason: String,
        /// Lower-level failure that caused the terminal operation failure, when one exists.
        source: Option<Box<dyn StdError + Send + Sync>>,
    },
    /// A media worker thread panicked before it could be joined cleanly.
    #[error("media worker `{operation}` panicked")]
    ThreadPanicked {
        /// Join operation that failed.
        operation: &'static str,
        /// Captured panic.
        source: ThreadPanicError,
    },
    /// The system clock cannot be represented relative to the Unix epoch.
    #[error("system clock is before the Unix epoch")]
    ClockBeforeEpoch {
        /// Underlying clock comparison failure.
        source: SystemTimeError,
    },
    /// A required external media command failed.
    #[error("{operation} failed{}", .reason.as_ref().map_or_else(String::new, |reason| return format!(": {reason}")))]
    ExternalCommand {
        /// Command or command-stage description.
        operation: String,
        /// Actionable process failure reason, when the command reported one.
        reason: Option<String>,
        /// Lower-level failure that stopped the command, when one exists.
        #[source]
        source: Option<Box<dyn StdError + Send + Sync>>,
    },
    /// Media production was blocked by a required capability probe.
    #[error("required capability `{id}` is blocked ({code}): {detail}")]
    CapabilityBlocked {
        /// Stable capability identifier.
        id: String,
        /// Stable blocked-status code.
        code: String,
        /// Human-readable probe result.
        detail: String,
        /// Action required to make the capability available.
        remediation: String,
    },
    /// Native capture failed and retained diagnostic evidence for inspection.
    #[error("native capture failed; diagnostic evidence retained at `{}`", evidence.display())]
    CaptureFailed {
        /// Directory containing retained diagnostic artifacts.
        evidence: PathBuf,
        /// Underlying capture failure.
        source: Box<Error>,
    },
    /// An original-execution capture failed at a classified stage.
    #[error("original capture failed ({})", code.code())]
    OriginalCapture {
        /// Stable failure code.
        code: OriginalCaptureFailure,
        /// Underlying failure.
        source: Box<Error>,
    },
    /// A primary media failure was followed by a cleanup failure.
    #[error("{}; cleanup also failed", format_error_chain(.primary.as_ref()))]
    CleanupFailed {
        /// Original media failure.
        primary: Box<Error>,
        /// Failure encountered while restoring or removing resources.
        #[source]
        cleanup: Box<Error>,
    },
    /// Session phase observation failed.
    #[error(transparent)]
    Control(#[from] termtrace_control::Error),
    /// Evidence reading, validation, or publication failed.
    #[error(transparent)]
    Evidence(#[from] EvidenceError),
    /// Replay or semantic analysis failed.
    #[error(transparent)]
    Engine(#[from] EngineError),
    /// Terminal emulation failed.
    #[error(transparent)]
    Terminal(#[from] TerminalError),
    /// Deterministic semantic rendering failed.
    #[error(transparent)]
    Render(#[from] RenderError),
}

impl Error {
    pub(crate) fn external(operation: impl Into<String>, reason: impl Into<String>) -> Self {
        return Self::ExternalCommand {
            operation: operation.into(),
            reason: Some(reason.into()),
            source: None,
        };
    }

    pub(crate) fn external_with_source(
        operation: impl Into<String>,
        source: impl Into<Box<dyn StdError + Send + Sync>>,
    ) -> Self {
        return Self::ExternalCommand {
            operation: operation.into(),
            reason: None,
            source: Some(source.into()),
        };
    }

    pub(crate) fn invalid_json(
        path: impl Into<PathBuf>,
        json_path: impl Into<String>,
        source: serde_json::Error,
    ) -> Self {
        return Self::InvalidJson {
            path: path.into(),
            json_path: json_path.into(),
            source: JsonError::new(source),
        };
    }
}

/// Result returned by media operations.
pub type Result<T, E = Error> = StdResult<T, E>;

pub(crate) fn finish_with_cleanup<T>(primary: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (primary, cleanup) {
        (Ok(value), Ok(())) => return Ok(value),
        (Err(error), Ok(())) => return Err(error),
        (Ok(_), Err(error)) => return Err(error),
        (Err(primary), Err(cleanup)) => {
            return Err(Error::CleanupFailed {
                primary: Box::new(primary),
                cleanup: Box::new(cleanup),
            });
        }
    }
}
