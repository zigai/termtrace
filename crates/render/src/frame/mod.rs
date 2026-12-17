//! Framed native terminal captures.
//!
//! A frame adds window chrome, a title, an edge, and a shadow around one native PNG capture.
//! The chrome is built as an SVG scene and rasterized with resvg so corners, text, and filters
//! share one deterministic renderer.

mod crop;
mod svg;

use crate::{
    error::{frame_error, frame_error_with_source, Result},
    raster::{encode_pixmap_png, write_rgba_png},
    video::{
        draw_framed_pane, even_dimension, hex, static_overlay_rgba, video_pane, VideoCanvas,
        VideoFrame, VideoLayout, VideoPanePlan, VideoPaneSpec,
    },
};
pub(crate) use crop::cell_is_empty;
use crop::{apply_row_highlight, frame_content, mask_cursor_pixmap, pad_content};
use resvg::{
    tiny_skia::{
        Color, GradientStop, LinearGradient, Paint, Pixmap, PixmapPaint, Point, Rect, SpreadMode,
        Transform,
    },
    usvg::{
        fontdb::{Database, Family, Query, Weight},
        Options, Tree,
    },
};
use std::{
    ops::Range,
    sync::{Arc, LazyLock},
};
use svg::{
    build_svg, default_bar_height_points, default_title_align, default_title_weight,
    minimum_window_width,
};
use termtrace_model::{
    artifact::frame::{
        FrameBackground, FrameCanvas, FrameEdge, FramePosition, FramePreset, FrameSettings,
        FrameShadow, FrameTitleAlign, FrameTitleFont, FrameWindow,
    },
    execution::visual_profile::DEFAULT_PROFILE_DPI,
    terminal::state::SemanticState,
};

/// Stable framed PNG renderer identity.
pub const FRAME_PNG_RENDERER: &str = "termtrace-frame-png-resvg-v1";
/// Default capture DPI when none is recorded or supplied.
pub(crate) const DEFAULT_FRAME_DPI: u32 = DEFAULT_PROFILE_DPI;

/// Native capture geometry that maps recorded cells to capture pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameGridGeometry {
    /// Width of one cell in capture pixels.
    pub cell_width: u16,
    /// Height of one cell in capture pixels.
    pub cell_height: u16,
    /// Capture pixels left of grid column zero.
    pub left: u32,
    /// Capture pixels above grid row zero.
    pub top: u32,
}

/// Recorded screen grid and its position inside the native capture.
#[derive(Clone, Copy, Debug)]
pub struct FrameGrid<'grid> {
    /// Complete recorded viewport.
    pub state: &'grid SemanticState,
    /// Cell and origin mapping inside the capture.
    pub geometry: FrameGridGeometry,
}

/// One framed capture request.
#[derive(Clone, Copy, Debug)]
pub struct FrameRequest<'request> {
    /// Native PNG bytes.
    pub capture_png: &'request [u8],
    /// Frame settings.
    pub settings: &'request FrameSettings,
    /// Recording grid used by crop settings.
    pub grid: Option<FrameGrid<'request>>,
}

/// Rasterize one framed native capture into PNG bytes.
///
/// # Errors
///
/// Returns an error when the capture cannot be decoded, crop settings have no recording grid,
/// the grid does not fit the capture, a color or geometry value is invalid, the title font
/// family is not installed, or the SVG cannot be rasterized.
pub fn frame_png(request: FrameRequest<'_>) -> Result<Vec<u8>> {
    let content = prepare_content(request.capture_png, request.settings, request.grid)?;
    let frame = render_frame(&content, request.settings)?;
    return encode_pixmap_png(&frame.pixmap)
        .map_err(|error| return frame_error_with_source("encode frame PNG", error));
}

/// Return one PNG's pixel dimensions without decoding its pixels.
///
/// # Errors
///
/// Returns an error when the PNG header is unreadable.
pub fn png_dimensions(png: &[u8]) -> Result<(u32, u32)> {
    let decoder = png::Decoder::new(png);
    let reader = decoder
        .read_info()
        .map_err(|error| return frame_error_with_source("read capture PNG header", error))?;
    let info = reader.info();
    return Ok((info.width, info.height));
}

/// Capture content prepared for one frame, before chrome is drawn.
pub(crate) struct PreparedContent {
    pub(crate) pixmap: Pixmap,
    pub(crate) background: Rgba,
}

/// Window card position inside a rendered frame.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameCard {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) width: f32,
    pub(crate) height: f32,
}

/// One rendered frame and the bounds of its window card.
pub(crate) struct RenderedFrame {
    pub(crate) pixmap: Pixmap,
    pub(crate) card: FrameCard,
}

/// Mask the active terminal cursor in a native capture PNG using its recorded grid.
///
/// # Errors
///
/// Returns an error when the capture PNG cannot be decoded, the grid cell size is zero,
/// or the masked PNG cannot be encoded.
pub fn mask_native_cursor_png(capture_png: &[u8], grid: FrameGrid<'_>) -> Result<Vec<u8>> {
    let mut capture = Pixmap::decode_png(capture_png)
        .map_err(|error| return frame_error_with_source("decode native capture PNG", error))?;
    let background = sample_background(&capture);
    mask_cursor_pixmap(&mut capture, grid, background)?;
    return encode_pixmap_png(&capture)
        .map_err(|error| return frame_error_with_source("encode masked PNG", error));
}

pub(crate) fn prepare_content(
    capture_png: &[u8],
    settings: &FrameSettings,
    grid: Option<FrameGrid<'_>>,
) -> Result<PreparedContent> {
    return prepare_content_with_bands(capture_png, settings, grid, None, None);
}

pub(crate) fn prepare_content_with_bands(
    capture_png: &[u8],
    settings: &FrameSettings,
    grid: Option<FrameGrid<'_>>,
    bands: Option<&[Range<u16>]>,
    columns: Option<Range<u16>>,
) -> Result<PreparedContent> {
    let dpi = settings.dpi.unwrap_or(DEFAULT_FRAME_DPI);
    let scale = point_scale(dpi)?;
    let mut capture = Pixmap::decode_png(capture_png)
        .map_err(|error| return frame_error_with_source("decode native capture PNG", error))?;
    let background = sample_background(&capture);

    if settings.hide_cursor {
        let grid = grid.ok_or_else(|| {
            return frame_error("frame hide_cursor requires the recording screen grid");
        })?;
        mask_cursor_pixmap(&mut capture, grid, background)?;
    }

    let cropped = frame_content(capture, grid, settings, background, columns, bands)?;
    let mut pixmap = cropped.pixmap;
    let mut grid_top = cropped.grid_top;

    if let Some(inner_padding_points) = settings.inner_padding_points {
        if !inner_padding_points.is_finite() || inner_padding_points < 0.0 {
            return Err(frame_error(format!(
                "inner_padding_points must be a non-negative finite number, got {inner_padding_points}"
            )));
        }

        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "inner padding is non-negative and validated below 32768px by frame geometry"
        )]
        let pad_px = (inner_padding_points * scale).round() as u32;
        if pad_px > 0 {
            pixmap = pad_content(pixmap, pad_px, background)?;
            grid_top = grid_top
                .checked_add(pad_px)
                .ok_or_else(|| return frame_error("inner padding offset overflow"))?;
        }
    }

    if let Some(range) = settings.highlight_rows {
        let grid = grid.ok_or_else(|| {
            return frame_error("frame highlight_rows requires the recording screen grid");
        })?;

        let active_bands = cropped.bands.as_deref().unwrap_or(&[]);
        apply_row_highlight(
            &mut pixmap,
            grid,
            active_bands,
            grid_top,
            range,
            background,
            scale,
        )?;
    }

    return Ok(PreparedContent { pixmap, background });
}

pub(crate) fn render_frame(
    content: &PreparedContent,
    settings: &FrameSettings,
) -> Result<RenderedFrame> {
    let resolved = ResolvedSettings::resolve(settings, content.background)?;
    let title_width = resolved_title_width(&resolved)?;
    let geometry = FrameGeometry::new(
        &resolved,
        content.pixmap.width(),
        content.pixmap.height(),
        title_width,
    )?;

    let chrome = chrome_layer(&resolved, &geometry, title_width)?;
    let card = chrome.card;
    let mut canvas = paint_background(
        geometry.canvas_width,
        geometry.canvas_height,
        &resolved.background,
    )?;

    let pane = video_pane(
        chrome,
        VideoPaneSpec {
            content_width: content.pixmap.width(),
            content_height: content.pixmap.height(),
            background: content.background.rgb(),
        },
        (0, 0),
        geometry.canvas_width,
        geometry.canvas_height,
    )?;

    let backed = backed_content(&content.pixmap, &resolved.titlebar)?;
    draw_framed_pane(
        &mut canvas,
        &pane,
        backed.as_ref().unwrap_or(&content.pixmap),
    );

    return Ok(RenderedFrame {
        pixmap: canvas,
        card,
    });
}

fn backed_content(content: &Pixmap, backing: &Rgba) -> Result<Option<Pixmap>> {
    if backing.a == 0
        || content
            .pixels()
            .iter()
            .all(|pixel| return pixel.alpha() == u8::MAX)
    {
        return Ok(None);
    }

    let mut pixmap = Pixmap::new(content.width(), content.height())
        .ok_or_else(|| return frame_error("allocate framed card backing"))?;
    pixmap.fill(Color::from_rgba8(
        backing.r, backing.g, backing.b, backing.a,
    ));
    pixmap.draw_pixmap(
        0,
        0,
        content.as_ref(),
        &PixmapPaint::default(),
        Transform::default(),
        None,
    );
    return Ok(Some(pixmap));
}

/// Static window chrome with a transparent terminal area.
pub(crate) struct ChromeLayer {
    /// Chrome rendered over a transparent terminal area.
    pub pixmap: Pixmap,
    /// Window card position inside the chrome pixmap.
    pub card: FrameCard,
    /// Title bar height in pixels.
    pub bar_height: f32,
    /// Window corner radius in pixels.
    pub radius: f32,
}

/// Render only the window chrome, leaving the terminal area transparent.
///
/// # Errors
///
/// Returns an error when the frame settings are invalid, the title font is missing, or the
/// SVG cannot be rasterized.
pub(crate) fn render_chrome(
    content_width: u32,
    content_height: u32,
    settings: &FrameSettings,
) -> Result<ChromeLayer> {
    let resolved = ResolvedSettings::resolve(settings, Rgba::WHITE)?;
    let title_width = resolved_title_width(&resolved)?;
    let geometry = FrameGeometry::new(&resolved, content_width, content_height, title_width)?;
    return chrome_layer(&resolved, &geometry, title_width);
}

fn chrome_layer(
    resolved: &ResolvedSettings,
    geometry: &FrameGeometry,
    title_width: Option<f32>,
) -> Result<ChromeLayer> {
    let svg = build_svg(resolved, geometry, title_width)?;
    let pixmap = rasterize_svg(&svg, resolved.title_text().is_some())?;

    return Ok(ChromeLayer {
        pixmap,
        card: FrameCard {
            x: geometry.window_x,
            y: geometry.window_y,
            width: geometry.window_width,
            height: geometry.window_height,
        },
        bar_height: geometry.bar_height,
        radius: resolved.radius,
    });
}

