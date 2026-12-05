//! Edit normalization, presentation videos, and frame mapping.

use crate::host::{Arg, Model};
use crate::{to_napi_err, Termtrace};
use napi_derive::napi;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use termtrace_model::artifact::compare::CompareSettings;
use termtrace_model::artifact::frame::FrameSettings;
use termtrace_model::value::ExactPath;
use termtrace_sdk::artifacts::{
    output_frames_for_source_frame as output_frames, source_for_output_frame as output_source,
    ArtifactService, CompareOutcome, CompareVideoMarkers, CompareVideoOutcome, EditSource,
    FrameOutcome, FrameVideoOptions, FrameVideoOutcome, NormalizedEdit, OutputFrameSource,
    PresentationPlan, PreviewOptions, VideoMode, VideoOptions, VideoOutcome, VideoPreview,
    VideoRender,
};
use termtrace_sdk::system::SystemService;

/// Options of one framed capture.
#[napi(object, object_to_js = false, js_name = "FrameOptions")]
pub struct JsFrameOptions {
    /// Session state marker, or `end` for the latest presented state; session inputs only.
    pub at: Option<String>,
}

/// Options of one before/after comparison.
#[napi(object, object_to_js = false, js_name = "CompareOptions")]
pub struct JsCompareOptions {
    /// First session's state marker, or `end`; session inputs only.
    pub a_at: Option<String>,
    /// Second session's state marker, or `end`; session inputs only.
    pub b_at: Option<String>,
}

async fn video(
    binary: PathBuf,
    session: PathBuf,
    edit: EditSource,
    mode: VideoMode,
    options: VideoOptions,
) -> napi::Result<VideoOutcome> {
    return tokio::task::spawn_blocking(move || {
        let request = options.request(session, edit, mode).map_err(to_napi_err)?;
        let cancelled = AtomicBool::new(false);

        return ArtifactService::video(
            &request,
            &binary,
            &mut |id| return SystemService::require(id, &cancelled),
            &mut |_| {},
        )
        .map_err(to_napi_err);
    })
    .await
    .map_err(|error| return napi::Error::from_reason(error.to_string()))?;
}

#[napi]
impl Termtrace {
    /// Resolve the presentation plan of `edit` over a completed `session` without rendering.
    /// `renderer` is `native` (verified Ghostty pixels, captured first when missing; never
    /// semantic) or `semantic`; `fps` defaults to 30.
    ///
    /// # Errors
    ///
    /// Rejects with an edit failure `code` and `details` for a rejected edit, and for blocked
    /// capabilities, invalid evidence, or capture failures.
    #[napi]
    pub async fn video_plan(
        &self,
        session: Arg<ExactPath>,
        edit: Arg<EditSource>,
        options: Arg<VideoOptions>,
    ) -> napi::Result<Model<PresentationPlan>> {
        let binary = self.terminal.binary().to_path_buf();
        let outcome = video(binary, session.0 .0, edit.0, VideoMode::Plan, options.0).await?;
        let VideoOutcome::Planned(plan) = outcome else {
            return Err(napi::Error::from_reason("plan returned another outcome"));
        };

        return Ok(Model(*plan));
    }

    /// Render a contact sheet and low-resolution review video of `edit` into the new
    /// `directory`. `options.preview` sets the storyboard.
    ///
    /// # Errors
    ///
    /// Rejects like `videoPlan`, and when the directory exists or rendering fails.
    #[napi]
    pub async fn video_preview(
        &self,
        session: Arg<ExactPath>,
        edit: Arg<EditSource>,
        directory: Arg<ExactPath>,
        options: Arg<VideoOptions>,
    ) -> napi::Result<Model<VideoPreview>> {
        let binary = self.terminal.binary().to_path_buf();
        let mode = VideoMode::Preview {
            directory: directory.0 .0,
            options: PreviewOptions::default(),
        };
        let outcome = video(binary, session.0 .0, edit.0, mode, options.0).await?;
        let VideoOutcome::Previewed(preview) = outcome else {
            return Err(napi::Error::from_reason("preview returned another outcome"));
        };

        return Ok(Model(*preview));
    }

