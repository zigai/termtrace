use crate::cli::{
    artifacts::args::GifLoopArg,
    frame::config::{merge_frame_settings, parse_frame_json_arg, resolve_user_config_settings},
    parsers::{parse_derivative_video_fps, parse_media_hold_duration},
};
use clap::{Args, ValueEnum};
use miette::Result as MietteResult;
use std::{
    path::{Path, PathBuf},
    str::FromStr as _,
    time::Duration,
};
use termtrace_model::artifact::frame::{
    FrameAspect, FrameBackground, FrameCanvas, FrameCrop, FrameEdge, FrameGradient, FramePosition,
    FramePreset, FrameRenderer, FrameRowRange, FrameSettings, FrameShadow, FrameShadowLayer,
    FrameTitleAlign, FrameTitleFont, FrameWindow,
};
use termtrace_service::artifacts::{FrameCaptureOptions, FrameVideoOptions};

#[derive(Debug, Args)]
pub(in crate::cli) struct FrameArgs {
    /// Capture PNG or live/completed session.
    pub(in crate::cli) input: PathBuf,
    /// Framed PNG/WebP, or `.mp4`, `.gif`, or `.webm` video of a session.
    #[arg(short = 'o', long, required_unless_present = "clipboard")]
    pub(in crate::cli) out: Option<PathBuf>,
    /// Session state marker, or `end` for the latest presented state; still image output only.
    #[arg(long, value_name = "MARKER|end")]
    pub(in crate::cli) at: Option<String>,
    /// Video start marker.
    #[arg(long, value_name = "MARKER")]
    pub(in crate::cli) from: Option<String>,
    /// Video end marker.
    #[arg(long, value_name = "MARKER")]
    pub(in crate::cli) to: Option<String>,
    /// Remove child-output gaps longer than two seconds from the video.
    #[arg(long)]
    pub(in crate::cli) trim_idle: bool,
    #[command(flatten)]
    pub(in crate::cli) video: VideoOutputArgs,
    /// Title text.
    #[arg(long)]
    pub(in crate::cli) title: Option<String>,
    /// Drop empty rows and columns at all four grid edges.
    #[arg(long)]
    pub(in crate::cli) trim: bool,
    /// Crop the larger empty grid margin on each axis to the smaller one.
    #[arg(long)]
    pub(in crate::cli) balance: bool,
    /// Keep at most this many rows from a run of empty grid rows.
    #[arg(long, value_name = "N")]
    pub(in crate::cli) collapse_blank: Option<u16>,
    /// Recorded row range as `START..END`.
    #[arg(long, value_name = "START..END", value_parser = parse_rows)]
    pub(in crate::cli) rows: Option<FrameRowRange>,
    /// Spotlight a recorded row range as `START..END`, dimming all other rows.
    #[arg(long, value_name = "START..END", value_parser = parse_rows)]
    pub(in crate::cli) highlight_rows: Option<FrameRowRange>,
    /// Canvas: `auto`, an aspect ratio like `16:9`, or a fixed pixel width like `1600`.
    #[arg(long, value_parser = parse_canvas)]
    pub(in crate::cli) canvas: Option<FrameCanvas>,
    /// Window placement on a non-auto canvas.
    #[arg(long, value_enum)]
    pub(in crate::cli) position: Option<FramePositionArg>,
    #[command(flatten)]
    pub(in crate::cli) style: FrameStyleArgs,
}

#[derive(Debug, Args)]
pub(in crate::cli) struct VideoOutputArgs {
    /// Video frame rate; defaults to 15 for GIF and 30 otherwise.
    #[arg(long, value_parser = parse_derivative_video_fps)]
    pub(in crate::cli) fps: Option<u16>,
    /// Hold the first video frame for this long.
    #[arg(long, value_parser = parse_media_hold_duration)]
    pub(in crate::cli) hold_start: Option<Duration>,
    /// Hold the final video frame for this long.
    #[arg(long, value_parser = parse_media_hold_duration)]
    pub(in crate::cli) hold_end: Option<Duration>,
    /// GIF loop policy (infinite by default); GIF output only.
    #[arg(long, value_enum)]
    pub(in crate::cli) gif_loop: Option<GifLoopArg>,
    /// Directory that receives the first, middle, and last composed video frames as PNGs.
    #[arg(long, value_name = "DIR")]
    pub(in crate::cli) preview_frames_dir: Option<PathBuf>,
}

