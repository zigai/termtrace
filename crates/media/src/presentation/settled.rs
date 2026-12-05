//! Fixed-session-time selection of settled native capture frames.

use super::{
    mapping::mapped_source_frame, plan_error, planning::native_cfr_frame_count, NANOS_PER_SECOND,
};
use crate::{Error, Result};
use std::{
    fs::File,
    io::{BufRead as _, BufReader, BufWriter, Read as _, Write as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use termtrace_model::artifact::{
    presentation::{NormalizedClip, PresentationPlan, PresentationSource},
    visual::{VideoMapEntry, VisualManifest},
};

const MAP_MEMBER: &str = "video-map.jsonl";
const ALIGNED_MEMBER: &str = "settled-source.mkv";
const MAX_MAP_LINE_BYTES: u64 = 64 * 1024;

pub(super) struct SettledSource {
    pub video: PathBuf,
}

/// Select the last fully drawn grab at or before each output frame's fixed session time.
///
/// The map's state timestamps are canonical. A state that lasts at least one frame and
/// has been active for two frames has settled pixels; shorter or freshly started states
/// hold the previous settled grab. Two frames cover the capture phase while the state is
/// drawn. Frame indices only locate content; the choice never depends on the capture
/// pre-roll.
pub(super) fn settled_source_frames(
    clips: &[NormalizedClip],
    output_frame_count: u64,
    fps: u16,
    entries: &[VideoMapEntry],
) -> Result<Vec<u64>> {
    if fps == 0 {
        return Err(plan_error("settled native timeline requires positive FPS"));
    }

    let frame_ns = NANOS_PER_SECOND.div_ceil(u64::from(fps));
    let mut presented = entries
        .iter()
        .filter(|entry| return entry.presented)
        .filter_map(|entry| {
            return entry.frame.map(|frame| return (entry.monotonic_ns, frame));
        })
        .collect::<Vec<_>>();
    presented.sort_by_key(|entry| return *entry);

    let mut schedule = Vec::with_capacity(usize::try_from(output_frame_count).unwrap_or(0));
    let mut last_settled = None;
    for clip in clips {
        for output_frame in clip.output_start_frame..clip.output_end_frame {
            let (nominal, _) = mapped_source_frame(clip, output_frame);
            let time_ns = output_time_ns(clip, nominal, fps)?;
            let current = presented.partition_point(|entry| return entry.0 <= time_ns);
            let selected = if current == 0 {
                nominal
            } else {
                let Some(&(start_ns, first_frame)) = presented.get(current - 1) else {
                    return Err(plan_error("settled native state index is inconsistent"));
                };

                let next = presented.get(current);
                let next_start_ns = next.map_or(u64::MAX, |entry| return entry.0);
                let next_frame = next.map_or(u64::MAX, |entry| return entry.1);
                let lasts_a_frame = next_start_ns.saturating_sub(start_ns) >= frame_ns;
                let settled_by_time =
                    time_ns.saturating_sub(start_ns) >= frame_ns.saturating_mul(2);

                if lasts_a_frame && settled_by_time {
                    let latest = nominal.min(next_frame.saturating_sub(1));
                    last_settled = Some(latest);
                    latest
                } else {
                    last_settled.unwrap_or_else(|| {
                        return first_frame
                            .saturating_sub(1)
                            .min(nominal)
                            .min(next_frame.saturating_sub(1));
                    })
                }
            };
            schedule.push(selected.max(clip.source_start_frame));
        }
    }

    if schedule.len() != usize::try_from(output_frame_count).unwrap_or(usize::MAX) {
        return Err(plan_error(
            "settled native schedule length differs from output frames",
        ));
    }
    return Ok(schedule);
}

/// Build a settled frame schedule from one verified native video capture.
pub(super) fn schedule_for_capture(
    video: &Path,
    manifest: &VisualManifest,
    clips: &[NormalizedClip],
    output_frame_count: u64,
    fps: u16,
) -> Result<Option<Vec<u64>>> {
    let directory = video
        .parent()
        .ok_or_else(|| return plan_error("native capture video has no directory"))?;

    if manifest.capture_kind != "video" {
        return Ok(None);
    }

    let entries = read_verified_map(directory, manifest)?;
    let frame_count = native_cfr_frame_count(manifest)?;
    let schedule = settled_source_frames(clips, output_frame_count, fps, &entries)?;

    if let Some(&frame) = schedule.iter().find(|frame| return **frame >= frame_count) {
        return Err(plan_error(format!(
            "settled native schedule selects frame {frame} beyond {frame_count} captured frames"
        )));
    }

    for pair in schedule.windows(2) {
        let [previous, next] = pair else {
            continue;
        };
        if next < previous {
            return Err(plan_error(
                "settled native schedule is not monotonically increasing",
            ));
        }
    }

    return Ok(Some(schedule));
}

fn output_time_ns(clip: &NormalizedClip, source_frame: u64, fps: u16) -> Result<u64> {
    let offset = source_frame.saturating_sub(clip.source_start_frame);
    let elapsed = u64::try_from(
        i128::from(offset)
            .checked_mul(i128::from(NANOS_PER_SECOND))
            .ok_or_else(|| return plan_error("settled native frame time overflow"))?
            / i128::from(fps),
    )
    .map_err(|_error| return plan_error("settled native frame time exceeds unsigned range"))?;

    return clip
        .source_range
        .start_monotonic_ns
        .checked_add(elapsed)
        .ok_or_else(|| return plan_error("settled native frame time overflow"));
}

/// Build a lossless CFR video whose frame `N` is the settled source grab for output `N`.
pub(super) fn materialize_settled_native(
    plan: &PresentationPlan,
    staging: &Path,
) -> Result<Option<SettledSource>> {
    let PresentationSource::Native { video, .. } = &plan.source else {
        return Ok(None);
    };

    let Some(schedule) = plan.native_frame_schedule.as_deref() else {
        return Ok(None);
    };
    if schedule.len() != usize::try_from(plan.output_frame_count).unwrap_or(usize::MAX) {
        return Err(plan_error(
            "settled native schedule length differs from output frames",
        ));
    }

    for pair in schedule.windows(2) {
        let [previous, next] = pair else {
            continue;
        };
        if next < previous {
            return Err(plan_error(
                "settled native schedule is not monotonically increasing",
            ));
        }
    }

    let aligned = staging.join(ALIGNED_MEMBER);
    encode_aligned(
        video,
        &aligned,
        schedule,
        plan.source_width,
        plan.source_height,
        plan.fps,
    )?;

    let aligned = aligned.canonicalize().map_err(|source| {
        return Error::Filesystem {
            path: aligned,
            source,
        };
    })?;

    return Ok(Some(SettledSource { video: aligned }));
}

fn read_verified_map(directory: &Path, manifest: &VisualManifest) -> Result<Vec<VideoMapEntry>> {
    let member = manifest
        .members
        .iter()
        .find(|member| return member.path == MAP_MEMBER)
        .ok_or_else(|| return plan_error("native video map is absent from its manifest"))?;

    let path = directory.join(MAP_MEMBER);
    let filesystem = |source| {
        return Error::Filesystem {
            path: path.clone(),
            source,
        };
    };
    let mut reader = BufReader::new(File::open(&path).map_err(filesystem)?);
    let mut hasher = blake3::Hasher::new();
    let mut byte_length = 0_u64;
    let mut line = Vec::new();
    let mut entries = Vec::new();

    for index in 1_usize.. {
        line.clear();
        // One byte past the limit is enough to reject an oversized line without buffering it.
        let read = (&mut reader)
            .take(MAX_MAP_LINE_BYTES + 2)
            .read_until(b'\n', &mut line)
            .map_err(filesystem)?;

        if read == 0 {
            break;
        }

        hasher.update(&line);
        byte_length = byte_length.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));

        let content = line.strip_suffix(b"\n").unwrap_or(&line);
        if u64::try_from(content.len()).unwrap_or(u64::MAX) > MAX_MAP_LINE_BYTES {
            return Err(plan_error(format!(
                "native video-map line {index} exceeds 64 KiB"
            )));
        }

        if content.is_empty() {
            continue;
        }

        entries.push(
            serde_json::from_slice::<VideoMapEntry>(content).map_err(|source| {
                return Error::InvalidJson {
                    path: path.clone(),
                    json_path: format!("line {index}"),
                    source,
                };
            })?,
        );
    }

    if byte_length != member.byte_length || hasher.finalize().to_hex().as_str() != member.blake3 {
        return Err(plan_error(
            "native video map content does not match its manifest",
        ));
    }

    if entries.is_empty() {
        return Err(plan_error("native video map is empty"));
    }
    return Ok(entries);
}

