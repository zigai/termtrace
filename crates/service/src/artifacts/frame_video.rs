//! Framed videos of one completed session, and the decode, compose, and encode pipeline they
//! share with video compare.

use super::{
    frame::{is_png, session_dpi, write_image_output, Scratch},
    ArtifactService, VideoMode, VideoOutcome, VideoPreset, VideoRenderer, VideoRequest,
};
use crate::{system::SystemService, Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    io::{self, Read as _, Write as _},
    mem::replace,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    sync::{atomic::AtomicBool, Arc},
    time::Duration,
};
use termtrace_model::error::JsonError;
use termtrace_model::{
    artifact::{
        derivative::GifLoop,
        frame::FrameSettings,
        presentation::{PresentationPlan, PresentationSource},
        visual::VisualManifest,
    },
    value::ExactPath,
};
use termtrace_render::{
    compose_single_video_frame_into, plan_video_frame, VideoCanvas, VideoFrame, VideoPaneSpec,
};
use uuid::Uuid;

const FRAME_VIDEO_RENDERER: &str = "termtrace-frame-video-v1";
const PANE_FPS: u16 = 30;
const GIF_FPS: u16 = 15;

/// Time range, timing, and delivery options of a framed session video.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FrameVideoOptions {
    /// Video start marker.
    #[serde(default)]
    pub from: Option<String>,
    /// Video end marker.
    #[serde(default)]
    pub to: Option<String>,
    /// Output frame rate; defaults to 15 for GIF and 30 otherwise.
    #[serde(default)]
    pub fps: Option<u16>,
    /// First-frame hold in milliseconds; defaults to none.
    #[serde(default)]
    pub hold_start_ms: Option<u64>,
    /// Final-frame hold in milliseconds; defaults to none.
    #[serde(default)]
    pub hold_end_ms: Option<u64>,
    /// Remove child-output gaps longer than two seconds.
    #[serde(default)]
    pub trim_idle: bool,
    /// GIF loop policy; GIF output only. Defaults to infinite.
    #[serde(default)]
    pub gif_loop: Option<GifLoop>,
    /// Directory that receives the first, middle, and last composed frames as PNGs.
    #[serde(default, with = "termtrace_model::value::exact_path::option")]
    #[schemars(with = "Option<ExactPath>")]
    pub preview_frames_dir: Option<PathBuf>,
}

/// Result of framing one session recording as a video.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FrameVideoOutcome {
    /// Stable framed video renderer identity.
    pub renderer: String,
    /// Input kind: always `session`.
    pub input_kind: String,
    /// Written MP4, GIF, or `WebM` path.
    pub output: ExactPath,
    /// Composed width in pixels.
    pub width: u32,
    /// Composed height in pixels.
    pub height: u32,
    /// Output frame rate.
    pub fps: u16,
    /// Composed frame count.
    pub frames: u64,
    /// Start marker.
    pub from: Option<String>,
    /// End marker.
    pub to: Option<String>,
}

