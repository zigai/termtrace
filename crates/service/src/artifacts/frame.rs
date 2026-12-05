//! Framed native capture PNGs, from files or recorded sessions.

use super::ArtifactService;
use crate::{
    client::{Session, SessionStatus},
    defaults::NATIVE_REPLAY_TIMEOUT,
    Error, Result,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{
    env,
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc},
};
use termtrace_engine::observation::semantic_state_for_session;
use termtrace_evidence::session::read_manifest;
use termtrace_model::{
    artifact::{frame::FrameSettings, visual::VisualManifest},
    execution::session::SessionManifest,
    execution::visual_profile::{PaddingPoints, DEFAULT_PROFILE_DPI},
    terminal::{observation::StatePoint, state::SemanticState},
    value::ExactPath,
};
use termtrace_render::{
    frame_png, png_dimensions, FrameGrid, FrameGridGeometry, FrameRequest, FRAME_PNG_RENDERER,
};
use uuid::Uuid;

/// Result of framing one native capture PNG.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FrameOutcome {
    /// Stable framed PNG renderer identity.
    pub renderer: String,
    /// Input kind: `png` or `session`.
    pub input_kind: String,
    /// Session state selector, or null for a PNG input.
    pub at: Option<String>,
    /// Written PNG path.
    pub output: ExactPath,
    /// Written PNG size in bytes.
    pub byte_count: u64,
    /// Settings used to render.
    pub settings: FrameSettings,
}

impl ArtifactService {
    /// Frame one native capture PNG, or one state of a completed session, into `output`.
    ///
    /// A session input captures the selected state, uses its recording grid for crop settings,
    /// and removes the private capture directory. A PNG input accepts no `at`.
    ///
    /// # Errors
    ///
    /// Returns an error when the input cannot be read or captured, the session is incomplete,
    /// the settings are invalid, the title font family is missing, rendering fails, or the
    /// output cannot be written.
    pub fn frame(
        binary: &Path,
        input: &Path,
        output: &Path,
        settings: &FrameSettings,
        at: Option<&str>,
    ) -> Result<FrameOutcome> {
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
        let (framed, input_kind, reported_at) = if is_png(input) {
            if at.is_some() {
                return Err(invalid(
                    "`at` selects a session state and requires a session input",
                ));
            }

            let capture = fs_err::read(input).map_err(|source| {
                return Error::Filesystem {
                    path: input.to_path_buf(),
                    source,
                };
            })?;
            let framed = render_frame(&capture, None, &effective)?;
            (framed, "png", None)
        } else {
            let at = at.unwrap_or("end");
            let captured = capture_session(binary, input, at, scratch_parent, effective.dpi)?;
            effective.dpi = Some(captured.dpi);
            let grid = FrameGrid {
                state: &captured.state,
                geometry: captured.geometry,
            };
            let framed = render_frame(&captured.png, Some(grid), &effective)?;
            (framed, "session", Some(at.to_owned()))
        };

        write_output(output, &framed)?;

        return Ok(FrameOutcome {
            renderer: FRAME_PNG_RENDERER.to_owned(),
            input_kind: input_kind.to_owned(),
            at: reported_at,
            output: ExactPath(output.to_path_buf()),
            byte_count: framed.len() as u64,
            settings: effective,
        });
    }
}

fn render_frame(
    capture: &[u8],
    grid: Option<FrameGrid<'_>>,
    settings: &FrameSettings,
) -> Result<Vec<u8>> {
    return frame_png(FrameRequest {
        capture_png: capture,
        settings,
        grid,
    })
    .map_err(termtrace_media::Error::Render)
    .map_err(Error::from);
}

