use super::{
    ffmpeg::{
        append_change_visualization, cursor_mask_ranges, generated_ass, probe_delivery_video,
    },
    mapping::{write_presentation_map, ChangeStates},
    pipeline::select_preview_frames,
    planning::{
        frame_ceil, frame_floor, hash_file, missing_native_capture_error, native_frame_ns,
        ranges_overlap, validate_transform_geometry,
    },
    validation::{validate_ass_resource, validate_edit_plan, validate_edit_selector},
    *,
};
use crate::semantic_video;
use std::{
    io,
    ops::Range,
    path::{Path, PathBuf},
    process::Command,
};
use termtrace_engine::recording::{record_with_output, RecordOptions};
use termtrace_evidence::event_log::EventLog;
use termtrace_model::execution::session::RecordingFailurePolicy;
use termtrace_model::{
    artifact::{save::SemanticRasterProfile, sdk::ArtifactSourceKind},
    terminal::replay::SourceRange,
    value::geometry::TerminalGeometryReport,
};

#[test]
fn missing_native_capture_guides_capture_or_semantic_fallback() {
    let error = missing_native_capture_error(
        Path::new("/evidence/session"),
        Path::new("/evidence/session/visual/manifest.json"),
    );

    let message = error.to_string();
    assert!(message.contains("/evidence/session/visual/manifest.json"));
    assert!(message.contains("termtrace artifact capture SESSION"));
    assert!(message.contains("termtrace doctor --require native-video"));
    assert!(message.contains("--renderer semantic"));
}

#[test]
fn rational_retiming_and_hold_round_up_to_frames() {
    assert_eq!(frame_floor(1_500_000_000, 24), 36);
    assert_eq!(frame_ceil(1_500_000_001, 24), 37);
}

#[test]
fn edit_selectors_require_one_source_coordinate() {
    let selector = EditSelector {
        marker: Some("before".to_owned()),
        monotonic_ns: Some(10),
        ..EditSelector::default()
    };
    let error = validate_edit_selector(&selector, "clips[0].from").expect_err("two coordinates");
    assert!(
        matches!(&error, Error::Edit(failure) if failure.code == EditFailureCode::InvalidSelector
            && failure.field == "clips[0].from"),
        "{error:?}"
    );
}

#[test]
fn native_frame_start_floors_back_to_the_same_frame() {
    for fps in [24, 30, 60] {
        for frame in 0..=10_000 {
            let ns = u64::try_from(native_frame_ns(frame, fps)).expect("nonnegative");
            assert_eq!(frame_floor(ns, fps), frame, "frame {frame} at {fps} FPS");
        }
    }

    // Math-only sweep over other rates; not a public frame rate.
    for fps in [1, 7, 25, 29, 50, 120, 1000] {
        for frame in 0..=2_000 {
            let ns = u64::try_from(native_frame_ns(frame, fps)).expect("nonnegative");
            assert_eq!(frame_floor(ns, fps), frame, "frame {frame} at {fps} FPS");
        }
    }
}