impl VideoOutputArgs {
    pub(in crate::cli) fn hold_start_ms(&self) -> Result<Option<u64>, String> {
        return hold_millis(self.hold_start, "--hold-start");
    }

    pub(in crate::cli) fn hold_end_ms(&self) -> Result<Option<u64>, String> {
        return hold_millis(self.hold_end, "--hold-end");
    }

    pub(in crate::cli) fn reject_for_png(&self, markers: &[(&str, bool)]) -> Result<(), String> {
        let given = [
            ("--fps", self.fps.is_some()),
            ("--hold-start", self.hold_start.is_some()),
            ("--hold-end", self.hold_end.is_some()),
            ("--gif-loop", self.gif_loop.is_some()),
            ("--preview-frames-dir", self.preview_frames_dir.is_some()),
        ]
        .iter()
        .chain(markers)
        .filter_map(|&(flag, given)| return given.then_some(flag))
        .collect::<Vec<_>>();

        if given.is_empty() {
            return Ok(());
        }
        return Err(format!(
            "video flags {} require an .mp4, .gif, or .webm output",
            given.join(", ")
        ));
    }
}

fn hold_millis(hold: Option<Duration>, flag: &str) -> Result<Option<u64>, String> {
    return hold
        .map(|hold| {
            return u64::try_from(hold.as_millis())
                .map_err(|_overflow| return format!("{flag} is too large"));
        })
        .transpose();
}

pub(in crate::cli) fn is_video_output(path: &Path) -> bool {
    return path.extension().is_some_and(|extension| {
        return ["mp4", "gif", "webm"]
            .iter()
            .any(|video| return extension.eq_ignore_ascii_case(video));
    });
}