pub(super) fn write_output(output: &Path, png: &[u8]) -> Result<()> {
    if let Some(parent) = output
        .parent()
        .filter(|parent| return !parent.as_os_str().is_empty())
    {
        fs_err::create_dir_all(parent).map_err(|source| {
            return Error::Filesystem {
                path: parent.to_path_buf(),
                source,
            };
        })?;
    }

    fs_err::write(output, png).map_err(|source| {
        return Error::Filesystem {
            path: output.to_path_buf(),
            source,
        };
    })?;
    return Ok(());
}

pub(super) fn is_png(input: &Path) -> bool {
    return input.is_file()
        || input
            .extension()
            .is_some_and(|extension| return extension.eq_ignore_ascii_case("png"));
}

/// One completed session capture and its recording grid.
pub(super) struct SessionCapture {
    pub(super) png: Vec<u8>,
    pub(super) state: SemanticState,
    pub(super) geometry: FrameGridGeometry,
    pub(super) dpi: u32,
}

pub(super) struct Scratch(pub(super) PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = fs_err::remove_dir_all(&self.0) {
            tracing::debug!(path = %self.0.display(), %error, "remove frame capture scratch directory");
        }
    }
}

pub(super) fn capture_session(
    binary: &Path,
    session: &Path,
    at: &str,
    scratch_parent: &Path,
    requested_dpi: Option<u32>,
) -> Result<SessionCapture> {
    let point = state_point(at);
    let session_manifest = read_manifest(session)?;
    let dpi = resolve_dpi(recording_dpi(&session_manifest), requested_dpi)?;
    let attached = Session::attach(session, binary.to_path_buf())?;
    if !matches!(attached.status()?, SessionStatus::Completed { .. }) {
        return Err(invalid(
            "frame and compare require a completed session; wait for the recording to finish or use PNG inputs",
        ));
    }

    let state = semantic_state_for_session(session, &point, false)?;
    let destination = scratch_parent.join(format!(".termtrace-frame-{}", Uuid::now_v7()));
    let scratch = Scratch(destination.clone());
    let capture = attached.native().screenshot(
        &point,
        &destination,
        None,
        Arc::new(AtomicBool::new(false)),
        NATIVE_REPLAY_TIMEOUT,
    )?;

    let png = fs_err::read(&capture.screenshot).map_err(|source| {
        return Error::Filesystem {
            path: capture.screenshot.clone(),
            source,
        };
    })?;

    let manifest_path = capture.directory.join("manifest.json");
    let manifest: VisualManifest =
        serde_json::from_slice(&fs_err::read(&manifest_path).map_err(|source| {
            return Error::Filesystem {
                path: manifest_path.clone(),
                source,
            };
        })?)
        .map_err(|source| {
            return Error::InvalidJson {
                path: manifest_path,
                json_path: "$".to_owned(),
                source,
            };
        })?;

    let config_path = capture.directory.join("ghostty-effective-config.txt");
    let effective_config = fs_err::read_to_string(&config_path).map_err(|source| {
        return Error::Filesystem {
            path: config_path,
            source,
        };
    })?;

    drop(scratch);

    let padding = configured_padding(
        &manifest.ghostty_overrides,
        &effective_config,
        session_manifest
            .visual_profile
            .as_ref()
            .and_then(|recorded| return recorded.profile.native.as_ref())
            .and_then(|native| return native.padding_points),
    )?;

    let balance = padding_balance(&manifest.ghostty_overrides, &effective_config)?;
    let geometry = grid_geometry(
        &manifest,
        &state,
        &png,
        padding,
        balance,
        capture_dpi(&session_manifest),
    )?;

    return Ok(SessionCapture {
        png,
        state,
        geometry,
        dpi,
    });
}

fn recording_dpi(manifest: &SessionManifest) -> Option<u32> {
    return manifest.native_profile_dpi();
}

fn capture_dpi(manifest: &SessionManifest) -> u32 {
    if let Some(dpi) = manifest.native_profile_dpi() {
        return dpi;
    }
    return capture_dpi_with_gdk_scale(env::var("GDK_SCALE").ok().as_deref());
}