/// Sample the terminal background from one capture PNG.
///
/// # Errors
///
/// Returns an error when the PNG cannot be decoded.
pub fn png_background(png: &[u8]) -> Result<[u8; 3]> {
    let capture = Pixmap::decode_png(png)
        .map_err(|error| return frame_error_with_source("decode native capture PNG", error))?;
    return Ok(sample_background(&capture).rgb());
}

/// Planned framed single-session video composition.
pub struct VideoFramePlan {
    width: u32,
    height: u32,
    layout: VideoLayout,
}

impl VideoFramePlan {
    /// Composed video width in pixels.
    #[must_use]
    pub fn width(&self) -> u32 {
        return self.width;
    }

    /// Composed video height in pixels.
    #[must_use]
    pub fn height(&self) -> u32 {
        return self.height;
    }
}

/// Static straight-alpha RGBA overlay for single-pass framed video composition.
#[derive(Clone, Debug)]
pub struct StaticVideoFrameOverlay {
    /// PNG-encoded straight-alpha RGBA overlay matching the composed video canvas.
    pub png: Vec<u8>,
    /// Final composed video width in pixels (even).
    pub width: u32,
    /// Final composed video height in pixels (even).
    pub height: u32,
    /// Terminal pane X offset inside the canvas in pixels.
    pub content_x: u32,
    /// Terminal pane Y offset inside the canvas in pixels.
    pub content_y: u32,
}

fn prepare_video_frame_parts(
    pane: VideoPaneSpec,
    settings: &FrameSettings,
) -> Result<(u32, u32, Pixmap, VideoPanePlan)> {
    if settings.crop.is_some() {
        return Err(frame_error("video framing does not support crop"));
    }

    let mut effective = settings.clone();
    if effective.titlebar_color.is_none() {
        effective.titlebar_color = Some(hex(pane.background));
    }

    let chrome = render_chrome(pane.content_width, pane.content_height, &effective)?;
    let width = even_dimension(chrome.pixmap.width(), "framed video width")?;
    let height = even_dimension(chrome.pixmap.height(), "framed video height")?;
    let background = render_canvas_background(width, height, &effective)?;
    let pane = video_pane(chrome, pane, (0, 0), width, height)?;

    return Ok((width, height, background, pane));
}

/// Plan the frame around one terminal video pane.
///
/// The canvas follows the still frame's canvas and position rules, then grows by at most one
/// pixel on the right and bottom so its dimensions are even. Without `titlebar_color`, the title
/// bar uses the pane's sampled background.
///
/// # Errors
///
/// Returns an error for a crop, invalid frame settings, a missing title font, or a canvas beyond
/// 32768 pixels.
pub fn plan_video_frame(pane: VideoPaneSpec, settings: &FrameSettings) -> Result<VideoFramePlan> {
    let (width, height, background, pane) = prepare_video_frame_parts(pane, settings)?;

    return Ok(VideoFramePlan {
        width,
        height,
        layout: VideoLayout::new(background, vec![pane])?,
    });
}

/// Build a static PNG overlay equivalent to [`plan_video_frame`] for single-pass video framing.
///
/// Returns `Ok(None)` when the terminal pane does not lie wholly inside the output canvas,
/// allowing callers to fall back to per-frame composition.
///
/// # Errors
///
/// Returns an error for a crop, invalid frame settings, a missing title font, a canvas beyond
/// 32768 pixels, or PNG encoding failure.
pub fn video_frame_static_overlay(
    pane: VideoPaneSpec,
    settings: &FrameSettings,
) -> Result<Option<StaticVideoFrameOverlay>> {
    let (width, height, background, pane) = prepare_video_frame_parts(pane, settings)?;
    let Some((rgba, content_x, content_y)) = static_overlay_rgba(&background, &pane)? else {
        return Ok(None);
    };

    let mut png = Vec::new();
    write_rgba_png(&mut png, width, height, &rgba).map_err(|error| {
        return frame_error_with_source("encode static video overlay PNG", error);
    })?;

    return Ok(Some(StaticVideoFrameOverlay {
        png,
        width,
        height,
        content_x,
        content_y,
    }));
}

/// Compose one framed output frame from one terminal video frame.
///
/// # Errors
///
/// Returns an error when the frame has the wrong dimensions or the canvas cannot be allocated.
pub fn compose_single_video_frame(plan: &VideoFramePlan, frame: &VideoFrame) -> Result<VideoFrame> {
    let mut canvas = VideoCanvas::new();
    compose_single_video_frame_into(&mut canvas, plan, frame)?;
    return canvas.into_frame();
}

/// Compose one framed output frame into a reusable canvas.
///
/// # Errors
///
/// Returns an error when the frame has the wrong dimensions or the canvas cannot be allocated.
pub fn compose_single_video_frame_into(
    canvas: &mut VideoCanvas,
    plan: &VideoFramePlan,
    frame: &VideoFrame,
) -> Result<()> {
    return plan.layout.compose(canvas, &[("terminal", frame)]);
}

fn resolved_title_width(resolved: &ResolvedSettings) -> Result<Option<f32>> {
    let Some(title) = resolved.title_text() else {
        return Ok(None);
    };

    let database = system_font_database();
    require_family(database, &resolved.title_font.family)?;

    return Ok(Some(measure_title_width(
        database,
        &resolved.title_font,
        resolved.scale,
        title,
    )?));
}

/// Paint the configured canvas background into a new RGBA surface.
pub(crate) fn render_canvas_background(
    width: u32,
    height: u32,
    settings: &FrameSettings,
) -> Result<Pixmap> {
    let background = match &settings.background {
        Some(background) => resolve_background(background)?,
        None => ResolvedBackground::Transparent,
    };

    return paint_background(width, height, &background);
}

fn paint_background(width: u32, height: u32, background: &ResolvedBackground) -> Result<Pixmap> {
    let mut pixmap =
        Pixmap::new(width, height).ok_or_else(|| return frame_error("allocate frame canvas"))?;

    match background {
        ResolvedBackground::Transparent => {}
        ResolvedBackground::Color(color) => {
            pixmap.fill(Color::from_rgba8(color.r, color.g, color.b, color.a));
        }
        ResolvedBackground::Gradient {
            top,
            bottom,
            angle_degrees,
        } => {
            let canvas_w = pixel_extent(width);
            let canvas_h = pixel_extent(height);
            let theta = angle_degrees.to_radians();
            let dx = theta.sin();
            let dy = -theta.cos();
            let half_len = f32::midpoint(canvas_w * dx.abs(), canvas_h * dy.abs());
            let cx = canvas_w / 2.0;
            let cy = canvas_h / 2.0;
            let start = Point::from_xy(cx - dx * half_len, cy - dy * half_len);
            let end = Point::from_xy(cx + dx * half_len, cy + dy * half_len);

            let shader = LinearGradient::new(
                start,
                end,
                vec![
                    GradientStop::new(0.0, Color::from_rgba8(top.r, top.g, top.b, top.a)),
                    GradientStop::new(
                        1.0,
                        Color::from_rgba8(bottom.r, bottom.g, bottom.b, bottom.a),
                    ),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            )
            .ok_or_else(|| return frame_error("canvas gradient is invalid"))?;

            let rect = Rect::from_xywh(0.0, 0.0, canvas_w, canvas_h)
                .ok_or_else(|| return frame_error("canvas bounds are invalid"))?;

            let paint = Paint {
                shader,
                ..Paint::default()
            };
            pixmap.fill_rect(rect, &paint, Transform::identity(), None);
        }
    }

    return Ok(pixmap);
}

#[expect(
    clippy::cast_precision_loss,
    reason = "canvas dimensions are validated to stay at or below 32769, so f32 is exact"
)]
fn pixel_extent(value: u32) -> f32 {
    return value as f32;
}

