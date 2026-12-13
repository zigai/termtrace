use crate::cli::{
    frame::clipboard::copy_png_to_clipboard,
    output::{path_value, write_json_line, ResponseWriter},
    session_helpers::attach_session,
    tooling::{capability_report, require_cli_capability},
};
use miette::{IntoDiagnostic as _, Result};
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    flag, low_level,
};
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use termtrace_engine::observation::{semantic_state_for_prefix, semantic_state_for_session};
use termtrace_model::{
    artifact::{frame::FrameSettings, visual::CaptureOutcome},
    execution::{
        event_log::CanonicalBoundary, session::CaptureTarget, visual_profile::DEFAULT_PROFILE_DPI,
    },
    protocol::capability::NATIVE_SCREENSHOT_CAPABILITY,
    terminal::observation::StatePoint,
};
use termtrace_render::{frame_png, mask_native_cursor_png, FrameGrid, FrameRequest};
use termtrace_sdk::{defaults::NATIVE_REPLAY_TIMEOUT, session::SessionStatus, Session};
use termtrace_service::artifacts::{frame_grid_for_native_capture, write_image_output};
use uuid::Uuid;

#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent CLI screenshot options"
)]
pub(super) struct NativeScreenshotOptions {
    pub(super) out: Option<PathBuf>,
    pub(super) direct_file: bool,
    pub(super) sidecar: bool,
    pub(super) overwrite: bool,
    pub(super) viewport: Option<CaptureTarget>,
    pub(super) scale: Option<u16>,
    pub(super) hide_cursor: bool,
    pub(super) frame_settings: Option<FrameSettings>,
    pub(super) clipboard: bool,
}

struct CancellationSignals(Vec<signal_hook::SigId>);

impl Drop for CancellationSignals {
    fn drop(&mut self) {
        for signal in self.0.drain(..) {
            low_level::unregister(signal);
        }
    }
}

struct ScratchDir(PathBuf);

impl Drop for ScratchDir {
    fn drop(&mut self) {
        drop(fs_err::remove_dir_all(&self.0));
    }
}

pub(super) fn sidecar_path_for(output: &Path) -> PathBuf {
    let mut name = OsString::from(output.as_os_str());
    name.push(".termtrace");
    return PathBuf::from(name);
}

pub(super) fn run(
    response: &mut ResponseWriter,
    session: &Path,
    points: &[StatePoint],
    options: NativeScreenshotOptions,
) -> Result<ExitCode> {
    let dpi_override = options
        .scale
        .map(|scale| return DEFAULT_PROFILE_DPI.saturating_mul(u32::from(scale)));

    let cancelled = Arc::new(AtomicBool::new(false));
    let mut signals = CancellationSignals(Vec::new());
    for signal in [SIGINT, SIGTERM] {
        signals
            .0
            .push(flag::register(signal, Arc::clone(&cancelled)).into_diagnostic()?);
    }

    let attached = attach_session(session)?;
    let timeout = NATIVE_REPLAY_TIMEOUT;
    let live_boundary = match attached.status().into_diagnostic()? {
        SessionStatus::Completed { .. } => None,
        SessionStatus::Live { boundaries, .. } => {
            if points != [StatePoint::LatestPresented] {
                return Err(miette::miette!(
                    "live native capture currently requires the latest presented state"
                ));
            }

            Some(boundaries.durable)
        }
    };

    if options.direct_file {
        return run_direct(
            response,
            session,
            &attached,
            points,
            live_boundary,
            dpi_override,
            cancelled,
            timeout,
            options,
        );
    }

    let destination = options
        .out
        .as_deref()
        .ok_or_else(|| return miette::miette!("screenshot requires --out or --clipboard"))?;

    if options.sidecar {
        return Err(miette::miette!(
            "--sidecar applies only when --out is a direct image path (.png, .svg, .webp)"
        ));
    }

    if options.hide_cursor || options.frame_settings.is_some() || options.clipboard {
        return Err(miette::miette!(
            "--hide-cursor, --frame-settings, and --clipboard require a direct image file path (such as -o screen.png) or --clipboard"
        ));
    }

    if destination.exists() {
        if options.overwrite {
            fs_err::remove_dir_all(destination).into_diagnostic()?;
        } else {
            return Err(miette::miette!(
                "screenshot destination already exists: {}; pass --overwrite to replace it",
                destination.display()
            ));
        }
    }

    if let (None, [point]) = (&live_boundary, points) {
        let capture = attached
            .native()
            .screenshot_with_dpi(
                point,
                destination,
                options.viewport,
                dpi_override,
                Arc::clone(&cancelled),
                timeout,
            )
            .map_err(|error| {
                if cancelled.load(Ordering::SeqCst) {
                    return miette::miette!(
                        "the `{NATIVE_SCREENSHOT_CAPABILITY}` capture was cancelled"
                    );
                }
                return capability_report(error);
            })?;

        return write_single(response, &capture, destination);
    }

    require_cli_capability(NATIVE_SCREENSHOT_CAPABILITY, &cancelled)?;
    let mut worker = attached
        .native()
        .replay_worker_with_dpi(options.viewport, dpi_override, cancelled, timeout)
        .into_diagnostic()?;

    if points.len() > 1 {
        let captures = worker
            .capture_batch(points, destination)
            .into_diagnostic()?;
        worker.close();

        return write_json_line(
            response,
            &serde_json::json!({
                "kind": "native_screenshot_batch", "truth_layer": "native", "directory": path_value(destination),
                "manifest": path_value(&destination.join("batch-manifest.json")),
                "images": captures.iter().map(|capture| return path_value(&capture.screenshot)).collect::<Vec<_>>(),
                "presentation_evidence": "post_endpoint_stable_capture",
            }),
        );
    }

    let boundary = live_boundary.ok_or_else(|| miette::miette!("missing screenshot selection"))?;
    let capture = worker
        .capture_latest_prefix(&boundary, destination)
        .into_diagnostic()?;
    worker.close();

    return write_single(response, &capture, destination);
}