impl ArtifactService {
    /// Frame one completed session recording as an MP4, GIF, or VP9 `WebM` video.
    ///
    /// The terminal is rendered through the native video path, trimmed to the markers, and
    /// drawn inside the frame chrome on an even canvas. Only `output` is written, unless
    /// `preview_frames_dir` asks for preview PNGs; an existing `output` is replaced.
    ///
    /// # Errors
    ///
    /// Returns an error for a PNG input, a frame crop, an unsupported output extension or frame
    /// rate, an incomplete session, failed capture or composition, or failed encoding or
    /// publication.
    pub fn frame_video(
        binary: &Path,
        session: &Path,
        output: &Path,
        settings: &FrameSettings,
        options: &FrameVideoOptions,
        progress: &mut dyn FnMut(fmt::Arguments<'_>),
    ) -> Result<FrameVideoOutcome> {
        if is_png(session) {
            return Err(invalid("video framing requires a session input"));
        }

        if settings.crop.is_some() {
            return Err(invalid("video framing does not support crop"));
        }

        let encoding = Encoding::new(
            output,
            options.fps,
            options.gif_loop,
            options.preview_frames_dir.clone(),
        )?;

        let scratch = Scratch(output_scratch(output, "frame-video")?);
        let pane = render_pane(
            binary,
            &PaneRequest {
                session,
                from: options.from.as_deref(),
                to: options.to.as_deref(),
                trim_idle: options.trim_idle,
                hold_start: options
                    .hold_start_ms
                    .map_or(Duration::ZERO, Duration::from_millis),
                hold_end: options
                    .hold_end_ms
                    .map_or(Duration::ZERO, Duration::from_millis),
                requested_dpi: settings.dpi,
                fps: encoding.source_fps,
            },
            &scratch.0,
            "session.mp4",
            progress,
        )?;

        let result = scratch
            .0
            .join(format!("result.{}", encoding.format.extension()));

        progress(format_args!(
            "Framing {} terminal frames...",
            pane.frame_count
        ));

        let framed = frame_pane(&pane, settings, &encoding, &result, output)?;
        fs_err::rename(&result, output).map_err(|source| {
            return filesystem(output.to_path_buf(), source);
        })?;

        drop(scratch);

        return Ok(FrameVideoOutcome {
            renderer: FRAME_VIDEO_RENDERER.to_owned(),
            input_kind: "session".to_owned(),
            output: ExactPath(output.to_path_buf()),
            width: framed.width,
            height: framed.height,
            fps: framed.fps,
            frames: framed.frames,
            from: options.from.clone(),
            to: options.to.clone(),
        });
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum VideoFormat {
    Mp4,
    Gif,
    Webm,
}

impl VideoFormat {
    pub(super) fn of(output: &Path) -> Result<Self> {
        return match output
            .extension()
            .and_then(|extension| return extension.to_str())
        {
            Some("mp4") => Ok(Self::Mp4),
            Some("gif") => Ok(Self::Gif),
            Some("webm") => Ok(Self::Webm),
            _ => Err(invalid(
                "video output must use lowercase .mp4, .gif, or .webm",
            )),
        };
    }

    pub(super) const fn extension(self) -> &'static str {
        return match self {
            Self::Mp4 => "mp4",
            Self::Gif => "gif",
            Self::Webm => "webm",
        };
    }
}

/// Output format and timing of a composed video.
pub(super) struct Encoding {
    pub(super) format: VideoFormat,
    pub(super) fps: u16,
    pub(super) source_fps: u16,
    gif_loop: GifLoop,
    preview_frames_dir: Option<PathBuf>,
}

impl Encoding {
    /// Encode at `fps`, or the format's default, from panes rendered at no less than 30 FPS.
    pub(super) fn new(
        output: &Path,
        fps: Option<u16>,
        gif_loop: Option<GifLoop>,
        preview_frames_dir: Option<PathBuf>,
    ) -> Result<Self> {
        let format = VideoFormat::of(output)?;
        let fps = fps.unwrap_or(if format == VideoFormat::Gif { GIF_FPS } else { PANE_FPS });
        return Self::build(format, fps, fps.max(PANE_FPS), gif_loop, preview_frames_dir);
    }

    /// Encode at the rate the pane was rendered at.
    pub(super) fn same_rate(output: &Path, fps: u16, gif_loop: Option<GifLoop>) -> Result<Self> {
        return Self::build(VideoFormat::of(output)?, fps, fps, gif_loop, None);
    }

    fn build(
        format: VideoFormat,
        fps: u16,
        source_fps: u16,
        gif_loop: Option<GifLoop>,
        preview_frames_dir: Option<PathBuf>,
    ) -> Result<Self> {
        let limit = if format == VideoFormat::Gif { 100 } else { 120 };
        if fps == 0 || fps > limit {
            return Err(invalid(format!(
                "video FPS must be between 1 and {limit} for .{} output, got {fps}",
                format.extension()
            )));
        }

        if gif_loop.is_some() && format != VideoFormat::Gif {
            return Err(invalid("GIF loop policy is only valid for .gif output"));
        }
        return Ok(Self {
            format,
            fps,
            source_fps,
            gif_loop: gif_loop.unwrap_or_default(),
            preview_frames_dir,
        });
    }

    pub(super) fn output_frames(&self, source_frames: u64) -> Result<u64> {
        let scaled = source_frames
            .checked_mul(u64::from(self.fps))
            .ok_or_else(|| return invalid("video frame count overflow"))?;
        return Ok(scaled.div_ceil(u64::from(self.source_fps)));
    }

    pub(super) fn source_index(&self, output_index: u64) -> u64 {
        return output_index * u64::from(self.source_fps) / u64::from(self.fps);
    }
}

pub(super) struct FramedVideo {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) fps: u16,
    pub(super) frames: u64,
}

/// One rendered terminal video and its encoded geometry.
pub(super) struct Pane {
    pub(super) video: PathBuf,
    pub(super) frame_count: u64,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) dpi: u32,
}