fn rasterize_svg(svg: &str, needs_fonts: bool) -> Result<Pixmap> {
    static NO_FONTS: LazyLock<Arc<Database>> = LazyLock::new(|| return Arc::new(Database::new()));

    let font_database = if needs_fonts { system_font_database() } else { &NO_FONTS };
    let options = Options {
        fontdb: Arc::clone(font_database),
        ..Options::default()
    };
    let tree = Tree::from_str(svg, &options)
        .map_err(|error| return frame_error_with_source("parse frame SVG", error))?;
    let size = tree.size().to_int_size();
    let mut pixmap = Pixmap::new(size.width(), size.height())
        .ok_or_else(|| return frame_error("allocate frame PNG surface"))?;
    resvg::render(&tree, Transform::default(), &mut pixmap.as_mut());
    return Ok(pixmap);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Rgba {
    pub(super) r: u8,
    pub(super) g: u8,
    pub(super) b: u8,
    pub(super) a: u8,
}

impl Rgba {
    const WHITE: Self = Self::new(255, 255, 255, 255);
    const BLACK: Self = Self::new(0, 0, 0, 255);

    pub(super) const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        return Self { r, g, b, a };
    }

    pub(super) fn opacity(self) -> f32 {
        return f32::from(self.a) / 255.0;
    }

    pub(crate) fn rgb(self) -> [u8; 3] {
        return [self.r, self.g, self.b];
    }

    pub(super) fn is_light(self) -> bool {
        let luma =
            0.299 * f32::from(self.r) + 0.587 * f32::from(self.g) + 0.114 * f32::from(self.b);
        return luma > 140.0;
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ShadowLayer {
    pub(super) sigma: f32,
    pub(super) offset_x: f32,
    pub(super) offset_y: f32,
    pub(super) opacity: f32,
    pub(super) color: Rgba,
}

#[derive(Clone, Debug)]
enum ResolvedBackground {
    Transparent,
    Color(Rgba),
    Gradient {
        top: Rgba,
        bottom: Rgba,
        angle_degrees: f32,
    },
}

#[derive(Clone, Debug)]
pub(super) struct ResolvedFont {
    pub(super) family: String,
    pub(super) size_points: f32,
    pub(super) weight: u16,
    pub(super) color: Rgba,
}

#[derive(Clone, Debug)]
pub(super) struct ResolvedSettings {
    pub(super) window: FrameWindow,
    pub(super) title: Option<String>,
    pub(super) title_align: FrameTitleAlign,
    pub(super) title_font: ResolvedFont,
    pub(super) titlebar: Rgba,
    pub(super) titlebar_height_points: f32,
    pub(super) titlebar_divider: Option<(Rgba, f32)>,
    pub(super) radius: f32,
    pub(super) edge: Option<(Rgba, f32)>,
    pub(super) outer_edge: Option<(Rgba, f32)>,
    pub(super) shadows: Vec<ShadowLayer>,
    pub(super) padding: f32,
    background: ResolvedBackground,
    canvas: FrameCanvas,
    position: FramePosition,
    pub(super) scale: f32,
}

impl ResolvedSettings {
    pub(super) fn title_text(&self) -> Option<&str> {
        return self
            .title
            .as_deref()
            .filter(|title| return !title.is_empty() && self.window != FrameWindow::None);
    }

    fn resolve(settings: &FrameSettings, sampled: Rgba) -> Result<Self> {
        let dpi = settings.dpi.unwrap_or(DEFAULT_FRAME_DPI);
        let scale = point_scale(dpi)?;
        let preset = preset(settings.preset, scale)?;
        let window = settings.window.unwrap_or(preset.window);
        let title_align = settings
            .title_align
            .or(preset.title_align)
            .unwrap_or_else(|| return default_title_align(window));

        let titlebar = match settings.titlebar_color.as_deref() {
            Some(value) => parse_color("titlebar_color", value)?,
            None => sampled,
        };

        let title_font = resolve_title_font(settings.title_font.as_ref(), window, titlebar)?;
        let title = settings.title.clone();

        let titlebar_height_points = match settings.titlebar_height_points {
            Some(height) => {
                if !height.is_finite() || height <= 0.0 {
                    return Err(frame_error(format!(
                        "titlebar_height_points must be a positive finite number, got {height}"
                    )));
                }

                height
            }
            None => default_bar_height_points(window),
        };

        let titlebar_divider = resolve_optional_edge(
            "titlebar_divider",
            settings.titlebar_divider.as_ref(),
            preset.titlebar_divider,
            "#ffffff1a",
            1.0,
        )?;

        let radius_points = settings.radius_points.unwrap_or(preset.radius_points);
        let edge = resolve_optional_edge(
            "edge",
            settings.edge.as_ref(),
            preset.edge,
            "#ffffff22",
            1.0,
        )?;

        let outer_edge = resolve_optional_edge(
            "outer_edge",
            settings.outer_edge.as_ref(),
            preset.outer_edge,
            "#0000008c",
            1.0,
        )?;

        let shadows = match &settings.shadow {
            Some(shadow) => resolve_shadow(shadow, scale)?,
            None => preset.shadows,
        };

        let padding_points = settings.padding_points.unwrap_or(preset.padding_points);
        let background = match &settings.background {
            Some(background) => resolve_background(background)?,
            None => ResolvedBackground::Transparent,
        };

        let canvas = settings.canvas.clone().unwrap_or(FrameCanvas::Auto);
        let position = settings.position.unwrap_or(FramePosition::Center);

        if !radius_points.is_finite() || radius_points < 0.0 {
            return Err(frame_error(format!(
                "radius_points must be a non-negative finite number, got {radius_points}"
            )));
        }

        if !padding_points.is_finite() || padding_points < 0.0 {
            return Err(frame_error(format!(
                "padding_points must be a non-negative finite number, got {padding_points}"
            )));
        }
        return Ok(Self {
            window,
            title,
            title_align,
            title_font,
            titlebar,
            titlebar_height_points,
            titlebar_divider,
            radius: radius_points * scale,
            edge,
            outer_edge,
            shadows,
            padding: (padding_points * scale).round(),
            background,
            canvas,
            position,
            scale,
        });
    }
}

struct Preset {
    window: FrameWindow,
    title_align: Option<FrameTitleAlign>,
    titlebar_divider: Option<(Rgba, f32)>,
    radius_points: f32,
    edge: Option<(Rgba, f32)>,
    outer_edge: Option<(Rgba, f32)>,
    shadows: Vec<ShadowLayer>,
    padding_points: f32,
}

pub(crate) fn point_scale(dpi: u32) -> Result<f32> {
    if !(24..=960).contains(&dpi) {
        return Err(frame_error(format!(
            "frame dpi must be between 24 and 960, got {dpi}"
        )));
    }

    let dpi = u16::try_from(dpi)
        .map_err(|_error| return frame_error(format!("frame dpi {dpi} does not fit 16 bits")))?;
    return Ok(f32::from(dpi) / 96.0);
}

fn measure_title_width(
    database: &Database,
    font: &ResolvedFont,
    scale: f32,
    title: &str,
) -> Result<f32> {
    let families = [Family::Name(&font.family)];
    let query = Query {
        families: &families,
        weight: Weight(font.weight),
        ..Query::default()
    };
    let Some(face_id) = database.query(&query) else {
        return Err(frame_error(format!(
            "title font family `{}` is not installed",
            font.family
        )));
    };
    let advance = database.with_face_data(face_id, |data, index| -> Option<f32> {
        let face = ttf_parser::Face::parse(data, index).ok()?;
        let units = f32::from(face.units_per_em());
        if units == 0.0 {
            return None;
        }

        let mut total = 0.0;

        for character in title.chars() {
            let glyph = face.glyph_index(character);
            let advance = glyph
                .and_then(|glyph| return face.glyph_hor_advance(glyph))
                .map_or_else(|| return units, |advance| return f32::from(advance));
            total += advance;
        }

        return Some(total * (font.size_points * scale) / units);
    });

    return advance.flatten().ok_or_else(|| {
        return frame_error(format!(
            "cannot measure title font family `{}`",
            font.family
        ));
    });
}

fn preset(preset: FramePreset, scale: f32) -> Result<Preset> {
    let default_outer = Some((parse_color("outer_edge.color", "#0000008c")?, 1.0));
    let soft = || return resolve_shadow(&FrameShadow::Soft, scale);

    return match preset {
        FramePreset::Macos | FramePreset::MacosRings | FramePreset::MacosMuted => {
            let window = match preset {
                FramePreset::Macos => FrameWindow::Macos,
                FramePreset::MacosRings => FrameWindow::MacosRings,
                _ => FrameWindow::MacosMuted,
            };
            Ok(Preset {
                window,
                title_align: None,
                titlebar_divider: None,
                radius_points: 10.0,
                edge: Some((parse_color("edge.color", "#ffffff22")?, 1.0)),
                outer_edge: default_outer,
                shadows: soft()?,
                padding_points: 40.0,
            })
        }
        FramePreset::MacosTab => Ok(Preset {
            window: FrameWindow::MacosTab,
            title_align: None,
            titlebar_divider: Some((parse_color("titlebar_divider.color", "#ffffff18")?, 1.0)),
            radius_points: 10.0,
            edge: Some((parse_color("edge.color", "#ffffff22")?, 1.0)),
            outer_edge: default_outer,
            shadows: soft()?,
            padding_points: 40.0,
        }),
        FramePreset::Adwaita => Ok(Preset {
            window: FrameWindow::Adwaita,
            title_align: Some(FrameTitleAlign::Center),
            titlebar_divider: Some((parse_color("titlebar_divider.color", "#ffffff1a")?, 1.0)),
            radius_points: 12.0,
            edge: Some((parse_color("edge.color", "#ffffff1e")?, 1.0)),
            outer_edge: default_outer,
            shadows: soft()?,
            padding_points: 40.0,
        }),
        FramePreset::Windows => Ok(Preset {
            window: FrameWindow::Windows,
            title_align: Some(FrameTitleAlign::Left),
            titlebar_divider: Some((parse_color("titlebar_divider.color", "#ffffff16")?, 1.0)),
            radius_points: 8.0,
            edge: Some((parse_color("edge.color", "#ffffff24")?, 1.0)),
            outer_edge: default_outer,
            shadows: soft()?,
            padding_points: 40.0,
        }),
        FramePreset::Breeze => Ok(Preset {
            window: FrameWindow::Breeze,
            title_align: Some(FrameTitleAlign::Center),
            titlebar_divider: Some((parse_color("titlebar_divider.color", "#3daee966")?, 1.0)),
            radius_points: 6.0,
            edge: Some((parse_color("edge.color", "#ffffff1f")?, 1.0)),
            outer_edge: default_outer,
            shadows: soft()?,
            padding_points: 40.0,
        }),
        FramePreset::Klassy => Ok(Preset {
            window: FrameWindow::Klassy,
            title_align: Some(FrameTitleAlign::Center),
            titlebar_divider: None,
            radius_points: 6.0,
            edge: Some((parse_color("edge.color", "#ffffff2a")?, 1.0)),
            outer_edge: Some((parse_color("outer_edge.color", "#00000099")?, 1.0)),
            shadows: resolve_shadow(&FrameShadow::Strong, scale)?,
            padding_points: 40.0,
        }),
        FramePreset::Minimal => Ok(Preset {
            window: FrameWindow::Minimal,
            title_align: Some(FrameTitleAlign::Left),
            titlebar_divider: Some((parse_color("titlebar_divider.color", "#ffffff18")?, 1.0)),
            radius_points: 10.0,
            edge: Some((parse_color("edge.color", "#ffffff20")?, 1.0)),
            outer_edge: default_outer,
            shadows: soft()?,
            padding_points: 36.0,
        }),
        FramePreset::Tiling => Ok(Preset {
            window: FrameWindow::None,
            title_align: None,
            titlebar_divider: None,
            radius_points: 8.0,
            edge: Some((parse_color("edge.color", "#7aa2f7cc")?, 2.0)),
            outer_edge: None,
            shadows: soft()?,
            padding_points: 36.0,
        }),
        FramePreset::None => Ok(Preset {
            window: FrameWindow::None,
            title_align: None,
            titlebar_divider: None,
            radius_points: 0.0,
            edge: None,
            outer_edge: None,
            shadows: Vec::new(),
            padding_points: 0.0,
        }),
    };
}

fn resolve_title_font(
    font: Option<&FrameTitleFont>,
    window: FrameWindow,
    titlebar: Rgba,
) -> Result<ResolvedFont> {
    let default_color = if window == FrameWindow::Klassy {
        if titlebar.is_light() {
            "#111827eb"
        } else {
            "#fcfcfcf2"
        }
    } else if titlebar.is_light() {
        "#111827cc"
    } else {
        "#ffffffb0"
    };
    let default_size = if window == FrameWindow::Klassy { 13.0 } else { 12.5 };
    let mut resolved = ResolvedFont {
        family: "Inter".to_owned(),
        size_points: default_size,
        weight: default_title_weight(window),
        color: parse_color("title_font.color", default_color)?,
    };
    let Some(font) = font else {
        return Ok(resolved);
    };

    if let Some(family) = &font.family {
        resolved.family.clone_from(family);
    }

    if let Some(size_points) = font.size_points {
        if !size_points.is_finite() || size_points <= 0.0 {
            return Err(frame_error(format!(
                "title_font.size_points must be a positive finite number, got {size_points}"
            )));
        }

        resolved.size_points = size_points;
    }

    if let Some(weight) = font.weight {
        if !(1..=1000).contains(&weight) {
            return Err(frame_error(format!(
                "title_font.weight must be between 1 and 1000, got {weight}"
            )));
        }

        resolved.weight = weight;
    }

    if let Some(color) = &font.color {
        resolved.color = parse_color("title_font.color", color)?;
    }

    return Ok(resolved);
}

fn resolve_optional_edge(
    field: &str,
    edge: Option<&FrameEdge>,
    preset: Option<(Rgba, f32)>,
    default_color: &str,
    default_width_px: f32,
) -> Result<Option<(Rgba, f32)>> {
    let Some(edge) = edge else {
        return Ok(preset);
    };

    let (mut color, mut width_px) = match preset {
        Some((color, width)) => (color, width),
        None => (
            parse_color(&format!("{field}.color"), default_color)?,
            default_width_px,
        ),
    };

    if let Some(value) = &edge.color {
        color = parse_color(&format!("{field}.color"), value)?;
    }

    if let Some(width) = edge.width_px {
        if !width.is_finite() || width < 0.0 {
            return Err(frame_error(format!(
                "{field}.width_px must be a non-negative finite number, got {width}"
            )));
        }

        width_px = width;
    }

    if width_px == 0.0 {
        return Ok(None);
    }
    return Ok(Some((color, width_px)));
}

fn resolve_shadow(shadow: &FrameShadow, scale: f32) -> Result<Vec<ShadowLayer>> {
    let tight = ShadowLayer {
        sigma: 3.0 * scale / 2.0,
        offset_x: 0.0,
        offset_y: 1.0 * scale,
        opacity: 0.1225,
        color: Rgba::BLACK,
    };

    return match shadow {
        FrameShadow::None => Ok(Vec::new()),
        FrameShadow::Soft => Ok(vec![
            ShadowLayer {
                sigma: 34.0 * scale / 2.0,
                offset_x: 0.0,
                offset_y: 20.0 * scale,
                opacity: 0.25,
                color: Rgba::BLACK,
            },
            tight,
        ]),
        FrameShadow::Strong => Ok(vec![
            ShadowLayer {
                sigma: 56.0 * scale / 2.0,
                offset_x: 0.0,
                offset_y: 30.0 * scale,
                opacity: 0.5,
                color: Rgba::BLACK,
            },
            tight,
        ]),
        FrameShadow::Custom(layer) => {
            if !layer.blur_points.is_finite() || layer.blur_points < 0.0 {
                return Err(frame_error(format!(
                    "shadow blur_points must be a non-negative finite number, got {}",
                    layer.blur_points
                )));
            }

            if !layer.offset_x_points.is_finite() {
                return Err(frame_error(format!(
                    "shadow offset_x_points must be finite, got {}",
                    layer.offset_x_points
                )));
            }

            if !layer.offset_y_points.is_finite() {
                return Err(frame_error(format!(
                    "shadow offset_y_points must be finite, got {}",
                    layer.offset_y_points
                )));
            }

            if !layer.opacity.is_finite() || !(0.0..=1.0).contains(&layer.opacity) {
                return Err(frame_error(format!(
                    "shadow opacity must be between 0 and 1, got {}",
                    layer.opacity
                )));
            }

            let color = match layer.color.as_deref() {
                Some(value) => parse_color("shadow.color", value)?,
                None => Rgba::BLACK,
            };

            Ok(vec![ShadowLayer {
                sigma: layer.blur_points * scale / 2.0,
                offset_x: layer.offset_x_points * scale,
                offset_y: layer.offset_y_points * scale,
                opacity: layer.opacity,
                color,
            }])
        }
    };
}

fn resolve_background(background: &FrameBackground) -> Result<ResolvedBackground> {
    return match background {
        FrameBackground::Transparent => Ok(ResolvedBackground::Transparent),
        FrameBackground::Color(value) => Ok(ResolvedBackground::Color(parse_color(
            "background.color",
            value,
        )?)),
        FrameBackground::Gradient(gradient) => {
            let angle_degrees = gradient.angle_degrees.unwrap_or(180.0);
            if !angle_degrees.is_finite() {
                return Err(frame_error(format!(
                    "background.angle_degrees must be finite, got {angle_degrees}"
                )));
            }

            Ok(ResolvedBackground::Gradient {
                top: parse_color("background.top", &gradient.top)?,
                bottom: parse_color("background.bottom", &gradient.bottom)?,
                angle_degrees,
            })
        }
    };
}

fn parse_color(field: &str, value: &str) -> Result<Rgba> {
    let hex = value
        .strip_prefix('#')
        .ok_or_else(|| return frame_error(format!("{field} must use #RRGGBB or #RRGGBBAA")))?;

    let (red, green, blue, alpha) = match hex.len() {
        6 => (
            parse_hex_byte(field, hex, 0)?,
            parse_hex_byte(field, hex, 2)?,
            parse_hex_byte(field, hex, 4)?,
            255,
        ),
        8 => (
            parse_hex_byte(field, hex, 0)?,
            parse_hex_byte(field, hex, 2)?,
            parse_hex_byte(field, hex, 4)?,
            parse_hex_byte(field, hex, 6)?,
        ),
        _ => {
            return Err(frame_error(format!(
                "{field} must use #RRGGBB or #RRGGBBAA"
            )));
        }
    };

    return Ok(Rgba::new(red, green, blue, alpha));
}

fn parse_hex_byte(field: &str, hex: &str, start: usize) -> Result<u8> {
    let end = start
        .checked_add(2)
        .ok_or_else(|| return frame_error(format!("{field} color offset overflow")))?;
    let pair = hex
        .get(start..end)
        .ok_or_else(|| return frame_error(format!("{field} must use #RRGGBB or #RRGGBBAA")))?;
    return u8::from_str_radix(pair, 16)
        .map_err(|_error| return frame_error(format!("{field} contains a non-hex color digit")));
}

pub(crate) fn sample_background(capture: &Pixmap) -> Rgba {
    let x = capture.width() / 2;
    let y = capture.height().saturating_sub(2);
    let Some(pixel) = capture.pixel(x, y) else {
        return Rgba::WHITE;
    };
    let color = pixel.demultiply();
    return Rgba::new(color.red(), color.green(), color.blue(), color.alpha());
}

fn system_font_database() -> &'static Arc<Database> {
    static DATABASE: LazyLock<Arc<Database>> = LazyLock::new(|| {
        let mut database = Database::new();
        database.load_system_fonts();
        return Arc::new(database);
    });

    return &DATABASE;
}

fn require_family(database: &Database, family: &str) -> Result<()> {
    let families = [Family::Name(family)];
    let query = Query {
        families: &families,
        ..Query::default()
    };

    if database.query(&query).is_none() {
        return Err(frame_error(format!(
            "title font family `{family}` is not installed"
        )));
    }
    return Ok(());
}

#[derive(Clone, Copy, Debug)]
pub(super) struct FrameGeometry {
    pub(super) canvas_width: u32,
    pub(super) canvas_height: u32,
    pub(super) window_x: f32,
    pub(super) window_y: f32,
    pub(super) window_width: f32,
    pub(super) window_height: f32,
    pub(super) bar_height: f32,
    pub(super) content_width: f32,
    pub(super) content_height: f32,
}

impl FrameGeometry {
    fn new(
        settings: &ResolvedSettings,
        content_width: u32,
        content_height: u32,
        title_width: Option<f32>,
    ) -> Result<Self> {
        let bar_height = if settings.window == FrameWindow::None {
            0.0
        } else {
            (settings.titlebar_height_points * settings.scale).round()
        };

        #[expect(
            clippy::cast_precision_loss,
            reason = "capture dimensions are validated below to stay below 2^24, so f32 is exact"
        )]
        let content_width = content_width as f32;
        #[expect(
            clippy::cast_precision_loss,
            reason = "capture dimensions are validated below to stay below 2^24, so f32 is exact"
        )]
        let content_height = content_height as f32;
        let min_width = minimum_window_width(
            settings.window,
            settings.title_align,
            title_width,
            settings.scale,
        );
        let window_width = content_width.max(min_width);
        let window_height = content_height + bar_height;
        let auto_width = window_width + settings.padding * 2.0;
        let auto_height = window_height + settings.padding * 2.0;

        let (canvas_width, canvas_height) = match &settings.canvas {
            FrameCanvas::Auto => (auto_width, auto_height),
            FrameCanvas::Width(width) => {
                let width = f32::from(*width);
                if width < window_width {
                    return Err(frame_error(format!(
                        "canvas width {width} is narrower than the {window_width}-pixel window"
                    )));
                }

                (width.max(auto_width), auto_height)
            }
            FrameCanvas::Aspect(aspect) => {
                if aspect.width == 0 || aspect.height == 0 {
                    return Err(frame_error("canvas aspect must be nonzero"));
                }

                let ratio = f32::from(aspect.width) / f32::from(aspect.height);
                let auto_ratio = auto_width / auto_height;

                if auto_ratio < ratio {
                    (auto_height * ratio, auto_height)
                } else {
                    (auto_width, auto_width / ratio)
                }
            }
        };

        let (window_x, window_y) = position(
            settings,
            canvas_width,
            canvas_height,
            window_width,
            window_height,
        )?;

        return Ok(Self {
            canvas_width: whole_pixels(canvas_width, "canvas width")?,
            canvas_height: whole_pixels(canvas_height, "canvas height")?,
            window_x,
            window_y,
            window_width,
            window_height,
            bar_height,
            content_width,
            content_height,
        });
    }
}

