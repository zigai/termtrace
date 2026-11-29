pub(super) mod args;

use crate::cli::{
    compare::args::CompareArgs,
    output::{write_json_line, write_progress, ResponseWriter},
    session_helpers::resolve_png_or_session,
    tooling::capability_report,
};
use miette::{IntoDiagnostic as _, Result};
use std::{env, process::ExitCode};
use termtrace_service::artifacts::ArtifactService;

pub(super) fn run(response: &mut ResponseWriter, arguments: CompareArgs) -> Result<ExitCode> {
    let markers = arguments
        .video_markers()
        .map_err(|message| return miette::miette!(message))?;

    let before = resolve_png_or_session(arguments.before.clone())?;
    let after = resolve_png_or_session(arguments.after.clone())?;
    let out = arguments.out.clone();
    let a_at = arguments.a_at.clone();
    let b_at = arguments.b_at.clone();
    let settings = arguments
        .into_settings()
        .map_err(|message| return miette::miette!(message))?;

    let binary = env::current_exe().into_diagnostic()?;

    if let Some(markers) = markers {
        let outcome = ArtifactService::compare_video(
            &binary,
            &before,
            &after,
            &out,
            &settings,
            &markers,
            &mut |message| return write_progress(response, message),
        )
        .map_err(capability_report)?;

        return write_json_line(
            response,
            &serde_json::json!({
                "kind": "compare_video",
                "renderer": outcome.renderer,
                "input_kind": outcome.input_kind,
                "output": outcome.output,
                "width": outcome.width,
                "height": outcome.height,
                "fps": outcome.fps,
                "frames": outcome.frames,
                "before_frames": outcome.before_frames,
                "after_frames": outcome.after_frames,
                "a_from": outcome.a_from,
                "a_to": outcome.a_to,
                "b_from": outcome.b_from,
                "b_to": outcome.b_to,
            }),
        );
    }

    let outcome = ArtifactService::compare(
        &binary,
        &before,
        &after,
        &out,
        &settings,
        a_at.as_deref(),
        b_at.as_deref(),
    )
    .map_err(capability_report)?;

    return write_json_line(
        response,
        &serde_json::json!({
            "kind": "compare",
            "renderer": outcome.renderer,
            "input_kind": outcome.input_kind,
            "output": outcome.output,
            "byte_count": outcome.byte_count,
            "layout": outcome.layout,
            "crop": outcome.crop,
            "settings": outcome.settings,
        }),
    );
}
