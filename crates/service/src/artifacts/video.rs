//! Presentation videos of completed sessions: plan, preview, or render.

use super::{
    frame::{session_dpi, Scratch},
    frame_video::{frame_pane, output_scratch, Encoding, Pane},
    ArtifactService,
};
use crate::{error::Error, Result};
use nix::{
    errno::Errno,
    fcntl::{open, openat, renameat2, OFlag, RenameFlags},
    sys::stat::{fchmod, fstat, Mode, SFlag},
    unistd::{unlinkat, UnlinkatFlags},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    fmt,
    fs::File,
    io, iter,
    os::fd::OwnedFd,
    os::unix::ffi::OsStrExt as _,
    path::{Component, Path, PathBuf},
    time::Duration,
};
use termtrace_engine::{
    replay::index_session_for_video,
    timeline::{resolve_session_source_selection, SourceRange},
    Error as EngineError,
};
use termtrace_evidence::{
    artifact::commit_directory, event_log::EventLogSummary, session::validate_completed_session,
};
use termtrace_media::{
    native_capture::{
        capture, native_capture_target, CaptureKind, CaptureOptions, VISUAL_DIRECTORY,
    },
    presentation::{
        export as export_presentation, export_derivatives, export_framed_mp4, normalize_edit,
        plan_with_capture_directory, preview as preview_presentation, read_edit_plan,
        verify_source_selection, video_clip_ranges_session, video_clips, EditPlan, NormalizedEdit,
        PixelTransform, PresentationDelivery, PresentationPlan, PresentationSource,
        PresentationSourceRequest, PreviewOptions, VideoIdlePolicy, VideoRenderConfig,
        EDIT_PLAN_VERSION,
    },
    Error as MediaError,
};
use termtrace_model::error::JsonError;
use termtrace_model::{
    artifact::{
        derivative::{DerivativeExportOptions, DerivativeFormat, GifLoop},
        frame::FrameSettings,
        save::SemanticRasterProfile,
        sdk::{ArtifactSourceKind, MediaArtifactResult},
        visual::VisualManifest,
    },
    execution::layout::SessionLayout,
    execution::session::CaptureTarget,
    protocol::capability::{
        NATIVE_VIDEO_CAPABILITY, PRESENTATION_CAPABILITY, SEMANTIC_VIDEO_CAPABILITY,
    },
    terminal::replay::StateSelection,
    value::ByteString,
};

const VIDEO_IDLE_THRESHOLD_NS: u64 = 2_000_000_000;
const VIDEO_IDLE_CONTEXT_NS: u64 = 500_000_000;
const VISUAL_MANIFEST: &str = "manifest.json";
/// Suffix of the manifested render directory kept next to a published video.
const SIDECAR_SUFFIX: &str = ".termtrace";

/// Delivery quality and default timing policy.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VideoPreset {
    /// Crisp, compact H.264 suitable for documentation.
    #[default]
    Docs,
    /// High-motion H.264 suitable for social publishing.
    Social,
    /// Lossless H.264 encoding with full chroma.
    Lossless,
}

/// Where a video's pixels come from.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VideoRenderer {
    /// Verified pixels captured from the real Ghostty renderer; never falls back.
    #[default]
    Native,
    /// Deterministic pixels generated from canonical semantic replay.
    Semantic,
    /// Explicit native replay pixels; never original execution or semantic substitution.
    #[serde(rename = "native_replay")]
    ReplayNative,
    /// Reuse verified original-execution CFR pixels only; never replay the application.
    OriginalExecution,
}

impl VideoRenderer {
    const fn as_str(self) -> &'static str {
        return match self {
            Self::Native => "native",
            Self::Semantic => "semantic",
            Self::ReplayNative => "native_replay",
            Self::OriginalExecution => "original_execution",
        };
    }
}

/// Whether the recorded cursor stays visible.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CursorStyle {
    /// Preserve the cursor captured in the source.
    #[default]
    Recorded,
    /// Mask the cursor using canonical cursor geometry.
    Hidden,
}

/// What a video request produces.
#[derive(Clone, Debug)]
pub enum VideoMode {
    /// Resolve the presentation plan without rendering.
    Plan,
    /// Render a contact sheet and low-resolution review video into a new directory.
    Preview {
        /// New preview directory.
        directory: PathBuf,
        /// Storyboard and review-video settings.
        options: PreviewOptions,
    },
    /// Render MP4, GIF, or VP9 `WebM`. [`VideoRequest::sidecar`] keeps the manifested render
    /// directory beside it, and [`VideoRequest::overwrite`] lets the render replace existing
    /// paths.
    Render {
        /// Lowercase `.mp4`, `.gif`, or `.webm` output path.
        out: PathBuf,
    },
}

/// Where an edit plan comes from.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EditSource {
    /// JSON edit file; relative subtitle paths resolve beside it.
    File {
        /// Edit-plan JSON file.
        #[serde(with = "termtrace_model::value::exact_path")]
        #[schemars(with = "termtrace_model::value::ExactPath")]
        path: PathBuf,
    },
    /// In-memory edit; relative subtitle paths need `resource_base`.
    Plan {
        /// Edit plan.
        edit: Box<EditPlan>,
        /// Directory that relative subtitle paths are joined to.
        #[serde(default, with = "termtrace_model::value::exact_path::option")]
        #[schemars(with = "Option<termtrace_model::value::ExactPath>")]
        resource_base: Option<PathBuf>,
    },
}

/// A presentation video of one completed session.
#[derive(Clone, Debug)]
pub struct VideoRequest {
    /// Completed canonical session.
    pub session: PathBuf,
    /// Plan, preview, or render.
    pub mode: VideoMode,
    /// Strict versioned edit plan; the facade options below are ignored when set.
    pub edit: Option<EditSource>,
    /// Delivery quality and default timing policy.
    pub preset: VideoPreset,
    /// Exact output frame rate; a native capture must match.
    pub fps: Option<u16>,
    /// Pixel source.
    pub renderer: VideoRenderer,
    /// Semantic rasterization quality; invalid for the native renderer.
    pub semantic_raster_profile: Option<SemanticRasterProfile>,
    /// Exact even output dimensions.
    pub resolution: Option<CaptureTarget>,
    /// Integer output scale.
    pub scale: Option<u16>,
    /// Begin at this unique marker.
    pub start_marker: Option<String>,
    /// End at this unique marker.
    pub end_marker: Option<String>,
    /// Remove child-output gaps longer than two seconds.
    pub trim_idle: bool,
    /// First-frame hold; preset-specific when `None`.
    pub hold_start: Option<Duration>,
    /// Final-frame hold; preset-specific when `None`.
    pub hold_end: Option<Duration>,
    /// Whether the recorded cursor stays visible.
    pub cursor_style: CursorStyle,
    /// GIF loop policy; None defaults to infinite. Invalid for other outputs.
    pub gif_loop: Option<GifLoop>,
    /// Frame the rendered terminal in window chrome; render only, without a crop or the
    /// lossless preset.
    pub frame: Option<FrameSettings>,
    /// Keep the manifested render directory as `<out>.termtrace`; render only. With `frame`, it
    /// holds the unframed render.
    pub sidecar: bool,
    /// Let a render replace an existing output and, with `sidecar`, an existing sidecar.
    pub overwrite: bool,
}