fn position(
    settings: &ResolvedSettings,
    canvas_width: f32,
    canvas_height: f32,
    window_width: f32,
    window_height: f32,
) -> Result<(f32, f32)> {
    if settings.canvas == FrameCanvas::Auto && settings.position != FramePosition::Center {
        return Err(frame_error(
            "frame position requires an explicit canvas width or aspect",
        ));
    }

    let flat_x = canvas_width - window_width;
    let flat_y = canvas_height - window_height;
    let padding = settings.padding;

    let (x, y) = match settings.position {
        FramePosition::Center => (flat_x / 2.0, flat_y / 2.0),
        FramePosition::TopLeft => (padding, padding),
        FramePosition::TopRight => (flat_x - padding, padding),
        FramePosition::BottomLeft => (padding, flat_y - padding),
        FramePosition::BottomRight => (flat_x - padding, flat_y - padding),
    };

    return Ok((x.round(), y.round()));
}

fn whole_pixels(value: f32, field: &str) -> Result<u32> {
    if !value.is_finite() || value < 1.0 || value > 32_768.0 {
        return Err(frame_error(format!(
            "{field} must be between 1 and 32768 pixels, got {value}"
        )));
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "checked above to be finite and within 1..=32768, and `round` makes it whole"
    )]
    let pixels = value.round() as u32;
    return Ok(pixels);
}

#[cfg(test)]
mod tests {
    use super::{crop::GridCropPlan, *};
    use resvg::tiny_skia::IntSize;
    use termtrace_model::artifact::frame::{
        FrameAspect, FrameCrop, FrameEdge, FrameGradient, FrameRowRange, FrameShadow,
        FrameShadowLayer, FrameTitleFont,
    };
    use termtrace_terminal::GhosttyVt;