#[expect(
    clippy::too_many_arguments,
    reason = "direct native capture orchestrates session, state point, live boundary, cancellation, and output options"
)]
fn run_direct(
    response: &mut ResponseWriter,
    session: &Path,
    attached: &Session,
    points: &[StatePoint],
    live_boundary: Option<CanonicalBoundary>,
    dpi_override: Option<u32>,
    cancelled: Arc<AtomicBool>,
    timeout: Duration,
    options: NativeScreenshotOptions,
) -> Result<ExitCode> {
    if points.len() > 1 {
        return Err(miette::miette!(
            "multi-state screenshot batches require a directory path for --out, not a single image file"
        ));
    }

    if let Some(out) = &options.out {
        if !options.overwrite && out.exists() {
            return Err(miette::miette!(
                "output already exists: {}; pass --overwrite to replace it",
                out.display()
            ));
        }

        if options.sidecar {
            let sidecar = sidecar_path_for(out);
            if sidecar.exists() {
                if options.overwrite {
                    fs_err::remove_dir_all(&sidecar).into_diagnostic()?;
                } else {
                    return Err(miette::miette!(
                        "sidecar directory already exists: {}; pass --overwrite to replace it",
                        sidecar.display()
                    ));
                }
            }
        }
    }

    let (capture_dir, _scratch_guard) = match (&options.out, options.sidecar) {
        (Some(out), true) => (sidecar_path_for(out), None),
        (Some(out), false) => {
            let parent = out
                .parent()
                .filter(|parent| return !parent.as_os_str().is_empty())
                .unwrap_or_else(|| return Path::new("."));

            fs_err::create_dir_all(parent).into_diagnostic()?;
            let dir = parent.join(format!(".termtrace-shot-{}", Uuid::now_v7()));
            (dir.clone(), Some(ScratchDir(dir)))
        }
        (None, _) => {
            let cache = env::var_os("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .filter(|path| return path.is_absolute())
                .or_else(|| {
                    return env::var_os("HOME")
                        .map(PathBuf::from)
                        .filter(|path| return path.is_absolute())
                        .map(|home| return home.join(".cache"));
                })
                .map_or_else(
                    || return PathBuf::from("."),
                    |dir| return dir.join("termtrace"),
                );

            fs_err::create_dir_all(&cache).into_diagnostic()?;
            let dir = cache.join(format!(".termtrace-shot-{}", Uuid::now_v7()));
            (dir.clone(), Some(ScratchDir(dir)))
        }
    };

    let point = points
        .first()
        .ok_or_else(|| return miette::miette!("missing screenshot point"))?;

    let capture = match &live_boundary {
        None => attached
            .native()
            .screenshot_with_dpi(
                point,
                &capture_dir,
                options.viewport,
                dpi_override,
                Arc::clone(&cancelled),
                timeout,
            )
            .map_err(|error| {
                if cancelled.load(Ordering::SeqCst) {
                    return miette::miette!(
                        "the `{NATIVE_SCREENSHOT_CAPABILITY}` capture was cancelled"
                    );
                }
                return capability_report(error);
            })?,
        Some(boundary) => attached
            .native()
            .screenshot_live_with_dpi(
                boundary,
                &capture_dir,
                options.viewport,
                dpi_override,
                Arc::clone(&cancelled),
                timeout,
            )
            .map_err(|error| {
                if cancelled.load(Ordering::SeqCst) {
                    return miette::miette!(
                        "the `{NATIVE_SCREENSHOT_CAPABILITY}` capture was cancelled"
                    );
                }
                return capability_report(error);
            })?,
    };

    let mut png = fs_err::read(&capture.screenshot).into_diagnostic()?;

    if options.hide_cursor || options.frame_settings.is_some() {
        let state = match &live_boundary {
            None => semantic_state_for_session(session, point, false).into_diagnostic()?,
            Some(boundary) => {
                semantic_state_for_prefix(session, boundary, &cancelled).into_diagnostic()?
            }
        };
        let (geometry, dpi) =
            frame_grid_for_native_capture(session, &capture.directory, &state, &png, dpi_override)
                .into_diagnostic()?;

        let grid = FrameGrid {
            state: &state,
            geometry,
        };

        if let Some(mut settings) = options.frame_settings {
            if options.hide_cursor {
                settings.hide_cursor = true;
            }

            if settings.dpi.is_none() {
                settings.dpi = Some(dpi);
            }

            if settings.auto_title && settings.title.is_none() {
                let title = String::from_utf8_lossy(state.metadata.title.as_bytes())
                    .trim()
                    .to_owned();

                if !title.is_empty() {
                    settings.title = Some(title);
                }
            }

            png = frame_png(FrameRequest {
                capture_png: &png,
                settings: &settings,
                grid: Some(grid),
            })
            .into_diagnostic()?;
        } else {
            png = mask_native_cursor_png(&png, grid).into_diagnostic()?;
        }
    }

    let clipboard_backend = if options.clipboard {
        Some(copy_png_to_clipboard(&png).map_err(|message| return miette::miette!(message))?)
    } else {
        None
    };

    let byte_count = if let Some(out) = &options.out {
        write_image_output(out, &png, options.overwrite).into_diagnostic()?
    } else {
        png.len() as u64
    };

    let mut payload = serde_json::json!({
        "kind": "native_screenshot",
        "truth_layer": "native",
        "image": options.out.as_deref().map(path_value),
        "byte_count": byte_count,
        "presentation_evidence": "post_endpoint_stable_capture",
    });

    if options.sidecar
        && let Some(out) = &options.out
        && let Some(object) = payload.as_object_mut()
    {
        let sidecar = sidecar_path_for(out);
        object.insert(
            "sidecar".to_owned(),
            serde_json::json!(path_value(&sidecar)),
        );
        object.insert(
            "manifest".to_owned(),
            serde_json::json!(path_value(&sidecar.join("manifest.json"))),
        );
    }

    if let Some(backend) = clipboard_backend
        && let Some(object) = payload.as_object_mut()
    {
        object.insert("clipboard".to_owned(), serde_json::json!(backend));
    }

    return write_json_line(response, &payload);
}

fn write_single(
    response: &mut ResponseWriter,
    capture: &CaptureOutcome,
    destination: &Path,
) -> Result<ExitCode> {
    return write_json_line(
        response,
        &serde_json::json!({
            "kind": "native_screenshot", "truth_layer": "native", "directory": path_value(&capture.directory),
            "image": path_value(&capture.screenshot), "manifest": path_value(&destination.join("manifest.json")),
            "endpoint": path_value(&destination.join("replay-endpoint.json")),
            "presentation_evidence": "post_endpoint_stable_capture",
        }),
    );
}
