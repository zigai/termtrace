//! Bounded capability probes owned by the media layer.

use crate::{native_capture::process::probe_output, tool_probe::cached_probe, Error, Result};
use std::{process::Command, time::Duration};
use termtrace_model::artifact::derivative::DerivativeFormat;
use termtrace_model::error::format_error_chain;
use termtrace_model::protocol::capability::{
    Capability, CapabilityStatus, DELIVERY_TOOLS, GIF_DELIVERY_CAPABILITY, PRESENTATION_CAPABILITY,
    PRESENTATION_TOOLS, SEMANTIC_VIDEO_CAPABILITY, SEMANTIC_VIDEO_TOOLS, WEBM_DELIVERY_CAPABILITY,
};
use termtrace_process::find_executable;

const DEPENDENCY_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Probe deterministic semantic-video encoding without creating an artifact.
///
/// `semantic_ready` is the result of the semantic-engine probe, which this capability needs.
#[must_use]
pub fn semantic_video_capability(semantic_ready: bool) -> Capability {
    let missing = missing(SEMANTIC_VIDEO_TOOLS);
    if !missing.is_empty() {
        return blocked(
            SEMANTIC_VIDEO_CAPABILITY,
            "semantic_video_dependency_missing",
            format!("missing tools: {}", missing.join(", ")),
            "install FFmpeg/FFprobe with libx264rgb",
        );
    }

    if !semantic_ready {
        return blocked(
            SEMANTIC_VIDEO_CAPABILITY,
            "semantic_video_engine_blocked",
            "the semantic engine is blocked",
            "reinstall a build containing the pinned semantic engine",
        );
    }
    return match probe_semantic_video_encode() {
        Ok(()) => ready(
            SEMANTIC_VIDEO_CAPABILITY,
            "semantic_video_tools_ready",
            "the semantic engine and a bounded libx264rgb encode probe completed; native display tools are not required",
        ),
        Err(error) => blocked(
            SEMANTIC_VIDEO_CAPABILITY,
            "semantic_video_probe_failed",
            format!("the libx264rgb encode probe failed: {}", format_error_chain(&error)),
            "install an FFmpeg build with the libx264rgb encoder",
        ),
    };
}

/// Probe presentation delivery encoding and subtitle-filter support.
#[must_use]
pub fn presentation_capability() -> Capability {
    let missing = missing(PRESENTATION_TOOLS);
    if !missing.is_empty() {
        return blocked(
            PRESENTATION_CAPABILITY,
            "presentation_dependency_missing",
            format!("missing tools: {}", missing.join(", ")),
            "install FFmpeg/FFprobe with libx264 and libass support",
        );
    }

    let encoder = ffmpeg_has_entry("-encoders", "libx264");
    let ass_filter = ffmpeg_has_entry("-filters", "ass");

    if encoder && ass_filter {
        return ready(
            PRESENTATION_CAPABILITY,
            "presentation_tools_ready",
            "FFmpeg/FFprobe, H.264 delivery encoding, and the ASS/libass filter were found",
        );
    }

    let absent: Vec<&str> = [
        (encoder, "libx264 encoder"),
        (ass_filter, "ASS/libass filter"),
    ]
    .into_iter()
    .filter(|(available, _)| return !available)
    .map(|(_, feature)| return feature)
    .collect();

    return blocked(
        PRESENTATION_CAPABILITY,
        "presentation_ffmpeg_unsupported",
        format!("FFmpeg lacks: {}", absent.join(", ")),
        "install an FFmpeg build with libx264 and libass support",
    );
}

fn ready(id: &str, code: &str, detail: impl Into<String>) -> Capability {
    return Capability {
        id: id.to_owned(),
        status: CapabilityStatus::Ready,
        code: code.to_owned(),
        detail: detail.into(),
        remediation: None,
    };
}

fn blocked(
    id: &str,
    code: &str,
    detail: impl Into<String>,
    remediation: impl Into<String>,
) -> Capability {
    return Capability {
        id: id.to_owned(),
        status: CapabilityStatus::Blocked,
        code: code.to_owned(),
        detail: detail.into(),
        remediation: Some(remediation.into()),
    };
}

fn missing(commands: &[&str]) -> Vec<String> {
    return commands
        .iter()
        .filter(|command| return find_executable(command).is_none())
        .map(|command| return (*command).to_owned())
        .collect();
}

fn ffmpeg_has_entry(argument: &str, entry: &str) -> bool {
    let Some(ffmpeg) = find_executable("ffmpeg") else {
        return false;
    };

    return cached_probe(&["ffmpeg"], "ffmpeg-list", argument, || {
        return probe_output(
            "ffmpeg",
            Command::new(ffmpeg).args(["-hide_banner", argument]),
            DEPENDENCY_PROBE_TIMEOUT,
        );
    })
    .is_ok_and(|output| {
        return String::from_utf8_lossy(&output)
            .split_whitespace()
            .any(|value| return value == entry);
    });
}