#[derive(Debug, Args)]
#[expect(clippy::struct_excessive_bools, reason = "Independent CLI flags")]
pub(in crate::cli) struct FrameStyleArgs {
    /// Preset applied before every explicit setting (defaults to `macos`, or user config).
    #[arg(long, value_enum)]
    pub(in crate::cli) preset: Option<FramePresetArg>,
    /// Named preset from `$XDG_CONFIG_HOME/termtrace/frame.json` (`~/.config/termtrace/frame.json`).
    #[arg(long, value_name = "NAME", conflicts_with = "no_config")]
    pub(in crate::cli) user_preset: Option<String>,
    /// Ignore `$XDG_CONFIG_HOME/termtrace/frame.json`.
    #[arg(long)]
    pub(in crate::cli) no_config: bool,
    /// Base frame settings JSON or `@PATH` applied before explicit CLI flags.
    #[arg(long, value_name = "JSON|@PATH")]
    pub(in crate::cli) frame_settings: Option<String>,
    /// Session capture backend for still frames (`native` Ghostty or `semantic` deterministic renderer).
    #[arg(long, value_enum, default_value_t = FrameRendererArg::Native)]
    pub(in crate::cli) renderer: FrameRendererArg,
    /// Integer display scale (`1..=4`) for semantic rendering or unprofiled native captures.
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=4))]
    pub(in crate::cli) scale: Option<u16>,
    /// Allow installed system fonts as fallback for semantic rendering (CJK, emoji).
    #[arg(long)]
    pub(in crate::cli) system_fonts: bool,
    /// Populate the title from the session's OSC terminal title when `--title` is omitted.
    #[arg(long)]
    pub(in crate::cli) auto_title: bool,
    /// Hide the terminal cursor before framing.
    #[arg(long)]
    pub(in crate::cli) hide_cursor: bool,
    /// Symmetric terminal-background padding in points added around the capture inside the window card.
    #[arg(long, value_name = "PT")]
    pub(in crate::cli) inner_padding: Option<f32>,
    /// Copy the rendered PNG image to the system clipboard (`wl-copy` or `xclip`).
    #[arg(long)]
    pub(in crate::cli) clipboard: bool,
    /// Window chrome, overriding the preset.
    #[arg(long, value_enum)]
    pub(in crate::cli) window: Option<FrameWindowArg>,
    /// Title horizontal alignment inside the title bar.
    #[arg(long, value_enum)]
    pub(in crate::cli) title_align: Option<FrameTitleAlignArg>,
    /// Installed title font family.
    #[arg(long)]
    pub(in crate::cli) title_font: Option<String>,
    /// Title font size in points.
    #[arg(long)]
    pub(in crate::cli) title_font_size: Option<f32>,
    /// Title font CSS weight from 1 through 1000.
    #[arg(long)]
    pub(in crate::cli) title_font_weight: Option<u16>,
    /// Title text `#RRGGBB` or `#RRGGBBAA` color.
    #[arg(long)]
    pub(in crate::cli) title_color: Option<String>,
    /// Title bar `#RRGGBB` or `#RRGGBBAA` color; omitted samples the capture.
    #[arg(long)]
    pub(in crate::cli) titlebar_color: Option<String>,
    /// Title bar height in points, overriding the window style's default.
    #[arg(long)]
    pub(in crate::cli) titlebar_height: Option<f32>,
    /// Title bar bottom divider `#RRGGBB` or `#RRGGBBAA` color.
    #[arg(long)]
    pub(in crate::cli) titlebar_divider_color: Option<String>,
    /// Title bar bottom divider width in pixels; zero disables the divider.
    #[arg(long)]
    pub(in crate::cli) titlebar_divider_width: Option<f32>,
    /// Window corner radius in points.
    #[arg(long)]
    pub(in crate::cli) radius: Option<f32>,
    /// Inside edge `#RRGGBB` or `#RRGGBBAA` color.
    #[arg(long)]
    pub(in crate::cli) edge_color: Option<String>,
    /// Inside edge width in pixels; zero disables the edge.
    #[arg(long)]
    pub(in crate::cli) edge_width: Option<f32>,
    /// Outer hairline `#RRGGBB` or `#RRGGBBAA` color.
    #[arg(long)]
    pub(in crate::cli) outer_edge_color: Option<String>,
    /// Outer hairline width in pixels; zero disables the outer edge.
    #[arg(long)]
    pub(in crate::cli) outer_edge_width: Option<f32>,
    /// Window shadow.
    #[arg(long, value_enum)]
    pub(in crate::cli) shadow: Option<FrameShadowArg>,
    /// Custom shadow Gaussian blur radius in points; zero renders a hard shadow.
    #[arg(long)]
    pub(in crate::cli) shadow_blur: Option<f32>,
    /// Custom shadow horizontal offset in points; defaults to zero.
    #[arg(long, allow_hyphen_values = true)]
    pub(in crate::cli) shadow_offset_x: Option<f32>,
    /// Custom shadow downward offset in points.
    #[arg(long, allow_hyphen_values = true)]
    pub(in crate::cli) shadow_offset_y: Option<f32>,
    /// Custom shadow opacity from 0 through 1.
    #[arg(long)]
    pub(in crate::cli) shadow_opacity: Option<f32>,
    /// Custom shadow `#RRGGBB` or `#RRGGBBAA` color; defaults to `#000000`.
    #[arg(long)]
    pub(in crate::cli) shadow_color: Option<String>,
    /// Empty canvas margin in points.
    #[arg(long)]
    pub(in crate::cli) padding: Option<f32>,
    /// Canvas fill: `transparent` or `#RRGGBB`/`#RRGGBBAA`.
    #[arg(long, value_parser = parse_background, conflicts_with_all = ["background_top", "background_bottom", "background_angle"])]
    pub(in crate::cli) background: Option<FrameBackground>,
    /// Start `#RRGGBB`/`#RRGGBBAA` color of a linear background gradient.
    #[arg(long, requires = "background_bottom")]
    pub(in crate::cli) background_top: Option<String>,
    /// End `#RRGGBB`/`#RRGGBBAA` color of a linear background gradient.
    #[arg(long, requires = "background_top")]
    pub(in crate::cli) background_bottom: Option<String>,
    /// CSS linear-gradient angle in degrees (`180` top-to-bottom, `90` left-to-right).
    #[arg(long, requires_all = ["background_top", "background_bottom"], allow_hyphen_values = true)]
    pub(in crate::cli) background_angle: Option<f32>,
    /// Capture DPI used to turn points into pixels.
    #[arg(long)]
    pub(in crate::cli) dpi: Option<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(in crate::cli) enum FrameRendererArg {
    /// Real Ghostty pixels captured on a private headless display.
    Native,
    /// Fast deterministic semantic renderer using bundled fonts (and optional system fallback).
    Semantic,
}