impl Pane {
    /// Describe a rendered presentation video from its output probe.
    pub(super) fn probed(
        video: PathBuf,
        probe_path: &Path,
        plan: &PresentationPlan,
        dpi: u32,
    ) -> Result<Self> {
        let probe: serde_json::Value =
            serde_json::from_slice(&fs_err::read(probe_path).map_err(|source| {
                return filesystem(probe_path.to_path_buf(), source);
            })?)
            .map_err(|source| {
                return Error::InvalidJson {
                    path: probe_path.to_path_buf(),
                    json_path: "$".to_owned(),
                    source: JsonError::new(source),
                };
            })?;
        let (width, height, frame_count) = encoded_pane_geometry(&probe, plan)?;

        return Ok(Self {
            video,
            frame_count,
            width,
            height,
            dpi,
        });
    }
}

pub(super) struct PaneRequest<'request> {
    pub(super) session: &'request Path,
    pub(super) from: Option<&'request str>,
    pub(super) to: Option<&'request str>,
    pub(super) trim_idle: bool,
    pub(super) hold_start: Duration,
    pub(super) hold_end: Duration,
    pub(super) requested_dpi: Option<u32>,
    pub(super) fps: u16,
}

/// Create a fresh scratch directory beside `output`.
pub(super) fn output_scratch(output: &Path, label: &str) -> Result<PathBuf> {
    let parent = output
        .parent()
        .filter(|parent| return !parent.as_os_str().is_empty())
        .unwrap_or_else(|| return Path::new("."));

    let scratch = parent.join(format!(".{label}-{}", Uuid::now_v7()));
    fs_err::create_dir_all(&scratch).map_err(|source| {
        return filesystem(scratch.clone(), source);
    })?;
    return Ok(scratch);
}