    /// Failure cases these tests cover:
    ///
    /// Frame: missing font falls back, output is nondeterministic, transparent corners become
    /// opaque, `none` still draws chrome, rings get fills, the titlebar color is not sampled,
    /// DPI does not match 96-DPI 1x scaling or scales pixel edge width, canvas aspect or position
    /// is wrong, invalid colors are accepted, crop settings are ignored without a grid, new window
    /// controls/dividers/alignment miss their region or overlap titles, bezel tints terminal
    /// pixels or fails to expand outer bounds, angled gradients ignore angles, hard/offset/colored
    /// shadows fail to paint at the offset, or `window == none` emits a zero-height SVG rect.
    ///
    /// Crop: an empty styled cell or a wide tail counts as empty, trim does not cut all four
    /// edges, balance does not equalize margins or escapes an explicit row range, collapse keeps
    /// the wrong number of empty rows or ignores trimmed edges, an explicit row range is not
    /// clamped, an all-empty grid is trimmed to nothing, the cell origin maps to the wrong
    /// pixels, or a capture smaller than its grid reads out of bounds.
    ///
    /// Video frame: an odd canvas reaches the encoder, the canvas differs from the still frame,
    /// the shadow darkens the terminal, corners are not rounded, the title bar is not sampled or
    /// ignores an explicit color, the canvas background or position is ignored, a crop or a
    /// wrong frame size is accepted, new presets (glass, brutalist, adwaita) diverge between still
    /// and video composition, or composition is nondeterministic.
    const BACKGROUND: [u8; 4] = [0x10, 0x20, 0x30, 0xff];

    fn capture(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(
            usize::try_from(width * height * 4).expect("test capture fits memory"),
        );
        for y in 0..height {
            for x in 0..width {
                bytes.extend_from_slice(&pixel(x, y));
            }
        }

        let size = IntSize::from_wh(width, height).expect("test capture size");
        let pixmap = Pixmap::from_vec(bytes, size).expect("test capture pixels");
        return pixmap.encode_png().expect("encode test capture");
    }

    fn solid_capture(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
        return capture(width, height, |_, _| return color);
    }

    fn frame(capture_png: &[u8], settings: &FrameSettings) -> Result<Vec<u8>> {
        return frame_png(FrameRequest {
            capture_png,
            settings,
            grid: None,
        });
    }

    fn pixmap(png: &[u8]) -> Pixmap {
        return Pixmap::decode_png(png).expect("decode framed test PNG");
    }

    fn rgba(pixmap: &Pixmap, x: u32, y: u32) -> [u8; 4] {
        let pixel = pixmap.pixel(x, y).expect("test pixel inside framed PNG");
        let color = pixel.demultiply();
        return [color.red(), color.green(), color.blue(), color.alpha()];
    }

    fn terminal(cols: u16, rows: u16, writes: &[(u16, u16, &str)]) -> SemanticState {
        let mut terminal = GhosttyVt::new(cols, rows, 0).expect("create test terminal");
        for (row, column, text) in writes {
            terminal.write(format!("\x1b[{};{}H{text}", row + 1, column + 1).as_bytes());
        }

        let mut state = terminal.snapshot().expect("snapshot test terminal");
        state.cursor.visible = false;
        return state;
    }

    fn settings(preset: FramePreset) -> FrameSettings {
        return FrameSettings {
            preset,
            ..FrameSettings::default()
        };
    }

    fn interpolate(mine: [u8; 4], expected: [u8; 4], tolerance: u8, label: &str) {
        for (actual, expected) in mine.iter().zip(expected) {
            assert!(
                actual.abs_diff(expected) <= tolerance,
                "{label}: got {mine:?}, expected {expected:?}"
            );
        }
    }

    const WIDTH: u32 = 400;
    const HEIGHT: u32 = 100;

    fn standard_capture() -> Vec<u8> {
        return solid_capture(WIDTH, HEIGHT, BACKGROUND);
    }

    #[test]
    fn macos_preset_adds_the_point_scaled_title_bar_and_padding() {
        let framed = frame(&standard_capture(), &settings(FramePreset::Macos)).expect("frame");
        let framed = pixmap(&framed);
        // At default 96 DPI (1x): 400 + 40*2 = 480 width; 100 + 28 + 40*2 = 208 height.
        assert_eq!(framed.width(), 480);
        assert_eq!(framed.height(), 208);
        assert_eq!(rgba(&framed, 0, 0)[3], 0, "canvas corner stays transparent");
        assert_eq!(
            rgba(&framed, 240, 54),
            BACKGROUND,
            "the title bar samples the capture background"
        );
        assert_eq!(
            rgba(&framed, 240, 100),
            BACKGROUND,
            "the capture is placed below the bar"
        );
        assert_ne!(
            rgba(&framed, 240, 40),
            BACKGROUND,
            "the inside edge row is highlighted"
        );

        interpolate(
            rgba(&framed, 240, 41),
            BACKGROUND,
            1,
            "the edge stays one pixel wide",
        );
    }

    #[test]
    fn none_preset_returns_the_bare_capture() {
        let framed = frame(&standard_capture(), &settings(FramePreset::None)).expect("frame");
        let framed = pixmap(&framed);
        assert_eq!(framed.width(), WIDTH);
        assert_eq!(framed.height(), HEIGHT);
        assert_eq!(rgba(&framed, 0, 0), BACKGROUND);
        assert_eq!(rgba(&framed, WIDTH - 1, HEIGHT - 1), BACKGROUND);
    }

    #[test]
    fn macos_rings_draw_outlines_instead_of_filled_buttons() {
        let mut settings = settings(FramePreset::MacosRings);
        settings.title = Some("rings".to_owned());
        let framed = pixmap(&frame(&standard_capture(), &settings).expect("frame"));
        // 1x: window_x = 40, first button cx = 58, cy = 54, r = 6.
        assert_eq!(
            rgba(&framed, 58, 54),
            BACKGROUND,
            "ring centers stay unfilled"
        );

        let mut saw_ring = false;
        for x in 50..67 {
            let pixel = rgba(&framed, x, 54);
            if pixel[0] > BACKGROUND[0] + 20
                && pixel[1] > BACKGROUND[1] + 20
                && pixel[2] > BACKGROUND[2] + 20
            {
                saw_ring = true;
            }
        }

        assert!(saw_ring, "a gray ring outline is drawn");
    }

    #[test]
    fn macos_preset_fills_traffic_lights_in_carbon_colors() {
        let framed =
            pixmap(&frame(&standard_capture(), &settings(FramePreset::Macos)).expect("frame"));
        // 1x: window_x = 40, cx = 58, 78, 98, cy = 54.
        let red = rgba(&framed, 58, 54);
        assert!(red[0] > 200 && red[1] < 140 && red[2] < 140, "{red:?}");
        let yellow = rgba(&framed, 78, 54);
        assert!(
            yellow[0] > 200 && yellow[1] > 150 && yellow[2] < 100,
            "{yellow:?}"
        );
        let green = rgba(&framed, 98, 54);
        assert!(green[1] > 150 && green[0] < 120, "{green:?}");
    }

    #[test]
    fn dpi_scales_points_at_96_dpi_baseline_but_not_the_edge_width() {
        let png = standard_capture();
        let mut low = settings(FramePreset::Macos);
        low.dpi = Some(96);
        let low = pixmap(&frame(&png, &low).expect("frame capture at 1x"));
        let mut high = settings(FramePreset::Macos);
        high.dpi = Some(192);
        let high = pixmap(&frame(&png, &high).expect("frame capture at 2x"));

        assert_eq!((low.width(), low.height()), (480, 208));
        assert_eq!((high.width(), high.height()), (560, 316));
        assert_ne!(
            rgba(&high, 280, 80),
            BACKGROUND,
            "the 2x edge occupies the first window row"
        );

        interpolate(
            rgba(&high, 280, 81),
            BACKGROUND,
            1,
            "the edge stays one pixel wide at 2x",
        );

        assert_ne!(
            rgba(&low, 240, 40),
            BACKGROUND,
            "the 1x edge occupies the first window row"
        );

        interpolate(
            rgba(&low, 240, 41),
            BACKGROUND,
            1,
            "the edge stays one pixel wide at 1x",
        );
    }

    #[test]
    fn fixed_canvas_position_places_the_window_in_the_corner() {
        let mut settings = settings(FramePreset::Macos);
        settings.canvas = Some(FrameCanvas::Width(800));
        settings.position = Some(FramePosition::TopLeft);
        let framed = pixmap(&frame(&standard_capture(), &settings).expect("frame"));
        assert_eq!(framed.width(), 800);
        assert_eq!(framed.height(), 208);
        assert_eq!(rgba(&framed, 120, 54), BACKGROUND);
        assert_eq!(rgba(&framed, 0, 0)[3], 0);
    }

    #[test]
    fn canvas_aspect_centers_the_window() {
        let mut settings = settings(FramePreset::Macos);
        settings.canvas = Some(FrameCanvas::Aspect(FrameAspect {
            width: 16,
            height: 9,
        }));
        let framed = pixmap(&frame(&standard_capture(), &settings).expect("frame"));
        let ratio = f64::from(framed.width()) / f64::from(framed.height());

        assert!((ratio - 16.0 / 9.0).abs() < 0.02, "{ratio}");
        assert!(framed.height() > 208 || framed.width() > 480);
    }

    #[test]
    fn background_gradient_supports_vertical_horizontal_and_diagonal_angles() {
        let mut vertical = settings(FramePreset::Macos);
        vertical.background = Some(FrameBackground::Gradient(FrameGradient {
            top: "#ffffff".to_owned(),
            bottom: "#000000".to_owned(),
            angle_degrees: None,
        }));
        let framed = pixmap(&frame(&standard_capture(), &vertical).expect("vertical gradient"));
        let top = rgba(&framed, 6, 6);
        let bottom = rgba(&framed, 6, framed.height() - 6);

        assert!(top[0] > 230, "{top:?}");
        assert!(bottom[0] < 20, "{bottom:?}");

        let mut horizontal = settings(FramePreset::Macos);
        horizontal.background = Some(FrameBackground::Gradient(FrameGradient {
            top: "#ffffff".to_owned(),
            bottom: "#000000".to_owned(),
            angle_degrees: Some(90.0),
        }));
        let framed = pixmap(&frame(&standard_capture(), &horizontal).expect("horizontal gradient"));
        let left = rgba(&framed, 6, framed.height() / 2);
        let right = rgba(&framed, framed.width() - 6, framed.height() / 2);

        assert!(left[0] > 230, "{left:?}");
        assert!(right[0] < 20, "{right:?}");

        let mut diagonal = settings(FramePreset::Macos);
        diagonal.background = Some(FrameBackground::Gradient(FrameGradient {
            top: "#ffffff".to_owned(),
            bottom: "#000000".to_owned(),
            angle_degrees: Some(135.0),
        }));
        let framed = pixmap(&frame(&standard_capture(), &diagonal).expect("diagonal gradient"));
        let top_left = rgba(&framed, 6, 6);
        let bottom_right = rgba(&framed, framed.width() - 6, framed.height() - 6);

        assert!(top_left[0] > 210, "{top_left:?}");
        assert!(bottom_right[0] < 45, "{bottom_right:?}");
    }