#[test]
fn relative_subtitles_resolve_only_against_an_explicit_base() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let resources = temporary.path().join("resources");
    let elsewhere = temporary.path().join("elsewhere");

    fs_err::create_dir(&resources).expect("resource directory");

    fs_err::create_dir(&elsewhere).expect("other directory");
    fs_err::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/conformance/sdk/editing-captions.ass"),
        resources.join("captions.ass"),
    )
    .expect("copy subtitles");

    let relative = EditPlan {
        subtitles: vec![SubtitleTrack {
            ass: PathBuf::from("captions.ass"),
        }],
        ..EditPlan::new(vec![EditClip::new(
            EditSelector::monotonic_ns(0),
            EditSelector::monotonic_ns(1_000_000_000),
        )])
    };
    let error = normalize_edit(&relative, None).expect_err("relative path without a base");
    assert!(
        matches!(&error, Error::Edit(failure)
            if failure.code == EditFailureCode::RelativeResourceWithoutBase
                && failure.field == "subtitles[0].ass"),
        "{error:?}"
    );
    let based = normalize_edit(&relative, Some(&resources)).expect("explicit base");
    assert_eq!(
        based
            .edit
            .subtitles
            .first()
            .map(|track| return track.ass.clone()),
        Some(resources.join("captions.ass"))
    );

    let absolute = EditPlan {
        subtitles: vec![SubtitleTrack {
            ass: resources.join("captions.ass"),
        }],
        ..relative.clone()
    };
    let absolute = normalize_edit(&absolute, None).expect("absolute path");

    fs_err::copy(
        resources.join("captions.ass"),
        elsewhere.join("captions.ass"),
    )
    .expect("copy subtitles elsewhere");
    let file = elsewhere.join("edit.json");
    fs_err::write(&file, serde_json::to_vec(&relative).expect("edit JSON")).expect("edit file");
    let from_file = read_edit_plan(&file).expect("file plan");

    assert_eq!(absolute.edit_plan_hash, based.edit_plan_hash);
    assert_eq!(from_file.edit_plan_hash, based.edit_plan_hash);
    assert_eq!(
        from_file
            .edit
            .subtitles
            .first()
            .map(|track| return track.ass.clone()),
        Some(elsewhere.join("captions.ass"))
    );
}

#[test]
fn output_frames_map_back_to_retimed_and_held_source_frames() {
    let clip = |source: (u64, u64), output: (u64, u64), retimed, speed: (u32, u32)| {
        return NormalizedClip {
            source_range: SourceRange {
                start_monotonic_ns: 0,
                end_monotonic_ns: 1,
            },
            source_start_frame: source.0,
            source_end_frame: source.1,
            output_start_frame: output.0,
            output_end_frame: output.1,
            retimed_frame_count: retimed,
            hold_frame_count: output.1 - output.0 - retimed,
            speed: RationalSpeed::new(speed.0, speed.1),
            caption: None,
        };
    };
    // Clip 0 plays source 10..14 at 1/2 speed (8 frames) and holds 2; clip 1 plays 12..18 at 3/1.
    let plan = PresentationPlan {
        clips: vec![
            clip((10, 14), (0, 10), 8, (1, 2)),
            clip((12, 18), (10, 12), 2, (3, 1)),
        ],
        output_frame_count: 12,
        ..PresentationPlan::default()
    };

    let source = |frame| {
        return source_for_output_frame(&plan, frame)
            .map(|found| return (found.clip_index, found.source_frame, found.operation));
    };

    assert_eq!(source(0), Some((0, 10, "source".to_owned())));
    assert_eq!(source(3), Some((0, 11, "source".to_owned())));
    assert_eq!(source(7), Some((0, 13, "source".to_owned())));
    assert_eq!(source(8), Some((0, 13, "hold".to_owned())));
    assert_eq!(source(9), Some((0, 13, "hold".to_owned())));
    assert_eq!(source(10), Some((1, 12, "source".to_owned())));
    assert_eq!(source(11), Some((1, 15, "source".to_owned())));
    assert_eq!(source(12), None);
    assert_eq!(
        output_frames_for_source_frame(&plan, 12),
        vec![4..6, 10..11]
    );
    assert_eq!(output_frames_for_source_frame(&plan, 13), vec![6..10]);
    assert_eq!(
        output_frames_for_source_frame(&plan, 14),
        Vec::<Range<u64>>::new()
    );
}

#[test]
fn edit_plan_bounds_speed_caption_and_source_overlap() {
    let clip = EditClip {
        from: EditSelector {
            monotonic_ns: Some(0),
            ..EditSelector::default()
        },
        to: EditSelector {
            monotonic_ns: Some(1_000_000_000),
            ..EditSelector::default()
        },
        speed: RationalSpeed {
            numerator: 65,
            denominator: 1,
        },
        hold_ms: 0,
        caption: Some("bounded".to_owned()),
    };
    let edit = EditPlan {
        version: EDIT_PLAN_VERSION,
        clips: vec![clip],
        ..EditPlan::default()
    };
    assert!(validate_edit_plan(&edit).is_err());
    assert!(ranges_overlap(
        SourceRange {
            start_monotonic_ns: 0,
            end_monotonic_ns: 10,
        },
        SourceRange {
            start_monotonic_ns: 9,
            end_monotonic_ns: 20,
        }
    ));
    assert!(!ranges_overlap(
        SourceRange {
            start_monotonic_ns: 0,
            end_monotonic_ns: 10,
        },
        SourceRange {
            start_monotonic_ns: 10,
            end_monotonic_ns: 20,
        }
    ));
}