/// Render one session's native terminal video into `scratch`.
pub(super) fn render_pane(
    binary: &Path,
    pane: &PaneRequest<'_>,
    scratch: &Path,
    filename: &str,
    progress: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<Pane> {
    let request = VideoRequest {
        preset: VideoPreset::Docs,
        fps: Some(pane.fps),
        renderer: VideoRenderer::Native,
        start_marker: pane.from.map(str::to_owned),
        end_marker: pane.to.map(str::to_owned),
        trim_idle: pane.trim_idle,
        hold_start: Some(pane.hold_start),
        hold_end: Some(pane.hold_end),
        sidecar: true,
        overwrite: true,
        ..VideoRequest::new(
            pane.session.to_path_buf(),
            VideoMode::Render {
                out: scratch.join(filename),
            },
        )
    };

    let cancelled = Arc::new(AtomicBool::new(false));
    let mut require = |id: &str| return SystemService::require(id, &cancelled);
    let outcome = ArtifactService::video(&request, binary, &mut require, progress)?;
    let VideoOutcome::Rendered(render) = outcome else {
        return Err(invalid("video pane did not render"));
    };
    let capture_video = match &render.plan.source {
        PresentationSource::Native { video, .. } => video,
        PresentationSource::Semantic { .. } => {
            return Err(invalid(
                "video framing requires native pane pixels, but the renderer selected semantics",
            ));
        }
    };
    let manifest_path = capture_video
        .parent()
        .ok_or_else(|| return invalid("native capture video has no directory"))?
        .join("manifest.json");

    let manifest: VisualManifest =
        serde_json::from_slice(&fs_err::read(&manifest_path).map_err(|source| {
            return filesystem(manifest_path.clone(), source);
        })?)
        .map_err(|source| {
            return Error::InvalidJson {
                path: manifest_path,
                json_path: "$".to_owned(),
                source: JsonError::new(source),
            };
        })?;

    if (u32::from(manifest.width), u32::from(manifest.height))
        != (
            u32::from(render.plan.source_width),
            u32::from(render.plan.source_height),
        )
    {
        return Err(invalid(format!(
            "video pane is {}x{}, but its native manifest records {}x{}",
            render.plan.source_width, render.plan.source_height, manifest.width, manifest.height
        )));
    }

    let sidecar = render
        .sidecar
        .as_deref()
        .ok_or_else(|| return invalid("video pane render kept no sidecar"))?;

    return Pane::probed(
        render.output.clone(),
        &sidecar.join("output-probe.json"),
        &render.plan,
        session_dpi(pane.session, pane.requested_dpi)?,
    );
}

/// Frame every pane frame into `result` and write requested preview frames.
pub(super) fn frame_pane(
    pane: &Pane,
    settings: &FrameSettings,
    encoding: &Encoding,
    result: &Path,
    output: &Path,
) -> Result<FramedVideo> {
    let mut effective = settings.clone();
    effective.dpi = Some(pane.dpi);
    let mut decoder = Decoder::start(pane)?;
    let background = decoder.frame(0)?.background();
    let plan = plan_video_frame(
        VideoPaneSpec {
            content_width: pane.width,
            content_height: pane.height,
            background,
        },
        &effective,
    )
    .map_err(render_error)?;

    let frames = encoding.output_frames(pane.frame_count)?;
    let previews = Previews::new(encoding, output, frames)?;

    let mut encoder = Encoder::start(result, plan.width(), plan.height(), encoding)?;
    let mut canvas = VideoCanvas::new();
    let mut composed: Option<u64> = None;

    for index in 0..frames {
        let version = decoder.advance(encoding.source_index(index))?;

        if composed != Some(version) {
            compose_single_video_frame_into(&mut canvas, &plan, decoder.current()?)
                .map_err(render_error)?;

            composed = Some(version);
        }

        encoder.write(canvas.rgba())?;
        previews.write(index, &canvas)?;
    }

    encoder.finish()?;

    decoder.finish()?;

    return Ok(FramedVideo {
        width: plan.width(),
        height: plan.height(),
        fps: encoding.fps,
        frames,
    });
}

/// Preview PNGs of the first, middle, and last composed frames.
pub(super) struct Previews {
    directory: Option<PathBuf>,
    stem: String,
    indexes: [u64; 3],
}

impl Previews {
    pub(super) fn new(encoding: &Encoding, output: &Path, frames: u64) -> Result<Self> {
        if frames == 0 {
            return Err(invalid("video produced no frames"));
        }

        let stem = output
            .file_stem()
            .and_then(|stem| return stem.to_str())
            .unwrap_or("video")
            .to_owned();

        return Ok(Self {
            directory: encoding.preview_frames_dir.clone(),
            stem,
            indexes: [0, frames / 2, frames - 1],
        });
    }

    pub(super) fn write(&self, index: u64, canvas: &VideoCanvas) -> Result<()> {
        let Some(directory) = &self.directory else {
            return Ok(());
        };

        if !self.indexes.contains(&index) {
            return Ok(());
        }

        let path = directory.join(format!("{}-frame-{index:03}.png", self.stem));
        let _ = write_image_output(&path, &canvas.png().map_err(render_error)?, true)?;
        return Ok(());
    }
}

#[derive(Deserialize)]
struct DeliveryProbe {
    streams: Vec<DeliveryStream>,
}

#[derive(Deserialize)]
struct DeliveryStream {
    width: u32,
    height: u32,
    nb_frames: Option<String>,
}

// The encoded pane is the canvas, never the capture: H.264 needs an even canvas, so an odd
// capture row count is composed one padded row taller.
fn encoded_pane_geometry(
    probe: &serde_json::Value,
    plan: &PresentationPlan,
) -> Result<(u32, u32, u64)> {
    let raw = serde_json::to_string(probe).unwrap_or_default();
    let probe: DeliveryProbe = serde_json::from_value(probe.clone()).map_err(|error| {
        return Error::invalid_operation_with_source(
            format!("pane probe is invalid: {raw}"),
            error,
        );
    })?;
    let mut streams = probe.streams.into_iter();
    let stream = streams
        .next()
        .ok_or_else(|| return invalid(format!("pane probe has no video stream: {raw}")))?;

    if streams.next().is_some() {
        return Err(invalid(format!(
            "pane probe holds more than one video stream: {raw}"
        )));
    }

    if stream.width == 0 || stream.height == 0 {
        return Err(invalid(format!(
            "pane video is {}x{}: {raw}",
            stream.width, stream.height
        )));
    }

    let frame_count = stream
        .nb_frames
        .as_deref()
        .and_then(|count| return count.parse::<u64>().ok())
        .filter(|count| return *count > 0)
        .ok_or_else(|| return invalid(format!("pane probe has no frame count: {raw}")))?;

    if frame_count != plan.output_frame_count {
        return Err(invalid(format!(
            "pane video encodes {frame_count} frames, but its plan declares {}",
            plan.output_frame_count
        )));
    }
    return Ok((stream.width, stream.height, frame_count));
}

/// Sequential RGBA decoder that holds its last frame past the end of the video.
pub(super) struct Decoder {
    child: Child,
    stdout: Option<ChildStdout>,
    buffer: Vec<u8>,
    width: u32,
    height: u32,
    frame_count: u64,
    decoded: u64,
    last: Option<VideoFrame>,
    version: u64,
}

impl Decoder {
    pub(super) fn start(pane: &Pane) -> Result<Self> {
        let frame_bytes = usize::try_from(pane.width)
            .ok()
            .and_then(|width| return width.checked_mul(usize::try_from(pane.height).ok()?))
            .and_then(|pixels| return pixels.checked_mul(4))
            .ok_or_else(|| return invalid("video frame size overflow"))?;

        let mut child = Command::new("ffmpeg")
            .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-i"])
            .arg(&pane.video)
            .args([
                "-fps_mode",
                "passthrough",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| {
                return external_command_io("start ffmpeg video decoder", source);
            })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| return invalid("ffmpeg decoder has no output pipe"))?;

        return Ok(Self {
            child,
            stdout: Some(stdout),
            buffer: vec![0; frame_bytes],
            width: pane.width,
            height: pane.height,
            frame_count: pane.frame_count,
            decoded: 0,
            last: None,
            version: 0,
        });
    }

    /// Frame `index`, skipping frames in between; indexes must not decrease.
    pub(super) fn frame(&mut self, index: u64) -> Result<&VideoFrame> {
        self.advance(index)?;
        return self.current();
    }

    /// Decode through frame `index` and return a version that changes only with its pixels.
    pub(super) fn advance(&mut self, index: u64) -> Result<u64> {
        let mut read = false;
        while self.decoded <= index && self.decoded < self.frame_count {
            let stdout = self
                .stdout
                .as_mut()
                .ok_or_else(|| return invalid("ffmpeg decoder output is closed"))?;

            if let Err(source) = stdout.read_exact(&mut self.buffer) {
                return Err(process_failure(
                    &mut self.child,
                    format!("decode video frame {}", self.decoded),
                    source,
                ));
            }

            read = true;
            self.decoded += 1;
        }

        // Skipped frames are never built, and an unchanged frame keeps its version.
        if read
            && self
                .last
                .as_ref()
                .is_none_or(|last| return last.rgba() != self.buffer.as_slice())
        {
            let frame_bytes = self.buffer.len();
            let rgba = replace(&mut self.buffer, vec![0; frame_bytes]);
            self.last = Some(
                VideoFrame::from_rgba_owned(self.width, self.height, rgba).map_err(render_error)?,
            );

            self.version += 1;
        }

        return Ok(self.version);
    }

    /// Last decoded frame.
    pub(super) fn current(&self) -> Result<&VideoFrame> {
        return self
            .last
            .as_ref()
            .ok_or_else(|| return invalid("video pane has no frames"));
    }

    pub(super) fn finish(mut self) -> Result<()> {
        if let Some(mut stdout) = self.stdout.take()
            && let Err(source) = io::copy(&mut stdout, &mut io::sink())
        {
            return Err(process_failure(
                &mut self.child,
                "drain pane video decoder",
                source,
            ));
        }
        return wait_success(&mut self.child, "decode pane video");
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        drop(self.stdout.take());
        stop(&mut self.child);
    }
}

/// Raw RGBA encoder for the composed MP4, GIF, or `WebM`.
pub(super) struct Encoder {
    child: Child,
    stdin: Option<ChildStdin>,
    gif: Option<GifPasses>,
}

struct GifPasses {
    intermediate: PathBuf,
    palette: PathBuf,
    output: PathBuf,
    gif_loop: GifLoop,
}

impl Encoder {
    pub(super) fn start(out: &Path, width: u32, height: u32, encoding: &Encoding) -> Result<Self> {
        let mut command = Command::new("ffmpeg");
        command
            .args([
                "-y",
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-s",
            ])
            .arg(format!("{width}x{height}"))
            .args(["-r", &encoding.fps.to_string(), "-i", "-", "-an"]);

        // GIF palettes need every frame, so the frames go to a lossless file for two passes
        // instead of being buffered in memory by a single filtergraph.
        let gif = match encoding.format {
            VideoFormat::Mp4 => {
                command.args([
                    "-c:v",
                    "libx264",
                    "-preset",
                    "slow",
                    "-crf",
                    "18",
                    "-pix_fmt",
                    "yuv420p",
                    "-movflags",
                    "+faststart",
                ]);
                command.arg(out);
                None
            }
            VideoFormat::Webm => {
                command.args([
                    "-c:v",
                    "libvpx-vp9",
                    "-b:v",
                    "0",
                    "-crf",
                    "30",
                    "-pix_fmt",
                    "yuv420p",
                ]);
                command.arg(out);
                None
            }
            VideoFormat::Gif => {
                let passes = GifPasses {
                    intermediate: sibling(out, "ffv1.mkv")?,
                    palette: sibling(out, "palette.png")?,
                    output: out.to_path_buf(),
                    gif_loop: encoding.gif_loop,
                };

                command.args(["-c:v", "ffv1", "-pix_fmt", "bgr0"]);
                command.arg(&passes.intermediate);

                Some(passes)
            }
        };

        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| {
                return external_command_io("start ffmpeg video encoder", source);
            })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| return invalid("ffmpeg encoder has no input pipe"))?;

        return Ok(Self {
            child,
            stdin: Some(stdin),
            gif,
        });
    }

    pub(super) fn write(&mut self, rgba: &[u8]) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| return invalid("ffmpeg encoder input is closed"))?;

        if let Err(source) = stdin.write_all(rgba) {
            return Err(process_failure(
                &mut self.child,
                "write composed video frame",
                source,
            ));
        }
        return Ok(());
    }

    pub(super) fn finish(mut self) -> Result<()> {
        drop(self.stdin.take());
        wait_success(&mut self.child, "encode composed video")?;

        let Some(passes) = self.gif.take() else {
            return Ok(());
        };
        let encoded = passes.encode();

        for path in [&passes.intermediate, &passes.palette] {
            if let Err(error) = fs_err::remove_file(path) {
                tracing::debug!(path = %path.display(), %error, "remove GIF pass file");
            }
        }

        return encoded;
    }
}