    /// Render `edit` to `out`, whose lowercase `.mp4`, `.gif`, or `.webm` extension selects
    /// the format. `options.frame` adds window chrome, `options.sidecar` keeps the manifested
    /// render directory as `<out>.termtrace`, and `options.overwrite` replaces an existing
    /// output and sidecar.
    ///
    /// # Errors
    ///
    /// Rejects like `videoPlan`, and when the output exists or rendering fails.
    #[napi]
    pub async fn video_render(
        &self,
        session: Arg<ExactPath>,
        edit: Arg<EditSource>,
        out: Arg<ExactPath>,
        options: Arg<VideoOptions>,
    ) -> napi::Result<Model<VideoRender>> {
        let binary = self.terminal.binary().to_path_buf();
        let mode = VideoMode::Render { out: out.0 .0 };
        let outcome = video(binary, session.0 .0, edit.0, mode, options.0).await?;
        let VideoOutcome::Rendered(render) = outcome else {
            return Err(napi::Error::from_reason("render returned another outcome"));
        };

        return Ok(Model(*render));
    }

    /// Frame one native capture PNG, or one state of a completed session, into `output`.
    /// `settings` are the frame settings, with the `macos` preset applied first. `options.at`
    /// selects a session marker or `end` and requires a session input.
    ///
    /// # Errors
    ///
    /// Rejects when the input cannot be read or captured, the session is incomplete, the
    /// settings are invalid, the title font family is missing, rendering fails, or the output
    /// cannot be written.
    #[napi]
    pub async fn frame(
        &self,
        input: Arg<ExactPath>,
        output: Arg<ExactPath>,
        settings: Arg<FrameSettings>,
        options: Option<JsFrameOptions>,
    ) -> napi::Result<Model<FrameOutcome>> {
        let binary = self.terminal.binary().to_path_buf();
        let at = options.and_then(|options| return options.at);
        return tokio::task::spawn_blocking(move || {
            return ArtifactService::frame(
                &binary,
                &input.0 .0,
                &output.0 .0,
                &settings.0,
                at.as_deref(),
            )
            .map(Model)
            .map_err(to_napi_err);
        })
        .await
        .map_err(|error| return napi::Error::from_reason(error.to_string()))?;
    }

    /// Compare two native captures, each a PNG path or a completed session path, into `output`.
    /// `settings` cover layout, crop, context, match height, titles, gap, max width, and shared
    /// frame settings. `options.a_at` and `options.b_at` select session markers or `end`.
    ///
    /// # Errors
    ///
    /// Rejects when the inputs mix PNGs and sessions, a state selector is used with a PNG,
    /// `crop: changed` has no session grids, a session is incomplete, a capture fails, the
    /// settings are invalid, rendering fails, or the output cannot be written.
    #[napi]
    pub async fn compare(
        &self,
        a: Arg<ExactPath>,
        b: Arg<ExactPath>,
        output: Arg<ExactPath>,
        settings: Arg<CompareSettings>,
        options: Option<JsCompareOptions>,
    ) -> napi::Result<Model<CompareOutcome>> {
        let binary = self.terminal.binary().to_path_buf();
        let (a_at, b_at) = options.map_or((None, None), |options| {
            return (options.a_at, options.b_at);
        });
        return tokio::task::spawn_blocking(move || {
            return ArtifactService::compare(
                &binary,
                &a.0 .0,
                &b.0 .0,
                &output.0 .0,
                &settings.0,
                a_at.as_deref(),
                b_at.as_deref(),
            )
            .map(Model)
            .map_err(to_napi_err);
        })
        .await
        .map_err(|error| return napi::Error::from_reason(error.to_string()))?;
    }