impl From<FrameRendererArg> for FrameRenderer {
    fn from(value: FrameRendererArg) -> Self {
        return match value {
            FrameRendererArg::Native => Self::Native,
            FrameRendererArg::Semantic => Self::Semantic,
        };
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(in crate::cli) enum FramePresetArg {
    /// Filled macOS traffic lights.
    Macos,
    /// Hollow traffic-light rings.
    MacosRings,
    /// Monochrome muted traffic lights.
    MacosMuted,
    /// macOS traffic lights with an active title tab pill.
    MacosTab,
    /// GNOME Libadwaita header bar.
    Adwaita,
    /// Windows 11 Fluent header bar.
    Windows,
    /// KDE Breeze title bar.
    Breeze,
    /// KDE Klassy Fluent title bar.
    Klassy,
    /// Slim OS-neutral header bar with no buttons.
    Minimal,
    /// Frameless tiling-WM card with an accent border.
    Tiling,
    /// No window chrome.
    None,
}

impl From<FramePresetArg> for FramePreset {
    fn from(value: FramePresetArg) -> Self {
        return match value {
            FramePresetArg::Macos => Self::Macos,
            FramePresetArg::MacosRings => Self::MacosRings,
            FramePresetArg::MacosMuted => Self::MacosMuted,
            FramePresetArg::MacosTab => Self::MacosTab,
            FramePresetArg::Adwaita => Self::Adwaita,
            FramePresetArg::Windows => Self::Windows,
            FramePresetArg::Breeze => Self::Breeze,
            FramePresetArg::Klassy => Self::Klassy,
            FramePresetArg::Minimal => Self::Minimal,
            FramePresetArg::Tiling => Self::Tiling,
            FramePresetArg::None => Self::None,
        };
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(in crate::cli) enum FrameWindowArg {
    /// Filled macOS traffic lights.
    Macos,
    /// Hollow traffic-light rings.
    MacosRings,
    /// Monochrome muted traffic lights.
    MacosMuted,
    /// macOS traffic lights with an active title tab pill.
    MacosTab,
    /// GNOME Libadwaita header bar.
    Adwaita,
    /// Windows 11 Fluent header bar.
    Windows,
    /// KDE Breeze header bar.
    Breeze,
    /// KDE Klassy Fluent header bar.
    Klassy,
    /// Slim header bar with no window buttons.
    Minimal,
    /// No title bar and no buttons.
    None,
}

impl From<FrameWindowArg> for FrameWindow {
    fn from(value: FrameWindowArg) -> Self {
        return match value {
            FrameWindowArg::Macos => Self::Macos,
            FrameWindowArg::MacosRings => Self::MacosRings,
            FrameWindowArg::MacosMuted => Self::MacosMuted,
            FrameWindowArg::MacosTab => Self::MacosTab,
            FrameWindowArg::Adwaita => Self::Adwaita,
            FrameWindowArg::Windows => Self::Windows,
            FrameWindowArg::Breeze => Self::Breeze,
            FrameWindowArg::Klassy => Self::Klassy,
            FrameWindowArg::Minimal => Self::Minimal,
            FrameWindowArg::None => Self::None,
        };
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(in crate::cli) enum FrameTitleAlignArg {
    /// Center the title across the window width.
    Center,
    /// Align the title to the left after any left-side controls.
    Left,
}

impl From<FrameTitleAlignArg> for FrameTitleAlign {
    fn from(value: FrameTitleAlignArg) -> Self {
        return match value {
            FrameTitleAlignArg::Center => Self::Center,
            FrameTitleAlignArg::Left => Self::Left,
        };
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(in crate::cli) enum FrameShadowArg {
    /// No shadow.
    None,
    /// Wide, soft shadow.
    Soft,
    /// Wider and darker shadow.
    Strong,
    /// One custom layer.
    Custom,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(in crate::cli) enum FramePositionArg {
    /// Center on both axes.
    Center,
    /// Top-left corner.
    TopLeft,
    /// Top-right corner.
    TopRight,
    /// Bottom-left corner.
    BottomLeft,
    /// Bottom-right corner.
    BottomRight,
}

impl From<FramePositionArg> for FramePosition {
    fn from(value: FramePositionArg) -> Self {
        return match value {
            FramePositionArg::Center => Self::Center,
            FramePositionArg::TopLeft => Self::TopLeft,
            FramePositionArg::TopRight => Self::TopRight,
            FramePositionArg::BottomLeft => Self::BottomLeft,
            FramePositionArg::BottomRight => Self::BottomRight,
        };
    }
}

impl FrameStyleArgs {
    pub(in crate::cli) fn capture_options(&self) -> FrameCaptureOptions {
        return FrameCaptureOptions {
            renderer: self.renderer.into(),
            scale: self.scale,
            system_font_fallback: self.system_fonts,
            overwrite: true,
        };
    }

    pub(in crate::cli) fn into_settings(self) -> MietteResult<FrameSettings> {
        let mut resolved =
            resolve_user_config_settings(self.no_config, self.user_preset.as_deref())?;

        if let Some(raw_json) = self.frame_settings.as_deref() {
            let parsed = parse_frame_json_arg(raw_json)?;
            merge_frame_settings(&mut resolved, parsed.settings, parsed.has_preset);
        }

        let window = self.window.map(FrameWindow::from);
        let title_align = self.title_align.map(FrameTitleAlign::from);
        let title_font = title_font(
            self.title_font,
            self.title_font_size,
            self.title_font_weight,
            self.title_color,
        );

        let titlebar_divider = edge(self.titlebar_divider_color, self.titlebar_divider_width);
        let edge_setting = edge(self.edge_color, self.edge_width);
        let outer_edge = edge(self.outer_edge_color, self.outer_edge_width);
        let shadow = shadow(
            self.shadow,
            self.shadow_blur,
            self.shadow_offset_x,
            self.shadow_offset_y,
            self.shadow_opacity,
            self.shadow_color,
        )
        .map_err(|message| return miette::miette!("{message}"))?;

        let background = background(
            self.background,
            self.background_top,
            self.background_bottom,
            self.background_angle,
        )
        .map_err(|message| return miette::miette!("{message}"))?;

        let cli_overlay = FrameSettings {
            preset: self.preset.map_or(FramePreset::Macos, FramePreset::from),
            window,
            title: None,
            auto_title: self.auto_title,
            title_align,
            title_font,
            titlebar_color: self.titlebar_color,
            titlebar_height_points: self.titlebar_height,
            titlebar_divider,
            radius_points: self.radius,
            edge: edge_setting,
            outer_edge,
            shadow,
            padding_points: self.padding,
            inner_padding_points: self.inner_padding,
            background,
            canvas: None,
            position: None,
            dpi: self.dpi,
            crop: None,
            hide_cursor: self.hide_cursor,
            highlight_rows: None,
        };
        merge_frame_settings(&mut resolved, cli_overlay, self.preset.is_some());
        return Ok(resolved);
    }
}

impl FrameArgs {
    pub(in crate::cli) fn video_options(&self) -> Result<Option<FrameVideoOptions>, String> {
        let is_video = self.out.as_deref().is_some_and(is_video_output);
        if !is_video {
            self.video.reject_for_png(&[
                ("--from", self.from.is_some()),
                ("--to", self.to.is_some()),
                ("--trim-idle", self.trim_idle),
            ])?;
            return Ok(None);
        }

        if self.at.is_some() {
            return Err(
                "--at applies only to PNG/WebP output; use --from and --to for a video".to_owned(),
            );
        }

        if self.style.clipboard {
            return Err("--clipboard applies only to still image output, not video".to_owned());
        }

        if self.style.renderer == FrameRendererArg::Semantic {
            return Err("video framing does not support --renderer semantic".to_owned());
        }

        if self.style.scale.is_some() {
            return Err("video framing does not support --scale".to_owned());
        }

        if self.style.system_fonts {
            return Err("video framing does not support --system-fonts".to_owned());
        }

        if self.style.hide_cursor {
            return Err("video framing does not support --hide-cursor".to_owned());
        }

        if self.style.inner_padding.is_some() {
            return Err("video framing does not support --inner-padding".to_owned());
        }

        if self.highlight_rows.is_some() {
            return Err("video framing does not support --highlight-rows".to_owned());
        }

        if self.style.auto_title {
            return Err("video framing does not support --auto-title".to_owned());
        }
        return Ok(Some(FrameVideoOptions {
            from: self.from.clone(),
            to: self.to.clone(),
            fps: self.video.fps,
            hold_start_ms: self.video.hold_start_ms()?,
            hold_end_ms: self.video.hold_end_ms()?,
            trim_idle: self.trim_idle,
            gif_loop: self.video.gif_loop.map(Into::into),
            preview_frames_dir: self.video.preview_frames_dir.clone(),
        }));
    }

    pub(in crate::cli) fn into_settings(self) -> MietteResult<FrameSettings> {
        let mut settings = self.style.into_settings()?;

        if let Some(title) = self.title {
            settings.title = Some(title);
        }

        if let Some(canvas) = self.canvas {
            settings.canvas = Some(canvas);
        }

        if let Some(position) = self.position {
            settings.position = Some(FramePosition::from(position));
        }

        if let Some(crop_overlay) = crop(self.trim, self.balance, self.collapse_blank, self.rows) {
            let merged = FrameSettings {
                crop: Some(crop_overlay),
                ..FrameSettings::default()
            };
            merge_frame_settings(&mut settings, merged, false);
        }

        if let Some(highlight_rows) = self.highlight_rows {
            settings.highlight_rows = Some(highlight_rows);
        }

        return Ok(settings);
    }
}

fn crop(
    trim: bool,
    balance: bool,
    collapse_blank: Option<u16>,
    rows: Option<FrameRowRange>,
) -> Option<FrameCrop> {
    if !trim && !balance && collapse_blank.is_none() && rows.is_none() {
        return None;
    }
    return Some(FrameCrop {
        trim,
        balance,
        collapse_blank,
        rows,
    });
}

fn title_font(
    family: Option<String>,
    size_points: Option<f32>,
    weight: Option<u16>,
    color: Option<String>,
) -> Option<FrameTitleFont> {
    if family.is_none() && size_points.is_none() && weight.is_none() && color.is_none() {
        return None;
    }
    return Some(FrameTitleFont {
        family,
        size_points,
        weight,
        color,
    });
}

fn edge(color: Option<String>, width_px: Option<f32>) -> Option<FrameEdge> {
    if color.is_none() && width_px.is_none() {
        return None;
    }
    return Some(FrameEdge { color, width_px });
}

fn shadow(
    shadow: Option<FrameShadowArg>,
    blur_points: Option<f32>,
    offset_x_points: Option<f32>,
    offset_y_points: Option<f32>,
    opacity: Option<f32>,
    color: Option<String>,
) -> Result<Option<FrameShadow>, String> {
    let custom_values = blur_points.is_some()
        || offset_x_points.is_some()
        || offset_y_points.is_some()
        || opacity.is_some()
        || color.is_some();

    let shadow =
        match (shadow, custom_values) {
            (None, true) => return Err(
                "--shadow-blur, --shadow-offset-x, --shadow-offset-y, --shadow-opacity, and --shadow-color require --shadow custom"
                    .to_owned(),
            ),
            (None, false) => return Ok(None),
            (Some(shadow), false) => shadow,
            (Some(FrameShadowArg::Custom), true) => FrameShadowArg::Custom,
            (Some(shadow), true) => {
                let name = match shadow {
                    FrameShadowArg::None => "none",
                    FrameShadowArg::Soft => "soft",
                    FrameShadowArg::Strong => "strong",
                    FrameShadowArg::Custom => "custom",
                };

                return Err(format!(
                    "--shadow {name} does not take custom shadow values"
                ));
            }
        };

    let shadow = match shadow {
        FrameShadowArg::None => FrameShadow::None,
        FrameShadowArg::Soft => FrameShadow::Soft,
        FrameShadowArg::Strong => FrameShadow::Strong,
        FrameShadowArg::Custom => {
            let (Some(blur_points), Some(offset_y_points), Some(opacity)) =
                (blur_points, offset_y_points, opacity)
            else {
                return Err(
                    "--shadow custom requires --shadow-blur, --shadow-offset-y, and --shadow-opacity"
                        .to_owned(),
                );
            };
            FrameShadow::Custom(FrameShadowLayer {
                blur_points,
                offset_x_points: offset_x_points.unwrap_or(0.0),
                offset_y_points,
                opacity,
                color,
            })
        }
    };

    return Ok(Some(shadow));
}

fn background(
    background: Option<FrameBackground>,
    top: Option<String>,
    bottom: Option<String>,
    angle_degrees: Option<f32>,
) -> Result<Option<FrameBackground>, String> {
    return match (top, bottom) {
        (Some(top), Some(bottom)) => Ok(Some(FrameBackground::Gradient(FrameGradient {
            top,
            bottom,
            angle_degrees,
        }))),
        (None, None) => {
            if angle_degrees.is_some() {
                return Err(
                    "--background-angle requires --background-top and --background-bottom"
                        .to_owned(),
                );
            }

            Ok(background)
        }
        _ => Err("--background-top and --background-bottom must be used together".to_owned()),
    };
}

fn parse_background(value: &str) -> Result<FrameBackground, String> {
    if value == "transparent" {
        return Ok(FrameBackground::Transparent);
    }

    let color = value.strip_prefix('#').ok_or_else(|| {
        return "background must be `transparent`, #RRGGBB, or #RRGGBBAA".to_owned();
    })?;

    if color.len() != 6 && color.len() != 8 {
        return Err("background must be `transparent`, #RRGGBB, or #RRGGBBAA".to_owned());
    }

    if !color.bytes().all(|byte| return byte.is_ascii_hexdigit()) {
        return Err("background color contains a non-hex digit".to_owned());
    }
    return Ok(FrameBackground::Color(value.to_owned()));
}

fn parse_canvas(value: &str) -> Result<FrameCanvas, String> {
    if value == "auto" {
        return Ok(FrameCanvas::Auto);
    }

    if let Some((width, height)) = value.split_once(':') {
        let width = parse_positive(width, "canvas aspect width")?;
        let height = parse_positive(height, "canvas aspect height")?;
        return Ok(FrameCanvas::Aspect(FrameAspect { width, height }));
    }

    let width = u16::from_str(value).map_err(|_error| {
        return format!("canvas width must be an integer pixel count, got `{value}`");
    })?;

    if width == 0 || width > 32_768 {
        return Err(format!(
            "canvas width must be between 1 and 32768 pixels, got {width}"
        ));
    }
    return Ok(FrameCanvas::Width(width));
}

fn parse_rows(value: &str) -> Result<FrameRowRange, String> {
    let (start, end) = value
        .split_once("..")
        .ok_or_else(|| return format!("rows must use START..END syntax, got `{value}`"))?;
    let start = u16::from_str(start)
        .map_err(|_error| return format!("row start must be an integer, got `{start}`"))?;

    let end = u16::from_str(end)
        .map_err(|_error| return format!("row end must be an integer, got `{end}`"))?;

    if start >= end {
        return Err(format!(
            "row range must have a start below its end, got {start}..{end}"
        ));
    }
    return Ok(FrameRowRange { start, end });
}

fn parse_positive(value: &str, field: &str) -> Result<u16, String> {
    let parsed = u16::from_str(value)
        .map_err(|_error| return format!("{field} must be an integer, got `{value}`"))?;

    if parsed == 0 {
        return Err(format!("{field} must be nonzero"));
    }
    return Ok(parsed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use termtrace_model::artifact::derivative::GifLoop;

    #[derive(Debug, Parser)]
    struct Harness {
        #[command(flatten)]
        args: FrameArgs,
    }

    fn video_options(argv: &[&str]) -> Result<Option<FrameVideoOptions>, String> {
        let argv = ["frame", "session"].iter().chain(argv);
        let harness = Harness::try_parse_from(argv).expect("parse frame arguments");
        return harness.args.video_options();
    }

    #[test]
    fn png_output_takes_no_video_options() {
        assert_eq!(video_options(&["-o", "out.png", "--at", "end"]), Ok(None));
    }

    #[test]
    fn png_output_rejects_every_video_flag_it_was_given() {
        let error = video_options(&[
            "-o",
            "out.png",
            "--from",
            "start",
            "--fps",
            "30",
            "--gif-loop",
            "once",
            "--trim-idle",
        ])
        .expect_err("video flags on a PNG must fail");

        for flag in ["--from", "--fps", "--gif-loop", "--trim-idle"] {
            assert!(error.contains(flag), "{error}");
        }

        assert!(!error.contains("--to"), "{error}");
    }

    #[test]
    fn video_output_rejects_a_state_marker() {
        let error = video_options(&["-o", "out.gif", "--at", "end"])
            .expect_err("--at on a video must fail");
        assert!(error.contains("--at"), "{error}");
    }

    #[test]
    fn video_output_carries_markers_timing_and_delivery() {
        let options = video_options(&[
            "-o",
            "out.GIF",
            "--from",
            "start",
            "--to",
            "end",
            "--fps",
            "24",
            "--hold-start",
            "1500ms",
            "--hold-end",
            "250ms",
            "--trim-idle",
            "--gif-loop",
            "once",
            "--preview-frames-dir",
            "previews",
        ]);
        assert_eq!(
            options,
            Ok(Some(FrameVideoOptions {
                from: Some("start".to_owned()),
                to: Some("end".to_owned()),
                fps: Some(24),
                hold_start_ms: Some(1500),
                hold_end_ms: Some(250),
                trim_idle: true,
                gif_loop: Some(GifLoop::Once),
                preview_frames_dir: Some(PathBuf::from("previews")),
            }))
        );
    }

    #[test]
    fn canvas_parser_accepts_auto_aspect_and_fixed_width() {
        assert_eq!(parse_canvas("auto"), Ok(FrameCanvas::Auto));
        assert_eq!(
            parse_canvas("16:9"),
            Ok(FrameCanvas::Aspect(FrameAspect {
                width: 16,
                height: 9,
            }))
        );
        assert_eq!(parse_canvas("1600"), Ok(FrameCanvas::Width(1600)));
    }

    #[test]
    fn canvas_parser_rejects_zero_and_malformed_units() {
        for value in ["0", "0:9", "16:0", "wide", ""] {
            assert!(parse_canvas(value).is_err(), "{value:?}");
        }
    }

    #[test]
    fn background_parser_accepts_transparent_and_hex_colors() {
        assert_eq!(
            parse_background("transparent"),
            Ok(FrameBackground::Transparent)
        );
        assert_eq!(
            parse_background("#0d1117"),
            Ok(FrameBackground::Color("#0d1117".to_owned()))
        );
        assert_eq!(
            parse_background("#0d1117ff"),
            Ok(FrameBackground::Color("#0d1117ff".to_owned()))
        );
    }

    #[test]
    fn background_parser_rejects_other_syntax() {
        for value in ["red", "#fff", "#gggggg", "0d1117"] {
            assert!(parse_background(value).is_err(), "{value:?}");
        }
    }

    #[test]
    fn background_gradient_requires_both_colors() {
        assert!(background(None, Some("#ffffff".to_owned()), None, None).is_err());
        assert!(background(None, None, Some("#000000".to_owned()), None).is_err());
        assert!(background(None, None, None, Some(135.0)).is_err());
        assert_eq!(
            background(
                None,
                Some("#ffffff".to_owned()),
                Some("#000000".to_owned()),
                Some(135.0)
            ),
            Ok(Some(FrameBackground::Gradient(FrameGradient {
                top: "#ffffff".to_owned(),
                bottom: "#000000".to_owned(),
                angle_degrees: Some(135.0),
            })))
        );
    }

    #[test]
    fn custom_shadow_requires_every_layer_value() {
        let error = shadow(
            Some(FrameShadowArg::Custom),
            Some(10.0),
            None,
            None,
            Some(0.5),
            None,
        )
        .expect_err("partial custom shadow must fail");
        assert!(error.contains("requires --shadow-blur"), "{error}");
        let ok = shadow(
            Some(FrameShadowArg::Custom),
            Some(0.0),
            Some(6.0),
            Some(6.0),
            Some(0.85),
            Some("#112233".to_owned()),
        )
        .expect("custom shadow with x offset and color");
        assert_eq!(
            ok,
            Some(FrameShadow::Custom(FrameShadowLayer {
                blur_points: 0.0,
                offset_x_points: 6.0,
                offset_y_points: 6.0,
                opacity: 0.85,
                color: Some("#112233".to_owned()),
            }))
        );
    }

    #[test]
    fn custom_shadow_values_require_the_custom_kind() {
        let error = shadow(None, Some(10.0), None, Some(1.0), Some(0.5), None)
            .expect_err("custom values without a kind must fail");
        assert!(error.contains("require --shadow custom"), "{error}");

        let error = shadow(None, None, Some(4.0), None, None, None)
            .expect_err("offset_x without custom kind must fail");
        assert!(error.contains("require --shadow custom"), "{error}");

        let error = shadow(
            Some(FrameShadowArg::Soft),
            Some(10.0),
            None,
            Some(1.0),
            Some(0.5),
            None,
        )
        .expect_err("custom values with a presets kind must fail");
        assert!(
            error.contains("does not take custom shadow values"),
            "{error}"
        );
    }
}
