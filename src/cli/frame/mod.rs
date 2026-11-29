pub(super) mod args;

use crate::cli::{
    frame::args::FrameArgs,
    output::{write_json_line, write_progress, ResponseWriter},
    session_helpers::resolve_png_or_session,
    tooling::capability_report,
};
use miette::{IntoDiagnostic as _, Result};
use std::{env, process::ExitCode};
use termtrace_service::artifacts::ArtifactService;

pub(super) fn run(response: &mut ResponseWriter, arguments: FrameArgs) -> Result<ExitCode> {
    let video = arguments
        .video_options()
        .map_err(|message| return miette::miette!(message))?;

    let input = resolve_png_or_session(arguments.input.clone())?;
    let out = arguments.out.clone();
    let at = arguments.at.clone();
    let settings = arguments
        .into_settings()
        .map_err(|message| return miette::miette!(message))?;

    let binary = env::current_exe().into_diagnostic()?;

    if let Some(options) = video {
        let outcome = ArtifactService::frame_video(
            &binary,
            &input,
            &out,
            &settings,
            &options,
            &mut |message| return write_progress(response, message),
        )
        .map_err(capability_report)?;

        return write_json_line(
            response,
            &serde_json::json!({
                "kind": "frame_video",
                "renderer": outcome.renderer,
                "input_kind": outcome.input_kind,
                "output": outcome.output,
                "width": outcome.width,
                "height": outcome.height,
                "fps": outcome.fps,
                "frames": outcome.frames,
                "from": outcome.from,
                "to": outcome.to,
            }),
        );
    }

    let outcome = ArtifactService::frame(&binary, &input, &out, &settings, at.as_deref())
        .map_err(capability_report)?;

    return write_json_line(
        response,
        &serde_json::json!({
            "kind": "frame",
            "renderer": outcome.renderer,
            "input_kind": outcome.input_kind,
            "at": outcome.at,
            "output": outcome.output,
            "byte_count": outcome.byte_count,
            "settings": outcome.settings,
        }),
    );
}