#[test]
fn presentation_map_distinguishes_retimed_and_hold_frames() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let path = temporary.path().join("presentation-map.jsonl");
    let plan = PresentationPlan {
        version: 1,
        edit_plan_hash: "a".repeat(64),
        source: PresentationSource::Native {
            video: PathBuf::from("source.mkv"),
            video_hash: "b".repeat(64),
        },
        fps: 24,
        clips: vec![NormalizedClip {
            source_range: SourceRange {
                start_monotonic_ns: 0,
                end_monotonic_ns: 1_000_000_000,
            },
            source_start_frame: 0,
            source_end_frame: 24,
            output_start_frame: 0,
            output_end_frame: 8,
            retimed_frame_count: 6,
            hold_frame_count: 2,
            speed: RationalSpeed {
                numerator: 4,
                denominator: 1,
            },
            caption: Some("fast clip".to_owned()),
        }],
        output_frame_count: 8,
        ..PresentationPlan::default()
    };

    write_presentation_map(&path, &plan, &[]).expect("write frame map");
    let entries = fs_err::read_to_string(path)
        .expect("read map")
        .lines()
        .map(|line| {
            return serde_json::from_str::<PresentationMapEntry>(line).expect("map entry");
        })
        .collect::<Vec<_>>();
    assert_eq!(entries.len(), 8);
    assert_eq!(entries[5].source_frame, 20);
    assert_eq!(entries[6].operation, "hold");
    assert!(entries.iter().all(|entry| return entry.captioned));
}

#[test]
fn source_mapping_uses_the_plan_native_frame_schedule() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let path = temporary.path().join("presentation-map.jsonl");
    let plan = PresentationPlan {
        version: PRESENTATION_FORMAT_VERSION,
        edit_plan_hash: "a".repeat(64),
        source: PresentationSource::Native {
            video: PathBuf::from("source.mkv"),
            video_hash: "b".repeat(64),
        },
        fps: 30,
        clips: vec![NormalizedClip {
            source_range: SourceRange {
                start_monotonic_ns: 0,
                end_monotonic_ns: 4 * 1_000_000_000 / 30,
            },
            source_start_frame: 0,
            source_end_frame: 4,
            output_start_frame: 0,
            output_end_frame: 4,
            retimed_frame_count: 4,
            hold_frame_count: 0,
            speed: RationalSpeed::default(),
            caption: None,
        }],
        native_frame_schedule: Some(vec![5, 6, 6, 7]),
        output_frame_count: 4,
        ..PresentationPlan::default()
    };
    let second = source_for_output_frame(&plan, 2).expect("scheduled output frame");

    assert_eq!(second.source_frame, 6);
    assert_eq!(output_frames_for_source_frame(&plan, 6), vec![1..3]);

    write_presentation_map(&path, &plan, &[]).expect("write scheduled frame map");
    let entries = fs_err::read_to_string(path)
        .expect("read map")
        .lines()
        .map(|line| {
            return serde_json::from_str::<PresentationMapEntry>(line).expect("map entry");
        })
        .collect::<Vec<_>>();

    assert_eq!(entries[2].source_frame, 6);
}