impl VideoRequest {
    /// Request `mode` for `session` with every facade option at its default.
    pub fn new(session: impl Into<PathBuf>, mode: VideoMode) -> Self {
        return Self {
            session: session.into(),
            mode,
            edit: None,
            preset: VideoPreset::default(),
            fps: None,
            renderer: VideoRenderer::default(),
            semantic_raster_profile: None,
            resolution: None,
            scale: None,
            start_marker: None,
            end_marker: None,
            trim_idle: false,
            hold_start: None,
            hold_end: None,
            cursor_style: CursorStyle::default(),
            gif_loop: None,
            frame: None,
            sidecar: false,
            overwrite: false,
        };
    }
}

/// SDK options for a video of an explicit edit.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VideoOptions {
    /// Pixel source; native never falls back to semantic.
    pub renderer: VideoRenderer,
    /// Exact output frame rate; a native capture must match. Defaults to 30.
    #[serde(default)]
    pub fps: Option<u16>,
    /// Semantic rasterization quality; semantic renderer only.
    #[serde(default)]
    pub semantic_raster_profile: Option<SemanticRasterProfile>,
    /// Storyboard and review-video settings; preview only.
    #[serde(default)]
    pub preview: Option<PreviewOptions>,
    /// GIF loop policy; GIF render only.
    #[serde(default)]
    pub gif_loop: Option<GifLoop>,
    /// Frame the rendered terminal in window chrome; render only.
    #[serde(default)]
    pub frame: Option<FrameSettings>,
    /// Keep the manifested render directory as `<out>.termtrace`; render only.
    #[serde(default)]
    pub sidecar: bool,
    /// Let a render replace an existing output and sidecar; render only.
    #[serde(default)]
    pub overwrite: bool,
}

impl VideoOptions {
    /// Request `mode` of `session` with `edit`; preview options are the default unless set.
    ///
    /// # Errors
    /// Returns [`Error::InvalidOperation`] when an option does not apply to `mode`.
    pub fn request(
        &self,
        session: PathBuf,
        edit: EditSource,
        mode: VideoMode,
    ) -> Result<VideoRequest> {
        let mode = match mode {
            VideoMode::Preview { directory, options } => VideoMode::Preview {
                directory,
                options: self.preview.unwrap_or(options),
            },
            VideoMode::Plan | VideoMode::Render { .. } if self.preview.is_some() => {
                return Err(invalid("preview options apply only to a preview"));
            }
            other => other,
        };

        if !matches!(mode, VideoMode::Render { .. })
            && (self.gif_loop.is_some() || self.frame.is_some() || self.sidecar || self.overwrite)
        {
            return Err(invalid(
                "gif_loop, frame, sidecar, and overwrite apply only to a render",
            ));
        }
        return Ok(VideoRequest {
            edit: Some(edit),
            fps: self.fps,
            renderer: self.renderer,
            semantic_raster_profile: self.semantic_raster_profile,
            gif_loop: self.gif_loop,
            frame: self.frame.clone(),
            sidecar: self.sidecar,
            overwrite: self.overwrite,
            ..VideoRequest::new(session, mode)
        });
    }
}

/// A rendered preview and its plan.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VideoPreview {
    /// Rendered plan.
    pub plan: PresentationPlan,
    /// No-replace preview directory.
    #[serde(with = "termtrace_model::value::exact_path")]
    #[schemars(with = "termtrace_model::value::ExactPath")]
    pub directory: PathBuf,
    /// Contact-sheet PNG.
    #[serde(with = "termtrace_model::value::exact_path")]
    #[schemars(with = "termtrace_model::value::ExactPath")]
    pub contact_sheet: PathBuf,
    /// Low-resolution H.264 MP4.
    #[serde(with = "termtrace_model::value::exact_path")]
    #[schemars(with = "termtrace_model::value::ExactPath")]
    pub video: PathBuf,
}

/// A published video, its plan, and its manifested sidecar when one was kept.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VideoRender {
    /// Rendered plan.
    pub plan: PresentationPlan,
    /// Published MP4, GIF, or `WebM`.
    #[serde(with = "termtrace_model::value::exact_path")]
    #[schemars(with = "termtrace_model::value::ExactPath")]
    pub output: PathBuf,
    /// Manifested render directory kept next to the output, when requested.
    #[serde(default, with = "termtrace_model::value::exact_path::option")]
    #[schemars(with = "Option<termtrace_model::value::ExactPath>")]
    pub sidecar: Option<PathBuf>,
    /// Shared artifact envelope of the sidecar; present for an unframed GIF or `WebM` with a
    /// sidecar.
    pub artifact: Option<MediaArtifactResult>,
}

/// What a video request produced.
#[derive(Debug)]
pub enum VideoOutcome {
    /// The resolved presentation plan.
    Planned(Box<PresentationPlan>),
    /// A rendered preview of the plan.
    Previewed(Box<VideoPreview>),
    /// A published video.
    Rendered(Box<VideoRender>),
}

