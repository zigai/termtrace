use crate::{artifact::TmuxRecordingLifecycle, lifecycle::LifecycleTrigger};
use std::{error::Error as StdError, fmt, io, iter, path::PathBuf, result::Result as StdResult};
use termtrace_model::error::JsonError;
use termtrace_model::protocol::management::ManagementFailure;

/// Opaque SQLite catalog failure for a tmux recording index.
#[derive(Debug)]
pub struct IndexError(rusqlite::Error);

impl IndexError {
    pub(crate) fn new(source: rusqlite::Error) -> Self {
        return Self(source);
    }
}

impl fmt::Display for IndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        return fmt::Display::fmt(&self.0, f);
    }
}

impl StdError for IndexError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        return self.0.source();
    }
}

/// Failure of an aggregate tmux recording operation.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A filesystem operation failed for the named path.
    #[error("filesystem operation failed for `{path}`")]
    Filesystem {
        /// Path involved in the failed operation.
        path: PathBuf,
        /// Underlying I/O failure.
        source: io::Error,
    },
    /// A JSON document or record could not be encoded or decoded.
    #[error("invalid JSON in `{path}`")]
    Json {
        /// Document or record location.
        path: PathBuf,
        /// Underlying JSON failure.
        source: JsonError,
    },
    /// The derived SQLite catalog failed.
    #[error("tmux catalog `{path}` failed")]
    Index {
        /// Catalog path.
        path: PathBuf,
        /// Underlying SQLite failure.
        source: IndexError,
    },
    /// Stored or observed tmux state violates the recording contract.
    #[error("{reason}")]
    Invalid {
        /// Stable explanation of the violated contract.
        reason: String,
        /// Lower-level failure that exposed the violation, when one exists.
        source: Option<Box<dyn StdError + Send + Sync>>,
    },
    /// A tmux command could not run or failed.
    #[error("{message}")]
    Tmux {
        /// Diagnostic explaining the tmux failure.
        message: String,
        /// Lower-level failure that caused the tmux failure, when one exists.
        source: Option<Box<dyn StdError + Send + Sync>>,
    },
    /// No tmux server listens on the selected socket.
    #[error("{message}")]
    ServerUnavailable {
        /// Diagnostic reported by tmux.
        message: String,
    },
    /// Canonical session evidence could not be read.
    #[error(transparent)]
    Evidence(#[from] termtrace_evidence::Error),
    /// Session completion could not be observed.
    #[error(transparent)]
    Control(#[from] termtrace_control::Error),
    /// The reachable tmux server is not the one this recording bound.
    #[error("tmux server identity changed for aggregate {name}: {detail}")]
    ServerIdentityChanged {
        /// Aggregate recording name.
        name: String,
        /// Expected and observed identities.
        detail: String,
    },
    /// A lifecycle trigger is not legal in the current lifecycle.
    #[error("tmux recording cannot apply {trigger:?} while {from:?}")]
    IllegalTransition {
        /// Lifecycle before the trigger.
        from: TmuxRecordingLifecycle,
        /// Rejected trigger.
        trigger: LifecycleTrigger,
    },
    /// A completed recording's history is sealed.
    #[error("tmux recording `{0}` is completed; its history is sealed")]
    Sealed(String),
    /// The recording name is already taken.
    #[error("tmux recording `{0}` already exists")]
    Exists(String),
    /// No recording has this name.
    #[error("tmux recording `{0}` was not found")]
    NotFound(String),
    /// Non-actor progress receipts, retaining the original failure and source.
    #[error("tmux management operation failed")]
    Management {
        /// Actual progress, never input-atom counts.
        facts: Box<ManagementFailure>,
        /// Underlying failure.
        #[source]
        source: Box<Error>,
    },
    /// A caller track operation failed, retaining its typed error source.
    #[error("{operation} failed")]
    TrackSource {
        /// Failed operation.
        operation: &'static str,
        /// Original caller failure.
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
    /// A track operation supplied by the caller failed.
    #[error("{operation} failed: {message}")]
    Track {
        /// Failed operation.
        operation: &'static str,
        /// Caller diagnostic.
        message: String,
    },
}

impl Error {
    /// Non-actor workflow receipts, when the owning operation recorded them.
    pub fn management_facts(&self) -> Option<&ManagementFailure> {
        return match self {
            Self::Management { facts, .. } => Some(facts),
            _ => None,
        };
    }

    /// Whether tmux failed because no server listens on the selected socket.
    pub fn is_server_unavailable(&self) -> bool {
        return iter::successors(Some(self as &(dyn StdError + 'static)), |&error| {
            return error.source();
        })
        .any(|error| {
            return matches!(
                error.downcast_ref::<Self>(),
                Some(Self::ServerUnavailable { .. })
            );
        });
    }

    pub(crate) fn filesystem(path: impl Into<PathBuf>, source: io::Error) -> Self {
        return Self::Filesystem {
            path: path.into(),
            source,
        };
    }

    pub(crate) fn json(path: impl Into<PathBuf>, source: serde_json::Error) -> Self {
        return Self::Json {
            path: path.into(),
            source: JsonError::new(source),
        };
    }

    pub(crate) fn index(path: impl Into<PathBuf>, source: rusqlite::Error) -> Self {
        return Self::Index {
            path: path.into(),
            source: IndexError::new(source),
        };
    }

    pub(crate) fn tmux(message: impl Into<String>) -> Self {
        return Self::Tmux {
            message: message.into(),
            source: None,
        };
    }

    pub(crate) fn tmux_with_source(
        message: impl Into<String>,
        source: impl Into<Box<dyn StdError + Send + Sync>>,
    ) -> Self {
        return Self::Tmux {
            message: message.into(),
            source: Some(source.into()),
        };
    }

    pub(crate) fn invalid(reason: impl Into<String>) -> Self {
        return Self::Invalid {
            reason: reason.into(),
            source: None,
        };
    }

    pub(crate) fn invalid_with_source(
        reason: impl Into<String>,
        source: impl Into<Box<dyn StdError + Send + Sync>>,
    ) -> Self {
        return Self::Invalid {
            reason: reason.into(),
            source: Some(source.into()),
        };
    }
}

/// Result of an aggregate tmux recording operation.
pub type Result<T, E = Error> = StdResult<T, E>;