fn capture_dpi_with_gdk_scale(gdk_scale: Option<&str>) -> u32 {
    let scale = gdk_scale
        .and_then(|value| return value.trim().parse::<u32>().ok())
        .filter(|value| return *value > 0)
        .unwrap_or(1);
    return DEFAULT_PROFILE_DPI.saturating_mul(scale);
}

fn resolve_dpi(recorded: Option<u32>, requested: Option<u32>) -> Result<u32> {
    return match (recorded, requested) {
        (Some(recorded), Some(requested)) if recorded != requested => Err(invalid(format!(
            "recorded session DPI is {recorded}, but the requested DPI {requested} disagrees"
        ))),
        (Some(recorded), _) => Ok(recorded),
        (None, Some(requested)) => Ok(requested),
        (None, None) => Ok(144),
    };
}

/// Resolve a session's recorded capture DPI against a requested value.
pub(super) fn session_dpi(session: &Path, requested: Option<u32>) -> Result<u32> {
    return resolve_dpi(recording_dpi(&read_manifest(session)?), requested);
}

const GHOSTTY_DEFAULT_PADDING_POINTS: u32 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ConfiguredPadding {
    left: u32,
    right: u32,
    top: u32,
}

fn configured_padding(
    overrides: &[String],
    config: &str,
    recorded: Option<PaddingPoints>,
) -> Result<ConfiguredPadding> {
    let fallback_x = recorded.map_or(GHOSTTY_DEFAULT_PADDING_POINTS, |padding| {
        return u32::from(padding.x);
    });
    let fallback_y = recorded.map_or(GHOSTTY_DEFAULT_PADDING_POINTS, |padding| {
        return u32::from(padding.y);
    });

    let (left, right) =
        padding_pair(overrides, config, "window-padding-x")?.unwrap_or((fallback_x, fallback_x));

    let (top, _) =
        padding_pair(overrides, config, "window-padding-y")?.unwrap_or((fallback_y, fallback_y));
    return Ok(ConfiguredPadding { left, right, top });
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PaddingBalance {
    Off,
    CappedTop,
    Equal,
}

fn padding_balance(overrides: &[String], config: &str) -> Result<PaddingBalance> {
    return match setting(overrides, config, "window-padding-balance") {
        None | Some("false") => Ok(PaddingBalance::Off),
        Some("true") => Ok(PaddingBalance::CappedTop),
        Some("equal") => Ok(PaddingBalance::Equal),
        Some(other) => Err(invalid(format!(
            "capture config `window-padding-balance` is not true, equal, or false: `{other}`"
        ))),
    };
}

fn padding_pair(overrides: &[String], config: &str, key: &str) -> Result<Option<(u32, u32)>> {
    return setting(overrides, config, key)
        .map(|raw| {
            let not_padding = || {
                return invalid(format!(
                    "capture config `{key}` is not an integer or an integer pair: `{raw}`"
                ));
            };

            let (leading, trailing) = raw.split_once(',').unwrap_or((raw, raw));
            let leading = leading
                .trim()
                .parse::<u32>()
                .map_err(|_error| return not_padding())?;
            let trailing = trailing
                .trim()
                .parse::<u32>()
                .map_err(|_error| return not_padding())?;

            return Ok((leading, trailing));
        })
        .transpose();
}

fn setting<'value>(
    overrides: &'value [String],
    config: &'value str,
    key: &str,
) -> Option<&'value str> {
    let flag = format!("--{key}=");
    if let Some(value) = overrides
        .iter()
        .rev()
        .find_map(|value| return value.strip_prefix(&flag))
    {
        return Some(value.trim());
    }
    return config
        .lines()
        .rev()
        .filter_map(|line| return line.split_once('='))
        .find(|(name, _)| return name.trim() == key)
        .map(|(_, raw)| return raw.trim());
}

fn padding_pixels(points: u32, dpi: u32) -> u32 {
    return points.saturating_mul(dpi) / 72;
}