impl ArtifactService {
    /// Plan, preview, or render a presentation video of a completed session.
    ///
    /// `helper` is the Termtrace executable that runs native capture helpers; `require` fails
    /// unless a capability is ready, normally through
    /// [`crate::system::SystemService::require`]; `progress` receives human-readable stage
    /// announcements.
    ///
    /// # Errors
    /// Returns invalid requests, blocked capabilities, incomplete or invalid evidence, and
    /// capture, planning, or render failures.
    pub fn video(
        request: &VideoRequest,
        helper: &Path,
        require: &mut dyn FnMut(&str) -> Result<()>,
        progress: &mut dyn FnMut(fmt::Arguments<'_>),
    ) -> Result<VideoOutcome> {
        let format = match &request.mode {
            VideoMode::Render { out } => match out.extension().and_then(|s| return s.to_str()) {
                Some("mp4") => None,
                Some("gif") => Some(DerivativeFormat::Gif {
                    loop_policy: request.gif_loop.unwrap_or(GifLoop::Infinite),
                }),
                Some("webm") => Some(DerivativeFormat::Webm {}),
                _ => {
                    return Err(invalid(
                        "video output must use lowercase `.mp4`, `.gif` or `.webm`",
                    ))
                }
            },
            _ => None,
        };

        if let Some(fps) = request.fps
            && format.is_some()
            && (fps == 0
                || fps > 120
                || (matches!(format, Some(DerivativeFormat::Gif { .. })) && fps > 100))
        {
            return Err(invalid(
                "derivative FPS must be positive, GIF at most 100 and WebM at most 120",
            ));
        }

        if request.gif_loop.is_some() && !matches!(format, Some(DerivativeFormat::Gif { .. })) {
            return Err(invalid("GIF loop policy is only valid for .gif output"));
        }

        if format.is_some() && request.preset == VideoPreset::Lossless {
            return Err(invalid(
                "GIF/VP9 WebM are lossy derivatives; the lossless preset is not supported",
            ));
        }

        let rendering = matches!(request.mode, VideoMode::Render { .. });
        if !rendering && (request.frame.is_some() || request.sidecar || request.overwrite) {
            return Err(invalid(
                "frame, sidecar, and overwrite apply only to a render",
            ));
        }

        if let Some(frame) = &request.frame {
            if request.preset == VideoPreset::Lossless {
                return Err(invalid(
                    "a framed video re-encodes its composed frames; the lossless preset is not supported",
                ));
            }

            if frame.crop.is_some() {
                return Err(invalid("video framing does not support crop"));
            }
        }

        if let VideoMode::Render { out } = &request.mode {
            check_destinations(out, request.sidecar, request.overwrite)?;
        }

        if request.renderer != VideoRenderer::Semantic && request.semantic_raster_profile.is_some()
        {
            return Err(invalid(
                "--semantic-raster-profile configures semantic video only",
            ));
        }

        let session = request.session.as_path();
        let preset = PresetConfig::from_preset(request.preset);
        let provisional_fps = request.fps.unwrap_or(preset.fps);
        let source_kind = match request.renderer {
            VideoRenderer::Native | VideoRenderer::ReplayNative => ArtifactSourceKind::NativeReplay,
            VideoRenderer::OriginalExecution => ArtifactSourceKind::OriginalExecution,
            VideoRenderer::Semantic => ArtifactSourceKind::SemanticRendering,
        };

        let capture_directory = if source_kind == ArtifactSourceKind::OriginalExecution {
            let original = session.join("visual-original");
            if !original.join(VISUAL_MANIFEST).is_file() {
                return Err(MediaError::CapabilityBlocked { id: "native.original_recording".into(), code: "original_execution_source_unavailable".into(), detail: "verified original-execution CFR pixels are absent; replay and semantic pixels cannot substitute".into(), remediation: "supply a completed recording with verified CFR visual-original pixels (task07 live adapter)".into() }.into());
            }

            Some(original)
        } else if source_kind == ArtifactSourceKind::NativeReplay {
            Some(ensure_native_capture(
                session,
                provisional_fps,
                helper,
                request,
                require,
                progress,
            )?)
        } else {
            None
        };

        let source = match request.renderer {
            VideoRenderer::Native
            | VideoRenderer::ReplayNative
            | VideoRenderer::OriginalExecution => PresentationSourceRequest::Native,
            VideoRenderer::Semantic => PresentationSourceRequest::Semantic {
                fps: provisional_fps,
                raster_profile: request
                    .semantic_raster_profile
                    .unwrap_or(preset.default_raster_profile),
            },
        };

        progress(format_args!("Planning video from {}...", session.display()));

        let plan = plan_video(
            request,
            session,
            &preset,
            provisional_fps,
            source,
            capture_directory.as_deref(),
        )?;

        verify_source_selection(&plan, session, source_kind)?;
        if let Some(requested) = request.fps
            && requested != plan.fps
        {
            return Err(invalid(format!(
                "requested {requested} FPS but the verified native capture is {} FPS; recapture at the requested rate",
                plan.fps
            )));
        }

        let out = match &request.mode {
            VideoMode::Plan => return Ok(VideoOutcome::Planned(Box::new(plan))),
            VideoMode::Preview { directory, options } => {
                require_render_capabilities(source, require)?;

                let preview = preview_presentation(&plan, directory, source_kind, *options)?;

                return Ok(VideoOutcome::Previewed(Box::new(VideoPreview {
                    plan,
                    directory: preview.directory,
                    contact_sheet: preview.contact_sheet,
                    video: preview.video,
                })));
            }
            VideoMode::Render { out } => out,
        };

        if format.is_none() || request.frame.is_some() {
            require_render_capabilities(source, require)?;
        }

        progress(format_args!(
            "Rendering {} frames at {} FPS with the {} renderer...",
            plan.output_frame_count,
            plan.fps,
            source_name(&plan.source),
        ));

        let staging = Staging::beside(out);
        let mut artifact = None;
        let mut framing = None;
        let rendered = match (&request.frame, format) {
            (Some(frame), None) if !request.sidecar => {
                let dpi = session_dpi(session, frame.dpi)?;
                progress(format_args!(
                    "Framing {} frames...",
                    plan.output_frame_count
                ));

                if let Some(framed_video) =
                    export_framed_mp4(&plan, &staging.0, source_kind, frame, dpi)?
                {
                    framed_video
                } else {
                    let outcome =
                        export_presentation(&scratch_pane_plan(&plan), &staging.0, source_kind)?;

                    let scratch = Scratch(output_scratch(out, "termtrace-frame-video")?);
                    let pane = Pane::probed(
                        outcome.video,
                        &staging.0.join("output-probe.json"),
                        &plan,
                        dpi,
                    )?;

                    let encoding = Encoding::same_rate(out, plan.fps, request.gif_loop)?;
                    let result = scratch
                        .0
                        .join(format!("framed.{}", encoding.format.extension()));

                    frame_pane(&pane, frame, &encoding, &result, out)?;
                    framing = Some(scratch);
                    result
                }
            }
            (Some(frame), _) => {
                let outcome = if request.sidecar {
                    export_presentation(&plan, &staging.0, source_kind)?
                } else {
                    export_presentation(&scratch_pane_plan(&plan), &staging.0, source_kind)?
                };

                let scratch = Scratch(output_scratch(out, "termtrace-frame-video")?);
                let pane = Pane::probed(
                    outcome.video,
                    &staging.0.join("output-probe.json"),
                    &plan,
                    session_dpi(session, frame.dpi)?,
                )?;

                let encoding = Encoding::same_rate(out, plan.fps, request.gif_loop)?;
                let result = scratch
                    .0
                    .join(format!("framed.{}", encoding.format.extension()));

                progress(format_args!(
                    "Framing {} frames...",
                    plan.output_frame_count
                ));

                frame_pane(&pane, frame, &encoding, &result, out)?;
                framing = Some(scratch);
                result
            }
            (None, Some(format)) => {
                artifact = Some(export_derivatives(
                    &plan,
                    session,
                    &staging.0,
                    &DerivativeExportOptions {
                        formats: vec![format],
                        source_kind,
                    },
                )?);

                staging.0.join(format.filename())
            }
            (None, None) => export_presentation(&plan, &staging.0, source_kind)?.video,
        };

        let sidecar = publish_render(&rendered, out, staging, request.sidecar, request.overwrite)?;

        drop(framing);

        match (&sidecar, artifact.as_mut()) {
            (Some(sidecar), Some(artifact)) => {
                artifact.directory_bytes = ByteString::from(sidecar.as_os_str().as_bytes());
            }
            (None, _) => artifact = None,
            (Some(_), None) => {}
        }

        if sidecar.is_some() {
            progress(format_args!(
                "Published video and manifested render configuration."
            ));
        } else {
            progress(format_args!("Published video."));
        }

        return Ok(VideoOutcome::Rendered(Box::new(VideoRender {
            plan,
            output: out.clone(),
            sidecar,
            artifact,
        })));
    }
}

impl ArtifactService {
    /// Resolve an edit's resource paths, validate it, and compute its `edit_plan_hash`.
    ///
    /// # Errors
    /// Returns typed edit failures (see [`Error::edit_failure`]) and read or decode errors.
    pub fn normalize_edit(edit: &EditSource) -> Result<NormalizedEdit> {
        return normalize_edit_source(edit);
    }
}

fn normalize_edit_source(edit: &EditSource) -> Result<NormalizedEdit> {
    return Ok(match edit {
        EditSource::File { path } => read_edit_plan(path)?,
        EditSource::Plan {
            edit,
            resource_base,
        } => normalize_edit(edit, resource_base.as_deref())?,
    });
}

/// Stable name of a plan's pixel source.
#[must_use]
pub const fn source_name(source: &PresentationSource) -> &'static str {
    return match source {
        PresentationSource::Native { .. } => VideoRenderer::Native.as_str(),
        PresentationSource::Semantic { .. } => VideoRenderer::Semantic.as_str(),
    };
}

