//! Framed before/after videos of two native session captures.

use super::{
    frame::{is_png, Scratch},
    frame_video::{
        filesystem, invalid, output_scratch, render_error, render_pane, Decoder, Encoder, Encoding,
        Pane, PaneRequest, Previews,
    },
    ArtifactService,
};
use crate::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{
    fmt, panic,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};
use termtrace_model::{
    artifact::{
        compare::{CompareCrop, CompareSettings},
        derivative::GifLoop,
    },
    value::ExactPath,
};
use termtrace_render::{compose_video_frame_into, plan_video_compare, VideoCanvas, VideoPaneSpec};

const COMPARE_VIDEO_RENDERER: &str = "termtrace-compare-video-v1";

/// Session markers selecting each video pane's time range.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompareVideoMarkers {
    /// First session video start marker.
    #[serde(default)]
    pub a_from: Option<String>,
    /// First session video end marker.
    #[serde(default)]
    pub a_to: Option<String>,
    /// Second session video start marker.
    #[serde(default)]
    pub b_from: Option<String>,
    /// Second session video end marker.
    #[serde(default)]
    pub b_to: Option<String>,
    /// Output frame rate; defaults to 15 for GIF and 30 otherwise.
    #[serde(default)]
    pub fps: Option<u16>,
    /// GIF loop policy; GIF output only. Defaults to infinite.
    #[serde(default)]
    pub gif_loop: Option<GifLoop>,
    /// First-frame hold of each pane in milliseconds; defaults to none.
    #[serde(default)]
    pub hold_start_ms: Option<u64>,
    /// Final-frame hold of each pane in milliseconds; defaults to none.
    #[serde(default)]
    pub hold_end_ms: Option<u64>,
    /// Directory that receives the first, middle, and last composed frames as PNGs.
    #[serde(default, with = "termtrace_model::value::exact_path::option")]
    #[schemars(with = "Option<ExactPath>")]
    pub preview_frames_dir: Option<PathBuf>,
}

/// Result of comparing two native captures as one video.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompareVideoOutcome {
    /// Stable comparison renderer identity.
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
    /// Frames rendered for the first pane at its source rate.
    pub before_frames: u64,
    /// Frames rendered for the second pane at its source rate.
    pub after_frames: u64,
    /// First pane start marker.
    pub a_from: Option<String>,
    /// First pane end marker.
    pub a_to: Option<String>,
    /// Second pane start marker.
    pub b_from: Option<String>,
    /// Second pane end marker.
    pub b_to: Option<String>,
}