    /// Compare two completed sessions as one framed, side-by-side `.mp4`, `.gif`, or `.webm`
    /// video. `markers` bound each pane and set the frame rate, holds, GIF loop, and
    /// `preview_frames_dir`; the shorter pane holds its final frame.
    ///
    /// # Errors
    ///
    /// Rejects for PNG inputs, a crop or column trim, an unsupported extension or frame rate,
    /// unequal session DPIs, incomplete sessions, or failed capture, encoding, or publication.
    #[napi]
    pub async fn compare_video(
        &self,
        a: Arg<ExactPath>,
        b: Arg<ExactPath>,
        output: Arg<ExactPath>,
        settings: Arg<CompareSettings>,
        markers: Option<Arg<CompareVideoMarkers>>,
    ) -> napi::Result<Model<CompareVideoOutcome>> {
        let binary = self.terminal.binary().to_path_buf();
        return tokio::task::spawn_blocking(move || {
            let markers =
                markers.map_or_else(CompareVideoMarkers::default, |markers| return markers.0);
            return ArtifactService::compare_video(
                &binary,
                &a.0 .0,
                &b.0 .0,
                &output.0 .0,
                &settings.0,
                &markers,
                &mut |_| {},
            )
            .map(Model)
            .map_err(to_napi_err);
        })
        .await
        .map_err(|error| return napi::Error::from_reason(error.to_string()))?;
    }

    /// Frame one completed session as an `.mp4`, `.gif`, or `.webm` video. `settings` are the
    /// frame settings without a crop; `options` set the markers, frame rate, holds, idle trim,
    /// GIF loop, and `preview_frames_dir`. An existing `output` is replaced.
    ///
    /// # Errors
    ///
    /// Rejects for a PNG input, a frame crop, an unsupported extension or frame rate, an
    /// incomplete session, or failed capture, encoding, or publication.
    #[napi]
    pub async fn frame_video(
        &self,
        session: Arg<ExactPath>,
        output: Arg<ExactPath>,
        settings: Arg<FrameSettings>,
        options: Option<Arg<FrameVideoOptions>>,
    ) -> napi::Result<Model<FrameVideoOutcome>> {
        let binary = self.terminal.binary().to_path_buf();
        return tokio::task::spawn_blocking(move || {
            let options =
                options.map_or_else(FrameVideoOptions::default, |options| return options.0);
            return ArtifactService::frame_video(
                &binary,
                &session.0 .0,
                &output.0 .0,
                &settings.0,
                &options,
                &mut |_| {},
            )
            .map(Model)
            .map_err(to_napi_err);
        })
        .await
        .map_err(|error| return napi::Error::from_reason(error.to_string()))?;
    }
}

/// Resolve an edit's subtitle paths, validate it, and return it with its `edit_plan_hash`.
///
/// # Errors
///
/// Rejects with an edit failure `code` (for example `invalid_speed` or
/// `relative_resource_without_base`) and `details` holding `field`, `clip_index`, and `marker`.
#[napi]
pub async fn normalize_edit(edit: Arg<EditSource>) -> napi::Result<Model<NormalizedEdit>> {
    return tokio::task::spawn_blocking(move || {
        return ArtifactService::normalize_edit(&edit.0)
            .map(Model)
            .map_err(to_napi_err);
    })
    .await
    .map_err(|error| return napi::Error::from_reason(error.to_string()))?;
}

/// Clip, source frame, and operation (`source` or `hold`) shown on `outputFrame`, or `null`
/// past the end.
#[napi]
pub fn source_for_output_frame(
    plan: Arg<PresentationPlan>,
    output_frame: Arg<u64>,
) -> Option<Model<OutputFrameSource>> {
    return output_source(&plan.0, output_frame.0).map(Model);
}

/// Half-open `[start, end]` output-frame spans that show `sourceFrame`, in output order.
#[napi(ts_return_type = "Array<[bigint, bigint]>")]
pub fn output_frames_for_source_frame(
    plan: Arg<PresentationPlan>,
    source_frame: Arg<u64>,
) -> Model<Vec<(u64, u64)>> {
    return Model(
        output_frames(&plan.0, source_frame.0)
            .into_iter()
            .map(|span| return (span.start, span.end))
            .collect(),
    );
}