fn state_point(at: &str) -> StatePoint {
    if at == "end" {
        return StatePoint::LatestPresented;
    }
    return StatePoint::Marker {
        label: at.to_owned(),
    };
}

fn grid_geometry(
    manifest: &VisualManifest,
    state: &SemanticState,
    png: &[u8],
    padding_points: ConfiguredPadding,
    balance: PaddingBalance,
    dpi: u32,
) -> Result<FrameGridGeometry> {
    let report = manifest.geometry_report;
    if report.cols != state.cols || report.rows != state.rows {
        return Err(invalid(format!(
            "native capture grid {}x{} differs from the recorded {}x{} grid",
            report.cols, report.rows, state.cols, state.rows
        )));
    }

    if report.cell_width == 0 || report.cell_height == 0 {
        return Err(invalid("native capture reports a zero cell size"));
    }

    let (png_width, png_height) = png_dimensions(png).map_err(termtrace_media::Error::Render)?;
    if (png_width, png_height) != (u32::from(manifest.width), u32::from(manifest.height)) {
        return Err(invalid(format!(
            "native capture image is {png_width}x{png_height}, but its manifest records {}x{}",
            manifest.width, manifest.height
        )));
    }

    let width = u32::from(manifest.width);
    let height = u32::from(manifest.height);
    let text_width = u32::from(report.text_width);
    let text_height = u32::from(report.text_height);
    let padding_left = padding_pixels(padding_points.left, dpi);
    let padding_right = padding_pixels(padding_points.right, dpi);
    let padding_top = padding_pixels(padding_points.top, dpi);
    if padding_left.saturating_add(text_width) > width
        || padding_top.saturating_add(text_height) > height
    {
        return Err(invalid(format!(
            "native capture padding {padding_left}x{padding_top} and text area {text_width}x{text_height} exceed its {width}x{height} image"
        )));
    }

    let (left, top) = grid_origin(
        (width, height),
        (
            u32::from(report.cols) * u32::from(report.cell_width),
            u32::from(report.rows) * u32::from(report.cell_height),
        ),
        ConfiguredPadding {
            left: padding_left,
            right: padding_right,
            top: padding_top,
        },
        u32::from(report.cell_width),
        balance,
    );

    return Ok(FrameGridGeometry {
        cell_width: report.cell_width,
        cell_height: report.cell_height,
        left,
        top,
    });
}

fn grid_origin(
    image: (u32, u32),
    grid: (u32, u32),
    padding: ConfiguredPadding,
    cell_width: u32,
    balance: PaddingBalance,
) -> (u32, u32) {
    if balance == PaddingBalance::Off {
        return (padding.left, padding.top);
    }

    let left = image.0.saturating_sub(grid.0) / 2;
    let top = image.1.saturating_sub(grid.1) / 2;

    if balance == PaddingBalance::Equal {
        return (left, top);
    }

    // Ghostty caps the balanced top padding at the balanced explicit horizontal padding plus half
    // a cell width and moves the rest below the grid.
    let horizontal = padding.left.saturating_add(padding.right);
    return (left, top.min(u32::midpoint(horizontal, cell_width)));
}