fn encode_aligned(
    source: &Path,
    destination: &Path,
    schedule: &[u64],
    width: u16,
    height: u16,
    fps: u16,
) -> Result<()> {
    let frame_bytes = usize::from(width)
        .checked_mul(usize::from(height))
        .and_then(|pixels| return pixels.checked_mul(3))
        .ok_or_else(|| return plan_error("settled native frame size overflow"))?;

    let last = *schedule
        .last()
        .ok_or_else(|| return plan_error("settled native schedule is empty"))?;
    let frames = last
        .checked_add(1)
        .ok_or_else(|| return plan_error("settled native frame limit overflow"))?;

    let size = format!("{width}x{height}");
    let rate = fps.to_string();
    let frame_limit = frames.to_string();
    let decode_log_path = destination.with_extension("decode.log");
    let encode_log_path = destination.with_extension("encode.log");

    let decoder_log = File::create(&decode_log_path).map_err(|source| {
        return Error::Filesystem {
            path: decode_log_path.clone(),
            source,
        };
    })?;
    let mut decoder = Command::new("ffmpeg")
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-i"])
        .arg(source)
        .args([
            "-an",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-frames:v",
            &frame_limit,
            "-",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::from(decoder_log))
        .spawn()
        .map_err(|source| {
            return Error::Filesystem {
                path: PathBuf::from("ffmpeg"),
                source,
            };
        })?;

    let encoder_log = File::create(&encode_log_path).map_err(|source| {
        return Error::Filesystem {
            path: encode_log_path.clone(),
            source,
        };
    })?;
    let mut encoder = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-nostdin",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-s",
            &size,
            "-r",
            &rate,
            "-i",
            "-",
            "-an",
            "-threads",
            "1",
            "-c:v",
            "libx264rgb",
            "-preset",
            "ultrafast",
            "-crf",
            "0",
            "-pix_fmt",
            "rgb24",
        ])
        .arg(destination)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::from(encoder_log))
        .spawn()
        .map_err(|source| {
            return Error::Filesystem {
                path: PathBuf::from("ffmpeg"),
                source,
            };
        })?;

    let stdout = decoder
        .stdout
        .take()
        .ok_or_else(|| return plan_error("settled decoder has no stdout"))?;

    let stdin = encoder
        .stdin
        .take()
        .ok_or_else(|| return plan_error("settled encoder has no stdin"))?;

    let mut reader = BufReader::with_capacity(frame_bytes, stdout);
    let mut writer = BufWriter::with_capacity(frame_bytes, stdin);

    let mut frame = vec![0_u8; frame_bytes];

    let mut last_read = None;

    for &selected in schedule {
        if let Some(last) = last_read
            && selected < last
        {
            return Err(plan_error(
                "settled native schedule is not monotonically increasing",
            ));
        }

        if last_read != Some(selected) {
            while last_read.map_or(0, |frame| return frame + 1) <= selected {
                reader.read_exact(&mut frame).map_err(|source| {
                    return Error::Filesystem {
                        path: destination.to_path_buf(),
                        source,
                    };
                })?;

                last_read = Some(last_read.map_or(0, |frame| return frame + 1));
            }
        }

        writer.write_all(&frame).map_err(|source| {
            return Error::Filesystem {
                path: destination.to_path_buf(),
                source,
            };
        })?;
    }

    drop(writer);
    drop(reader);

    let decoder_status = decoder.wait().map_err(|source| {
        return Error::Filesystem {
            path: PathBuf::from("ffmpeg"),
            source,
        };
    })?;

    let encoder_status = encoder.wait().map_err(|source| {
        return Error::Filesystem {
            path: PathBuf::from("ffmpeg"),
            source,
        };
    })?;

    if !decoder_status.success() {
        return Err(plan_error(format!(
            "settled native decoder failed with {decoder_status}"
        )));
    }

    if !encoder_status.success() {
        return Err(plan_error(format!(
            "settled native encoder failed with {encoder_status}"
        )));
    }
    return Ok(());
}

