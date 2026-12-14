//! Before/after comparisons of terminal captures.

use super::{
    frame::{capture_session_with_options, is_png, write_image_output, FrameCaptureOptions},
    ArtifactService,
};
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{path::Path, thread};
use termtrace_model::{
    artifact::{
        compare::{CompareCrop, CompareLayout, CompareSettings},
        frame::FrameRenderer,
    },
    value::ExactPath,
};
use termtrace_render::{
    compare_captures, ComparePane, CompareRequest, FrameGrid, COMPARE_PNG_RENDERER,
};

/// Result of comparing two captures.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompareOutcome {
    /// Stable comparison renderer identity.
    pub renderer: String,
    /// Input kind: `png` or `session`.
    pub input_kind: String,
    /// Written image path.
    pub output: ExactPath,
    /// Written image size in bytes.
    pub byte_count: u64,
    /// Window arrangement.
    pub layout: CompareLayout,
    /// Shared grid crop.
    pub crop: CompareCrop,
    /// Settings used to render.
    pub settings: CompareSettings,
}

impl ArtifactService {
    /// Compare two native capture PNGs, or two states of sessions, into `output`.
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
        return Self::compare_with_options(
            binary,
            before,
            after,
            output,
            settings,
            before_at,
            after_at,
            &FrameCaptureOptions::default(),
        );
    }

    /// Compare two capture PNGs, or two states of live or completed sessions, into `output`
    /// (`.png` or `.webp`) using custom capture and output options.
    ///
    /// # Errors
    ///
    /// Returns an error when the inputs mix PNGs and sessions, a state selector or semantic/scale
    /// option is used with a PNG, `crop: changed` has no session grids, a capture cannot be
    /// produced, the settings are invalid, rendering or WebP encoding fails, the output exists
    /// without `overwrite`, or the output cannot be written.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors compare() inputs with explicit before/after paths, selectors, and options"
    )]
    pub fn compare_with_options(
        binary: &Path,
        before: &Path,
        after: &Path,
        output: &Path,
        settings: &CompareSettings,
        before_at: Option<&str>,
        after_at: Option<&str>,
        options: &FrameCaptureOptions,
    ) -> Result<CompareOutcome> {
        if !options.overwrite && output.exists() {
            return Err(invalid(format!(
                "output already exists: {}; pass --overwrite to replace it",
                output.display()
            )));
        }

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

            if options.renderer == FrameRenderer::Semantic {
                return Err(invalid(
                    "`renderer: semantic` requires session inputs, not PNG files",
                ));
            }

            if options.scale.is_some() {
                return Err(invalid("`scale` requires session inputs, not PNG files"));
            }

            if options.system_font_fallback {
                return Err(invalid(
                    "`system_font_fallback` requires session inputs with semantic rendering",
                ));
            }

            if effective.frame.auto_title {
                return Err(invalid(
                    "`auto_title` reads terminal titles from session inputs, not PNG files",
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
            let has_explicit_inner_padding = effective.frame.inner_padding_points.is_some();
            let requested_dpi = effective.frame.dpi;
            let hide_cursor = effective.frame.hide_cursor;
            let (before_capture, after_capture) = thread::scope(|scope| {
                let before_handle = scope.spawn(|| {
                    return capture_session_with_options(
                        binary,
                        before,
                        before_at.unwrap_or("end"),
                        scratch_parent,
                        requested_dpi,
                        options,
                        hide_cursor,
                        has_explicit_inner_padding,
                    );
                });

                let after_result = capture_session_with_options(
                    binary,
                    after,
                    after_at.unwrap_or("end"),
                    scratch_parent,
                    requested_dpi,
                    options,
                    hide_cursor,
                    has_explicit_inner_padding,
                );

                let before_result = before_handle.join().unwrap_or_else(|_panic| {
                    return Err(invalid("before capture thread panicked"));
                });
                return (before_result, after_result);
            });
            let before_capture = before_capture?;
            let after_capture = after_capture?;
            if before_capture.dpi != after_capture.dpi {
                return Err(invalid(format!(
                    "compare requires equal session DPIs, got {} and {}",
                    before_capture.dpi, after_capture.dpi
                )));
            }

            effective.frame.dpi = Some(before_capture.dpi);

            if effective.frame.auto_title {
                if effective.before_title.is_empty() || effective.before_title == "Before" {
                    let title =
                        String::from_utf8_lossy(before_capture.state.metadata.title.as_bytes())
                            .trim()
                            .to_owned();

                    if !title.is_empty() {
                        effective.before_title = title;
                    }
                }

                if effective.after_title.is_empty() || effective.after_title == "After" {
                    let title =
                        String::from_utf8_lossy(after_capture.state.metadata.title.as_bytes())
                            .trim()
                            .to_owned();

                    if !title.is_empty() {
                        effective.after_title = title;
                    }
                }
            }

            let semantic_settings = (options.renderer == FrameRenderer::Semantic
                && effective.frame.hide_cursor)
                .then(|| {
                    let mut copy = effective.clone();
                    copy.frame.hide_cursor = false;
                    return copy;
                });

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
                semantic_settings.as_ref().unwrap_or(&effective),
            )?
        };

        let byte_count = write_image_output(output, &png, options.overwrite)?;

        return Ok(CompareOutcome {
            renderer: COMPARE_PNG_RENDERER.to_owned(),
            input_kind: if before_is_png { "png" } else { "session" }.to_owned(),
            output: ExactPath(output.to_path_buf()),
            byte_count,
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