#[test]
fn failed_export_removes_its_staging_directory() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let source = temporary.path().join("invalid.mkv");
    fs_err::write(&source, b"not a video").expect("invalid source fixture");
    let plan = PresentationPlan {
        version: PRESENTATION_FORMAT_VERSION,
        edit_plan_hash: "a".repeat(64),
        source: PresentationSource::Native {
            video_hash: hash_file(&source).expect("source hash"),
            video: source,
        },
        fps: 24,
        clips: vec![NormalizedClip {
            source_range: SourceRange {
                start_monotonic_ns: 0,
                end_monotonic_ns: 1,
            },
            source_start_frame: 0,
            source_end_frame: 1,
            output_start_frame: 0,
            output_end_frame: 1,
            retimed_frame_count: 1,
            hold_frame_count: 0,
            speed: RationalSpeed::default(),
            caption: None,
        }],
        output_frame_count: 1,
        ..PresentationPlan::default()
    };

    let destination = temporary.path().join("presentation");
    pipeline::export_with_capability_check(
        &plan,
        &destination,
        ArtifactSourceKind::NativeReplay,
        false,
    )
    .expect_err("invalid source video should fail export");
    assert!(!destination.exists());

    let staging = fs_err::read_dir(temporary.path())
        .expect("temporary directory entries")
        .map(|entry| return entry.expect("temporary directory entry").file_name())
        .filter(|name| {
            return name.as_encoded_bytes().starts_with(b".presentation-");
        })
        .collect::<Vec<_>>();
    assert!(
        staging.is_empty(),
        "failed export leaked staging: {staging:?}"
    );
}

#[test]
fn full_screen_outline_change_composes_beyond_the_argument_limit() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let source = temporary.path().join("source.mkv");
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=size=640x384:rate=24:duration=0.25",
            "-c:v",
            "ffv1",
        ])
        .arg(&source)
        .status()
        .expect("run FFmpeg fixture");
    assert!(status.success());

    let geometry = TerminalGeometryReport {
        cols: 80,
        rows: 24,
        cell_width: 8,
        cell_height: 16,
        text_width: 640,
        text_height: 384,
    };

    let every_cell = (0..24u16)
        .flat_map(|row| {
            return (0..80u16).map(move |column| {
                return ChangeRegion {
                    x: column * 8,
                    y: row * 16,
                    width: 8,
                    height: 16,
                };
            });
        })
        .collect::<Vec<_>>();

    let plan = PresentationPlan {
        version: PRESENTATION_FORMAT_VERSION,
        edit_plan_hash: "a".repeat(64),
        source: PresentationSource::Native {
            video_hash: hash_file(&source).expect("source hash"),
            video: source,
        },
        fps: 24,
        clips: vec![NormalizedClip {
            source_range: SourceRange {
                start_monotonic_ns: 0,
                end_monotonic_ns: 250_000_000,
            },
            source_start_frame: 0,
            source_end_frame: 6,
            output_start_frame: 0,
            output_end_frame: 6,
            retimed_frame_count: 6,
            hold_frame_count: 0,
            speed: RationalSpeed::default(),
            caption: None,
        }],
        output_frame_count: 6,
        source_width: 640,
        source_height: 384,
        output_width: 640,
        output_height: 384,
        source_geometry: geometry,
        change_visualization: Some(ChangeVisualization {
            source: ChangeSource::SemanticCells,
            mode: ChangeMode::Outline,
            hold_frames: 0,
            pixel_threshold: None,
        }),
        change_frames: vec![NormalizedChangeFrame {
            state_id: 1,
            state_hash: "b".repeat(64),
            source_frame: 0,
            output_frames: vec![0],
            changed_regions: every_cell,
            dirty_rows: (0..24).collect(),
            evidence_level: "semantic_scheduled_for_frame".to_owned(),
        }],
        ..PresentationPlan::default()
    };

    let staging = temporary.path().join("staging");
    fs_err::create_dir(&staging).expect("staging directory");
    pipeline::compose_pixels(&plan, &staging, true, None)
        .expect("compose a full-screen outline overlay");
    assert!(staging.join("composed.mkv").is_file());
}

