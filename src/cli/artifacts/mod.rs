use crate::cli::output::path_value;
use crate::cli::output::ResponseWriter;
use termtrace_model::execution::layout::SessionLayout;

pub(super) mod args;
mod native_screenshot;

use crate::cli::{
    analysis::args::ShowRenderer,
    artifacts::args::{
        BundleArgs, BundleProfileArg, BundleVerifyArgs, CaptureArgs, ExportArgs, ImportArgs,
        SaveArgs, ScreenshotArgs, ScreenshotFormat, VideoFacadeArgs,
    },
    frame::clipboard::copy_png_to_clipboard,
    output::{write_json_line, write_progress, write_stdout},
    session_helpers::{
        attach_session, resolve_cli_range, resolve_session, resolve_session_path,
        resolve_state_point, write_session_lifecycle,
    },
    tooling::{capability_report, require_cli_capability},
};
use args::ArtifactSubcommand;
use miette::{IntoDiagnostic as _, Result};
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    flag,
};
use std::{
    env,
    io::{self, Read as _},
    path::Path,
    process::{Command as ProcessCommand, ExitCode, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use termtrace_engine::{
    observation::{semantic_state_for_prefix, semantic_state_for_session},
    Error,
};
use termtrace_evidence::{
    artifact::write_secure,
    event_log::EventLogCursor,
    session::{read_manifest, validate_completed_session},
};
use termtrace_export::{
    archive::{create as create_bundle_archive, verify as verify_bundle_archive},
    asciicast::{export as export_asciicast, export_to_writer as export_asciicast_to_writer},
    bug_report::create as create_bug_report,
    bundle::{create as create_bundle, plan as plan_bundle, verify_profile},
};
use termtrace_media::native_capture::{
    capture, check_video_source, native_capture_target, CaptureKind, CaptureOptions,
};
use termtrace_media::presentation::PreviewOptions;
use termtrace_media::save::{save, save_screenshot_batch};
use termtrace_model::{
    artifact::bundle::BundleVerificationPolicy, artifact::save::SaveFormat,
    artifact::sdk::DecimalU64, execution::event::Event, execution::session::CaptureTarget,
    execution::session::SessionPhase, execution::visual_profile::DEFAULT_PROFILE_DPI,
    protocol::capability::NATIVE_VIDEO_CAPABILITY, terminal::observation::StatePoint,
    terminal::replay::StateSelection,
};
use termtrace_render::{
    frame_png, render_png_with_options, render_svg_with_options, FrameGrid, FrameGridGeometry,
    FrameRequest, SemanticRenderOptions, SEMANTIC_CELL_HEIGHT, SEMANTIC_CELL_WIDTH,
};
use termtrace_sdk::session::SessionStatus;
use termtrace_service::{
    artifacts::{
        source_name, write_image_output, ArtifactService, EditSource, VideoMode, VideoOutcome,
        VideoRender, VideoRenderer, VideoRequest,
    },
    system::SystemService,
};

pub(super) fn run_export_asciicast(
    response: &mut ResponseWriter,
    arguments: ExportArgs,
) -> Result<ExitCode> {
    let session = resolve_session_path(arguments.session)?;
    let output = arguments.out;

    if output == Path::new("-") {
        let mut buffer = Vec::new();
        export_asciicast_to_writer(session, &mut buffer, "<stdout>").into_diagnostic()?;

        return write_stdout(response, buffer);
    }

    export_asciicast(session, &output).into_diagnostic()?;

    return write_json_line(
        response,
        &serde_json::json!({
            "kind": "asciicast",
            "output": path_value(&output),
        }),
    );
}

pub(super) fn run_import(response: &mut ResponseWriter, arguments: ImportArgs) -> Result<ExitCode> {
    let bytes = if arguments.input == Path::new("-") {
        let mut bytes: Vec<u8> = Vec::new();
        io::stdin().read_to_end(&mut bytes).into_diagnostic()?;
        bytes
    } else {
        fs_err::read(&arguments.input).into_diagnostic()?
    };

    if bytes.is_empty() {
        return Err(miette::miette!("ANSI import input must not be empty"));
    }

    if arguments.out.exists() {
        return Err(Error::ArtifactExists {
            path: arguments.out,
        })
        .into_diagnostic();
    }

    let parent = arguments
        .out
        .parent()
        .ok_or_else(|| miette::miette!("ANSI import destination has no parent"))?;

    fs_err::create_dir_all(parent).into_diagnostic()?;
    let input = parent.join(format!(".ansi-import-{}.tmp", uuid::Uuid::now_v7()));
    write_secure(&input, &bytes).into_diagnostic()?;
    let hash = blake3::hash(&bytes).to_hex().to_string();

    let process = ProcessCommand::new(env::current_exe().into_diagnostic()?)
        .env_remove("TERMTRACE_RESPONSE")
        .args(["record", "--no-input", "--out"])
        .arg(&arguments.out)
        .args([
            "--cols",
            &arguments.cols.to_string(),
            "--rows",
            &arguments.rows.to_string(),
        ])
        .args(["--import-source-kind", "ansi_stream"])
        .args(["--import-source-byte-count", &bytes.len().to_string()])
        .args(["--import-source-blake3", &hash])
        .arg("--import-source")
        .arg(arguments.input.as_os_str())
        .args([
            "--",
            "/bin/sh",
            "-c",
            "stty raw -echo < /dev/tty; exec /bin/cat -- \"$1\"",
            "termtrace-ansi-import",
        ])
        .arg(&input)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();

    let cleanup = fs_err::remove_file(&input);
    let process = process.into_diagnostic()?;

    cleanup.into_diagnostic()?;

    if !process.status.success() {
        return Err(miette::miette!(
            "ANSI import recorder failed with {}: {}",
            process.status,
            String::from_utf8_lossy(&process.stderr)
        ));
    }

    validate_completed_session(&arguments.out).into_diagnostic()?;

    let mut cursor =
        EventLogCursor::open(SessionLayout::new(&arguments.out).event_log()).into_diagnostic()?;

    let mut offset = 0_usize;
    while let Some(record) = cursor.next_record().into_diagnostic()? {
        if let Event::Output { data } = record.event {
            let end = offset.saturating_add(data.as_bytes().len());
            if bytes.get(offset..end) != Some(data.as_bytes()) {
                return Err(miette::miette!(
                    "ANSI import canonical output does not match the exact source bytes"
                ));
            }

            offset = end;
        }
    }

    if offset != bytes.len() {
        return Err(miette::miette!(
            "ANSI import canonical output does not match the exact source bytes"
        ));
    }

    let manifest = read_manifest(&arguments.out).into_diagnostic()?;
    if manifest
        .import_provenance
        .as_ref()
        .is_none_or(|provenance| {
            return provenance.source_kind != "ansi_stream"
                || provenance.byte_count != u64::try_from(bytes.len()).unwrap_or(u64::MAX)
                || provenance.blake3 != hash;
        })
    {
        return Err(miette::miette!(
            "ANSI import session did not bind its source provenance"
        ));
    }
    return write_json_line(
        response,
        &serde_json::json!({
            "kind": "ansi_import",
            "session": path_value(&arguments.out),
            "byte_count": bytes.len(),
            "blake3": hash,
        }),
    );
}

pub(super) fn run_video_facade(
    response: &mut ResponseWriter,
    arguments: VideoFacadeArgs,
) -> Result<ExitCode> {
    if let Some(fps) = arguments.fps {
        let extension = arguments
            .out
            .as_ref()
            .and_then(|p| return p.extension())
            .and_then(|e| return e.to_str());

        if extension == Some("gif") && fps > 100 {
            return Err(miette::miette!("GIF FPS must be in 1..=100"));
        }

        if !matches!(extension, Some("gif" | "webm")) && !matches!(fps, 24 | 30 | 60) {
            return Err(miette::miette!("video FPS must be 24, 30, or 60"));
        }
    }

    let resolved = resolve_session(arguments.session.clone())?;
    if resolved.phase != SessionPhase::Completed {
        return write_session_lifecycle(response, &resolved, "video", ExitCode::FAILURE);
    }

    let mode = match (arguments.out, arguments.preview_out) {
        (Some(out), _) => VideoMode::Render { out },
        (None, Some(directory)) => VideoMode::Preview {
            directory,
            options: PreviewOptions {
                columns: arguments.columns,
                tile_width: arguments.tile_width,
                max_frames: arguments.max_frames,
                change_only: arguments.change_only,
                preview_width: arguments.preview_width,
            },
        },
        (None, None) => VideoMode::Plan,
    };

    let request = VideoRequest {
        edit: arguments.edit.map(|path| return EditSource::File { path }),
        preset: arguments.preset.into(),
        fps: arguments.fps,
        renderer: arguments.renderer.into(),
        semantic_raster_profile: arguments.semantic_raster_profile.map(Into::into),
        resolution: arguments.resolution,
        scale: arguments.scale,
        start_marker: arguments.start_marker,
        end_marker: arguments.end_marker,
        trim_idle: arguments.trim_idle,
        hold_start: arguments.hold_start,
        hold_end: arguments.hold_end,
        cursor_style: arguments.cursor_style.into(),
        gif_loop: arguments.gif_loop.map(Into::into),
        frame: arguments.frame_settings,
        sidecar: arguments.sidecar,
        overwrite: arguments.overwrite,
        ..VideoRequest::new(resolved.path, mode)
    };

    return render_video(response, &request);
}

/// Run a video request and write its outcome.
pub(super) fn render_video(
    response: &mut ResponseWriter,
    request: &VideoRequest,
) -> Result<ExitCode> {
    let helper = env::current_exe().into_diagnostic()?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let idle = Arc::new(AtomicBool::new(true));

    // Only capability probes can be cancelled; signals elsewhere terminate as unhandled.
    for signal in [SIGINT, SIGTERM] {
        flag::register_conditional_default(signal, Arc::clone(&idle)).into_diagnostic()?;
        flag::register(signal, Arc::clone(&cancelled)).into_diagnostic()?;
    }

    let mut require = |id: &str| {
        idle.store(false, Ordering::SeqCst);
        let result = SystemService::require(id, &cancelled);
        idle.store(true, Ordering::SeqCst);

        return result;
    };
    let outcome = ArtifactService::video(request, &helper, &mut require, &mut |message| {
        return write_progress(response, message);
    })
    .map_err(|error| {
        if cancelled.load(Ordering::SeqCst) {
            return miette::miette!("video was cancelled");
        }
        return capability_report(error);
    })?;

    return match outcome {
        VideoOutcome::Planned(plan) => write_json_line(response, &plan),
        VideoOutcome::Previewed(preview) => write_json_line(
            response,
            &serde_json::json!({
                "kind": "presentation_preview",
                "directory": path_value(&preview.directory),
                "contact_sheet": path_value(&preview.contact_sheet),
                "video": path_value(&preview.video),
                "edit_plan_hash": preview.plan.edit_plan_hash,
                "source": source_name(&preview.plan.source),
            }),
        ),
        VideoOutcome::Rendered(render) => write_render(response, request, &render),
    };
}

fn write_render(
    response: &mut ResponseWriter,
    request: &VideoRequest,
    render: &VideoRender,
) -> Result<ExitCode> {
    let VideoRender {
        plan,
        output,
        sidecar,
        artifact,
    } = render;

    return match artifact {
        Some(artifact) => write_json_line(
            response,
            &serde_json::json!({
                "kind": "video",
                "output": path_value(output),
                "artifact": artifact,
                "fps": plan.fps,
                "width": plan.output_width,
                "height": plan.output_height,
                "frame_count": DecimalU64(plan.output_frame_count),
                "edit_plan_hash": plan.edit_plan_hash,
            }),
        ),
        None => write_json_line(
            response,
            &serde_json::json!({
                "kind": "video",
                "output": path_value(output),
                "manifest": sidecar
                    .as_deref()
                    .map(|sidecar| return path_value(&sidecar.join("manifest.json"))),
                "artifact_directory": sidecar.as_deref().map(path_value),
                "renderer": source_name(&plan.source),
                "source_kind": match request.renderer {
                    VideoRenderer::Semantic => "semantic_rendering",
                    VideoRenderer::OriginalExecution => "original_execution",
                    _ => "native_replay",
                },
                "fps": plan.fps,
                "width": plan.output_width,
                "height": plan.output_height,
                "frame_count": plan.output_frame_count,
                "edit_plan_hash": plan.edit_plan_hash,
            }),
        ),
    };
}

pub(super) fn run_capture(
    response: &mut ResponseWriter,
    arguments: CaptureArgs,
) -> Result<ExitCode> {
    let session = resolve_session_path(arguments.session)?;
    let (start_monotonic_ns, end_monotonic_ns) = resolve_cli_range(&session, &arguments.range)?;
    let state_selection = if arguments.presented_only {
        StateSelection::Presented
    } else {
        StateSelection::All
    };

    check_video_source(
        &session,
        start_monotonic_ns,
        end_monotonic_ns,
        state_selection,
    )
    .into_diagnostic()?;

    let cancelled = Arc::new(AtomicBool::new(false));
    let probed = Arc::new(AtomicBool::new(false));

    for signal in [SIGINT, SIGTERM] {
        flag::register_conditional_default(signal, Arc::clone(&probed)).into_diagnostic()?;
        flag::register(signal, Arc::clone(&cancelled)).into_diagnostic()?;
    }

    require_cli_capability(NATIVE_VIDEO_CAPABILITY, &cancelled)?;

    // The capture itself has no cancellation, so later signals terminate as they did unhandled.
    probed.store(true, Ordering::SeqCst);

    let viewport = match (arguments.width, arguments.height) {
        (Some(width), Some(height)) => Some(CaptureTarget::new(width, height)),
        (None, None) => None,
        _ => {
            return Err(miette::miette!(
                "--width and --height must be supplied together"
            ));
        }
    };

    let helper = env::current_exe().into_diagnostic()?;
    let (target, geometry_solver) =
        native_capture_target(&helper, &session, viewport).into_diagnostic()?;

    let outcome = capture(
        &helper,
        &CaptureOptions {
            session_directory: session,
            width: target.width,
            height: target.height,
            padding: target.padding,
            fps: arguments.fps,
            start_monotonic_ns,
            end_monotonic_ns,
            state_selection,
            geometry_solver,
            kind: CaptureKind::Video,
            destination: None,
            scale: None,
            dpi: None,
        },
    )
    .into_diagnostic()?;

    return write_json_line(
        response,
        &serde_json::json!({
            "directory": path_value(&outcome.directory),
            "video": outcome.video.as_deref().map(path_value),
            "screenshot": path_value(&outcome.screenshot),
        }),
    );
}

pub(super) fn run_save(response: &mut ResponseWriter, arguments: SaveArgs) -> Result<ExitCode> {
    let session = resolve_session_path(arguments.session)?;
    let point = resolve_state_point(
        arguments.state,
        arguments.state_hash,
        arguments.event_seq,
        arguments.at,
        arguments.at_marker,
        Some(StatePoint::LatestPresented),
        "save",
    )?;

    let formats = arguments
        .format
        .into_iter()
        .map(SaveFormat::from)
        .collect::<Vec<_>>();

    let outcome = save(
        &session,
        &arguments.out,
        point,
        &formats,
        arguments.include_hidden,
        None,
    )
    .into_diagnostic()?;

    return write_json_line(
        response,
        &serde_json::json!({
            "directory": path_value(&outcome.directory),
            "state_id": outcome.manifest.state_id,
            "state_hash": outcome.manifest.state_hash,
            "files": outcome.manifest.files,
            "manifest": path_value(&outcome.directory.join("save-manifest.json")),
        }),
    );
}

fn is_direct_image_path(path: &Path) -> bool {
    return path.extension().is_some_and(|extension| {
        return extension.eq_ignore_ascii_case("png")
            || extension.eq_ignore_ascii_case("svg")
            || extension.eq_ignore_ascii_case("webp");
    });
}

pub(super) fn run_screenshot(
    response: &mut ResponseWriter,
    arguments: ScreenshotArgs,
) -> Result<ExitCode> {
    if let Some(out) = &arguments.out
        && let Some(parent) = out
            .parent()
            .filter(|parent| return !parent.as_os_str().is_empty())
    {
        fs_err::create_dir_all(parent).into_diagnostic()?;
    }

    let direct_file = arguments.out.as_deref().is_none_or(is_direct_image_path);
    let out_ext_is_svg = arguments
        .out
        .as_deref()
        .and_then(Path::extension)
        .is_some_and(|ext| return ext.eq_ignore_ascii_case("svg"));
    let out_ext_is_raster = arguments
        .out
        .as_deref()
        .and_then(Path::extension)
        .is_some_and(|ext| {
            return ext.eq_ignore_ascii_case("png") || ext.eq_ignore_ascii_case("webp");
        });

    let effective_format = match (arguments.format, out_ext_is_svg, out_ext_is_raster) {
        (Some(ScreenshotFormat::Svg), false, true) => {
            return Err(miette::miette!(
                "--format svg conflicts with raster output extension `{}`",
                arguments
                    .out
                    .as_deref()
                    .map_or_else(String::new, |path| return path.display().to_string())
            ));
        }
        (Some(ScreenshotFormat::Png), true, false) => {
            return Err(miette::miette!(
                "--format png conflicts with `.svg` output extension"
            ));
        }
        (Some(explicit), _, _) => explicit,
        (None, true, _) => ScreenshotFormat::Svg,
        (None, false, _) => ScreenshotFormat::Png,
    };

    let resolved = resolve_session(arguments.session)?;
    let session = resolved.path;
    let renderer = arguments.renderer.unwrap_or(match resolved.phase {
        SessionPhase::Live => ShowRenderer::Native,
        _ => ShowRenderer::Semantic,
    });

    let mut points = Vec::new();
    points.extend(
        arguments
            .state
            .into_iter()
            .map(|state_id| return StatePoint::StateId { state_id }),
    );
    points.extend(
        arguments
            .state_hash
            .into_iter()
            .map(|state_hash| return StatePoint::StateHash { state_hash }),
    );
    points.extend(
        arguments
            .event_seq
            .into_iter()
            .map(|event_seq| return StatePoint::EventSeq { event_seq }),
    );
    points.extend(
        arguments
            .at
            .into_iter()
            .map(|monotonic_ns| return StatePoint::MonotonicNs { monotonic_ns }),
    );
    points.extend(
        arguments
            .at_marker
            .into_iter()
            .map(|label| return StatePoint::Marker { label }),
    );

    if points.is_empty() {
        points.push(StatePoint::LatestPresented);
    }

    if renderer == ShowRenderer::Native {
        if effective_format != ScreenshotFormat::Png {
            return Err(miette::miette!(
                "native screenshots are PNG/WebP; semantic SVG fallback is disabled"
            ));
        }

        if arguments.include_hidden {
            return Err(miette::miette!(
                "native screenshots cannot render hidden synchronized-output states"
            ));
        }

        if arguments.padding.is_some() {
            return Err(miette::miette!(
                "--padding applies to semantic screenshots; use --frame-settings with inner_padding_points for native captures"
            ));
        }

        if arguments.system_fonts {
            return Err(miette::miette!(
                "--system-fonts applies only to --renderer semantic"
            ));
        }
        return native_screenshot::run(
            response,
            &session,
            &points,
            native_screenshot::NativeScreenshotOptions {
                out: arguments.out,
                direct_file,
                sidecar: arguments.sidecar,
                overwrite: arguments.overwrite,
                viewport: arguments.viewport,
                scale: arguments.scale,
                hide_cursor: arguments.hide_cursor,
                frame_settings: arguments.frame_settings,
                clipboard: arguments.clipboard,
            },
        );
    }

    if arguments.viewport.is_some() || arguments.strict {
        return Err(miette::miette!(
            "native viewport options require --renderer native"
        ));
    }

    let format = match effective_format {
        ScreenshotFormat::Svg => SaveFormat::Svg,
        ScreenshotFormat::Png => SaveFormat::Png,
    };

    let filename = match effective_format {
        ScreenshotFormat::Svg => "screen.svg",
        ScreenshotFormat::Png => "screen.png",
    };

    if direct_file {
        if points.len() > 1 {
            return Err(miette::miette!(
                "multi-state screenshot batches require a directory path for --out, not a single image file"
            ));
        }

        let point = points
            .into_iter()
            .next()
            .ok_or_else(|| return miette::miette!("missing screenshot point"))?;

        if let Some(out) = &arguments.out {
            if !arguments.overwrite && out.exists() {
                return Err(miette::miette!(
                    "output already exists: {}; pass --overwrite to replace it",
                    out.display()
                ));
            }

            if arguments.sidecar {
                let sidecar = native_screenshot::sidecar_path_for(out);
                if sidecar.exists() {
                    if arguments.overwrite {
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

        let state = if resolved.phase == SessionPhase::Live {
            if point != StatePoint::LatestPresented {
                return Err(miette::miette!(
                    "live semantic screenshots currently require the latest presented state"
                ));
            }

            if arguments.sidecar {
                return Err(miette::miette!(
                    "--sidecar requires a completed session for semantic screenshots"
                ));
            }

            let attached = attach_session(&session)?;
            let SessionStatus::Live { boundaries, .. } = attached.status().into_diagnostic()?
            else {
                return Err(miette::miette!("session is no longer live"));
            };
            semantic_state_for_prefix(&session, &boundaries.durable, &AtomicBool::new(false))
                .into_diagnostic()?
        } else {
            semantic_state_for_session(&session, &point, arguments.include_hidden)
                .into_diagnostic()?
        };

        if arguments.sidecar
            && let Some(out) = &arguments.out
        {
            let sidecar = native_screenshot::sidecar_path_for(out);
            save(
                &session,
                &sidecar,
                point,
                &[format],
                arguments.include_hidden,
                None,
            )
            .into_diagnostic()?;
        }

        if effective_format == ScreenshotFormat::Svg {
            if arguments.scale.is_some() {
                return Err(miette::miette!(
                    "--scale applies only to raster screenshots, not SVG"
                ));
            }

            if arguments.system_fonts {
                return Err(miette::miette!(
                    "--system-fonts applies only to raster PNG/WebP screenshots, not SVG"
                ));
            }

            if arguments.frame_settings.is_some() {
                return Err(miette::miette!(
                    "--frame-settings applies only to raster PNG/WebP screenshots, not SVG"
                ));
            }

            if arguments.clipboard {
                return Err(miette::miette!(
                    "--clipboard copies PNG images and does not support SVG output"
                ));
            }

            let out = arguments
                .out
                .as_ref()
                .ok_or_else(|| return miette::miette!("SVG screenshot requires --out"))?;

            let svg = render_svg_with_options(
                &state,
                arguments.padding.unwrap_or(0),
                arguments.hide_cursor,
            )
            .into_diagnostic()?;

            fs_err::write(out, &svg).into_diagnostic()?;

            let mut payload = serde_json::json!({
                "kind": "semantic_screenshot",
                "truth_layer": "semantic_rendering",
                "image": path_value(out),
                "byte_count": svg.len(),
            });

            if arguments.sidecar
                && let Some(object) = payload.as_object_mut()
            {
                let sidecar = native_screenshot::sidecar_path_for(out);
                object.insert(
                    "sidecar".to_owned(),
                    serde_json::json!(path_value(&sidecar)),
                );
                object.insert(
                    "manifest".to_owned(),
                    serde_json::json!(path_value(&sidecar.join("save-manifest.json"))),
                );
            }

            return write_json_line(response, &payload);
        }

        let scale = arguments.scale.unwrap_or(1);
        let default_pad = if arguments.frame_settings.is_some()
            && arguments
                .frame_settings
                .as_ref()
                .is_some_and(|fs| return fs.inner_padding_points.is_none())
        {
            12
        } else {
            0
        };

        let padding_px = arguments.padding.unwrap_or(default_pad);
        let hide_cursor = arguments.hide_cursor
            || arguments
                .frame_settings
                .as_ref()
                .is_some_and(|fs| return fs.hide_cursor);

        let mut png = render_png_with_options(
            &state,
            &SemanticRenderOptions {
                scale,
                padding_px,
                hide_cursor,
                system_font_fallback: arguments.system_fonts,
                ..SemanticRenderOptions::default()
            },
        )
        .into_diagnostic()?;

        if let Some(mut settings) = arguments.frame_settings {
            if settings.dpi.is_none() {
                settings.dpi = Some(DEFAULT_PROFILE_DPI.saturating_mul(u32::from(scale)));
            }

            if settings.auto_title && settings.title.is_none() {
                let title = String::from_utf8_lossy(state.metadata.title.as_bytes())
                    .trim()
                    .to_owned();

                if !title.is_empty() {
                    settings.title = Some(title);
                }
            }

            // Cursor was already omitted cleanly by semantic rasterization when requested.
            settings.hide_cursor = false;
            let scaled_pad = u32::from(padding_px).saturating_mul(u32::from(scale));
            let grid = FrameGrid {
                state: &state,
                geometry: FrameGridGeometry {
                    cell_width: SEMANTIC_CELL_WIDTH.saturating_mul(scale),
                    cell_height: SEMANTIC_CELL_HEIGHT.saturating_mul(scale),
                    left: scaled_pad,
                    top: scaled_pad,
                },
            };
            png = frame_png(FrameRequest {
                capture_png: &png,
                settings: &settings,
                grid: Some(grid),
            })
            .into_diagnostic()?;
        }

        let clipboard_backend = if arguments.clipboard {
            Some(copy_png_to_clipboard(&png).map_err(|message| return miette::miette!(message))?)
        } else {
            None
        };

        let byte_count = if let Some(out) = &arguments.out {
            write_image_output(out, &png, arguments.overwrite).into_diagnostic()?
        } else {
            png.len() as u64
        };

        let mut payload = serde_json::json!({
            "kind": "semantic_screenshot",
            "truth_layer": "semantic_rendering",
            "image": arguments.out.as_deref().map(path_value),
            "byte_count": byte_count,
        });

        if arguments.sidecar
            && let Some(out) = &arguments.out
            && let Some(object) = payload.as_object_mut()
        {
            let sidecar = native_screenshot::sidecar_path_for(out);
            object.insert(
                "sidecar".to_owned(),
                serde_json::json!(path_value(&sidecar)),
            );
            object.insert(
                "manifest".to_owned(),
                serde_json::json!(path_value(&sidecar.join("save-manifest.json"))),
            );
        }

        if let Some(backend) = clipboard_backend
            && let Some(object) = payload.as_object_mut()
        {
            object.insert("clipboard".to_owned(), serde_json::json!(backend));
        }

        return write_json_line(response, &payload);
    }

    let out = arguments
        .out
        .as_ref()
        .ok_or_else(|| return miette::miette!("screenshot requires --out or --clipboard"))?;

    if arguments.sidecar {
        return Err(miette::miette!(
            "--sidecar applies only when --out is a direct image file path (.png, .svg, .webp)"
        ));
    }

    if resolved.phase == SessionPhase::Live {
        return Err(miette::miette!(
            "manifested semantic screenshot directories require a completed session; pass an image file path like -o screen.png or --clipboard for a live semantic screenshot"
        ));
    }

    if arguments.scale.is_some()
        || arguments.padding.is_some()
        || arguments.hide_cursor
        || arguments.system_fonts
        || arguments.frame_settings.is_some()
        || arguments.clipboard
    {
        return Err(miette::miette!(
            "--scale, --padding, --hide-cursor, --system-fonts, --frame-settings, and --clipboard require a direct image file path (such as -o screen.png) or --clipboard"
        ));
    }

    if out.exists() {
        if arguments.overwrite {
            fs_err::remove_dir_all(out).into_diagnostic()?;
        } else {
            return Err(miette::miette!(
                "screenshot destination already exists: {}; pass --overwrite to replace it",
                out.display()
            ));
        }
    }

    if points.len() > 1 {
        let manifest =
            save_screenshot_batch(&session, out, &points, format, arguments.include_hidden)
                .into_diagnostic()?;

        let manifest_path = out.join("batch-manifest.json");

        return write_json_line(
            response,
            &serde_json::json!({
                "kind": "semantic_screenshot_batch",
                "truth_layer": "semantic_rendering",
                "directory": path_value(out),
                "manifest": path_value(&manifest_path),
                "entries": manifest.entries,
            }),
        );
    }

    let point = points
        .into_iter()
        .next()
        .ok_or_else(|| return miette::miette!("missing screenshot point"))?;

    let outcome = save(
        &session,
        out,
        point,
        &[format],
        arguments.include_hidden,
        None,
    )
    .into_diagnostic()?;

    let image_path = outcome.directory.join(filename);
    let manifest_path = outcome.directory.join("save-manifest.json");

    return write_json_line(
        response,
        &serde_json::json!({
            "kind": "semantic_screenshot",
            "truth_layer": "semantic_rendering",
            "directory": path_value(&outcome.directory),
            "image": path_value(&image_path),
            "manifest": path_value(&manifest_path),
            "state_hash": outcome.manifest.state_hash,
        }),
    );
}

pub(super) fn run_bundle(response: &mut ResponseWriter, arguments: BundleArgs) -> Result<ExitCode> {
    let profile = arguments.profile.into();

    if arguments.dry_run {
        return write_json_line(response, &plan_bundle(profile));
    }

    let session = resolve_session_path(arguments.session)?;

    if let Some(parent) = arguments
        .out
        .parent()
        .filter(|parent| return !parent.as_os_str().is_empty())
    {
        fs_err::create_dir_all(parent).into_diagnostic()?;
    }

    if arguments.archive {
        if arguments.out.exists() {
            return Err(Error::ArtifactExists {
                path: arguments.out,
            })
            .into_diagnostic();
        }

        let parent = arguments
            .out
            .parent()
            .ok_or_else(|| return miette::miette!("bundle archive path has no parent"))?;

        let staging = parent.join(format!(".bundle-source-{}.tmp", uuid::Uuid::now_v7()));
        let manifest = create_bundle(&session, &staging, profile, None).into_diagnostic()?;
        let policy = BundleVerificationPolicy::new(&session, profile);
        let result = create_bundle_archive(&staging, &arguments.out, &policy);
        let _cleanup = fs_err::remove_dir_all(&staging);

        result.into_diagnostic()?;

        return write_json_line(
            response,
            &serde_json::json!({
                "kind": "bundle_archive",
                "profile": manifest.profile,
                "archive": path_value(&arguments.out),
                "member_count": manifest.members.len(),
                "includes_canonical_evidence": manifest.includes_canonical_evidence,
            }),
        );
    }

    if arguments.profile == BundleProfileArg::Debug {
        let manifest =
            create_bug_report(&session, &arguments.out, arguments.screenshot).into_diagnostic()?;

        return write_json_line(
            response,
            &serde_json::json!({
                "kind": "bundle",
                "profile": "debug",
                "directory": path_value(&arguments.out),
                "manifest": manifest,
            }),
        );
    }

    let manifest = create_bundle(&session, &arguments.out, profile, None).into_diagnostic()?;

    return write_json_line(
        response,
        &serde_json::json!({
            "kind": "bundle",
            "directory": path_value(&arguments.out),
            "manifest": manifest,
        }),
    );
}

pub(super) fn run_bundle_verify(
    response: &mut ResponseWriter,
    arguments: BundleVerifyArgs,
) -> Result<ExitCode> {
    let source = resolve_session_path(arguments.source)?;
    let policy = BundleVerificationPolicy::new(source, arguments.profile.into());
    let manifest = if arguments.bundle.is_dir() {
        verify_profile(&arguments.bundle, &policy).into_diagnostic()?
    } else {
        verify_bundle_archive(&arguments.bundle, &policy).into_diagnostic()?
    };

    return write_json_line(
        response,
        &serde_json::json!({
            "kind": "bundle_verification",
            "valid": true,
            "bundle": path_value(&arguments.bundle),
            "manifest": manifest,
        }),
    );
}

pub(super) fn dispatch(
    response: &mut ResponseWriter,
    command: ArtifactSubcommand,
) -> Result<ExitCode> {
    return match command {
        ArtifactSubcommand::Import(arguments) => run_import(response, arguments),
        ArtifactSubcommand::Capture(arguments) => run_capture(response, arguments),
        ArtifactSubcommand::Save(arguments) => run_save(response, arguments),
        ArtifactSubcommand::Asciicast(arguments) => run_export_asciicast(response, arguments),
    };
}