#[cfg(test)]
mod tests {
    use super::*;
    use termtrace_model::{
        artifact::presentation::{PresentationPlan, RationalSpeed},
        terminal::replay::SourceRange,
        value::geometry::TerminalGeometryReport,
    };

    fn entry(monotonic_ns: u64, frame: u64) -> VideoMapEntry {
        return VideoMapEntry {
            state_id: frame,
            state_hash: format!("{frame:016x}"),
            monotonic_ns,
            frame: Some(frame),
            presented: true,
            acquisition_unix_ns: None,
            correlation: None,
        };
    }

    fn plan(source_start_frame: u64) -> PresentationPlan {
        return PresentationPlan {
            version: 3,
            edit_plan_hash: "a".repeat(64),
            source: PresentationSource::Native {
                video: PathBuf::from("source.mkv"),
                video_hash: "b".repeat(64),
            },
            fps: 30,
            source_width: 100,
            source_height: 100,
            source_geometry: TerminalGeometryReport {
                cols: 1,
                rows: 1,
                cell_width: 10,
                cell_height: 10,
                text_width: 10,
                text_height: 10,
            },
            clips: vec![NormalizedClip {
                source_range: SourceRange {
                    start_monotonic_ns: 1_000_000_000,
                    end_monotonic_ns: 1_200_000_000,
                },
                source_start_frame,
                source_end_frame: source_start_frame + 6,
                output_start_frame: 0,
                output_end_frame: 6,
                retimed_frame_count: 6,
                hold_frame_count: 0,
                speed: RationalSpeed::default(),
                caption: None,
            }],
            output_frame_count: 6,
            ..PresentationPlan::default()
        };
    }