fn probe_semantic_video_encode() -> Result<()> {
    let ffmpeg = find_executable("ffmpeg").ok_or_else(|| {
        return Error::external("semantic video encode probe", "FFmpeg is unavailable");
    })?;

    let _ = ffprobe_version()?;
    let _ = cached_probe(&["ffmpeg"], "semantic-encode", "", || {
        return probe_output(
            "ffmpeg",
            Command::new(ffmpeg).args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=16x16:d=0.04",
                "-frames:v",
                "1",
                "-vf",
                "format=rgb24",
                "-c:v",
                "libx264rgb",
                "-crf",
                "0",
                "-preset",
                "medium",
                "-f",
                "null",
                "-",
            ]),
            DEPENDENCY_PROBE_TIMEOUT,
        );
    })?;

    return Ok(());
}

fn ffprobe_version() -> Result<Vec<u8>> {
    return cached_probe(&["ffprobe"], "version", "", || {
        return probe_output(
            "ffprobe",
            Command::new("ffprobe").arg("-version"),
            DEPENDENCY_PROBE_TIMEOUT,
        );
    });
}

/// Bounded per-request real encode/mux probes. Does not require H.264 or ASS unless used.
#[must_use]
pub fn derivative_capability(
    format: DerivativeFormat,
    needs_ass: bool,
    needs_drawtext: bool,
) -> Capability {
    let id = match format {
        DerivativeFormat::Gif { .. } => GIF_DELIVERY_CAPABILITY,
        DerivativeFormat::Webm {} => WEBM_DELIVERY_CAPABILITY,
    };

    let probe = || -> Result<()> {
        if !missing(DELIVERY_TOOLS).is_empty() {
            return Err(Error::external(
                "derivative delivery probe",
                "FFmpeg/FFprobe unavailable",
            ));
        }

        if needs_ass && !ffmpeg_has_entry("-filters", "ass") {
            return Err(Error::external(
                "derivative delivery probe",
                "ASS/libass filter unavailable",
            ));
        }

        if needs_drawtext && !ffmpeg_has_entry("-filters", "drawtext") {
            return Err(Error::external(
                "derivative delivery probe",
                "drawtext filter unavailable",
            ));
        }

        let _ = ffprobe_version()?;

        // Composition availability is independent of the legacy H.264 delivery encoder.
        let _ = cached_probe(&["ffmpeg"], "ffv1-composition", "", || {
            return probe_output(
                "ffmpeg",
                Command::new("ffmpeg").args([
                    "-v",
                    "error",
                    "-nostdin",
                    "-filter_threads",
                    "1",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=black:s=16x16:r=30:d=0.04",
                    "-frames:v",
                    "1",
                    "-c:v",
                    "ffv1",
                    "-level",
                    "3",
                    "-pix_fmt",
                    "bgr0",
                    "-threads",
                    "1",
                    "-f",
                    "matroska",
                    "-",
                ]),
                DEPENDENCY_PROBE_TIMEOUT,
            );
        })
        .map_err(|source| {
            return Error::external_with_source("FFV1 RGB composition probe", source);
        })?;

        let mut command = Command::new("ffmpeg");
        command.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-filter_complex_threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            "color=black:s=16x16:r=30:d=0.1",
            "-frames:v",
            "3",
        ]);

        match format {
            DerivativeFormat::Gif { .. } => {
                command.args(["-filter_complex", "[0:v]split[a][b];[a]palettegen=stats_mode=full:reserve_transparent=0[p];[b][p]paletteuse=dither=bayer:bayer_scale=5", "-c:v", "gif", "-gifflags", "0", "-f", "gif", "-"]);
            }
            DerivativeFormat::Webm {} => {
                command.args([
                    "-vf",
                    "scale=out_color_matrix=bt709:out_range=tv,format=yuv420p",
                    "-c:v",
                    "libvpx-vp9",
                    "-threads",
                    "1",
                    "-crf",
                    "32",
                    "-b:v",
                    "0",
                    "-deadline",
                    "good",
                    "-cpu-used",
                    "2",
                    "-f",
                    "webm",
                    "-",
                ]);
            }
        }

        let _ = cached_probe(&["ffmpeg"], "derivative-encode", format.name(), || {
            return probe_output("ffmpeg", &mut command, DEPENDENCY_PROBE_TIMEOUT);
        })?;

        return Ok(());
    };

    match probe() {
        Ok(()) => return ready(id, "derivative_tools_ready", format!("{} encoder/filter/muxer bounded encode verified", format.name())),
        Err(error) => return blocked(id, "derivative_encoder_unavailable", format!("{}: {}", format.name(), format_error_chain(&error)), "install FFmpeg/FFprobe with gif, palettegen/paletteuse, FFV1 and libvpx-vp9 (and libass only for subtitles)"),
    }
}
