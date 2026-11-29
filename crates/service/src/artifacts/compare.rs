//! Before/after comparisons of native captures.

use super::{
    frame::{capture_session, is_png, write_output},
    ArtifactService,
};
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::Path;
use termtrace_model::{
    artifact::compare::{CompareCrop, CompareLayout, CompareSettings},
    value::ExactPath,
};
use termtrace_render::{
    compare_captures, ComparePane, CompareRequest, FrameGrid, COMPARE_PNG_RENDERER,
};

/// Result of comparing two native captures.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompareOutcome {
    /// Stable comparison renderer identity.
    pub renderer: String,
    /// Input kind: `png` or `session`.
    pub input_kind: String,
    /// Written PNG path.
    pub output: ExactPath,
    /// Written PNG size in bytes.
    pub byte_count: u64,
    /// Window arrangement.
    pub layout: CompareLayout,
    /// Shared grid crop.
    pub crop: CompareCrop,
    /// Settings used to render.
    pub settings: CompareSettings,
}

impl ArtifactService {
    /// Compare two native capture PNGs, or two states of completed sessions, into `output`.
    ///
    /// Session inputs capture the selected states and use their recording grids for
    /// `crop: changed`. The private capture directories are removed.
    ///
    /// # Errors
    ///
    /// Returns an error when the inputs mix PNGs and sessions, a state selector is used with a
    /// PNG, `crop: changed` has no session grids, a session is incomplete, a capture cannot be
    /// produced, the settings are invalid, rendering fails, or the output cannot be written.
    pub fn compare(
        binary: &Path,
        before: &Path,
        after: &Path,
        output: &Path,
        settings: &CompareSettings,
        before_at: Option<&str>,
        after_at: Option<&str>,
    ) -> Result<CompareOutcome> {
        let before_is_png = is_png(before);
        let after_is_png = is_png(after);

        if before_is_png != after_is_png {
            return Err(invalid(
                "compare needs two PNGs or two sessions, not one of each",
            ));
        }

        let scratch_parent = output.parent().filter(|parent| {
            return !parent.as_os_str().is_empty();
        });

        let scratch_parent = scratch_parent.unwrap_or_else(|| return Path::new("."));
        fs_err::create_dir_all(scratch_parent).map_err(|source| {
            return Error::Filesystem {
                path: scratch_parent.to_path_buf(),
                source,
            };
        })?;

        let mut effective = settings.clone();
        let png = if before_is_png {
            if before_at.is_some() || after_at.is_some() {
                return Err(invalid(
                    "`a_at` and `b_at` select session states and require session inputs",
                ));
            }

            if settings.crop == CompareCrop::Changed {
                return Err(invalid(
                    "compare crop changed requires two session inputs with recording grids",
                ));
            }

            if settings.trim_columns {
                return Err(invalid(
                    "compare trim_columns requires two session inputs with recording grids",
                ));
            }

            if settings.collapse_blank.is_some() {
                return Err(invalid(
                    "compare collapse_blank requires two session inputs with recording grids",
                ));
            }

            let before_png = read_capture(before)?;
            let after_png = read_capture(after)?;

            render_comparison(
                ComparePane {
                    capture_png: &before_png,
                    grid: None,
                },
                ComparePane {
                    capture_png: &after_png,
                    grid: None,
                },
                &effective,
            )?
        } else {
            let before_capture = capture_session(
                binary,
                before,
                before_at.unwrap_or("end"),
                scratch_parent,
                effective.frame.dpi,
            )?;

            let after_capture = capture_session(
                binary,
                after,
                after_at.unwrap_or("end"),
                scratch_parent,
                effective.frame.dpi,
            )?;

            if before_capture.dpi != after_capture.dpi {
                return Err(invalid(format!(
                    "compare requires equal session DPIs, got {} and {}",
                    before_capture.dpi, after_capture.dpi
                )));
            }

            effective.frame.dpi = Some(before_capture.dpi);

            render_comparison(
                ComparePane {
                    capture_png: &before_capture.png,
                    grid: Some(FrameGrid {
                        state: &before_capture.state,
                        geometry: before_capture.geometry,
                    }),
                },
                ComparePane {
                    capture_png: &after_capture.png,
                    grid: Some(FrameGrid {
                        state: &after_capture.state,
                        geometry: after_capture.geometry,
                    }),
                },
                &effective,
            )?
        };

        write_output(output, &png)?;

        return Ok(CompareOutcome {
            renderer: COMPARE_PNG_RENDERER.to_owned(),
            input_kind: if before_is_png { "png" } else { "session" }.to_owned(),
            output: ExactPath(output.to_path_buf()),
            byte_count: png.len() as u64,
            layout: effective.layout,
            crop: effective.crop,
            settings: effective,
        });
    }
}

fn render_comparison(
    before: ComparePane<'_>,
    after: ComparePane<'_>,
    settings: &CompareSettings,
) -> Result<Vec<u8>> {
    return compare_captures(CompareRequest {
        before,
        after,
        settings,
    })
    .map_err(termtrace_media::Error::Render)
    .map_err(Error::from);
}

fn read_capture(input: &Path) -> Result<Vec<u8>> {
    return fs_err::read(input).map_err(|source| {
        return Error::Filesystem {
            path: input.to_path_buf(),
            source,
        };
    });
}

fn invalid(reason: impl Into<String>) -> Error {
    return Error::InvalidOperation {
        reason: reason.into(),
        source: None,
    };
}