/// Capture verified native frames unless the session already holds a complete capture.
fn ensure_native_capture(
    session: &Path,
    fps: u16,
    helper: &Path,
    request: &VideoRequest,
    require: &mut dyn FnMut(&str) -> Result<()>,
    progress: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<PathBuf> {
    let visual = session.join(VISUAL_DIRECTORY);
    if visual.join(VISUAL_MANIFEST).is_file() {
        // Do not relabel original pixels as replay or recapture over an invalid artifact.
        let path = visual.join(VISUAL_MANIFEST);
        let bytes = fs_err::read(&path).map_err(|source| {
            return Error::Filesystem {
                path: path.clone(),
                source,
            };
        })?;

        let manifest: VisualManifest = serde_json::from_slice(&bytes).map_err(|source| {
            return Error::InvalidJson {
                path,
                json_path: "$".into(),
                source: JsonError::new(source),
            };
        })?;

        if manifest.capture_kind == "video" {
            return Ok(visual);
        }
    }

    require(NATIVE_VIDEO_CAPABILITY)?;

    match index_session_for_video(session, u32::from(fps)) {
        Ok(_) | Err(EngineError::ArtifactExists { .. }) => {}
        Err(error) => return Err(error.into()),
    }

    // A fresh sibling derivative, never remove/replace an existing capture (even incomplete).
    let parent = session
        .parent()
        .filter(|p| return !p.as_os_str().is_empty())
        .unwrap_or_else(|| return Path::new("."));

    let destination = parent.join(format!("native-replay-{}.termtrace", uuid::Uuid::now_v7()));
    progress(format_args!("Rendering canonical bytes in headless Ghostty (not rerunning the application), retained at {}...", destination.display()));

    let (target, geometry_solver) = native_capture_target(helper, session, request.resolution)?;
    capture(
        helper,
        &CaptureOptions {
            session_directory: session.to_path_buf(),
            width: target.width,
            height: target.height,
            padding: target.padding,
            fps,
            start_monotonic_ns: None,
            end_monotonic_ns: None,
            state_selection: StateSelection::All,
            geometry_solver,
            kind: CaptureKind::Video,
            destination: Some(destination.clone()),
            scale: None,
            dpi: None,
        },
    )?;
    return Ok(destination);
}

fn plan_video(
    request: &VideoRequest,
    session: &Path,
    preset: &PresetConfig,
    provisional_fps: u16,
    source: PresentationSourceRequest,
    capture_directory: Option<&Path>,
) -> Result<PresentationPlan> {
    if let Some(edit) = &request.edit {
        let normalized = normalize_edit_source(edit)?;

        return Ok(plan_with_capture_directory(
            session,
            &normalized.edit,
            source,
            capture_directory,
        )?);
    }

    validate_completed_session(session)?;

    let summary = EventLogSummary::read(SessionLayout::new(session).event_log())?;
    let final_monotonic_ns = summary
        .terminal
        .as_ref()
        .map_or(0, |record| return record.monotonic_ns);

    let mut selected = resolve_session_source_selection(
        session,
        None,
        None,
        request.start_marker.as_deref(),
        request.end_marker.as_deref(),
    )?
    .unwrap_or(SourceRange {
        start_monotonic_ns: 0,
        end_monotonic_ns: final_monotonic_ns,
    });
    selected.end_monotonic_ns = selected.end_monotonic_ns.min(final_monotonic_ns);

    if selected.start_monotonic_ns >= selected.end_monotonic_ns {
        return Err(invalid("video range must contain positive recorded time"));
    }

    let ranges = video_clip_ranges_session(
        session,
        selected,
        request.trim_idle.then_some(VideoIdlePolicy {
            threshold_ns: VIDEO_IDLE_THRESHOLD_NS,
            context_ns: VIDEO_IDLE_CONTEXT_NS,
        }),
    )?;

    let hold_start = request.hold_start.unwrap_or(preset.hold_start);
    let hold_end = request.hold_end.unwrap_or(preset.hold_end);
    // Native plans run at the capture's rate, so starting from it usually plans only once.
    let provisional_fps = match (source, capture_directory) {
        (PresentationSourceRequest::Native, Some(directory)) => {
            capture_fps(directory).unwrap_or(provisional_fps)
        }
        _ => provisional_fps,
    };

    let provisional = facade_edit_plan(
        request,
        preset,
        &ranges,
        provisional_fps,
        hold_start,
        hold_end,
    )?;

    let first_plan = plan_with_capture_directory(session, &provisional, source, capture_directory)?;
    let edit = facade_edit_plan(
        request,
        preset,
        &ranges,
        first_plan.fps,
        hold_start,
        hold_end,
    )?;

    if edit == provisional {
        return Ok(first_plan);
    }
    return Ok(plan_with_capture_directory(
        session,
        &edit,
        source,
        capture_directory,
    )?);
}

// An unframed pane that no sidecar keeps is only re-encoded by framing: encode it quickly and
// losslessly instead of at the delivery preset.
fn scratch_pane_plan(plan: &PresentationPlan) -> PresentationPlan {
    let mut scratch = plan.clone();
    scratch.delivery.crf = 0;
    "ultrafast".clone_into(&mut scratch.delivery.encoder_preset);
    return scratch;
}

fn capture_fps(capture_directory: &Path) -> Option<u16> {
    let bytes = fs_err::read(capture_directory.join(VISUAL_MANIFEST)).ok()?;
    let manifest: VisualManifest = serde_json::from_slice(&bytes).ok()?;
    return (manifest.fps != 0).then_some(manifest.fps);
}

fn facade_edit_plan(
    request: &VideoRequest,
    preset: &PresetConfig,
    ranges: &[SourceRange],
    fps: u16,
    hold_start: Duration,
    hold_end: Duration,
) -> Result<EditPlan> {
    let hold_start_ms = duration_millis(hold_start, "--hold-start")?;
    let hold_end_ms = duration_millis(hold_end, "--hold-end")?;
    let clips = video_clips(ranges, fps, hold_start_ms, hold_end_ms)?;

    let mut transforms: Vec<PixelTransform> = Vec::new();

    if request.cursor_style == CursorStyle::Hidden {
        transforms.push(PixelTransform::CursorMask);
    }

    if let Some(resolution) = request.resolution {
        transforms.push(PixelTransform::Resize {
            width: resolution.width,
            height: resolution.height,
        });
    }

    if let Some(scale) = request.scale
        && scale != 1
    {
        transforms.push(PixelTransform::Zoom {
            numerator: scale,
            denominator: 1,
        });
    }

    return Ok(EditPlan {
        version: EDIT_PLAN_VERSION,
        clips,
        delivery: preset.delivery(),
        transforms,
        render_config: Some(VideoRenderConfig {
            preset: preset.name.to_owned(),
            renderer: request.renderer.as_str().to_owned(),
            fps,
            resolution: request
                .resolution
                .map(|resolution| return [resolution.width, resolution.height]),
            scale: request.scale,
            start_marker: request.start_marker.clone(),
            end_marker: request.end_marker.clone(),
            trim_idle: request.trim_idle,
            idle_threshold_ms: request
                .trim_idle
                .then_some(VIDEO_IDLE_THRESHOLD_NS / 1_000_000),
            hold_start_ms,
            hold_end_ms,
            cursor_style: match request.cursor_style {
                CursorStyle::Recorded => "recorded",
                CursorStyle::Hidden => "hidden",
            }
            .to_owned(),
        }),
        ..EditPlan::default()
    });
}

struct PresetConfig {
    name: &'static str,
    fps: u16,
    hold_start: Duration,
    hold_end: Duration,
    codec: &'static str,
    pixel_format: &'static str,
    crf: u8,
    encoder_preset: &'static str,
    default_raster_profile: SemanticRasterProfile,
}

impl PresetConfig {
    const fn from_preset(preset: VideoPreset) -> Self {
        return match preset {
            VideoPreset::Docs => Self {
                name: "docs",
                fps: 30,
                hold_start: Duration::from_millis(500),
                hold_end: Duration::from_millis(1_000),
                codec: "h264",
                pixel_format: "yuv420p",
                crf: 18,
                encoder_preset: "slow",
                default_raster_profile: SemanticRasterProfile::Direct,
            },
            VideoPreset::Social => Self {
                name: "social",
                fps: 60,
                hold_start: Duration::from_millis(250),
                hold_end: Duration::from_millis(750),
                codec: "h264",
                pixel_format: "yuv420p",
                crf: 20,
                encoder_preset: "medium",
                default_raster_profile: SemanticRasterProfile::Direct,
            },
            VideoPreset::Lossless => Self {
                name: "lossless",
                fps: 60,
                hold_start: Duration::ZERO,
                hold_end: Duration::ZERO,
                codec: "h264_rgb",
                pixel_format: "rgb24",
                crf: 0,
                encoder_preset: "veryslow",
                default_raster_profile: SemanticRasterProfile::Supersampled2x,
            },
        };
    }

    fn delivery(&self) -> PresentationDelivery {
        return PresentationDelivery {
            codec: self.codec.to_owned(),
            pixel_format: self.pixel_format.to_owned(),
            crf: self.crf,
            encoder_preset: self.encoder_preset.to_owned(),
        };
    }
}

fn require_render_capabilities(
    source: PresentationSourceRequest,
    require: &mut dyn FnMut(&str) -> Result<()>,
) -> Result<()> {
    if let PresentationSourceRequest::Semantic { .. } = source {
        require(SEMANTIC_VIDEO_CAPABILITY)?;
    }

    return require(PRESENTATION_CAPABILITY);
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PublishSourceMode {
    MoveDisposable,
    CopyRetained,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PublishReplaceMode {
    PreserveExisting,
    ReplaceExisting,
}

fn open_directory_nofollow(directory: &Path, error_path: &Path) -> Result<OwnedFd> {
    let nix_error = |error: Errno| {
        return Error::Filesystem {
            path: error_path.into(),
            source: io::Error::from_raw_os_error(error as i32),
        };
    };

    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let mut handle = open(
        if directory.is_absolute() { "/" } else { "." },
        flags,
        Mode::empty(),
    )
    .map_err(nix_error)?;

    // Descriptor-relative traversal rejects symlinks in every parent component.
    for component in directory.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => {
                handle = openat(&handle, name, flags, Mode::empty()).map_err(nix_error)?;
            }
            _ => return Err(invalid("video path must not contain '..'")),
        }
    }

    return Ok(handle);
}

fn open_source_nofollow(video: &Path) -> Result<(OwnedFd, OsString, File)> {
    let nix_error = |error: Errno| {
        return Error::Filesystem {
            path: video.into(),
            source: io::Error::from_raw_os_error(error as i32),
        };
    };

    let parent = video
        .parent()
        .filter(|path| return !path.as_os_str().is_empty())
        .unwrap_or_else(|| return Path::new("."));
    let source_name = video
        .file_name()
        .ok_or_else(|| return invalid("source video has no basename"))?
        .to_os_string();

    let source_directory = open_directory_nofollow(parent, video)?;
    let fd = openat(
        &source_directory,
        source_name.as_os_str(),
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        Mode::empty(),
    )
    .map_err(nix_error)?;
    let stat = fstat(&fd).map_err(nix_error)?;
    if !SFlag::from_bits_truncate(stat.st_mode).contains(SFlag::S_IFREG) || stat.st_size < 0 {
        return Err(invalid("source video is not a regular file"));
    }
    return Ok((source_directory, source_name, File::from(fd)));
}

fn sync_parent_directory(directory: &OwnedFd, out: &Path) -> Result<()> {
    let cloned = directory.try_clone().map_err(|source| {
        return Error::Filesystem {
            path: out.into(),
            source,
        };
    })?;

    File::from(cloned).sync_all().map_err(|error| {
        return Error::invalid_operation_with_source(
            format!(
                "video published at {} but parent sync failed",
                out.display()
            ),
            error,
        );
    })?;

    return Ok(());
}

fn publish_with_policy(
    video: &Path,
    out: &Path,
    source_mode: PublishSourceMode,
    replace_mode: PublishReplaceMode,
) -> Result<()> {
    let parent = out
        .parent()
        .filter(|path| return !path.as_os_str().is_empty())
        .unwrap_or_else(|| return Path::new("."));

    let filesystem = |source| {
        return Error::Filesystem {
            path: out.into(),
            source,
        };
    };

    let nix_error = |error: Errno| return filesystem(io::Error::from_raw_os_error(error as i32));

    let directory = open_directory_nofollow(parent, out)?;
    let name = out
        .file_name()
        .ok_or_else(|| return invalid("output has no basename"))?;

    let (source_directory, source_name, mut source) = open_source_nofollow(video)?;
    let rename_flags = match replace_mode {
        PublishReplaceMode::PreserveExisting => RenameFlags::RENAME_NOREPLACE,
        PublishReplaceMode::ReplaceExisting => RenameFlags::empty(),
    };

    if source_mode == PublishSourceMode::MoveDisposable {
        fchmod(&source, Mode::from_bits_truncate(0o600)).map_err(nix_error)?;
        source.sync_all().map_err(filesystem)?;

        match renameat2(
            &source_directory,
            source_name.as_os_str(),
            &directory,
            name,
            rename_flags,
        ) {
            Ok(()) => {
                sync_parent_directory(&directory, out)?;
                return Ok(());
            }
            Err(Errno::EXDEV) => {}
            Err(error) => return Err(nix_error(error)),
        }
    }

    let temporary = format!(".video-{}.tmp", uuid::Uuid::now_v7());
    let primary = (|| {
        let fd = openat(
            &directory,
            temporary.as_str(),
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(nix_error)?;
        let mut destination = File::from(fd);
        fchmod(&destination, Mode::from_bits_truncate(0o600)).map_err(nix_error)?;
        io::copy(&mut source, &mut destination).map_err(filesystem)?;
        destination.sync_all().map_err(filesystem)?;

        renameat2(
            &directory,
            temporary.as_str(),
            &directory,
            name,
            rename_flags,
        )
        .map_err(nix_error)?;

        sync_parent_directory(&directory, out)?;
        return Ok(());
    })();

    let cleanup = match unlinkat(&directory, temporary.as_str(), UnlinkatFlags::NoRemoveDir) {
        Ok(()) | Err(Errno::ENOENT) => Ok(()),
        Err(error) => Err(nix_error(error)),
    };

    match (primary, cleanup) {
        (Ok(()), Ok(())) => return Ok(()),
        (Err(primary), Err(cleanup)) => {
            return Err(invalid(format!(
                "{primary}; cleanup also failed: {cleanup}"
            )));
        }
        (Err(error), Ok(())) | (Ok(()), Err(error)) => return Err(error),
    }
}

/// Replace `out` with the rendered video without aliasing retained sidecar members.
fn publish(video: &Path, out: &Path, source_mode: PublishSourceMode) -> Result<()> {
    return publish_with_policy(video, out, source_mode, PublishReplaceMode::ReplaceExisting);
}

/// Same-parent staged file and atomic no-replace rename, unlike legacy MP4 publish.
fn publish_no_replace(video: &Path, out: &Path, source_mode: PublishSourceMode) -> Result<()> {
    return publish_with_policy(
        video,
        out,
        source_mode,
        PublishReplaceMode::PreserveExisting,
    );
}

fn check_destinations(out: &Path, sidecar: bool, overwrite: bool) -> Result<()> {
    if overwrite {
        return Ok(());
    }

    let sidecar = sidecar.then(|| return video_sidecar_path(out));
    for path in iter::once(out).chain(sidecar.as_deref()) {
        if fs_err::symlink_metadata(path).is_ok() {
            return Err(invalid(format!(
                "video output already exists: {}; pass overwrite to replace it",
                path.display()
            )));
        }
    }

    return Ok(());
}

/// Render directory beside the output, removed on drop unless it became the sidecar.
struct Staging(PathBuf);

impl Staging {
    fn beside(out: &Path) -> Self {
        let parent = out
            .parent()
            .filter(|parent| return !parent.as_os_str().is_empty())
            .unwrap_or_else(|| return Path::new("."));
        return Self(parent.join(format!(".termtrace-video-{}.tmp", uuid::Uuid::now_v7())));
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let removed = match fs_err::symlink_metadata(&self.0) {
            Ok(metadata) if metadata.is_dir() => fs_err::remove_dir_all(&self.0),
            Ok(_) => fs_err::remove_file(&self.0),
            Err(_) => return,
        };

        if let Err(error) = removed {
            tracing::debug!(path = %self.0.display(), %error, "remove video render staging");
        }
    }
}

/// Publish `rendered` to `out` and either install `staging` as the sidecar or remove it.
fn publish_render(
    rendered: &Path,
    out: &Path,
    staging: Staging,
    sidecar: bool,
    overwrite: bool,
) -> Result<Option<PathBuf>> {
    let source_mode = if sidecar && rendered.starts_with(&staging.0) {
        PublishSourceMode::CopyRetained
    } else {
        PublishSourceMode::MoveDisposable
    };

    if overwrite {
        publish(rendered, out, source_mode)?;
    } else {
        publish_no_replace(rendered, out, source_mode)?;
    }

    if !sidecar {
        return Ok(None);
    }

    let path = video_sidecar_path(out);
    let parent = path
        .parent()
        .ok_or_else(|| return invalid("video sidecar has no parent"))?;

    // Replacement swaps the directories, leaving the previous sidecar at the staging path.
    commit_directory(parent, &staging.0, &path, overwrite)?;
    return Ok(Some(path));
}

fn duration_millis(duration: Duration, flag: &str) -> Result<u64> {
    return u64::try_from(duration.as_millis())
        .map_err(|_error| return invalid(format!("{flag} is too large")));
}

fn video_sidecar_path(output: &Path) -> PathBuf {
    let mut sidecar = output.as_os_str().to_os_string();
    sidecar.push(SIDECAR_SUFFIX);
    let sidecar = PathBuf::from(sidecar);
    if sidecar
        .parent()
        .is_some_and(|parent| return !parent.as_os_str().is_empty())
    {
        return sidecar;
    }
    return Path::new(".").join(sidecar);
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
    use std::io::ErrorKind as IoErrorKind;

    #[test]
    fn failed_video_publication_preserves_the_previous_file() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let out = temporary.path().join("output.mp4");
        fs_err::write(&out, b"previous video").expect("previous output");

        let error = publish(
            &temporary.path().join("missing.mp4"),
            &out,
            PublishSourceMode::MoveDisposable,
        )
        .expect_err("missing source must fail");
        assert!(matches!(error, Error::Filesystem { source, .. }
            if source.kind() == IoErrorKind::NotFound));
        assert_eq!(
            fs_err::read(out).expect("previous output"),
            b"previous video"
        );
    }

    #[test]
    fn video_publication_preserves_an_existing_directory() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let video = temporary.path().join("source.mp4");
        let out = temporary.path().join("output.mp4");

        fs_err::write(&video, b"new video").expect("source video");

        fs_err::create_dir(&out).expect("existing directory");
        fs_err::write(out.join("keep"), b"unrelated data").expect("directory contents");

        assert!(matches!(
            publish(&video, &out, PublishSourceMode::MoveDisposable),
            Err(Error::Filesystem { .. })
        ));
        assert_eq!(
            fs_err::read(out.join("keep")).expect("directory contents remain"),
            b"unrelated data"
        );
    }

    #[test]
    fn video_publication_replaces_the_previous_file() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let video = temporary.path().join("source.mp4");
        let out = temporary.path().join("output.mp4");

        fs_err::write(&video, b"new complete video").expect("source video");

        fs_err::write(&out, b"previous video").expect("previous output");

        publish(&video, &out, PublishSourceMode::MoveDisposable).expect("publish video");
        assert_eq!(
            fs_err::read(out).expect("published video"),
            b"new complete video"
        );
    }

    #[test]
    fn semantic_raster_profiles_follow_source_and_preset_precedence() {
        let profile = |preset, explicit: Option<SemanticRasterProfile>| {
            return explicit.unwrap_or_else(|| {
                return PresetConfig::from_preset(preset).default_raster_profile;
            });
        };

        assert_eq!(
            profile(VideoPreset::Docs, None),
            SemanticRasterProfile::Direct
        );
        assert_eq!(
            profile(VideoPreset::Social, None),
            SemanticRasterProfile::Direct
        );
        assert_eq!(
            profile(VideoPreset::Lossless, None),
            SemanticRasterProfile::Supersampled2x
        );
        assert_eq!(
            profile(VideoPreset::Lossless, Some(SemanticRasterProfile::Direct)),
            SemanticRasterProfile::Direct
        );
    }
}

