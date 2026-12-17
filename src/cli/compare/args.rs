use crate::cli::frame::args::{is_video_output, FrameRendererArg, FrameStyleArgs, VideoOutputArgs};
use clap::{Args, ValueEnum};
use miette::Result as MietteResult;
use std::path::PathBuf;
use termtrace_model::artifact::compare::{CompareCrop, CompareLayout, CompareSettings};
use termtrace_service::artifacts::CompareVideoMarkers;

#[derive(Debug, Args)]
pub(in crate::cli) struct CompareArgs {
    /// First capture PNG or completed session.
    pub(in crate::cli) before: PathBuf,
    /// Second capture PNG or completed session.
    pub(in crate::cli) after: PathBuf,
    /// Comparison PNG/WebP, or `.mp4`, `.gif`, or `.webm` video of two sessions.
    #[arg(short = 'o', long, required_unless_present = "clipboard")]
    pub(in crate::cli) out: Option<PathBuf>,
    /// First session's state marker, or `end` for the latest presented state; PNG output only.
    #[arg(long = "a-at", value_name = "MARKER|end")]
    pub(in crate::cli) a_at: Option<String>,
    /// Second session's state marker, or `end` for the latest presented state; PNG output only.
    #[arg(long = "b-at", value_name = "MARKER|end")]
    pub(in crate::cli) b_at: Option<String>,
    /// First session video start marker.
    #[arg(long = "a-from", value_name = "MARKER")]
    pub(in crate::cli) a_from: Option<String>,
    /// First session video end marker.
    #[arg(long = "a-to", value_name = "MARKER")]
    pub(in crate::cli) a_to: Option<String>,
    /// Second session video start marker.
    #[arg(long = "b-from", value_name = "MARKER")]
    pub(in crate::cli) b_from: Option<String>,
    /// Second session video end marker.
    #[arg(long = "b-to", value_name = "MARKER")]
    pub(in crate::cli) b_to: Option<String>,
    /// Window arrangement.
    #[arg(long, value_enum, default_value_t = CompareLayoutArg::Side)]
    pub(in crate::cli) layout: CompareLayoutArg,
    /// Canvas width above which `auto` switches to stacked windows.
    #[arg(long, default_value_t = 3840)]
    pub(in crate::cli) max_width: u32,
    /// Shared grid crop.
    #[arg(long, value_enum, default_value_t = CompareCropArg::None)]
    pub(in crate::cli) crop: CompareCropArg,
    /// Rows with content kept above and below changed rows.
    #[arg(long, default_value_t = 2)]
    pub(in crate::cli) context: u16,
    /// Collapse runs of more than this many empty rows in the shared crop.
    #[arg(long, value_name = "N")]
    pub(in crate::cli) collapse_blank: Option<u16>,
    /// Drop trailing columns that are empty in both recording grids.
    #[arg(long)]
    pub(in crate::cli) trim_columns: bool,
    /// Pad the shorter window with its own terminal background.
    #[arg(long)]
    pub(in crate::cli) match_height: bool,
    /// Title above the first window.
    #[arg(long)]
    pub(in crate::cli) before_title: Option<String>,
    /// Title above the second window.
    #[arg(long)]
    pub(in crate::cli) after_title: Option<String>,
    /// Empty space between the two window cards in points.
    #[arg(long, default_value_t = 24.0)]
    pub(in crate::cli) gap: f32,
    #[command(flatten)]
    pub(in crate::cli) video: VideoOutputArgs,
    #[command(flatten)]
    pub(in crate::cli) style: FrameStyleArgs,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(in crate::cli) enum CompareLayoutArg {
    /// Place the windows beside each other.
    Side,
    /// Place the windows above each other.
    Stack,
    /// Side unless the canvas exceeds `--max-width`.
    Auto,
}

impl From<CompareLayoutArg> for CompareLayout {
    fn from(value: CompareLayoutArg) -> Self {
        return match value {
            CompareLayoutArg::Side => Self::Side,
            CompareLayoutArg::Stack => Self::Stack,
            CompareLayoutArg::Auto => Self::Auto,
        };
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(in crate::cli) enum CompareCropArg {
    /// Keep every recorded row.
    None,
    /// Keep rows that differ in text or style, plus context.
    Changed,
}

impl From<CompareCropArg> for CompareCrop {
    fn from(value: CompareCropArg) -> Self {
        return match value {
            CompareCropArg::None => Self::None,
            CompareCropArg::Changed => Self::Changed,
        };
    }
}

impl CompareArgs {
    pub(in crate::cli) fn video_markers(&self) -> Result<Option<CompareVideoMarkers>, String> {
        let is_video = self.out.as_deref().is_some_and(is_video_output);
        if !is_video {
            self.video.reject_for_png(&[
                ("--a-from", self.a_from.is_some()),
                ("--a-to", self.a_to.is_some()),
                ("--b-from", self.b_from.is_some()),
                ("--b-to", self.b_to.is_some()),
            ])?;
            return Ok(None);
        }

        if self.a_at.is_some() || self.b_at.is_some() {
            return Err("--a-at and --b-at apply only to PNG/WebP output; use --a-from, --a-to, --b-from, and --b-to for a video".to_owned());
        }

        if self.collapse_blank.is_some() {
            return Err("video compare does not support --collapse-blank".to_owned());
        }

        if self.style.clipboard {
            return Err("--clipboard applies only to still image output, not video".to_owned());
        }

        if self.style.renderer == FrameRendererArg::Semantic {
            return Err("video compare does not support --renderer semantic".to_owned());
        }

        if self.style.scale.is_some() {
            return Err("video compare does not support --scale".to_owned());
        }

        if self.style.system_fonts {
            return Err("video compare does not support --system-fonts".to_owned());
        }

        if self.style.hide_cursor {
            return Err("video compare does not support --hide-cursor".to_owned());
        }

        if self.style.inner_padding.is_some() {
            return Err("video compare does not support --inner-padding".to_owned());
        }

        if self.style.auto_title {
            return Err("video compare does not support --auto-title".to_owned());
        }
        return Ok(Some(CompareVideoMarkers {
            a_from: self.a_from.clone(),
            a_to: self.a_to.clone(),
            b_from: self.b_from.clone(),
            b_to: self.b_to.clone(),
            fps: self.video.fps,
            gif_loop: self.video.gif_loop.map(Into::into),
            hold_start_ms: self.video.hold_start_ms()?,
            hold_end_ms: self.video.hold_end_ms()?,
            preview_frames_dir: self.video.preview_frames_dir.clone(),
        }));
    }

    pub(in crate::cli) fn into_settings(self) -> MietteResult<CompareSettings> {
        return Ok(CompareSettings {
            layout: self.layout.into(),
            max_width: self.max_width,
            crop: self.crop.into(),
            context: self.context,
            collapse_blank: self.collapse_blank,
            trim_columns: self.trim_columns,
            match_height: self.match_height,
            before_title: self
                .before_title
                .unwrap_or_else(|| return "Before".to_owned()),
            after_title: self
                .after_title
                .unwrap_or_else(|| return "After".to_owned()),
            gap_points: self.gap,
            frame: self.style.into_settings()?,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use termtrace_model::artifact::{derivative::GifLoop, frame::FramePreset};

    #[derive(Debug, Parser)]
    struct Harness {
        #[command(flatten)]
        args: CompareArgs,
    }

    fn parse(extra: &[&str]) -> MietteResult<CompareSettings> {
        let mut argv = vec!["compare", "a.png", "b.png", "-o", "out.png"];
        argv.extend_from_slice(extra);
        let harness = Harness::try_parse_from(argv).expect("parse compare arguments");
        return harness.args.into_settings();
    }

    #[test]
    fn defaults_use_side_layout_and_before_after_titles() {
        let settings = parse(&[]).expect("default compare settings");
        assert_eq!(settings.layout, CompareLayout::Side);
        assert_eq!(settings.before_title, "Before");
        assert_eq!(settings.after_title, "After");
        assert_eq!(settings.context, 2);
        assert_eq!(settings.collapse_blank, None);
        assert!(!settings.trim_columns);
        assert_eq!(settings.gap_points, 24.0);
        assert_eq!(settings.max_width, 3840);
    }

    #[test]
    fn explicit_titles_layout_and_crop_are_applied() {
        let settings = parse(&[
            "--layout",
            "stack",
            "--crop",
            "changed",
            "--context",
            "4",
            "--collapse-blank",
            "1",
            "--before-title",
            "Old",
            "--after-title",
            "New",
            "--gap",
            "8",
        ])
        .expect("explicit compare settings");
        assert_eq!(settings.layout, CompareLayout::Stack);
        assert_eq!(settings.crop, CompareCrop::Changed);
        assert_eq!(settings.context, 4);
        assert_eq!(settings.collapse_blank, Some(1));
        assert_eq!(settings.before_title, "Old");
        assert_eq!(settings.after_title, "New");
        assert_eq!(settings.gap_points, 8.0);
    }

    fn markers(extra: &[&str]) -> Result<Option<CompareVideoMarkers>, String> {
        let argv = ["compare", "a", "b"].iter().chain(extra);
        let harness = Harness::try_parse_from(argv).expect("parse compare arguments");
        return harness.args.video_markers();
    }

    #[test]
    fn png_output_rejects_video_markers_and_timing() {
        assert_eq!(markers(&["-o", "out.png", "--a-at", "end"]), Ok(None));
        let error = markers(&["-o", "out.png", "--b-to", "end", "--hold-end", "1s"])
            .expect_err("video flags on a PNG must fail");
        assert!(error.contains("--b-to"), "{error}");
        assert!(error.contains("--hold-end"), "{error}");
    }

    #[test]
    fn video_output_rejects_state_markers_and_collapse_blank() {
        let error =
            markers(&["-o", "out.webm", "--b-at", "end"]).expect_err("--b-at on a video must fail");
        assert!(error.contains("--b-at"), "{error}");
        let error = markers(&["-o", "out.mp4", "--collapse-blank", "1"])
            .expect_err("--collapse-blank on a video must fail");
        assert!(error.contains("--collapse-blank"), "{error}");
    }

    #[test]
    fn video_output_carries_pane_markers_and_timing() {
        let video = markers(&[
            "-o",
            "out.gif",
            "--a-from",
            "start",
            "--b-to",
            "end",
            "--fps",
            "12",
            "--hold-start",
            "100ms",
            "--gif-loop",
            "infinite",
        ])
        .expect("video markers")
        .expect("video output");
        assert_eq!(video.a_from.as_deref(), Some("start"));
        assert_eq!(video.a_to, None);
        assert_eq!(video.b_to.as_deref(), Some("end"));
        assert_eq!(video.fps, Some(12));
        assert_eq!(video.hold_start_ms, Some(100));
        assert_eq!(video.hold_end_ms, None);
        assert_eq!(video.gif_loop, Some(GifLoop::Infinite));
    }

    #[test]
    fn frame_style_flags_reach_the_shared_frame() {
        let settings = parse(&["--preset", "macos-rings", "--radius", "4"]).expect("frame style");
        assert_eq!(settings.frame.preset, FramePreset::MacosRings);
        assert_eq!(settings.frame.radius_points, Some(4.0));
    }
}