    #[test]
    fn non_finite_gradient_angle_is_rejected() {
        let mut gradient = settings(FramePreset::Macos);
        gradient.background = Some(FrameBackground::Gradient(FrameGradient {
            top: "#ffffff".to_owned(),
            bottom: "#000000".to_owned(),
            angle_degrees: Some(f32::NAN),
        }));
        let error = frame(&standard_capture(), &gradient).expect_err("NaN angle must fail");
        assert!(error.to_string().contains("angle_degrees"), "{error}");
    }

    #[test]
    fn invalid_color_fails_with_its_field_name() {
        let png = solid_capture(20, 10, BACKGROUND);
        let mut settings = settings(FramePreset::Macos);
        settings.titlebar_color = Some("not-a-color".to_owned());
        let error = frame(&png, &settings).expect_err("invalid color must fail");
        assert!(error.to_string().contains("titlebar_color"), "{error}");
    }

    #[test]
    fn crop_settings_without_a_grid_fail_loudly() {
        let png = solid_capture(20, 10, BACKGROUND);
        let mut settings = settings(FramePreset::Macos);
        settings.crop = Some(FrameCrop {
            trim: true,
            ..FrameCrop::default()
        });
        let error = frame(&png, &settings).expect_err("crop without a grid must fail");
        assert!(
            error.to_string().contains("recording screen grid"),
            "{error}"
        );
    }

    #[test]
    fn same_input_and_settings_produce_identical_bytes() {
        let png = solid_capture(20, 10, BACKGROUND);
        let settings = settings(FramePreset::Macos);
        assert_eq!(
            frame(&png, &settings).expect("first frame"),
            frame(&png, &settings).expect("second frame")
        );
    }

    #[test]
    fn missing_title_font_names_the_family() {
        let png = solid_capture(20, 10, BACKGROUND);
        let mut settings = settings(FramePreset::Macos);
        settings.title = Some("title".to_owned());
        settings.title_font = Some(FrameTitleFont {
            family: Some("Definitely Not An Installed Family".to_owned()),
            ..FrameTitleFont::default()
        });
        let error = frame(&png, &settings).expect_err("missing family must fail");
        assert!(
            error
                .to_string()
                .contains("Definitely Not An Installed Family"),
            "{error}"
        );
    }

    #[test]
    fn long_title_widens_a_narrow_window_with_terminal_background() {
        let png = solid_capture(100, 40, BACKGROUND);
        let mut settings = settings(FramePreset::Macos);
        settings.title = Some("A very long title for a narrow window".to_owned());
        let framed = pixmap(&frame(&png, &settings).expect("frame"));
        let window_left = 40u32;
        let content_right = window_left + 100;

        assert!(
            framed.width() > content_right + 40,
            "the window widened past the content"
        );
        assert_eq!(
            rgba(&framed, content_right + 1, window_left + 3),
            BACKGROUND,
            "the widened title bar is terminal background"
        );
        assert_eq!(
            rgba(&framed, content_right + 1, window_left + 40),
            BACKGROUND,
            "the widened body is terminal background"
        );

        let button_clearance = 76u32;

        let mut title_left = None;
        for y in (window_left + 4)..(window_left + 24) {
            for x in (window_left + button_clearance)..(framed.width() - 42) {
                let pixel = rgba(&framed, x, y);
                if pixel != BACKGROUND && pixel[3] > 0 {
                    title_left = Some(x);
                    break;
                }
            }
            if title_left.is_some() {
                break;
            }
        }

        let title_left = title_left.expect("title ink inside the bar");

        assert!(
            title_left >= window_left + button_clearance - 2,
            "title starts at {title_left}, before {}",
            window_left + button_clearance
        );
    }

    #[test]
    fn installed_title_font_draws_text() {
        let database = system_font_database();
        let Some(family) = database.faces().next().and_then(|face| {
            return face
                .families
                .first()
                .map(|(family, _)| return family.clone());
        }) else {
            panic!("the test host has no installed fonts");
        };

        let png = solid_capture(400, 20, BACKGROUND);
        let mut settings = settings(FramePreset::Macos);
        settings.title = Some("XYZ".to_owned());
        settings.title_font = Some(FrameTitleFont {
            family: Some(family),
            ..FrameTitleFont::default()
        });
        let framed = pixmap(&frame(&png, &settings).expect("frame capture"));
        let center = framed.width() / 2;

        let mut saw_glyph = false;
        for x in (center - 30)..(center + 30) {
            for y in 44..66 {
                let pixel = rgba(&framed, x, y);
                if pixel[0] > 40 && pixel[0] > BACKGROUND[0] + 10 {
                    saw_glyph = true;
                }
            }
        }

        assert!(saw_glyph, "the title text is drawn in the title bar");
    }

    #[test]
    fn all_presets_render_distinct_valid_frames() {
        let png = standard_capture();
        let presets = [
            FramePreset::Macos,
            FramePreset::MacosRings,
            FramePreset::MacosMuted,
            FramePreset::MacosTab,
            FramePreset::Adwaita,
            FramePreset::Windows,
            FramePreset::Breeze,
            FramePreset::Klassy,
            FramePreset::Minimal,
            FramePreset::Tiling,
            FramePreset::None,
        ];

        for preset in presets {
            let mut config = settings(preset);
            config.title = Some("demo".to_owned());
            let bytes = frame(&png, &config).unwrap_or_else(|error| {
                panic!("preset {preset:?} failed: {error}");
            });
            let img = pixmap(&bytes);
            assert!(img.width() >= WIDTH, "{preset:?}");
            assert!(img.height() >= HEIGHT, "{preset:?}");
        }
    }

    #[test]
    fn right_side_controls_render_for_adwaita_windows_breeze_and_klassy() {
        for preset in [
            FramePreset::Adwaita,
            FramePreset::Windows,
            FramePreset::Breeze,
            FramePreset::Klassy,
        ] {
            let framed = pixmap(&frame(&standard_capture(), &settings(preset)).expect("frame"));

            // Window starts at x=40, width=400 => right edge is x=440; controls live in 300..435.
            let mut saw_control = false;
            for y in 44..68 {
                for x in 300..435 {
                    if rgba(&framed, x, y) != BACKGROUND {
                        saw_control = true;
                        break;
                    }
                }
                if saw_control {
                    break;
                }
            }

            assert!(saw_control, "{preset:?} must draw right-side controls");
        }
    }

    #[test]
    fn klassy_omits_left_icon_and_divider() {
        let framed =
            pixmap(&frame(&standard_capture(), &settings(FramePreset::Klassy)).expect("klassy"));

        // Without a title, the left side of the title bar stays clean (only subtle sheen over BACKGROUND).
        let left_mid = rgba(&framed, 52, 54);
        assert!(
            left_mid[0].abs_diff(BACKGROUND[0]) <= 16 && left_mid[2].abs_diff(BACKGROUND[2]) <= 16,
            "klassy leaves the left side of the title bar free of fake icons: {left_mid:?}"
        );

        // Bottom row of title bar (y=67) has no opaque divider line.
        let bottom = rgba(&framed, 240, 67);
        assert!(
            bottom[0].abs_diff(BACKGROUND[0]) <= 3 && bottom[2].abs_diff(BACKGROUND[2]) <= 3,
            "klassy has no hard title bar separator: {bottom:?}"
        );
    }

    #[test]
    fn hard_offset_colored_shadow_paints_to_the_right_and_below() {
        let mut config = settings(FramePreset::Minimal);
        config.radius_points = Some(0.0);
        config.shadow = Some(FrameShadow::Custom(FrameShadowLayer {
            blur_points: 0.0,
            offset_x_points: 10.0,
            offset_y_points: 10.0,
            opacity: 1.0,
            color: Some("#ff0066".to_owned()),
        }));
        let framed = pixmap(&frame(&standard_capture(), &config).expect("hard shadow frame"));
        // Padding=36, window_x=36..436, window_y=36..162 (bar=26, height=100).
        // Shadow covers x=46..446, y=46..172.
        assert_eq!(
            rgba(&framed, 440, 166),
            [255, 0, 102, 255],
            "hard colored shadow appears at positive x/y offset"
        );
        assert_eq!(
            rgba(&framed, 30, 100)[3],
            0,
            "zero-blur shadow does not bleed left of the window"
        );
    }

    #[test]
    fn titlebar_divider_renders_and_can_be_disabled() {
        let mut with_divider = settings(FramePreset::Macos);
        with_divider.titlebar_divider = Some(FrameEdge {
            color: Some("#ff0000".to_owned()),
            width_px: Some(2.0),
        });
        let framed = pixmap(&frame(&standard_capture(), &with_divider).expect("divider frame"));
        // window_y=40, bar_height=28 => divider occupies y=66..68.
        assert_eq!(rgba(&framed, 240, 67), [255, 0, 0, 255]);

        let mut disabled = settings(FramePreset::Windows);
        disabled.titlebar_divider = Some(FrameEdge {
            color: None,
            width_px: Some(0.0),
        });
        let framed = pixmap(&frame(&standard_capture(), &disabled).expect("disabled divider"));
        // window_y=40, bar_height=30 => y=69 stays pure BACKGROUND.
        assert_eq!(rgba(&framed, 240, 69), BACKGROUND);
    }