#[test]
#[ignore = "requires FFmpeg with libx264"]
fn exports_multi_clip_h264_presentation_atomically() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let source = temporary.path().join("source.mkv");
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=size=64x64:rate=24:duration=1",
            "-c:v",
            "ffv1",
        ])
        .arg(&source)
        .status()
        .expect("run FFmpeg fixture");
    assert!(status.success());

    let plan = PresentationPlan {
        version: 1,
        edit_plan_hash: "a".repeat(64),
        source: PresentationSource::Native {
            video_hash: hash_file(&source).expect("source hash"),
            video: source,
        },
        fps: 24,
        clips: vec![NormalizedClip {
            source_range: SourceRange {
                start_monotonic_ns: 0,
                end_monotonic_ns: 500_000_000,
            },
            source_start_frame: 0,
            source_end_frame: 12,
            output_start_frame: 0,
            output_end_frame: 8,
            retimed_frame_count: 6,
            hold_frame_count: 2,
            speed: RationalSpeed {
                numerator: 2,
                denominator: 1,
            },
            caption: None,
        }],
        output_frame_count: 8,
        source_width: 64,
        source_height: 64,
        output_width: 64,
        output_height: 64,
        annotations: vec![NormalizedAnnotation {
            annotation_index: 0,
            output_start_frame: 0,
            output_end_frame: 8,
            text: None,
            template: Some("frame {output_frame} source {source_frame}".to_owned()),
            position: AnnotationPosition::default(),
            style: AnnotationStyle::default(),
            z_order: 0,
        }],
        change_visualization: Some(ChangeVisualization {
            source: ChangeSource::EncodedPixels,
            mode: ChangeMode::Heatmap,
            hold_frames: 0,
            pixel_threshold: Some(8),
        }),
        change_algorithm: Some("ffmpeg-adjacent-decoded-rgb-difference-v1".to_owned()),
        layout: PresentationLayout {
            caption: CaptionLayout::None,
            branding: Some("example".to_owned()),
        },
        transforms: vec![PixelTransform::Callout {
            x: 2,
            y: 26,
            width: 60,
            height: 30,
            label: Some("region".to_owned()),
        }],
        ..PresentationPlan::default()
    };

    let destination = temporary.path().join("presentation");
    let outcome =
        export(&plan, &destination, ArtifactSourceKind::NativeReplay).expect("export presentation");
    assert!(outcome.video.is_file());
    assert!(outcome.directory.join("manifest.json").is_file());
    assert!(outcome.directory.join("presentation-map.jsonl").is_file());
    assert!(outcome.directory.join("annotations.ass").is_file());
    assert!(
        fs_err::read_to_string(outcome.directory.join("annotations.ass"))
            .expect("read generated annotations")
            .contains("frame 7 source 11")
    );

    let probed = probe_delivery_video(&outcome.directory).expect("probe delivery video");
    assert_eq!(probed["streams"][0]["width"].as_u64(), Some(64));
    assert_eq!(probed["streams"][0]["height"].as_u64(), Some(64));

    let manifest_bytes =
        fs_err::read(outcome.directory.join("manifest.json")).expect("read manifest");

    let manifest: PresentationManifest =
        serde_json::from_slice(&manifest_bytes).expect("parse manifest");
    assert_eq!(manifest.plan.output_frame_count, plan.output_frame_count);
    assert!(!manifest.output_video_hash.is_empty());
    assert!(!manifest.members.is_empty());
    assert!(outcome.directory.join("branding.txt").is_file());

    let staged_regular = outcome.directory.join("fonts/JetBrainsMono-Regular.ttf");
    assert_eq!(
        fs_err::read(staged_regular).expect("read staged regular font"),
        termtrace_render::semantic_font_set()
            .expect("semantic font set")
            .regular_face_bytes()
    );

    for unexpected in [
        "JetBrainsMono-Bold.ttf",
        "JetBrainsMono-Italic.ttf",
        "JetBrainsMono-BoldItalic.ttf",
        "SymbolsNerdFont-Regular.ttf",
    ] {
        assert!(!outcome.directory.join("fonts").join(unexpected).exists());
    }

    assert!(
        fs_err::read_to_string(outcome.directory.join("source-frame-hashes.framemd5"))
            .expect("read decoded source hashes")
            .contains("#format: frame checksums")
    );

    let preview_outcome = preview(
        &plan,
        temporary.path().join("preview"),
        ArtifactSourceKind::NativeReplay,
        PreviewOptions {
            columns: 2,
            tile_width: 80,
            max_frames: 4,
            change_only: true,
            preview_width: 160,
        },
    )
    .expect("render preview");
    assert!(preview_outcome.contact_sheet.is_file());
    assert!(preview_outcome.video.is_file());
    assert!(preview_outcome.directory.join("manifest.json").is_file());
}

