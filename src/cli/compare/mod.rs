pub(super) mod args;

use crate::cli::{
    compare::args::CompareArgs,
    frame::{clipboard::copy_png_to_clipboard, clipboard_scratch_png, TempFile},
    output::{write_json_line, write_progress, ResponseWriter},
    session_helpers::resolve_png_or_session,
    tooling::capability_report,
};
use miette::{IntoDiagnostic as _, Result};
use std::{env, process::ExitCode};
use termtrace_model::value::ExactPath;
use termtrace_service::artifacts::{write_image_output, ArtifactService};

pub(super) fn run(response: &mut ResponseWriter, arguments: CompareArgs) -> Result<ExitCode> {
    let markers = arguments
        .video_markers()
        .map_err(|message| return miette::miette!(message))?;

    let before = resolve_png_or_session(arguments.before.clone())?;
    let after = resolve_png_or_session(arguments.after.clone())?;
    let out = arguments.out.clone();
    let a_at = arguments.a_at.clone();
    let b_at = arguments.b_at.clone();
    let clipboard = arguments.style.clipboard;
    let capture_options = arguments.style.capture_options();
    let settings = arguments
        .into_settings()
        .map_err(|message| return miette::miette!(message))?;

    let binary = env::current_exe().into_diagnostic()?;

    if let Some(markers) = markers {
        let out = out.ok_or_else(|| return miette::miette!("video compare requires --out"))?;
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

    let is_webp = out
        .as_deref()
        .and_then(|path| return path.extension())
        .is_some_and(|ext| return ext.eq_ignore_ascii_case("webp"));
    let (outcome, clipboard_backend) = if clipboard && (out.is_none() || is_webp) {
        let scratch = TempFile(clipboard_scratch_png(out.as_deref())?);
        let mut outcome = ArtifactService::compare_with_options(
            &binary,
            &before,
            &after,
            &scratch.0,
            &settings,
            a_at.as_deref(),
            b_at.as_deref(),
            &capture_options,
        )
        .map_err(capability_report)?;

        let png_bytes = fs_err::read(&scratch.0).into_diagnostic()?;
        let backend =
            copy_png_to_clipboard(&png_bytes).map_err(|message| return miette::miette!(message))?;

        if let Some(out_path) = &out {
            let written = write_image_output(out_path, &png_bytes, capture_options.overwrite)
                .map_err(capability_report)?;
            outcome.output = ExactPath(out_path.clone());
            outcome.byte_count = written;
        }

        (outcome, Some(backend))
    } else {
        let out_path = out
            .as_ref()
            .ok_or_else(|| return miette::miette!("compare requires --out or --clipboard"))?;

        let outcome = ArtifactService::compare_with_options(
            &binary,
            &before,
            &after,
            out_path,
            &settings,
            a_at.as_deref(),
            b_at.as_deref(),
            &capture_options,
        )
        .map_err(capability_report)?;

        let backend = if clipboard {
            let png_bytes = fs_err::read(out_path).into_diagnostic()?;
            Some(
                copy_png_to_clipboard(&png_bytes)
                    .map_err(|message| return miette::miette!(message))?,
            )
        } else {
            None
        };
        (outcome, backend)
    };

    let mut payload = serde_json::json!({
        "kind": "compare",
        "renderer": outcome.renderer,
        "input_kind": outcome.input_kind,
        "output": out.as_ref().map(|_| return &outcome.output),
        "byte_count": outcome.byte_count,
        "layout": outcome.layout,
        "crop": outcome.crop,
        "settings": outcome.settings,
    });

    if let Some(backend) = clipboard_backend
        && let Some(object) = payload.as_object_mut()
    {
        object.insert("clipboard".to_owned(), serde_json::json!(backend));
    }

    return write_json_line(response, &payload);
}