#[cfg(test)]
mod derivative_publication_tests {
    use super::*;
    use std::{
        os::unix::fs::symlink,
        sync::{Arc, Barrier},
        thread,
    };

    #[test]
    fn no_replace_preserves_files_symlinks_directories_and_legacy_mp4_still_replaces() {
        let temp = tempfile::tempdir().unwrap();
        let video = temp.path().join("source");
        fs_err::write(&video, b"new").unwrap();
        for name in ["file.gif", "link.webm", "directory.gif"] {
            let out = temp.path().join(name);

            if name.starts_with("file") {
                fs_err::write(&out, b"old").unwrap();
            } else if name.starts_with("link") {
                symlink(&video, &out).unwrap();
            } else {
                fs_err::create_dir(&out).unwrap();
            }

            assert!(publish_no_replace(&video, &out, PublishSourceMode::MoveDisposable).is_err());
        }

        assert_eq!(fs_err::read(temp.path().join("file.gif")).unwrap(), b"old");
        assert!(fs_err::symlink_metadata(temp.path().join("link.webm"))
            .unwrap()
            .is_symlink());
        assert!(temp.path().join("directory.gif").is_dir());

        publish(
            &video,
            &temp.path().join("file.gif"),
            PublishSourceMode::MoveDisposable,
        )
        .unwrap(); // legacy only

        assert_eq!(fs_err::read(temp.path().join("file.gif")).unwrap(), b"new");
    }