fn invalid(reason: impl Into<String>) -> Error {
    return Error::InvalidOperation {
        reason: reason.into(),
        source: None,
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn symmetric_padding(x: u32, y: u32) -> ConfiguredPadding {
        return ConfiguredPadding {
            left: x,
            right: x,
            top: y,
        };
    }

    #[test]
    fn unbalanced_padding_places_the_grid_at_the_configured_padding() {
        assert_eq!(
            grid_origin(
                (120, 90),
                (80, 40),
                symmetric_padding(6, 4),
                10,
                PaddingBalance::Off
            ),
            (6, 4)
        );
    }

    #[test]
    fn equal_balance_centers_the_grid_and_rounds_odd_remainders_down() {
        assert_eq!(
            grid_origin(
                (121, 87),
                (80, 40),
                symmetric_padding(6, 4),
                10,
                PaddingBalance::Equal
            ),
            (20, 23)
        );
    }

    #[test]
    fn true_balance_caps_the_top_padding_and_centers_the_columns() {
        assert_eq!(
            grid_origin(
                (121, 87),
                (80, 40),
                symmetric_padding(6, 4),
                10,
                PaddingBalance::CappedTop
            ),
            (20, 11)
        );
        assert_eq!(
            grid_origin(
                (121, 51),
                (80, 40),
                symmetric_padding(6, 4),
                11,
                PaddingBalance::CappedTop
            ),
            (20, 5)
        );
        assert_eq!(
            grid_origin(
                (121, 87),
                (80, 40),
                ConfiguredPadding {
                    left: 4,
                    right: 12,
                    top: 4,
                },
                10,
                PaddingBalance::CappedTop
            ),
            (20, 13)
        );
    }

    #[test]
    fn padding_settings_follow_the_overrides_ghostty_received_before_the_config() {
        let config =
            "window-padding-balance = equal\nwindow-padding-x = 10\nwindow-padding-y = 6\n";

        let overrides = [
            "--window-padding-x=4".to_owned(),
            "--window-padding-balance=true".to_owned(),
        ];

        assert_eq!(
            padding_balance(&[], config).expect("config balance"),
            PaddingBalance::Equal
        );
        assert_eq!(
            padding_balance(&overrides, config).expect("overridden balance"),
            PaddingBalance::CappedTop
        );
        assert_eq!(
            padding_balance(&[], "").expect("default balance"),
            PaddingBalance::Off
        );
        assert!(padding_balance(&[], "window-padding-balance = sideways\n").is_err());
        assert_eq!(
            configured_padding(&overrides, config, None).expect("padding"),
            symmetric_padding(4, 6)
        );
    }

    #[test]
    fn padding_pairs_and_defaults_match_ghostty_padding_rules() {
        let paired = "window-padding-x = 10,14\nwindow-padding-y = 8, 12\n";
        assert_eq!(
            configured_padding(&[], paired, None).expect("paired padding"),
            ConfiguredPadding {
                left: 10,
                right: 14,
                top: 8,
            }
        );

        let single = "window-padding-x = 10\nwindow-padding-y = 6\n";
        assert_eq!(
            configured_padding(&[], single, None).expect("single padding"),
            symmetric_padding(10, 6)
        );
        assert_eq!(
            configured_padding(&[], "", Some(PaddingPoints { x: 3, y: 5 }))
                .expect("recorded padding"),
            symmetric_padding(3, 5)
        );
        assert_eq!(
            configured_padding(&[], "", None).expect("ghostty default padding"),
            symmetric_padding(
                GHOSTTY_DEFAULT_PADDING_POINTS,
                GHOSTTY_DEFAULT_PADDING_POINTS
            )
        );
    }

    #[test]
    fn capture_dpi_defaults_to_96_and_scales_with_positive_gdk_scale() {
        assert_eq!(capture_dpi_with_gdk_scale(None), 96);
        assert_eq!(capture_dpi_with_gdk_scale(Some("")), 96);
        assert_eq!(capture_dpi_with_gdk_scale(Some("0")), 96);
        assert_eq!(capture_dpi_with_gdk_scale(Some("invalid")), 96);
        assert_eq!(capture_dpi_with_gdk_scale(Some("1")), 96);
        assert_eq!(capture_dpi_with_gdk_scale(Some("2")), 192);
    }

    #[test]
    fn malformed_padding_values_are_rejected() {
        for value in ["10,", ",10", "10,x", "x,10", "10,10,10", "-1", "1.5", ""] {
            let config = format!("window-padding-x = {value}\n");
            assert!(
                configured_padding(&[], &config, None).is_err(),
                "`{value}` must be rejected"
            );
        }
    }
}