#[test]
fn semantic_change_filters_retain_state_provenance_and_hold() {
    let plan = PresentationPlan {
        fps: 24,
        source_width: 80,
        source_height: 40,
        source_geometry: TerminalGeometryReport {
            cols: 10,
            rows: 2,
            cell_width: 8,
            cell_height: 20,
            text_width: 80,
            text_height: 40,
        },
        output_frame_count: 6,
        change_visualization: Some(ChangeVisualization {
            source: ChangeSource::SemanticCells,
            mode: ChangeMode::Outline,
            hold_frames: 2,
            pixel_threshold: None,
        }),
        change_frames: vec![NormalizedChangeFrame {
            state_id: 7,
            state_hash: "a".repeat(64),
            source_frame: 2,
            output_frames: vec![2],
            changed_regions: vec![ChangeRegion {
                x: 8,
                y: 0,
                width: 8,
                height: 20,
            }],
            dirty_rows: vec![0],
            evidence_level: "semantic_scheduled_for_frame".to_owned(),
        }],
        ..PresentationPlan::default()
    };

    let mut filters = Vec::new();
    let output =
        append_change_visualization(&mut filters, &plan, "input").expect("build semantic overlay");

    let mut change_states = ChangeStates::new(&plan);
    for frame in 0..6 {
        assert_eq!(
            change_states.at(frame),
            if (2..=4).contains(&frame) { vec![7] } else { Vec::new() }
        );
    }

    let rendered = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=black:s=80x40:r=24",
        ])
        .args([
            "-filter_complex",
            &filters.join(";").replace("[input]", "[0:v]"),
        ])
        .args(["-map", &format!("[{output}]"), "-frames:v", "6"])
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"])
        .output()
        .expect("render semantic overlay with FFmpeg");
    assert!(
        rendered.status.success(),
        "{}",
        String::from_utf8_lossy(&rendered.stderr)
    );

    let frames = rendered
        .stdout
        .as_chunks::<{ 80 * 40 * 3 }>()
        .0
        .iter()
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), 6);

    for (index, frame) in frames.iter().enumerate() {
        let outline = &frame[(8 * 3)..(9 * 3)];

        assert_eq!(
            outline.iter().any(|component| return *component != 0),
            (2..=4).contains(&index),
            "overlay pixels at frame {index}"
        );
        assert_eq!(&frame[..3], &[0, 0, 0], "outside overlay at frame {index}");
    }
}

#[test]
fn transform_geometry_is_ordered_bounded_and_even() {
    let edit = EditPlan {
        transforms: vec![
            PixelTransform::Crop {
                x: 8,
                y: 4,
                width: 32,
                height: 24,
            },
            PixelTransform::Zoom {
                numerator: 2,
                denominator: 1,
            },
            PixelTransform::Callout {
                x: 2,
                y: 2,
                width: 20,
                height: 10,
                label: None,
            },
        ],
        ..EditPlan::default()
    };
    assert_eq!(
        validate_transform_geometry(&edit, 80, 40, false).expect("valid transforms"),
        (64, 48)
    );
    assert_eq!(
        validate_transform_geometry(&EditPlan::default(), 705, 339, false)
            .expect("odd source canvas"),
        (706, 340)
    );

    let invalid = EditPlan {
        transforms: vec![
            PixelTransform::Crop {
                x: 0,
                y: 0,
                width: 32,
                height: 24,
            },
            PixelTransform::CursorMask,
        ],
        ..EditPlan::default()
    };
    assert!(validate_transform_geometry(&invalid, 80, 40, false).is_err());
}