impl GifPasses {
    fn encode(&self) -> Result<()> {
        let mut palette = ffmpeg_command();
        palette
            .arg("-i")
            .arg(&self.intermediate)
            .args(["-vf", "palettegen=stats_mode=full:reserve_transparent=0"])
            .arg(&self.palette);
        run(palette, "generate GIF palette")?;

        let mut gif = ffmpeg_command();
        gif.arg("-i")
            .arg(&self.intermediate)
            .arg("-i")
            .arg(&self.palette)
            .args([
                "-lavfi",
                "paletteuse=dither=bayer:bayer_scale=5:new=0",
                "-loop",
                match self.gif_loop {
                    GifLoop::Infinite => "0",
                    GifLoop::Once => "-1",
                },
            ])
            .arg(&self.output);
        return run(gif, "encode GIF");
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        drop(self.stdin.take());
        stop(&mut self.child);
    }
}

fn ffmpeg_command() -> Command {
    let mut command = Command::new("ffmpeg");
    command.args(["-y", "-hide_banner", "-nostdin", "-loglevel", "error"]);
    return command;
}

fn run(mut command: Command, operation: &str) -> Result<()> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|source| return external_command_io(operation, source))?;

    if !output.status.success() {
        return Err(external_command(
            operation,
            exit_reason(output.status, &output.stderr),
        ));
    }
    return Ok(());
}

