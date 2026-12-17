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
    io::Write as _,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{atomic::AtomicBool, Arc},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};
use termtrace_engine::observation::{semantic_state_for_prefix, semantic_state_for_session};
use termtrace_evidence::{
    artifact::{commit_directory, create_private_directory, write_secure_unsynced},
    session::{read_completion, read_manifest},
};
use termtrace_model::error::JsonError;
use termtrace_model::{
    artifact::{
        frame::{FrameRenderer, FrameSettings},
        visual::VisualManifest,
    },
    execution::layout::SessionLayout,
    execution::session::SessionManifest,
    execution::visual_profile::{NativeProfileBase, PaddingPoints, DEFAULT_PROFILE_DPI},
    terminal::{observation::StatePoint, state::SemanticState},
    value::ExactPath,
};
use termtrace_render::{
    frame_png, png_dimensions, render_png_with_options, FrameGrid, FrameGridGeometry, FrameRequest,
    SemanticRenderOptions, FRAME_PNG_RENDERER, SEMANTIC_CELL_HEIGHT, SEMANTIC_CELL_WIDTH,
};
use uuid::Uuid;

/// Capture and output options for framing and comparison.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameCaptureOptions {
    /// Capture backend for session inputs (`native` or `semantic`).
    pub renderer: FrameRenderer,
    /// Integer display scale (`1..=4`) applied to semantic rendering or unprofiled native captures.
    pub scale: Option<u16>,
    /// Allow installed system fonts as fallback for semantic rendering (CJK, emoji).
    pub system_font_fallback: bool,
    /// Replace an existing output file instead of failing when it already exists.
    pub overwrite: bool,
}