    #[test]
    fn settled_frames_hold_short_states_and_use_latest_settled_grab() {
        let entries = vec![
            entry(1_000_000_000, 100),
            entry(1_030_000_000, 101),
            entry(1_200_000_000, 110),
        ];

        let plan = plan(100);
        let schedule = settled_source_frames(&plan.clips, plan.output_frame_count, 30, &entries)
            .expect("schedule");
        assert_eq!(schedule, vec![100, 100, 100, 103, 104, 105]);
    }

    #[test]
    fn settled_frames_follow_source_time_not_capture_pre_roll() {
        let entries = vec![
            entry(1_000_000_000, 100),
            entry(1_030_000_000, 101),
            entry(1_200_000_000, 110),
        ];
        let shifted = entries
            .iter()
            .map(|source| return entry(source.monotonic_ns, source.frame.unwrap() + 20))
            .collect::<Vec<_>>();

        let first_plan = plan(100);
        let second_plan = plan(120);
        let first = settled_source_frames(
            &first_plan.clips,
            first_plan.output_frame_count,
            30,
            &entries,
        )
        .expect("first schedule");
        let second = settled_source_frames(
            &second_plan.clips,
            second_plan.output_frame_count,
            30,
            &shifted,
        )
        .expect("shifted schedule");
        assert_eq!(
            second,
            first
                .iter()
                .map(|frame| return frame + 20)
                .collect::<Vec<_>>()
        );
    }
}