    #[test]
    fn derivative_file_publication_rejects_symlink_parent_components() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("real");
        fs_err::create_dir(&target).unwrap();
        let link = temp.path().join("link");
        symlink(&target, &link).unwrap();
        let source = temp.path().join("source");
        fs_err::write(&source, b"pixels").unwrap();

        assert!(publish_no_replace(
            &source,
            &link.join("out.gif"),
            PublishSourceMode::MoveDisposable
        )
        .is_err());
        assert!(!target.join("out.gif").exists());
    }

    #[test]
    #[expect(
        clippy::needless_collect,
        reason = "spawn every racer before joining; a lazy iterator would deadlock the barrier"
    )]
    fn concurrent_derivative_publishers_have_exactly_one_winner() {
        let temp = tempfile::tempdir().unwrap();
        let out = temp.path().join("race.webm");
        let barrier = Arc::new(Barrier::new(2));
        let workers: Vec<_> = (0..2)
            .map(|i| {
                let source = temp.path().join(format!("source-{i}"));
                fs_err::write(&source, [i]).unwrap();

                let out = out.clone();
                let barrier = Arc::clone(&barrier);

                return thread::spawn(move || {
                    barrier.wait();

                    return (
                        i,
                        publish_no_replace(&source, &out, PublishSourceMode::MoveDisposable)
                            .is_ok(),
                    );
                });
            })
            .collect();

        let results: Vec<_> = workers
            .into_iter()
            .map(|w| return w.join().unwrap())
            .collect();
        assert_eq!(results.iter().filter(|(_, ok)| return *ok).count(), 1);

        let winner = results.iter().find(|(_, ok)| return *ok).unwrap().0;

        assert_eq!(fs_err::read(out).unwrap(), [winner]);
        assert!(fs_err::read_dir(temp.path()).unwrap().all(|e| return !e
            .unwrap()
            .file_name()
            .as_encoded_bytes()
            .starts_with(b".video-")));
    }
}

