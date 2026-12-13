pub(super) mod args;
pub(super) mod clipboard;
pub(super) mod config;

use crate::cli::{
    frame::{args::FrameArgs, clipboard::copy_png_to_clipboard},
    output::{write_json_line, write_progress, ResponseWriter},
    session_helpers::resolve_png_or_session,
    tooling::capability_report,
};
use miette::{IntoDiagnostic as _, Result};
use std::{
    env,
    path::{Path, PathBuf},
    process::ExitCode,
};
use termtrace_model::value::ExactPath;
use termtrace_service::artifacts::{write_image_output, ArtifactService};
use uuid::Uuid;

pub(super) struct TempFile(pub(super) PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        drop(fs_err::remove_file(&self.0));
    }
}

pub(super) fn clipboard_scratch_png(out: Option<&Path>) -> Result<PathBuf> {
    let dir = out
        .and_then(|path| return path.parent())
        .filter(|parent| return !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| {
            return env::var_os("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .filter(|path| return path.is_absolute())
                .or_else(|| {
                    return env::var_os("HOME")
                        .map(PathBuf::from)
                        .filter(|path| return path.is_absolute())
                        .map(|home| return home.join(".cache"));
                })
                .map(|cache| return cache.join("termtrace"));
        })
        .unwrap_or_else(|| return PathBuf::from("."));

    fs_err::create_dir_all(&dir).into_diagnostic()?;
    return Ok(dir.join(format!(".termtrace-clipboard-{}.png", Uuid::now_v7())));
}

pub(super) fn run(response: &mut ResponseWriter, arguments: FrameArgs) -> Result<ExitCode> {
    let video = arguments
        .video_options()
        .map_err(|message| return miette::miette!(message))?;

    let input = resolve_png_or_session(arguments.input.clone())?;
    let out = arguments.out.clone();
    let at = arguments.at.clone();
    let clipboard = arguments.style.clipboard;
    let capture_options = arguments.style.capture_options();
    let settings = arguments
        .into_settings()
        .map_err(|message| return miette::miette!(message))?;

    let binary = env::current_exe().into_diagnostic()?;

    if let Some(options) = video {
        let out = out.ok_or_else(|| return miette::miette!("video output requires --out"))?;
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

    let is_webp = out
        .as_deref()
        .and_then(|path| return path.extension())
        .is_some_and(|ext| return ext.eq_ignore_ascii_case("webp"));
    let (outcome, clipboard_backend) = if clipboard && (out.is_none() || is_webp) {
        let scratch = TempFile(clipboard_scratch_png(out.as_deref())?);
        let mut outcome = ArtifactService::frame_with_options(
            &binary,
            &input,
            &scratch.0,
            &settings,
            at.as_deref(),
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
            .ok_or_else(|| return miette::miette!("frame requires --out or --clipboard"))?;

        let outcome = ArtifactService::frame_with_options(
            &binary,
            &input,
            out_path,
            &settings,
            at.as_deref(),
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
        "kind": "frame",
        "renderer": outcome.renderer,
        "input_kind": outcome.input_kind,
        "at": outcome.at,
        "output": out.as_ref().map(|_| return &outcome.output),
        "byte_count": outcome.byte_count,
        "settings": outcome.settings,
    });

    if let Some(backend) = clipboard_backend
        && let Some(object) = payload.as_object_mut()
    {
        object.insert("clipboard".to_owned(), serde_json::json!(backend));
    }

    return write_json_line(response, &payload);
}