    #[test]
    fn window_none_svg_omits_zero_height_titlebar_rect() {
        let resolved =
            ResolvedSettings::resolve(&settings(FramePreset::None), Rgba::BLACK).expect("resolve");
        let geometry = FrameGeometry::new(&resolved, WIDTH, HEIGHT, None).expect("geometry");
        let markup = build_svg(&resolved, &geometry, None).expect("svg");
        assert!(
            !markup.contains(r#"height="0""#),
            "SVG must not emit zero-height rects: {markup}"
        );
    }

    #[test]
    fn trim_drops_empty_edges_and_keeps_styled_backgrounds() {
        let state = terminal(10, 6, &[(1, 3, "AB"), (3, 1, "\x1b[41m \x1b[0m")]);
        let plan = GridCropPlan::new(
            &state,
            &FrameCrop {
                trim: true,
                ..FrameCrop::default()
            },
        )
        .expect("trim grid");
        assert_eq!(plan.columns, 1..5);
        assert_eq!(plan.bands, vec![1..4]);
        assert_eq!(plan.rows, 3);
    }

    #[test]
    fn wide_tail_cells_are_content() {
        let state = terminal(6, 2, &[(0, 2, "界")]);
        let plan = GridCropPlan::new(
            &state,
            &FrameCrop {
                trim: true,
                ..FrameCrop::default()
            },
        )
        .expect("trim wide grid");
        assert_eq!(plan.columns, 2..4);
    }

    #[test]
    fn balance_equalizes_empty_margins() {
        let state = terminal(10, 6, &[(2, 2, "A")]);
        let plan = GridCropPlan::new(
            &state,
            &FrameCrop {
                balance: true,
                ..FrameCrop::default()
            },
        )
        .expect("balance grid");
        assert_eq!(plan.columns, 0..5);
        assert_eq!(plan.bands, vec![0..5]);
    }

    #[test]
    fn collapse_blank_keeps_only_the_requested_empty_rows() {
        let state = terminal(4, 8, &[(0, 0, "A"), (5, 0, "B")]);
        let plan = GridCropPlan::new(
            &state,
            &FrameCrop {
                collapse_blank: Some(2),
                ..FrameCrop::default()
            },
        )
        .expect("collapse grid");
        assert_eq!(plan.bands, vec![0..3, 5..8]);
        assert_eq!(plan.rows, 6);
    }

    #[test]
    fn explicit_rows_are_clamped_to_the_grid() {
        let state = terminal(4, 6, &[(0, 0, "A")]);
        let plan = GridCropPlan::new(
            &state,
            &FrameCrop {
                rows: Some(FrameRowRange { start: 4, end: 99 }),
                ..FrameCrop::default()
            },
        )
        .expect("explicit rows");
        assert_eq!(plan.bands, vec![4..6]);
        assert_eq!(plan.rows, 2);
    }

    #[test]
    fn empty_grid_cannot_be_trimmed() {
        let state = terminal(4, 3, &[]);
        let error = GridCropPlan::new(
            &state,
            &FrameCrop {
                trim: true,
                ..FrameCrop::default()
            },
        )
        .expect_err("empty trim must fail");
        assert!(error.to_string().contains("no non-empty cells"), "{error}");
    }

    #[test]
    fn crop_copies_the_requested_cells_and_padding() {
        let cell_width = 10u32;
        let cell_height = 10u32;
        let padding = 5u32;
        let cols = 4u32;
        let rows = 3u32;
        let width = cols * cell_width + padding * 2;
        let height = rows * cell_height + padding * 2;

        let png = capture(width, height, |x, y| {
            let inside_x = x
                .checked_sub(padding)
                .filter(|x| return *x < cols * cell_width);

            let inside_y = y
                .checked_sub(padding)
                .filter(|y| return *y < rows * cell_height);

            return match (inside_x, inside_y) {
                (Some(x), Some(y)) => {
                    let column = u8::try_from(x / cell_width).expect("test column");
                    let row = u8::try_from(y / cell_height).expect("test row");
                    [column * 20 + 10, row * 20 + 10, 100, 255]
                }
                _ => [0, 0, 0, 255],
            };
        });

        let state = terminal(4, 3, &[(1, 1, "A")]);
        let mut settings = settings(FramePreset::None);
        settings.crop = Some(FrameCrop {
            trim: true,
            ..FrameCrop::default()
        });
        let framed = frame_png(FrameRequest {
            capture_png: &png,
            settings: &settings,
            grid: Some(FrameGrid {
                state: &state,
                geometry: FrameGridGeometry {
                    cell_width: 10,
                    cell_height: 10,
                    left: padding,
                    top: padding,
                },
            }),
        })
        .expect("crop frame");
        let framed = pixmap(&framed);
        assert_eq!(framed.width(), cell_width + padding * 2);
        assert_eq!(framed.height(), cell_height + padding * 2);
        assert_eq!(rgba(&framed, padding, padding), [30, 30, 100, 255]);
        assert_eq!(rgba(&framed, 0, 0), [0, 0, 0, 255]);
    }

    #[test]
    fn capture_smaller_than_the_grid_fails() {
        let png = solid_capture(12, 12, BACKGROUND);
        let state = terminal(4, 3, &[(0, 0, "A")]);
        let mut settings = settings(FramePreset::None);
        settings.crop = Some(FrameCrop {
            rows: Some(FrameRowRange { start: 0, end: 3 }),
            ..FrameCrop::default()
        });
        let error = frame_png(FrameRequest {
            capture_png: &png,
            settings: &settings,
            grid: Some(FrameGrid {
                state: &state,
                geometry: FrameGridGeometry {
                    cell_width: 10,
                    cell_height: 10,
                    left: 5,
                    top: 5,
                },
            }),
        })
        .expect_err("small capture must fail");
        assert!(
            error.to_string().contains("smaller than its recorded"),
            "{error}"
        );
    }

    #[test]
    fn edge_width_zero_disables_the_highlight() {
        let png = standard_capture();
        let mut settings = settings(FramePreset::Macos);
        settings.edge = Some(FrameEdge {
            width_px: Some(0.0),
            ..FrameEdge::default()
        });
        let framed = pixmap(&frame(&png, &settings).expect("frame capture"));
        assert_eq!(rgba(&framed, 240, 40), BACKGROUND);
    }

    #[test]
    fn custom_shadow_is_optional_and_visible() {
        let png = standard_capture();
        let mut settings = settings(FramePreset::Macos);
        settings.shadow = Some(FrameShadow::Custom(FrameShadowLayer {
            blur_points: 10.0,
            offset_x_points: 0.0,
            offset_y_points: 8.0,
            opacity: 0.8,
            color: None,
        }));
        let framed = pixmap(&frame(&png, &settings).expect("frame capture"));
        // window_y=40, window_h=128 => window bottom=168; shadow paints below y=168.
        let below = rgba(&framed, 240, 174);
        assert!(below[3] > 0, "custom shadow paints below the window");
    }

    const VIDEO: [u8; 4] = [0x10, 0x20, 0x30, 0xff];

    fn video_frame(width: u32, height: u32, color: [u8; 4]) -> VideoFrame {
        let mut rgba = Vec::with_capacity(
            usize::try_from(width * height * 4).expect("test video frame fits memory"),
        );
        for _ in 0..width * height {
            rgba.extend_from_slice(&color);
        }
        return VideoFrame::from_rgba(width, height, &rgba).expect("test video frame");
    }

    fn pane(width: u32, height: u32) -> VideoPaneSpec {
        return VideoPaneSpec {
            content_width: width,
            content_height: height,
            background: [VIDEO[0], VIDEO[1], VIDEO[2]],
        };
    }

    fn framed_video(content: (u32, u32), settings: &FrameSettings) -> Pixmap {
        let plan = plan_video_frame(pane(content.0, content.1), settings).expect("video plan");
        let frame = video_frame(content.0, content.1, VIDEO);
        let composed = compose_single_video_frame(&plan, &frame).expect("compose video frame");
        assert_eq!(
            (composed.width(), composed.height()),
            (plan.width(), plan.height())
        );
        return pixmap(&composed.png().expect("encode composed frame"));
    }

    #[test]
    fn video_frame_pads_odd_canvases_to_even_dimensions() {
        let bare = framed_video((99, 49), &settings(FramePreset::None));
        assert_eq!((bare.width(), bare.height()), (100, 50));
        assert_eq!(rgba(&bare, 0, 0), VIDEO);
        assert_eq!(rgba(&bare, 98, 48), VIDEO);
        assert_eq!(rgba(&bare, 99, 0)[3], 0, "the padded column stays empty");
        assert_eq!(rgba(&bare, 0, 49)[3], 0, "the padded row stays empty");

        let mut low = settings(FramePreset::Macos);
        low.dpi = Some(75);
        let framed = framed_video((99, 49), &low);
        assert!(framed.width().is_multiple_of(2), "{}", framed.width());
        assert!(framed.height().is_multiple_of(2), "{}", framed.height());
    }

    #[test]
    fn video_frame_canvas_matches_the_still_frame_across_presets() {
        for preset in [
            FramePreset::Macos,
            FramePreset::Klassy,
            FramePreset::Windows,
            FramePreset::Adwaita,
        ] {
            let mut config = settings(preset);
            config.title = Some("demo".to_owned());
            let still = pixmap(&frame(&standard_capture(), &config).expect("still frame"));
            let video = framed_video((WIDTH, HEIGHT), &config);
            assert_eq!(
                (video.width(), video.height()),
                (still.width(), still.height()),
                "{preset:?}"
            );
            assert_eq!(video.data(), still.data(), "{preset:?} pixel parity");
        }
    }

    #[test]
    fn video_frame_shadow_stays_behind_the_terminal() {
        let mut settings = settings(FramePreset::Macos);
        settings.shadow = Some(FrameShadow::Strong);
        let video = framed_video((WIDTH, HEIGHT), &settings);

        for (x, y) in [(42, 70), (240, 118), (430, 150)] {
            assert_eq!(rgba(&video, x, y), VIDEO, "pixel {x},{y}");
        }

        assert!(
            rgba(&video, 240, 178)[3] > 0,
            "the shadow paints below the window"
        );
    }

    #[test]
    fn video_frame_masks_rounded_corners() {
        let video = framed_video((WIDTH, HEIGHT), &settings(FramePreset::Macos));
        let bottom = 40 + 28 + HEIGHT - 1;
        assert_ne!(rgba(&video, 40, bottom), VIDEO, "the corner is cut");
        assert_eq!(rgba(&video, 40 + 14, bottom - 14), VIDEO);
    }

    #[test]
    fn video_frame_samples_or_overrides_the_title_bar() {
        let sampled = framed_video((WIDTH, HEIGHT), &settings(FramePreset::Macos));
        assert_eq!(rgba(&sampled, 240, 54), VIDEO);

        let mut explicit = settings(FramePreset::Macos);
        explicit.titlebar_color = Some("#ff0000".to_owned());
        let explicit = framed_video((WIDTH, HEIGHT), &explicit);
        assert_eq!(rgba(&explicit, 240, 54), [255, 0, 0, 255]);
    }

    #[test]
    fn video_frame_paints_the_canvas_background() {
        let mut solid = settings(FramePreset::Macos);
        solid.background = Some(FrameBackground::Color("#00ff00".to_owned()));
        let solid = framed_video((WIDTH, HEIGHT), &solid);
        assert_eq!(rgba(&solid, 0, 0), [0, 255, 0, 255]);

        let mut gradient = settings(FramePreset::Macos);
        gradient.background = Some(FrameBackground::Gradient(FrameGradient {
            top: "#ffffff".to_owned(),
            bottom: "#000000".to_owned(),
            angle_degrees: None,
        }));
        let gradient = framed_video((WIDTH, HEIGHT), &gradient);
        assert!(rgba(&gradient, 6, 6)[0] > 230);
        assert!(rgba(&gradient, 6, gradient.height() - 6)[0] < 20);
    }

    #[test]
    fn video_frame_honors_canvas_width_and_position() {
        let mut settings = settings(FramePreset::Macos);
        settings.canvas = Some(FrameCanvas::Width(801));
        settings.position = Some(FramePosition::TopLeft);
        let video = framed_video((WIDTH, HEIGHT), &settings);
        assert_eq!((video.width(), video.height()), (802, 208));
        assert_eq!(rgba(&video, 42, 70), VIDEO);
        assert_eq!(rgba(&video, 801, 0)[3], 0, "the padded column stays empty");
    }

    #[test]
    fn video_frame_rejects_crops_and_wrong_frame_sizes() {
        let mut cropped = settings(FramePreset::None);
        cropped.crop = Some(FrameCrop {
            trim: true,
            ..FrameCrop::default()
        });
        let error = plan_video_frame(pane(10, 10), &cropped)
            .err()
            .expect("crop must fail");
        assert!(
            error.to_string().contains("does not support crop"),
            "{error}"
        );

        let plan = plan_video_frame(pane(10, 10), &settings(FramePreset::None)).expect("plan");
        let error = compose_single_video_frame(&plan, &video_frame(10, 12, VIDEO))
            .err()
            .expect("wrong size must fail");
        assert!(error.to_string().contains("expected 10x10"), "{error}");
    }

    #[test]
    fn video_frame_composition_is_deterministic() {
        let settings = settings(FramePreset::Macos);
        let compose = || {
            let plan = plan_video_frame(pane(40, 20), &settings).expect("plan");
            let frame = video_frame(40, 20, VIDEO);
            return compose_single_video_frame(&plan, &frame)
                .expect("compose")
                .rgba()
                .to_vec();
        };
        assert_eq!(compose(), compose());
    }

    #[test]
    fn balance_stays_inside_an_explicit_row_range() {
        let state = terminal(10, 10, &[(5, 4, "A")]);
        let plan = GridCropPlan::new(
            &state,
            &FrameCrop {
                balance: true,
                rows: Some(FrameRowRange { start: 4, end: 10 }),
                ..FrameCrop::default()
            },
        )
        .expect("balanced row range");
        assert_eq!(plan.bands, vec![4..7]);
        assert_eq!(plan.columns, 0..9);
    }

    #[test]
    fn trim_then_collapse_keeps_inner_blank_rows_only() {
        let state = terminal(6, 10, &[(2, 1, "A"), (7, 1, "B")]);
        let plan = GridCropPlan::new(
            &state,
            &FrameCrop {
                trim: true,
                collapse_blank: Some(1),
                ..FrameCrop::default()
            },
        )
        .expect("trim and collapse");
        assert_eq!(plan.bands, vec![2..4, 7..8]);
        assert_eq!(plan.columns, 1..2);
        assert_eq!(plan.rows, 3);
    }

    #[test]
    fn still_frame_preserves_card_backing_under_transparent_capture_pixels() {
        let transparent_and_semi = capture(WIDTH, HEIGHT, |x, _| {
            if x < WIDTH / 2 {
                return [0, 0, 0, 0];
            }
            // Premultiplied RGBA for 50% opaque pure red.
            return [128, 0, 0, 128];
        });

        let mut frame_settings = settings(FramePreset::Macos);
        frame_settings.titlebar_color = Some("#112233".to_owned());
        frame_settings.background = Some(FrameBackground::Color("#00ff00".to_owned()));
        frame_settings.edge = Some(FrameEdge {
            color: Some("#ff00ff".to_owned()),
            width_px: Some(2.0),
        });
        let framed = pixmap(&frame(&transparent_and_semi, &frame_settings).expect("frame"));
        assert_eq!(
            rgba(&framed, 0, 0),
            [0, 255, 0, 255],
            "outer canvas keeps its background"
        );
        assert_eq!(
            rgba(&framed, 120, 120),
            [0x11, 0x22, 0x33, 255],
            "transparent capture reveals card backing, not outer canvas"
        );

        let semi = rgba(&framed, 300, 120);

        assert_eq!(semi[3], 255);
        assert!(
            semi[0] > 0x60 && semi[1] < 0x22 && semi[2] < 0x33,
            "semi-transparent capture blends over card backing, not outer green: {semi:?}"
        );

        let bottom_corner_y = 40 + 28 + HEIGHT - 1;

        assert_ne!(
            rgba(&framed, 40, bottom_corner_y),
            [0x11, 0x22, 0x33, 255],
            "rounded corner outside card mask must not show card backing"
        );
        assert_eq!(
            rgba(&framed, 240, 40),
            [255, 0, 255, 255],
            "edge stroke renders on top of card"
        );
    }

    #[test]
    fn hide_cursor_inner_padding_and_highlight_rows_work_and_validate() {
        use termtrace_model::terminal::state::CursorStyle;

        let mut state = terminal(10, 6, &[(1, 1, "A"), (3, 1, "B")]);
        state.cursor.visible = true;
        state.cursor.in_viewport = true;
        state.cursor.column = Some(2);
        state.cursor.row = Some(2);
        state.cursor.style = CursorStyle::Block;

        let geometry = FrameGridGeometry {
            cell_width: 10,
            cell_height: 20,
            left: 10,
            top: 10,
        };

        let raw_w = 10 * 10 + 20;
        let raw_h = 6 * 20 + 20;
        let raw = capture(raw_w, raw_h, |x, y| {
            // Paint bright red cursor block at col 2, row 2 => x in 30..40, y in 50..70
            if (30..40).contains(&x) && (50..70).contains(&y) {
                return [255, 0, 0, 255];
            }

            // Paint bright green text strip on rows 1 and 3
            if (30..50).contains(&y) || (70..90).contains(&y) {
                return [40, 180, 90, 255];
            }
            return [20, 24, 30, 255];
        });

        // hide_cursor without grid must fail
        let mut no_grid = settings(FramePreset::None);
        no_grid.hide_cursor = true;
        assert!(frame(&raw, &no_grid).is_err());

        // highlight_rows without grid must fail
        let mut hl_no_grid = settings(FramePreset::None);
        hl_no_grid.highlight_rows = Some(FrameRowRange { start: 1, end: 2 });
        assert!(frame(&raw, &hl_no_grid).is_err());

        // invalid inner_padding_points must fail
        let mut bad_pad = settings(FramePreset::None);
        bad_pad.inner_padding_points = Some(-4.0);
        assert!(frame(&raw, &bad_pad).is_err());

        // mask_native_cursor_png erases the red cursor pixel cleanly
        let masked = mask_native_cursor_png(
            &raw,
            FrameGrid {
                state: &state,
                geometry,
            },
        )
        .expect("mask cursor");
        let masked_px = pixmap(&masked);
        assert_eq!(rgba(&masked_px, 35, 60), [20, 24, 30, 255]);

        // Combined hide_cursor + inner_padding_points + highlight_rows + crop
        let mut combined = settings(FramePreset::None);
        combined.padding_points = Some(0.0);
        combined.radius_points = Some(0.0);
        combined.hide_cursor = true;
        combined.inner_padding_points = Some(8.0);
        combined.highlight_rows = Some(FrameRowRange { start: 3, end: 4 });
        let framed = pixmap(
            &frame_png(FrameRequest {
                capture_png: &raw,
                settings: &combined,
                grid: Some(FrameGrid {
                    state: &state,
                    geometry,
                }),
            })
            .expect("combined frame"),
        );
        assert_eq!(framed.width(), raw_w + 16);
        assert_eq!(framed.height(), raw_h + 16);

        // Row 1 is non-highlighted -> dimmed green (below original 180)
        // Row 3 is highlighted -> bright green (close to original 180) and has blue accent at x=0
        let row1_y = 8 + 10 + 20 + 10;
        let row3_y = 8 + 10 + 3 * 20 + 10;
        let dimmed = rgba(&framed, 50, row1_y);
        let lit = rgba(&framed, 50, row3_y);
        assert!(
            dimmed[1] < lit[1],
            "non-highlighted row must be dimmed relative to highlighted row: dimmed={dimmed:?} lit={lit:?}"
        );
        let accent = rgba(&framed, 1, row3_y);
        assert!(
            accent[2] > accent[0] && accent[2] > 180,
            "highlighted row should have blue accent bar on left edge: {accent:?}"
        );
    }

    #[test]
    fn static_video_frame_overlay_matches_per_frame_composition() {
        let content_width = 160u32;
        let content_height = 100u32;
        let mut content_rgba = Vec::with_capacity((content_width * content_height * 4) as usize);
        for y in 0..content_height {
            for x in 0..content_width {
                let r = u8::try_from((x * 255) / content_width).unwrap_or(0);
                let g = u8::try_from((y * 255) / content_height).unwrap_or(0);
                let b =
                    u8::try_from(((x + y) * 127) / (content_width + content_height)).unwrap_or(0);
                content_rgba.extend_from_slice(&[r, g, b, 255]);
            }
        }

        let terminal =
            VideoFrame::from_rgba(content_width, content_height, &content_rgba).expect("frame");

        let spec = VideoPaneSpec {
            content_width,
            content_height,
            background: [24, 30, 42],
        };

        let cases = [
            {
                let mut s = settings(FramePreset::Klassy);
                s.background = Some(FrameBackground::Color("#161b22".to_owned()));
                s.title = Some("demo".to_owned());
                s
            },
            {
                use termtrace_model::artifact::frame::FrameGradient;

                let mut s = settings(FramePreset::Macos);
                s.background = Some(FrameBackground::Gradient(FrameGradient {
                    top: "#1e293b".to_owned(),
                    bottom: "#0f172a".to_owned(),
                    angle_degrees: Some(135.0),
                }));
                s
            },
            settings(FramePreset::Macos),
        ];

        for case in &cases {
            let plan = plan_video_frame(spec, case).expect("plan video frame");
            let composed = compose_single_video_frame(&plan, &terminal).expect("compose frame");
            let overlay = video_frame_static_overlay(spec, case)
                .expect("overlay")
                .expect("overlay present");
            assert_eq!(overlay.width, plan.width());
            assert_eq!(overlay.height, plan.height());

            let overlay_decoder = png::Decoder::new(overlay.png.as_slice());
            let mut reader = overlay_decoder.read_info().expect("overlay header");
            let mut overlay_rgba = vec![0u8; reader.output_buffer_size()];
            reader.next_frame(&mut overlay_rgba).expect("overlay frame");

            let expected = composed.rgba();

            let mut max_diff = 0u8;
            for y in 0..overlay.height {
                for x in 0..overlay.width {
                    let idx = ((y * overlay.width + x) * 4) as usize;
                    let (tr, tg, tb) = if x >= overlay.content_x
                        && x < overlay.content_x + content_width
                        && y >= overlay.content_y
                        && y < overlay.content_y + content_height
                    {
                        let tidx = (((y - overlay.content_y) * content_width
                            + (x - overlay.content_x))
                            * 4) as usize;
                        (
                            content_rgba[tidx],
                            content_rgba[tidx + 1],
                            content_rgba[tidx + 2],
                        )
                    } else {
                        (0, 0, 0)
                    };

                    let oa = f32::from(overlay_rgba[idx + 3]) / 255.0;
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "blended channel is clamped to 0..=255"
                    )]
                    let blend = |oc: u8, tc: u8| -> u8 {
                        let out = f32::from(oc) * oa + f32::from(tc) * (1.0 - oa);
                        return out.round().clamp(0.0, 255.0) as u8;
                    };
                    let got = [
                        blend(overlay_rgba[idx], tr),
                        blend(overlay_rgba[idx + 1], tg),
                        blend(overlay_rgba[idx + 2], tb),
                    ];

                    for channel in 0..3 {
                        max_diff = max_diff.max(got[channel].abs_diff(expected[idx + channel]));
                    }
                }
            }

            assert!(
                max_diff <= 1,
                "static overlay drifted from per-frame composition by {max_diff} LSB"
            );
        }
    }
}
