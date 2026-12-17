//! Deterministic rendering failures.

use std::{error::Error as StdError, fmt, result::Result as StdResult, sync::Arc};

/// Opaque font face parsing error for bundled rendering fonts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FontFaceError(ttf_parser::FaceParsingError);

impl FontFaceError {
    pub(crate) const fn new(source: ttf_parser::FaceParsingError) -> Self {
        return Self(source);
    }
}

impl fmt::Display for FontFaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        return fmt::Display::fmt(&self.0, f);
    }
}

impl StdError for FontFaceError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        return self.0.source();
    }
}

/// Failure while producing a deterministic semantic image.
#[derive(Clone, Debug)]
pub enum Error {
    /// A semantic image could not be rendered within the renderer contract.
    Render {
        /// Actionable rendering failure reason.
        reason: String,
        /// Lower-level failure that caused rendering to fail, when one exists.
        source: Option<Arc<dyn StdError + Send + Sync>>,
    },
    /// A framed native capture could not be rendered.
    Frame {
        /// Actionable rendering failure reason.
        reason: String,
        /// Lower-level failure that caused frame rendering to fail, when one exists.
        source: Option<Arc<dyn StdError + Send + Sync>>,
    },
    /// A bundled font face could not be parsed.
    FontFace {
        /// Actionable rendering failure reason.
        reason: String,
        /// Underlying font parsing failure.
        source: FontFaceError,
    },
    /// Formatting rendered markup failed.
    Format(fmt::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Render { reason, .. } => {
                return write!(f, "semantic image rendering failed: {reason}");
            }
            Self::Frame { reason, .. } => {
                return write!(f, "frame rendering failed: {reason}");
            }
            Self::FontFace { reason, .. } => {
                return write!(f, "semantic image rendering failed: {reason}");
            }
            Self::Format(_) => {
                return f.write_str("formatting rendered markup failed");
            }
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Render {
                source: Some(source),
                ..
            }
            | Self::Frame {
                source: Some(source),
                ..
            } => return Some(source.as_ref()),
            Self::Render { source: None, .. } | Self::Frame { source: None, .. } => return None,
            Self::FontFace { source, .. } => return Some(source),
            Self::Format(source) => return Some(source),
        }
    }
}

impl From<fmt::Error> for Error {
    fn from(source: fmt::Error) -> Self {
        return Self::Format(source);
    }
}

/// Semantic image rendering result.
pub type Result<T, E = Error> = StdResult<T, E>;

pub(super) fn render_error(reason: impl Into<String>) -> Error {
    return Error::Render {
        reason: reason.into(),
        source: None,
    };
}

pub(super) fn render_error_with_source(
    reason: impl Into<String>,
    source: impl StdError + Send + Sync + 'static,
) -> Error {
    return Error::Render {
        reason: reason.into(),
        source: Some(Arc::new(source)),
    };
}

pub(super) fn frame_error(reason: impl Into<String>) -> Error {
    return Error::Frame {
        reason: reason.into(),
        source: None,
    };
}

pub(super) fn frame_error_with_source(
    reason: impl Into<String>,
    source: impl StdError + Send + Sync + 'static,
) -> Error {
    return Error::Frame {
        reason: reason.into(),
        source: Some(Arc::new(source)),
    };
}