#[cfg(test)]
mod render_publication_tests {
    use super::*;

    /// Failure cases these tests cover:
    ///
    /// A render without a sidecar leaves its staging directory or a `.termtrace` directory
    /// behind, a failed publication leaves staging behind, overwrite still refuses an existing
    /// GIF or `WebM`, a refused overwrite damages the previous output, sidecar replacement keeps
    /// stale files or the previous directory, or an existing sidecar blocks a render that did
    /// not ask for one.
    fn staged(out: &Path, contents: &[u8]) -> (Staging, PathBuf) {
        let staging = Staging::beside(out);
        fs_err::create_dir(&staging.0).expect("staging directory");
        let video = staging.0.join("presentation.video");
        fs_err::write(&video, contents).expect("staged video");

        fs_err::write(staging.0.join("manifest.json"), b"{}").expect("staged manifest");
        return (staging, video);
    }

    fn entries(directory: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs_err::read_dir(directory)
            .expect("read test directory")
            .map(|entry| {
                return entry
                    .expect("test directory entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned();
            })
            .collect();
        names.sort();
        return names;
    }

    #[test]
    fn render_without_a_sidecar_leaves_only_the_output() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let out = temporary.path().join("out.gif");
        let (staging, video) = staged(&out, b"new");
        let sidecar = publish_render(&video, &out, staging, false, false).expect("publish");
        assert_eq!(sidecar, None);
        assert_eq!(entries(temporary.path()), ["out.gif"]);
        assert_eq!(fs_err::read(&out).expect("output"), b"new");
    }