#[test]
fn facade_render_configuration_survives_normalization() {
    let temporary = tempfile::TempDir::new().expect("temporary session");
    let session = temporary.path().join("session");
    let options = RecordOptions {
        failure_policy: RecordingFailurePolicy::Stop,
        output_directory: session.clone(),
        creation_alias: None,
        lineage: None,
        import_provenance: None,
        tmux_pane: None,
        command: vec!["/bin/printf".into(), "normalization".into()],
        working_directory: None,
        cols: 80,
        rows: 24,
        cell_width_px: 8,
        cell_height_px: 16,
        geometry_provenance: Default::default(),
        ghostty_profile: None,
        visual_profile: None,
        term: "xterm-256color".to_owned(),
        environment: Default::default(),
        colors: Default::default(),
        forward_stdin: false,
        output_is_terminal: false,
        continue_after_output_mirror_closes: false,
        durability_policy: Default::default(),
        provenance_policy: Default::default(),
        resource_limits: Default::default(),
    };

    record_with_output(&options, &mut io::sink()).expect("record completed evidence");

    let log = EventLog::read(session.join("events.jsonl")).expect("read completed evidence");
    let end = log.events.last().expect("terminal event").monotonic_ns;
    let edit = EditPlan {
        version: EDIT_PLAN_VERSION,
        clips: vec![EditClip {
            from: EditSelector {
                monotonic_ns: Some(0),
                ..EditSelector::default()
            },
            to: EditSelector {
                monotonic_ns: Some(end),
                ..EditSelector::default()
            },
            speed: RationalSpeed::default(),
            hold_ms: 1_000,
            caption: None,
        }],
        delivery: PresentationDelivery {
            codec: "h264_rgb".to_owned(),
            pixel_format: "rgb24".to_owned(),
            crf: 0,
            encoder_preset: "veryslow".to_owned(),
        },
        transforms: vec![PixelTransform::Resize {
            width: 1_920,
            height: 1_080,
        }],
        render_config: Some(VideoRenderConfig {
            preset: "lossless".to_owned(),
            renderer: "semantic".to_owned(),
            fps: 60,
            resolution: Some([1_920, 1_080]),
            scale: None,
            start_marker: Some("demo".to_owned()),
            end_marker: Some("done".to_owned()),
            trim_idle: true,
            idle_threshold_ms: Some(2_000),
            hold_start_ms: 500,
            hold_end_ms: 1_000,
            cursor_style: "hidden".to_owned(),
        }),
        ..EditPlan::default()
    };

    validate_edit_plan(&edit).expect("facade edit plan should validate");

    assert_eq!(
        validate_transform_geometry(&edit, 800, 600, false).expect("resize should be exact"),
        (1_920, 1_080)
    );

    let normalized = plan_with_source(
        &session,
        &edit,
        PresentationSourceRequest::Semantic {
            fps: 60,
            raster_profile: SemanticRasterProfile::Direct,
        },
    )
    .expect("normalize completed semantic evidence");

    let expected_source =
        semantic_video::plan(&session, &log, 60, 0, end, SemanticRasterProfile::Direct)
            .expect("legacy semantic source plan");

    let PresentationSource::Semantic {
        plan: actual_source,
    } = &normalized.source
    else {
        panic!("semantic source expected");
    };

    assert_eq!(*actual_source, expected_source);
    assert_eq!(normalized.render_config, edit.render_config);
    assert_eq!(
        (normalized.output_width, normalized.output_height),
        (1_920, 1_080)
    );
    assert_eq!(normalized.delivery.crf, 0);
    assert_eq!(normalized.delivery.pixel_format, "rgb24");
}

#[test]
fn cursor_masks_coalesce_only_consecutive_identical_regions() {
    let make = |output_frame, x| {
        return CursorMaskFrame {
            output_frame,
            source_frame: output_frame,
            state_id: output_frame,
            state_hash: "a".repeat(64),
            region: ChangeRegion {
                x,
                y: 0,
                width: 2,
                height: 16,
            },
            evidence_level: "semantic_scheduled_for_frame".to_owned(),
        };
    };
    assert_eq!(
        cursor_mask_ranges(&[make(0, 4), make(1, 4), make(2, 8)]),
        vec![
            (
                ChangeRegion {
                    x: 4,
                    y: 0,
                    width: 2,
                    height: 16
                },
                0,
                1
            ),
            (
                ChangeRegion {
                    x: 8,
                    y: 0,
                    width: 2,
                    height: 16
                },
                2,
                2
            )
        ]
    );
}