impl ArtifactService {
    /// Compare two completed session recordings as one framed, side-by-side MP4, GIF, or VP9
    /// `WebM` video.
    ///
    /// Each pane is rendered through the native video path, trimmed to its markers, and
    /// composed with the shared frame settings. The shorter pane holds its final frame. Only
    /// `output` is written, unless `preview_frames_dir` asks for preview PNGs.
    ///
    /// # Errors
    ///
    /// Returns an error for PNG inputs, a crop or column trim, an unsupported output extension
    /// or frame rate, unequal session DPIs, incomplete sessions, failed capture or composition,
    /// or failed encoding or publication.
    pub fn compare_video(
        binary: &Path,
        before: &Path,
        after: &Path,
        output: &Path,
        settings: &CompareSettings,
        markers: &CompareVideoMarkers,
        progress: &mut dyn FnMut(fmt::Arguments<'_>),
    ) -> Result<CompareVideoOutcome> {
        if is_png(before) || is_png(after) {
            return Err(invalid("video compare requires two session inputs"));
        }

        if settings.crop != CompareCrop::None || settings.trim_columns {
            return Err(invalid(
                "video compare does not support crop or trim_columns",
            ));
        }

        let encoding = Encoding::new(
            output,
            markers.fps,
            markers.gif_loop,
            markers.preview_frames_dir.clone(),
        )?;

        let scratch = Scratch(output_scratch(output, "compare-video")?);
        let hold_start = markers
            .hold_start_ms
            .map_or(Duration::ZERO, Duration::from_millis);

        let hold_end = markers
            .hold_end_ms
            .map_or(Duration::ZERO, Duration::from_millis);

        let before_request = PaneRequest {
            session: before,
            from: markers.a_from.as_deref(),
            to: markers.a_to.as_deref(),
            trim_idle: false,
            hold_start,
            hold_end,
            requested_dpi: settings.frame.dpi,
            fps: encoding.source_fps,
        };

        let after_request = PaneRequest {
            session: after,
            from: markers.b_from.as_deref(),
            to: markers.b_to.as_deref(),
            trim_idle: false,
            hold_start,
            hold_end,
            requested_dpi: settings.frame.dpi,
            fps: encoding.source_fps,
        };
        let (before_pane, after_pane) = if distinct_sessions(before, after) {
            render_panes_concurrently(
                binary,
                &before_request,
                &after_request,
                &scratch.0,
                progress,
            )?
        } else {
            (
                render_pane(binary, &before_request, &scratch.0, "before.mp4", progress)?,
                render_pane(binary, &after_request, &scratch.0, "after.mp4", progress)?,
            )
        };

        if before_pane.dpi != after_pane.dpi {
            return Err(invalid(format!(
                "video compare requires equal session DPIs, got {} and {}",
                before_pane.dpi, after_pane.dpi
            )));
        }

        let mut before_decoder = Decoder::start(&before_pane)?;
        let mut after_decoder = Decoder::start(&after_pane)?;
        let before_background = before_decoder.frame(0)?.background();
        let after_background = after_decoder.frame(0)?.background();
        let mut effective = settings.clone();
        effective.frame.dpi = Some(before_pane.dpi);
        let plan = plan_video_compare(
            VideoPaneSpec {
                content_width: before_pane.width,
                content_height: before_pane.height,
                background: before_background,
            },
            VideoPaneSpec {
                content_width: after_pane.width,
                content_height: after_pane.height,
                background: after_background,
            },
            &effective,
        )
        .map_err(render_error)?;

        let frames = encoding.output_frames(before_pane.frame_count.max(after_pane.frame_count))?;
        let previews = Previews::new(&encoding, output, frames)?;
        let result = scratch
            .0
            .join(format!("result.{}", encoding.format.extension()));

        let mut encoder = Encoder::start(&result, plan.width(), plan.height(), &encoding)?;
        let mut canvas = VideoCanvas::new();
        let mut composed: Option<(u64, u64)> = None;

        for index in 0..frames {
            let source = encoding.source_index(index);
            let versions = (
                before_decoder.advance(source)?,
                after_decoder.advance(source)?,
            );

            if composed != Some(versions) {
                compose_video_frame_into(
                    &mut canvas,
                    &plan,
                    before_decoder.current()?,
                    after_decoder.current()?,
                )
                .map_err(render_error)?;

                composed = Some(versions);
            }

            encoder.write(canvas.rgba())?;
            previews.write(index, &canvas)?;
        }

        encoder.finish()?;

        before_decoder.finish()?;

        after_decoder.finish()?;
        fs_err::rename(&result, output).map_err(|source| {
            return filesystem(output.to_path_buf(), source);
        })?;

        drop(scratch);

        return Ok(CompareVideoOutcome {
            renderer: COMPARE_VIDEO_RENDERER.to_owned(),
            input_kind: "session".to_owned(),
            output: ExactPath(output.to_path_buf()),
            width: plan.width(),
            height: plan.height(),
            fps: encoding.fps,
            frames,
            before_frames: before_pane.frame_count,
            after_frames: after_pane.frame_count,
            a_from: markers.a_from.clone(),
            a_to: markers.a_to.clone(),
            b_from: markers.b_from.clone(),
            b_to: markers.b_to.clone(),
        });
    }
}

// Two captures of one session would race on its shared replay index, so only distinct
// sessions render concurrently.
fn distinct_sessions(before: &Path, after: &Path) -> bool {
    return match (fs_err::canonicalize(before), fs_err::canonicalize(after)) {
        (Ok(before), Ok(after)) => before != after,
        _ => false,
    };
}

// The caller's progress sink stays on this thread: the `before` worker forwards its lines here,
// and they are relayed between the `after` pane's own lines and while waiting for the worker.
fn render_panes_concurrently(
    binary: &Path,
    before: &PaneRequest<'_>,
    after: &PaneRequest<'_>,
    scratch: &Path,
    progress: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<(Pane, Pane)> {
    let (sender, receiver) = mpsc::channel::<String>();

    return thread::scope(|scope| {
        let worker = scope.spawn(move || {
            let mut forward = |line: fmt::Arguments<'_>| {
                let _sent = sender.send(line.to_string());
            };
            return render_pane(binary, before, scratch, "before.mp4", &mut forward);
        });

        let after_pane = {
            let mut relay = |line: fmt::Arguments<'_>| {
                for queued in receiver.try_iter() {
                    progress(format_args!("{queued}"));
                }
                progress(line);
            };
            render_pane(binary, after, scratch, "after.mp4", &mut relay)
        };

        for queued in &receiver {
            progress(format_args!("{queued}"));
        }

        let before_pane = match worker.join() {
            Ok(pane) => pane,
            Err(panic) => panic::resume_unwind(panic),
        };
        return Ok((before_pane?, after_pane?));
    });
}