    #[test]
    fn failed_publication_removes_the_staging_directory() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let out = temporary.path().join("out.webm");
        let (staging, video) = staged(&out, b"new");
        fs_err::remove_file(&video).expect("lose the rendered video");

        assert!(publish_render(&video, &out, staging, true, false).is_err());
        assert!(entries(temporary.path()).is_empty());
    }

    #[test]
    fn overwrite_replaces_an_existing_gif_or_webm() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        for name in ["out.gif", "out.webm", "out.mp4"] {
            let out = temporary.path().join(name);
            fs_err::write(&out, b"old").expect("previous output");
            assert!(check_destinations(&out, false, false).is_err());
            let (staging, video) = staged(&out, b"refused");
            assert!(publish_render(&video, &out, staging, false, false).is_err());
            assert_eq!(fs_err::read(&out).expect("kept output"), b"old");
            check_destinations(&out, false, true).expect("overwrite allows replacement");
            let (staging, video) = staged(&out, b"new");
            publish_render(&video, &out, staging, false, true).expect("replace output");
            assert_eq!(fs_err::read(&out).expect("replaced output"), b"new");
        }

        assert_eq!(
            entries(temporary.path()),
            ["out.gif", "out.mp4", "out.webm"]
        );
    }

    #[test]
    fn overwrite_swaps_in_a_fresh_sidecar() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let out = temporary.path().join("out.webm");
        let previous = video_sidecar_path(&out);
        fs_err::write(&out, b"old").expect("previous output");

        fs_err::create_dir(&previous).expect("previous sidecar");
        fs_err::write(previous.join("stale.txt"), b"stale").expect("stale sidecar file");

        assert!(check_destinations(&out, true, false).is_err());

        let (staging, video) = staged(&out, b"new");
        let sidecar = publish_render(&video, &out, staging, true, true)
            .expect("replace output and sidecar")
            .expect("requested sidecar");
        assert_eq!(sidecar, previous);
        assert_eq!(entries(&sidecar), ["manifest.json", "presentation.video"]);
        assert_eq!(
            entries(temporary.path()),
            ["out.webm", "out.webm.termtrace"]
        );
        assert_eq!(fs_err::read(&out).expect("replaced output"), b"new");
    }

    #[test]
    fn an_unrequested_sidecar_does_not_block_a_render() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let out = temporary.path().join("out.gif");
        fs_err::create_dir(video_sidecar_path(&out)).expect("unrelated sidecar");

        check_destinations(&out, false, false).expect("sidecar not requested");
        let error = check_destinations(&out, true, false).expect_err("requested sidecar exists");
        assert!(error.to_string().contains("pass overwrite"), "{error}");
    }

    #[test]
    fn retained_sidecar_publication_uses_distinct_inode_and_private_mode() {
        use std::{
            fs::Permissions,
            os::unix::fs::{MetadataExt as _, PermissionsExt as _},
        };

        let temporary = tempfile::tempdir().expect("temporary directory");
        for (name, overwrite) in [("out.gif", false), ("out.webm", true)] {
            let out = temporary.path().join(name);
            let (staging, video) = staged(&out, b"original");
            fs_err::set_permissions(&video, Permissions::from_mode(0o644))
                .expect("set permissive source mode");

            let sidecar = publish_render(&video, &out, staging, true, overwrite)
                .expect("publish with sidecar")
                .expect("sidecar path");
            let sidecar_video = sidecar.join("presentation.video");
            let out_meta = fs_err::metadata(&out).expect("output metadata");
            let sidecar_meta = fs_err::metadata(&sidecar_video).expect("sidecar metadata");
            assert_ne!(out_meta.ino(), sidecar_meta.ino());
            assert_eq!(out_meta.mode() & 0o777, 0o600);

            fs_err::write(&out, b"mutated").expect("mutate published output");

            assert_eq!(
                fs_err::read(&sidecar_video).expect("sidecar remains intact"),
                b"original"
            );
        }

        let disposable_out = temporary.path().join("disposable.gif");
        let (staging, video) = staged(&disposable_out, b"disposable");
        fs_err::set_permissions(&video, Permissions::from_mode(0o644))
            .expect("set permissive source mode");

        publish_render(&video, &disposable_out, staging, false, false).expect("publish disposable");
        assert_eq!(
            fs_err::metadata(&disposable_out)
                .expect("disposable metadata")
                .mode()
                & 0o777,
            0o600
        );
    }
}