#[test]
fn preview_selection_is_bounded_deterministic_and_change_aware() {
    let plan = PresentationPlan {
        output_frame_count: 10,
        change_visualization: Some(ChangeVisualization {
            source: ChangeSource::SemanticCells,
            mode: ChangeMode::Outline,
            hold_frames: 1,
            pixel_threshold: None,
        }),
        change_frames: vec![NormalizedChangeFrame {
            state_id: 1,
            state_hash: "a".repeat(64),
            source_frame: 3,
            output_frames: vec![3, 8],
            changed_regions: Vec::new(),
            dirty_rows: Vec::new(),
            evidence_level: "semantic_scheduled_for_frame".to_owned(),
        }],
        ..PresentationPlan::default()
    };
    let selected = select_preview_frames(
        &plan,
        PreviewOptions {
            max_frames: 3,
            change_only: true,
            ..PreviewOptions::default()
        },
    )
    .expect("select changes");
    assert_eq!(selected, vec![3, 4, 9]);

    let dense = PresentationPlan {
        output_frame_count: u64::MAX,
        ..PresentationPlan::default()
    };
    let options = PreviewOptions {
        max_frames: 3,
        ..PreviewOptions::default()
    };
    assert_eq!(
        select_preview_frames(&dense, options).expect("sample huge frame range"),
        vec![0, (u64::MAX - 1) / 2, u64::MAX - 1]
    );

    let encoded = PresentationPlan {
        change_visualization: Some(ChangeVisualization {
            source: ChangeSource::EncodedPixels,
            mode: ChangeMode::Outline,
            hold_frames: 1,
            pixel_threshold: None,
        }),
        ..dense
    };
    assert_eq!(
        select_preview_frames(
            &encoded,
            PreviewOptions {
                change_only: true,
                ..options
            }
        )
        .expect("sample encoded changes"),
        vec![1, 1 + (u64::MAX - 2) / 2, u64::MAX - 1]
    );
    assert_eq!(
        select_preview_frames(
            &encoded,
            PreviewOptions {
                max_frames: 1,
                change_only: true,
                ..options
            }
        )
        .expect("sample single encoded change"),
        vec![1]
    );
}

#[test]
fn annotations_anchor_to_the_transformed_output_canvas() {
    let annotation = |annotation_index, anchor| {
        return NormalizedAnnotation {
            annotation_index,
            output_start_frame: 0,
            output_end_frame: 1,
            text: Some("label".to_owned()),
            template: None,
            position: AnnotationPosition { anchor, x: 0, y: 0 },
            style: AnnotationStyle::default(),
            z_order: 0,
        };
    };
    let plan = PresentationPlan {
        fps: 24,
        source_width: 120,
        source_height: 64,
        output_width: 60,
        output_height: 32,
        annotations: vec![
            annotation(0, AnnotationAnchor::BottomLeft),
            annotation(1, AnnotationAnchor::BottomRight),
            annotation(2, AnnotationAnchor::Center),
        ],
        ..PresentationPlan::default()
    };
    let ass = generated_ass(&plan).expect("generated ASS");
    assert!(ass.contains("PlayResX: 60\nPlayResY: 32\n"), "{ass}");
    assert!(ass.contains("{\\an1\\pos(0,32)}label"), "{ass}");
    assert!(ass.contains("{\\an3\\pos(60,32)}label"), "{ass}");
    assert!(ass.contains("{\\an5\\pos(30,16)}label"), "{ass}");
}

#[test]
fn validate_ass_resource_accepts_valid_file_and_rejects_invalid() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let valid_ass = temporary.path().join("valid.ass");
    fs_err::write(
        &valid_ass,
        "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Hello world\n",
    )
    .expect("write valid ASS");
    assert!(validate_ass_resource(&valid_ass).is_ok());

    let invalid_ass = temporary.path().join("invalid.ass");
    fs_err::write(&invalid_ass, "plain text without sections").expect("write invalid ASS");
    assert!(validate_ass_resource(&invalid_ass).is_err());
}