fn sibling(out: &Path, suffix: &str) -> Result<PathBuf> {
    let name = out
        .file_name()
        .and_then(|name| return name.to_str())
        .ok_or_else(|| return invalid("video output has no UTF-8 basename"))?;
    return Ok(out.with_file_name(format!(".{name}.{suffix}")));
}

fn wait_success(child: &mut Child, operation: &str) -> Result<()> {
    let mut stderr = Vec::new();

    if let Some(mut pipe) = child.stderr.take() {
        let _read = pipe.read_to_end(&mut stderr);
    }

    let status = child.wait().map_err(|source| {
        return external_command_io(format!("wait for {operation}"), source);
    })?;

    if !status.success() {
        return Err(external_command(operation, exit_reason(status, &stderr)));
    }
    return Ok(());
}

fn exit_reason(status: ExitStatus, stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    let stderr = stderr.trim();
    if stderr.is_empty() {
        return format!("ffmpeg exited with {status}");
    }
    return format!("ffmpeg exited with {status}: {stderr}");
}

fn stop(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }

    let _killed = child.kill();
    let _reaped = child.wait();
}

fn process_failure(child: &mut Child, operation: impl Into<String>, source: io::Error) -> Error {
    let _killed = child.kill();
    let mut stderr = String::new();

    if let Some(mut pipe) = child.stderr.take() {
        let _read = pipe.read_to_string(&mut stderr);
    }

    let _reaped = child.wait();
    let stderr = stderr.trim();
    return Error::Media(termtrace_media::Error::ExternalCommand {
        operation: operation.into(),
        reason: (!stderr.is_empty()).then(|| return stderr.to_owned()),
        source: Some(Box::new(source)),
    });
}

pub(super) fn filesystem(path: PathBuf, source: io::Error) -> Error {
    return Error::Filesystem { path, source };
}

pub(super) fn render_error(source: termtrace_render::Error) -> Error {
    return Error::Media(termtrace_media::Error::Render(source));
}

fn external_command(operation: impl Into<String>, reason: impl Into<String>) -> Error {
    return Error::Media(termtrace_media::Error::ExternalCommand {
        operation: operation.into(),
        reason: Some(reason.into()),
        source: None,
    });
}

fn external_command_io(operation: impl Into<String>, source: io::Error) -> Error {
    return Error::Media(termtrace_media::Error::ExternalCommand {
        operation: operation.into(),
        reason: None,
        source: Some(Box::new(source)),
    });
}