impl Default for FrameCaptureOptions {
    fn default() -> Self {
        return Self {
            renderer: FrameRenderer::Native,
            scale: None,
            system_font_fallback: false,
            overwrite: true,
        };
    }
}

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
        return Self::frame_with_options(
            binary,
            input,
            output,
            settings,
            at,
            &FrameCaptureOptions::default(),
        );
    }

    /// Frame one native capture PNG, or one state of a live or completed session, into `output`
    /// (`.png` or `.webp`) using custom capture and output options.
    ///
    /// # Errors
    ///
    /// Returns an error when the input cannot be read or captured, the session selector or scale
    /// is invalid, the settings are invalid, the title font family is missing, rendering or WebP
    /// encoding fails, the output exists without `overwrite`, or the output cannot be written.
    pub fn frame_with_options(
        binary: &Path,
        input: &Path,
        output: &Path,
        settings: &FrameSettings,
        at: Option<&str>,
        options: &FrameCaptureOptions,
    ) -> Result<FrameOutcome> {
        if !options.overwrite && output.exists() {
            return Err(invalid(format!(
                "output already exists: {}; pass --overwrite to replace it",
                output.display()
            )));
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
        let (framed, input_kind, reported_at) = if is_png(input) {
            if at.is_some() {
                return Err(invalid(
                    "`at` selects a session state and requires a session input",
                ));
            }

            if options.renderer == FrameRenderer::Semantic {
                return Err(invalid(
                    "`renderer: semantic` requires a session input, not a PNG file",
                ));
            }

            if options.scale.is_some() {
                return Err(invalid("`scale` requires a session input, not a PNG file"));
            }

            if options.system_font_fallback {
                return Err(invalid(
                    "`system_font_fallback` requires a session input with semantic rendering",
                ));
            }

            if effective.auto_title {
                return Err(invalid(
                    "`auto_title` reads the terminal title from a session input, not a PNG file",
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
            let captured = capture_session_with_options(
                binary,
                input,
                at,
                scratch_parent,
                effective.dpi,
                options,
                effective.hide_cursor,
                effective.inner_padding_points.is_some(),
            )?;
            effective.dpi = Some(captured.dpi);
            apply_auto_title(&mut effective, &captured.state);
            let mut render_settings = effective.clone();

            if options.renderer == FrameRenderer::Semantic {
                // Semantic rendering already omitted the cursor cleanly without erasing glyphs.
                render_settings.hide_cursor = false;
            }

            let grid = FrameGrid {
                state: &captured.state,
                geometry: captured.geometry,
            };
            let framed = render_frame(&captured.png, Some(grid), &render_settings)?;
            (framed, "session", Some(at.to_owned()))
        };
        let byte_count = write_image_output(output, &framed, options.overwrite)?;

        return Ok(FrameOutcome {
            renderer: FRAME_PNG_RENDERER.to_owned(),
            input_kind: input_kind.to_owned(),
            at: reported_at,
            output: ExactPath(output.to_path_buf()),
            byte_count,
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

/// Write PNG bytes to `output`, encoding as lossless WebP via `ffmpeg` when `output` ends with
/// `.webp`.
///
/// # Errors
///
/// Returns an error when `output` exists and `overwrite` is false, WebP encoding fails, or
/// filesystem writes fail.
pub fn write_image_output(output: &Path, png: &[u8], overwrite: bool) -> Result<u64> {
    if !overwrite && output.exists() {
        return Err(invalid(format!(
            "output already exists: {}; pass --overwrite to replace it",
            output.display()
        )));
    }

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

    let is_webp = output
        .extension()
        .is_some_and(|extension| return extension.eq_ignore_ascii_case("webp"));

    let encoded;
    let payload: &[u8] = if is_webp {
        encoded = encode_png_as_webp(png)?;

        &encoded
    } else {
        png
    };

    fs_err::write(output, payload).map_err(|source| {
        return Error::Filesystem {
            path: output.to_path_buf(),
            source,
        };
    })?;
    return Ok(payload.len() as u64);
}

/// Convert PNG bytes into lossless WebP bytes using `ffmpeg`.
///
/// # Errors
///
/// Returns an error when `ffmpeg` cannot be spawned or returns a non-zero exit status.
pub fn encode_png_as_webp(png: &[u8]) -> Result<Vec<u8>> {
    let mut child = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "png_pipe",
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-c:v",
            "libwebp",
            "-lossless",
            "1",
            "-f",
            "webp",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| {
            return Error::invalid_operation_with_source("spawn ffmpeg for WebP encoding", source);
        })?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| return invalid("ffmpeg stdin pipe unavailable for WebP encoding"))?;

    let (write_result, output_result) = thread::scope(|scope| {
        let writer = scope.spawn(move || {
            let result = stdin.write_all(png);
            drop(stdin);
            return result;
        });

        let output = child.wait_with_output();
        let written = writer.join();
        return (written, output);
    });

    let output = output_result.map_err(|source| {
        return Error::invalid_operation_with_source("wait for ffmpeg WebP encoding", source);
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();

        return Err(invalid(format!(
            "ffmpeg WebP encoding failed ({}): {stderr}",
            output.status
        )));
    }

    if let Ok(Err(source)) = write_result {
        return Err(Error::invalid_operation_with_source(
            "write PNG bytes to ffmpeg stdin",
            source,
        ));
    }

    if output.stdout.is_empty() {
        return Err(invalid("ffmpeg produced an empty WebP output"));
    }
    return Ok(output.stdout);
}

fn apply_auto_title(settings: &mut FrameSettings, state: &SemanticState) {
    if settings.auto_title && settings.title.is_none() {
        let title = String::from_utf8_lossy(state.metadata.title.as_bytes())
            .trim()
            .to_owned();

        if !title.is_empty() {
            settings.title = Some(title);
        }
    }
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

#[expect(
    clippy::too_many_arguments,
    reason = "internal session capture helper takes explicit binary, session, selector, scratch, dpi, and capture flags"
)]
pub(super) fn capture_session_with_options(
    binary: &Path,
    session: &Path,
    at: &str,
    scratch_parent: &Path,
    requested_dpi: Option<u32>,
    options: &FrameCaptureOptions,
    hide_cursor: bool,
    has_explicit_inner_padding: bool,
) -> Result<SessionCapture> {
    if let Some(scale) = options.scale
        && !(1..=4).contains(&scale)
    {
        return Err(invalid(format!(
            "scale must be between 1 and 4, got {scale}"
        )));
    }

    let point = state_point(at);
    let session_manifest = read_manifest(session)?;
    let attached = Session::attach(session, binary.to_path_buf())?;
    let status = attached.status()?;
    let live_boundary = match &status {
        SessionStatus::Completed { .. } => None,
        SessionStatus::Live { boundaries, .. } => {
            if at != "end" {
                return Err(invalid(
                    "live session framing supports only `--at end` (latest presented state); wait for completion to select a marker",
                ));
            }

            Some(boundaries.durable.clone())
        }
    };

    let cancelled = Arc::new(AtomicBool::new(false));
    let state = match &live_boundary {
        None => semantic_state_for_session(session, &point, false)?,
        Some(boundary) => semantic_state_for_prefix(session, boundary, &cancelled)?,
    };

    if options.renderer == FrameRenderer::Semantic {
        let scale = options.scale.unwrap_or(1);
        let default_dpi = DEFAULT_PROFILE_DPI.saturating_mul(u32::from(scale));
        let dpi = requested_dpi.unwrap_or(default_dpi);
        let pad_logical: u16 = if has_explicit_inner_padding { 0 } else { 12 };
        let png = render_png_with_options(
            &state,
            &SemanticRenderOptions {
                scale,
                padding_px: pad_logical,
                hide_cursor,
                system_font_fallback: options.system_font_fallback,
                ..SemanticRenderOptions::default()
            },
        )
        .map_err(termtrace_media::Error::Render)?;

        let scaled_pad = u32::from(pad_logical).saturating_mul(u32::from(scale));
        let geometry = FrameGridGeometry {
            cell_width: SEMANTIC_CELL_WIDTH.saturating_mul(scale),
            cell_height: SEMANTIC_CELL_HEIGHT.saturating_mul(scale),
            left: scaled_pad,
            top: scaled_pad,
        };

        return Ok(SessionCapture {
            png,
            state,
            geometry,
            dpi,
        });
    }

    let scale_dpi = options
        .scale
        .map(|scale| return DEFAULT_PROFILE_DPI.saturating_mul(u32::from(scale)));

    if let (Some(req), Some(scaled)) = (requested_dpi, scale_dpi)
        && req != scaled
    {
        return Err(invalid(format!(
            "requested DPI {req} disagrees with --scale {} ({scaled} DPI)",
            options.scale.unwrap_or(1)
        )));
    }

    let effective_requested_dpi = requested_dpi.or(scale_dpi);
    let dpi = resolve_dpi(recording_dpi(&session_manifest), effective_requested_dpi)?;
    let dpi_override = if recording_dpi(&session_manifest).is_none() { scale_dpi } else { None };
    let effective_dpi = dpi_override.unwrap_or_else(|| return capture_dpi(&session_manifest));

    let cache_dir = if live_boundary.is_none() {
        native_capture_cache_path(
            session,
            binary,
            &session_manifest,
            &point,
            dpi_override,
            effective_dpi,
        )
    } else {
        None
    };

    if let Some(cached_dir) = cache_dir.as_deref()
        && let Some((png, geometry)) =
            load_cached_native_capture(cached_dir, &session_manifest, &state, effective_dpi)
    {
        return Ok(SessionCapture {
            png,
            state,
            geometry,
            dpi,
        });
    }

    let destination = scratch_parent.join(format!(".termtrace-frame-{}", Uuid::now_v7()));
    let scratch = Scratch(destination.clone());
    let capture = match &live_boundary {
        None => attached.native().screenshot_with_dpi(
            &point,
            &destination,
            None,
            dpi_override,
            cancelled,
            NATIVE_REPLAY_TIMEOUT,
        )?,
        Some(boundary) => attached.native().screenshot_live_with_dpi(
            boundary,
            &destination,
            None,
            dpi_override,
            cancelled,
            NATIVE_REPLAY_TIMEOUT,
        )?,
    };

    let png = fs_err::read(&capture.screenshot).map_err(|source| {
        return Error::Filesystem {
            path: capture.screenshot.clone(),
            source,
        };
    })?;

    let manifest_path = capture.directory.join("manifest.json");
    let manifest_bytes = fs_err::read(&manifest_path).map_err(|source| {
        return Error::Filesystem {
            path: manifest_path.clone(),
            source,
        };
    })?;

    let manifest: VisualManifest = serde_json::from_slice(&manifest_bytes).map_err(|source| {
        return Error::InvalidJson {
            path: manifest_path,
            json_path: "$".to_owned(),
            source: JsonError::new(source),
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
    let geometry = grid_geometry(&manifest, &state, &png, padding, balance, effective_dpi)?;

    if let Some(cached_dir) = cache_dir.as_deref() {
        store_cached_native_capture(
            session,
            cached_dir,
            &png,
            &manifest_bytes,
            effective_config.as_bytes(),
        );
    }

    return Ok(SessionCapture {
        png,
        state,
        geometry,
        dpi,
    });
}

const NATIVE_CAPTURE_CACHE_VERSION: &str = "native-frame-capture-v1";
const NATIVE_CAPTURE_CACHE_PREFIX: &str = "native-capture-";
const MAX_NATIVE_CAPTURE_CACHE_ENTRIES: usize = 16;

fn native_capture_cache_path(
    session: &Path,
    binary: &Path,
    session_manifest: &SessionManifest,
    point: &StatePoint,
    dpi_override: Option<u32>,
    effective_dpi: u32,
) -> Option<PathBuf> {
    let completion = read_completion(session).ok()?;
    let encoded_point = serde_json::to_vec(point).ok()?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(NATIVE_CAPTURE_CACHE_VERSION.as_bytes());
    hasher.update(b"\0");
    hasher.update(completion.final_event_hash.as_bytes());
    hasher.update(b"\0");
    hasher.update(&encoded_point);
    hasher.update(b"\0");
    hasher.update(&dpi_override.unwrap_or(0).to_le_bytes());
    hasher.update(&effective_dpi.to_le_bytes());

    if let Some(profile) = &session_manifest.visual_profile {
        let encoded_profile = serde_json::to_vec(profile).ok()?;
        hasher.update(&encoded_profile);
    }

    hasher.update(b"\0");
    hash_file_stamp(&mut hasher, binary);

    if let Ok(ghostty) = env::var("TERMTRACE_GHOSTTY") {
        hasher.update(ghostty.as_bytes());
        hash_file_stamp(&mut hasher, Path::new(&ghostty));
    }

    let reads_user_ghostty = session_manifest
        .visual_profile
        .as_ref()
        .and_then(|recorded| return recorded.profile.native.as_ref())
        .is_none_or(|native| return native.base == NativeProfileBase::User);

    if reads_user_ghostty && let Some(config_dir) = user_ghostty_config_dir() {
        hash_file_stamp(&mut hasher, &config_dir.join("config"));
        hash_file_stamp(&mut hasher, &config_dir.join("config.ghostty"));
    }

    let key = hasher.finalize().to_hex();
    return Some(
        SessionLayout::new(session)
            .derived_cache()
            .join(format!("{NATIVE_CAPTURE_CACHE_PREFIX}{key}")),
    );
}

fn user_ghostty_config_dir() -> Option<PathBuf> {
    let base = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| return path.is_absolute())
        .or_else(|| {
            return env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| return path.is_absolute())
                .map(|home| return home.join(".config"));
        })?;
    return Some(base.join("ghostty"));
}

fn hash_file_stamp(hasher: &mut blake3::Hasher, path: &Path) {
    hasher.update(path.as_os_str().as_encoded_bytes());
    hasher.update(b"\0");

    if let Ok(metadata) = fs_err::metadata(path) {
        hasher.update(&metadata.len().to_le_bytes());

        if let Ok(modified) = metadata.modified()
            && let Ok(duration) = modified.duration_since(UNIX_EPOCH)
        {
            hasher.update(&duration.as_nanos().to_le_bytes());
        }
    }
}

fn is_owner_only_dir(path: &Path) -> bool {
    return fs_err::symlink_metadata(path).is_ok_and(|metadata| {
        return metadata.file_type().is_dir()
            && !metadata.file_type().is_symlink()
            && metadata.permissions().mode().trailing_zeros() >= 6;
    });
}

fn read_owner_only_file(path: &Path) -> Option<Vec<u8>> {
    let metadata = fs_err::symlink_metadata(path).ok()?;
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.permissions().mode().trailing_zeros() < 6
    {
        return None;
    }
    return fs_err::read(path).ok();
}

fn load_cached_native_capture(
    cache_dir: &Path,
    session_manifest: &SessionManifest,
    state: &SemanticState,
    effective_dpi: u32,
) -> Option<(Vec<u8>, FrameGridGeometry)> {
    if !is_owner_only_dir(cache_dir) {
        return None;
    }

    let png = read_owner_only_file(&cache_dir.join("screen.png"))?;
    let manifest_bytes = read_owner_only_file(&cache_dir.join("manifest.json"))?;
    let config_bytes = read_owner_only_file(&cache_dir.join("ghostty-effective-config.txt"))?;
    let effective_config = String::from_utf8(config_bytes).ok()?;
    let manifest: VisualManifest = serde_json::from_slice(&manifest_bytes).ok()?;
    let padding = configured_padding(
        &manifest.ghostty_overrides,
        &effective_config,
        session_manifest
            .visual_profile
            .as_ref()
            .and_then(|recorded| return recorded.profile.native.as_ref())
            .and_then(|native| return native.padding_points),
    )
    .ok()?;

    let balance = padding_balance(&manifest.ghostty_overrides, &effective_config).ok()?;
    let geometry = grid_geometry(&manifest, state, &png, padding, balance, effective_dpi).ok()?;
    return Some((png, geometry));
}

fn store_cached_native_capture(
    session: &Path,
    target: &Path,
    png: &[u8],
    manifest_bytes: &[u8],
    effective_config: &[u8],
) {
    let cache_root = SessionLayout::new(session).derived_cache();
    if !is_owner_only_dir(&cache_root)
        && let Err(error) = create_private_directory(&cache_root)
    {
        tracing::debug!(path = %cache_root.display(), %error, "create native capture cache root");
        return;
    }

    let staging = cache_root.join(format!(".native-capture-tmp-{}", Uuid::now_v7()));
    let _cleanup = Scratch(staging.clone());

    if let Err(error) = create_private_directory(&staging)
        .and_then(|()| return write_secure_unsynced(&staging.join("screen.png"), png))
        .and_then(|()| return write_secure_unsynced(&staging.join("manifest.json"), manifest_bytes))
        .and_then(|()| {
            return write_secure_unsynced(
                &staging.join("ghostty-effective-config.txt"),
                effective_config,
            );
        })
        .and_then(|()| return commit_directory(&cache_root, &staging, target, true))
    {
        tracing::debug!(path = %target.display(), %error, "store native capture cache entry");
        return;
    }

    prune_native_capture_cache(&cache_root, target);
}

fn prune_native_capture_cache(cache_root: &Path, preserve: &Path) {
    let Ok(read_dir) = fs_err::read_dir(cache_root) else {
        return;
    };
    let mut entries: Vec<(SystemTime, PathBuf)> = read_dir
        .filter_map(|entry| return entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name();
            if !name
                .as_encoded_bytes()
                .starts_with(NATIVE_CAPTURE_CACHE_PREFIX.as_bytes())
            {
                return None;
            }

            let path = entry.path();

            if path == preserve {
                return None;
            }

            let modified = fs_err::symlink_metadata(&path)
                .ok()
                .and_then(|metadata| return metadata.modified().ok())
                .unwrap_or(UNIX_EPOCH);
            return Some((modified, path));
        })
        .collect();

    if entries.len() < MAX_NATIVE_CAPTURE_CACHE_ENTRIES {
        return;
    }

    entries.sort_by_key(|(modified, _)| return *modified);
    let remove_count = entries
        .len()
        .saturating_sub(MAX_NATIVE_CAPTURE_CACHE_ENTRIES - 1);

    for (_, path) in entries.into_iter().take(remove_count) {
        if let Err(error) = fs_err::remove_dir_all(&path) {
            tracing::debug!(path = %path.display(), %error, "evict native capture cache entry");
        }
    }
}

/// Derive the terminal cell grid geometry for an existing native screenshot capture directory.
///
/// # Errors
///
/// Returns an error when the session manifest, visual manifest, or Ghostty config cannot be read
/// or disagrees with the capture PNG and semantic state.
pub fn frame_grid_for_native_capture(
    session: &Path,
    capture_dir: &Path,
    state: &SemanticState,
    png: &[u8],
    dpi_override: Option<u32>,
) -> Result<(FrameGridGeometry, u32)> {
    let session_manifest = read_manifest(session)?;
    let manifest_path = capture_dir.join("manifest.json");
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
                source: JsonError::new(source),
            };
        })?;

    let config_path = capture_dir.join("ghostty-effective-config.txt");
    let effective_config = fs_err::read_to_string(&config_path).map_err(|source| {
        return Error::Filesystem {
            path: config_path,
            source,
        };
    })?;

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
    let effective_dpi = dpi_override.unwrap_or_else(|| return capture_dpi(&session_manifest));
    let geometry = grid_geometry(&manifest, state, png, padding, balance, effective_dpi)?;
    let dpi = resolve_dpi(recording_dpi(&session_manifest), dpi_override)?;
    return Ok((geometry, dpi));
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
        (None, None) => Ok(DEFAULT_PROFILE_DPI),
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

    #[test]
    fn native_capture_cache_stores_inside_existing_derived_cache_and_evicts_oldest() {
        use tempfile::TempDir;

        let dir = TempDir::new().expect("temp session");
        let session = dir.path();
        let cache_root = SessionLayout::new(session).derived_cache();
        create_private_directory(&cache_root).expect("pre-existing derived cache");

        let target = cache_root.join(format!("{NATIVE_CAPTURE_CACHE_PREFIX}first"));
        store_cached_native_capture(session, &target, b"png-bytes", b"{}", b"");
        assert!(is_owner_only_dir(&target));
        assert_eq!(
            read_owner_only_file(&target.join("screen.png")).as_deref(),
            Some(b"png-bytes".as_slice())
        );

        for index in 0..=MAX_NATIVE_CAPTURE_CACHE_ENTRIES {
            let entry = cache_root.join(format!("{NATIVE_CAPTURE_CACHE_PREFIX}entry-{index:02}"));
            store_cached_native_capture(session, &entry, b"png", b"{}", b"");
        }

        let remaining = fs_err::read_dir(&cache_root)
            .expect("read cache root")
            .filter_map(|entry| return entry.ok())
            .filter(|entry| {
                return entry
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(NATIVE_CAPTURE_CACHE_PREFIX.as_bytes());
            })
            .count();
        assert!(remaining <= MAX_NATIVE_CAPTURE_CACHE_ENTRIES);
    }
}