pub(super) fn invalid(reason: impl Into<String>) -> Error {
    return Error::InvalidOperation {
        reason: reason.into(),
        source: None,
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use termtrace_model::artifact::frame::FramePreset;

    /// Failure cases these tests cover:
    ///
    /// The pane geometry trusts the capture instead of the encoded canvas or accepts a frame
    /// count that differs from the plan, a decoder failure hides ffmpeg's reason, an uppercase
    /// or unknown extension is accepted, GIF does not default to 15 FPS from 30 FPS panes, a GIF
    /// loop policy is accepted for another format, the output frame count or source stepping
    /// drops or repeats the wrong frames, an encoder writes the wrong frame count or loop
    /// policy, GIF pass files are left behind, or framing writes preview PNGs that were not
    /// requested or misnames the requested ones.
    fn plan(output_frame_count: u64) -> PresentationPlan {
        return PresentationPlan {
            output_frame_count,
            ..PresentationPlan::default()
        };
    }

    fn probe(width: u32, height: u32, frames: Option<&str>) -> serde_json::Value {
        let mut stream = serde_json::json!({
            "codec_name": "h264",
            "width": width,
            "height": height,
        });

        if let Some(frames) = frames {
            stream["nb_frames"] = serde_json::Value::String(frames.to_owned());
        }

        return serde_json::json!({ "streams": [stream] });
    }

    fn pane(video: PathBuf, frame_count: u64, width: u32, height: u32) -> Pane {
        return Pane {
            video,
            frame_count,
            width,
            height,
            dpi: 144,
        };
    }

    fn solid(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
        return color.repeat(usize::try_from(width * height).expect("test frame fits memory"));
    }

    fn encode(out: &Path, encoding: &Encoding, frames: &[[u8; 4]]) {
        let mut encoder = Encoder::start(out, 16, 10, encoding).expect("start encoder");
        for color in frames {
            encoder.write(&solid(16, 10, *color)).expect("write frame");
        }

        encoder.finish().expect("finish encoder");
    }

    fn decoded_frames(pane: &Pane) -> Result<()> {
        let mut decoder = Decoder::start(pane)?;
        for index in 0..pane.frame_count {
            decoder.frame(index)?;
        }
        return decoder.finish();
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
    fn pane_geometry_uses_the_encoded_canvas_not_the_captured_rows() {
        let (width, height, frames) =
            encoded_pane_geometry(&probe(1582, 1012, Some("107")), &plan(107)).expect("geometry");
        assert_eq!((width, height, frames), (1582, 1012, 107));
    }

    #[test]
    fn pane_geometry_rejects_a_frame_count_that_differs_from_the_plan() {
        let error = encoded_pane_geometry(&probe(1582, 1012, Some("108")), &plan(107))
            .expect_err("a pane whose encoded count differs must fail");
        let message = error.to_string();
        assert!(
            message.contains("108") && message.contains("107"),
            "{message}"
        );
    }

    #[test]
    fn pane_geometry_rejects_a_probe_without_a_usable_frame_count() {
        let error = encoded_pane_geometry(&probe(1582, 1012, None), &plan(107))
            .expect_err("a probe without a frame count must fail");
        assert!(error.to_string().contains("frame count"), "{error}");
    }

    #[test]
    fn decoder_failure_reports_ffmpeg_stderr() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let pane = pane(temporary.path().join("missing.mp4"), 1, 4, 4);
        let mut decoder = Decoder::start(&pane).expect("spawn decoder");
        let Err(error) = decoder.frame(0) else {
            panic!("a missing video must fail");
        };

        assert!(
            error.to_string().contains("No such file or directory"),
            "{error}"
        );
    }

    #[test]
    fn encoding_accepts_only_lowercase_video_extensions() {
        for name in ["out.MP4", "out.mov", "out"] {
            let error = Encoding::new(Path::new(name), None, None, None)
                .err()
                .expect("unsupported extension must fail");
            assert!(error.to_string().contains("lowercase .mp4"), "{error}");
        }
    }

    #[test]
    fn encoding_defaults_follow_the_output_format() {
        let gif = Encoding::new(Path::new("out.gif"), None, None, None).expect("gif");
        assert_eq!((gif.fps, gif.source_fps), (15, 30));

        let mp4 = Encoding::new(Path::new("out.mp4"), None, None, None).expect("mp4");
        assert_eq!((mp4.fps, mp4.source_fps), (30, 30));

        let fast = Encoding::new(Path::new("out.webm"), Some(60), None, None).expect("webm");
        assert_eq!((fast.fps, fast.source_fps), (60, 60));
    }

    #[test]
    fn encoding_rejects_invalid_rates_and_misplaced_loop_policies() {
        let error = Encoding::new(Path::new("out.mp4"), None, Some(GifLoop::Once), None)
            .err()
            .expect("loop policy on MP4 must fail");
        assert!(error.to_string().contains("only valid for .gif"), "{error}");

        for (name, fps) in [("out.mp4", 0), ("out.gif", 101), ("out.webm", 121)] {
            assert!(
                Encoding::new(Path::new(name), Some(fps), None, None).is_err(),
                "{name} at {fps} FPS must fail"
            );
        }
    }

    #[test]
    fn lower_output_rates_step_through_the_source_frames() {
        let gif = Encoding::new(Path::new("out.gif"), None, None, None).expect("gif");
        assert_eq!(gif.output_frames(10).expect("frames"), 5);

        let indexes: Vec<_> = (0..5).map(|index| return gif.source_index(index)).collect();
        assert_eq!(indexes, [0, 2, 4, 6, 8]);
        assert_eq!(gif.output_frames(11).expect("frames"), 6);

        let film = Encoding::new(Path::new("out.mp4"), Some(24), None, None).expect("mp4");
        assert_eq!(film.output_frames(30).expect("frames"), 24);
        assert_eq!(film.source_index(23), 28);

        let same = Encoding::same_rate(Path::new("out.gif"), 12, None).expect("gif");
        assert_eq!(same.output_frames(7).expect("frames"), 7);
        assert_eq!(same.source_index(6), 6);
    }

    #[test]
    fn encoders_write_every_frame_in_each_format() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let colors = [[16, 32, 48, 255], [200, 100, 50, 255], [16, 32, 48, 255]];

        for name in ["out.mp4", "out.webm", "out.gif"] {
            let out = temporary.path().join(name);
            let encoding = Encoding::same_rate(&out, 30, None).expect("encoding");
            encode(&out, &encoding, &colors);

            decoded_frames(&pane(out.clone(), 3, 16, 10)).expect("decode every frame");
            assert!(
                decoded_frames(&pane(out, 4, 16, 10)).is_err(),
                "{name} holds exactly three frames"
            );
        }

        assert_eq!(
            entries(temporary.path()),
            ["out.gif", "out.mp4", "out.webm"]
        );
    }

    #[test]
    fn gif_loop_policy_controls_the_loop_extension() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let colors = [[16, 32, 48, 255], [200, 100, 50, 255]];
        let infinite = temporary.path().join("infinite.gif");
        let encoding = Encoding::same_rate(&infinite, 30, Some(GifLoop::Infinite)).expect("gif");
        encode(&infinite, &encoding, &colors);

        let once = temporary.path().join("once.gif");
        let encoding = Encoding::same_rate(&once, 30, Some(GifLoop::Once)).expect("gif");
        encode(&once, &encoding, &colors);

        let has_loop = |path: &Path| {
            return fs_err::read(path)
                .expect("read GIF")
                .windows(11)
                .any(|window| return window == b"NETSCAPE2.0");
        };

        assert!(has_loop(&infinite));
        assert!(!has_loop(&once));
    }

    #[test]
    fn framing_writes_only_the_result_and_requested_previews() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let source = temporary.path().join("source.mp4");
        let colors = [[16, 32, 48, 255]; 6];
        encode(
            &source,
            &Encoding::same_rate(&source, 30, None).expect("encoding"),
            &colors,
        );

        let settings = FrameSettings {
            preset: FramePreset::None,
            ..FrameSettings::default()
        };

        let output = temporary.path().join("clip.gif");
        let quiet = temporary.path().join("quiet");
        fs_err::create_dir(&quiet).expect("quiet directory");
        let result = quiet.join("result.gif");
        let encoding = Encoding::new(&output, None, None, None).expect("encoding");
        frame_pane(
            &pane(source.clone(), 6, 16, 10),
            &settings,
            &encoding,
            &result,
            &output,
        )
        .expect("frame without previews");

        assert_eq!(entries(&quiet), ["result.gif"]);

        let previews = temporary.path().join("previews");
        let result = temporary.path().join("result.gif");
        let encoding =
            Encoding::new(&output, None, None, Some(previews.clone())).expect("encoding");

        let framed = frame_pane(
            &pane(source, 6, 16, 10),
            &settings,
            &encoding,
            &result,
            &output,
        )
        .expect("frame with previews");
        assert_eq!(
            (framed.width, framed.height, framed.fps, framed.frames),
            (16, 10, 15, 3)
        );
        assert_eq!(
            entries(&previews),
            [
                "clip-frame-000.png",
                "clip-frame-001.png",
                "clip-frame-002.png"
            ]
        );

        decoded_frames(&pane(result, 3, 16, 10)).expect("framed GIF decodes");
    }
}
