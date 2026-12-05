//! Framed native terminal captures.
//!
//! A frame adds window chrome, a title, an edge, and a shadow around one native PNG capture.
//! The chrome is built as an SVG scene and rasterized with resvg so corners, text, and filters
//! share one deterministic renderer.

use crate::{
    error::{frame_error, Result},
    raster::encode_pixmap_png,
    video::{
        draw_framed_pane, even_dimension, hex, video_pane, VideoCanvas, VideoFrame, VideoLayout,
        VideoPaneSpec,
    },
};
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
    fmt::Write as _,
    ops::Range,
    sync::{Arc, LazyLock},
};
use termtrace_model::{
    artifact::frame::{
        FrameBackground, FrameCanvas, FrameCrop, FrameEdge, FramePosition, FramePreset,
        FrameSettings, FrameShadow, FrameTitleFont, FrameWindow,
    },
    terminal::state::{CellState, ColorSpec, SemanticState, WideKind},
};

/// Stable framed PNG renderer identity.
pub const FRAME_PNG_RENDERER: &str = "termtrace-frame-png-resvg-v1";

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
        .map_err(|error| return frame_error(format!("encode frame PNG: {error}")));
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
        .map_err(|error| return frame_error(format!("read capture PNG header: {error}")))?;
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

pub(crate) fn prepare_content(
    capture_png: &[u8],
    settings: &FrameSettings,
    grid: Option<FrameGrid<'_>>,
) -> Result<PreparedContent> {
    return prepare_content_with_columns(capture_png, settings, grid, None);
}

pub(crate) fn prepare_content_with_columns(
    capture_png: &[u8],
    settings: &FrameSettings,
    grid: Option<FrameGrid<'_>>,
    columns: Option<Range<u16>>,
) -> Result<PreparedContent> {
    return prepare_content_with_bands(capture_png, settings, grid, None, columns);
}

pub(crate) fn prepare_content_with_bands(
    capture_png: &[u8],
    settings: &FrameSettings,
    grid: Option<FrameGrid<'_>>,
    bands: Option<&[Range<u16>]>,
    columns: Option<Range<u16>>,
) -> Result<PreparedContent> {
    let capture = Pixmap::decode_png(capture_png)
        .map_err(|error| return frame_error(format!("decode native capture PNG: {error}")))?;
    let background = sample_background(&capture);
    let pixmap = frame_content(capture, grid, settings, background, columns, bands)?;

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

    let chrome = chrome_layer(&resolved, &geometry)?;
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
    return chrome_layer(&resolved, &geometry);
}

fn chrome_layer(resolved: &ResolvedSettings, geometry: &FrameGeometry) -> Result<ChromeLayer> {
    let svg = build_svg(resolved, geometry)?;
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
        .map_err(|error| return frame_error(format!("decode native capture PNG: {error}")))?;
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

    return Ok(VideoFramePlan {
        width,
        height,
        layout: VideoLayout::new(background, vec![pane])?,
    });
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
        ResolvedBackground::Gradient { top, bottom } => {
            let shader = LinearGradient::new(
                Point::from_xy(0.0, 0.0),
                Point::from_xy(0.0, pixel_extent(height)),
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
            let rect = Rect::from_xywh(0.0, 0.0, pixel_extent(width), pixel_extent(height))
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
        .map_err(|error| return frame_error(format!("parse frame SVG: {error}")))?;
    let size = tree.size().to_int_size();
    let mut pixmap = Pixmap::new(size.width(), size.height())
        .ok_or_else(|| return frame_error("allocate frame PNG surface"))?;
    resvg::render(&tree, Transform::default(), &mut pixmap.as_mut());
    return Ok(pixmap);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Rgba {
    r: u8,
    g: u8,
    b: u8,
    a: u8,
}

impl Rgba {
    const WHITE: Self = Self {
        r: 255,
        g: 255,
        b: 255,
        a: 255,
    };

    fn opacity(self) -> f32 {
        return f32::from(self.a) / 255.0;
    }

    pub(crate) fn rgb(self) -> [u8; 3] {
        return [self.r, self.g, self.b];
    }
}

#[derive(Clone, Copy, Debug)]
struct ShadowLayer {
    sigma: f32,
    offset_y: f32,
    opacity: f32,
}

#[derive(Clone, Debug)]
enum ResolvedBackground {
    Transparent,
    Color(Rgba),
    Gradient { top: Rgba, bottom: Rgba },
}

#[derive(Clone, Debug)]
struct ResolvedFont {
    family: String,
    size_points: f32,
    weight: u16,
    color: Rgba,
}

#[derive(Clone, Debug)]
struct ResolvedSettings {
    window: FrameWindow,
    title: Option<String>,
    title_font: ResolvedFont,
    titlebar: Rgba,
    radius: f32,
    edge: Option<(Rgba, f32)>,
    shadows: Vec<ShadowLayer>,
    padding: f32,
    background: ResolvedBackground,
    canvas: FrameCanvas,
    position: FramePosition,
    scale: f32,
}

impl ResolvedSettings {
    fn title_text(&self) -> Option<&str> {
        return self
            .title
            .as_deref()
            .filter(|title| return !title.is_empty() && self.window != FrameWindow::None);
    }

    fn resolve(settings: &FrameSettings, sampled: Rgba) -> Result<Self> {
        let dpi = settings.dpi.unwrap_or(144);
        let scale = point_scale(dpi)?;
        let preset = preset(settings.preset, scale)?;
        let window = settings.window.unwrap_or(preset.window);
        let title_font = resolve_title_font(settings.title_font.as_ref())?;
        let title = settings.title.clone();
        let titlebar = match settings.titlebar_color.as_deref() {
            Some(value) => parse_color("titlebar_color", value)?,
            None => sampled,
        };

        let radius_points = settings.radius_points.unwrap_or(preset.radius_points);
        let edge = resolve_edge(settings.edge.as_ref(), preset.edge)?;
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
            title_font,
            titlebar,
            radius: radius_points * scale,
            edge,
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
    radius_points: f32,
    edge: Option<(Rgba, f32)>,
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
    return Ok(f32::from(dpi) / 72.0);
}

const TITLE_BUTTON_CLEARANCE_POINTS: f32 = 12.0;
const LAST_BUTTON_EDGE_POINTS: f32 = 66.0;

fn minimum_window_width(title_width: Option<f32>, scale: f32) -> f32 {
    let Some(title_width) = title_width else {
        return 0.0;
    };

    let title_margin = (LAST_BUTTON_EDGE_POINTS + TITLE_BUTTON_CLEARANCE_POINTS) * scale;
    return (2.0 * title_margin + title_width).ceil();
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
    return match preset {
        FramePreset::Macos | FramePreset::MacosRings => {
            let window = if preset == FramePreset::Macos {
                FrameWindow::Macos
            } else {
                FrameWindow::MacosRings
            };
            Ok(Preset {
                window,
                radius_points: 10.0,
                edge: Some((parse_color("edge.color", "#ffffff22")?, 1.0)),
                shadows: resolve_shadow(&FrameShadow::Soft, scale)?,
                padding_points: 56.0,
            })
        }
        FramePreset::None => Ok(Preset {
            window: FrameWindow::None,
            radius_points: 0.0,
            edge: None,
            shadows: Vec::new(),
            padding_points: 0.0,
        }),
    };
}

fn resolve_title_font(font: Option<&FrameTitleFont>) -> Result<ResolvedFont> {
    let mut resolved = ResolvedFont {
        family: "Inter".to_owned(),
        size_points: 13.0,
        weight: 400,
        color: parse_color("title_font.color", "#ffffff96")?,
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

fn resolve_edge(
    edge: Option<&FrameEdge>,
    preset: Option<(Rgba, f32)>,
) -> Result<Option<(Rgba, f32)>> {
    let Some(edge) = edge else {
        return Ok(preset);
    };

    let (mut color, mut width_px) = match preset {
        Some((color, width)) => (color, width),
        None => (parse_color("edge.color", "#ffffff22")?, 1.0),
    };

    if let Some(value) = &edge.color {
        color = parse_color("edge.color", value)?;
    }

    if let Some(width) = edge.width_px {
        if !width.is_finite() || width < 0.0 {
            return Err(frame_error(format!(
                "edge.width_px must be a non-negative finite number, got {width}"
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
        offset_y: 1.0 * scale,
        opacity: 0.1225,
    };

    return match shadow {
        FrameShadow::None => Ok(Vec::new()),
        FrameShadow::Soft => Ok(vec![
            ShadowLayer {
                sigma: 34.0 * scale / 2.0,
                offset_y: 20.0 * scale,
                opacity: 0.25,
            },
            tight,
        ]),
        FrameShadow::Strong => Ok(vec![
            ShadowLayer {
                sigma: 56.0 * scale / 2.0,
                offset_y: 30.0 * scale,
                opacity: 0.5,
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

            Ok(vec![ShadowLayer {
                sigma: layer.blur_points * scale / 2.0,
                offset_y: layer.offset_y_points * scale,
                opacity: layer.opacity,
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
        FrameBackground::Gradient(gradient) => Ok(ResolvedBackground::Gradient {
            top: parse_color("background.top", &gradient.top)?,
            bottom: parse_color("background.bottom", &gradient.bottom)?,
        }),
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

    return Ok(Rgba {
        r: red,
        g: green,
        b: blue,
        a: alpha,
    });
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
    return Rgba {
        r: color.red(),
        g: color.green(),
        b: color.blue(),
        a: color.alpha(),
    };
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

fn frame_content(
    capture: Pixmap,
    grid: Option<FrameGrid<'_>>,
    settings: &FrameSettings,
    background: Rgba,
    columns: Option<Range<u16>>,
    bands: Option<&[Range<u16>]>,
) -> Result<Pixmap> {
    let crop = settings.crop.filter(|crop| return !crop_is_noop(crop));
    if crop.is_none() && columns.is_none() && bands.is_none() {
        return Ok(capture);
    }

    let grid = grid.ok_or_else(|| {
        return frame_error("frame crop settings require the recording screen grid");
    })?;

    let mut plan = GridCropPlan::new(grid.state, &crop.unwrap_or_default())?;

    if let Some(bands) = bands {
        let mut total = 0u32;

        for band in bands {
            if band.start >= band.end || band.end > grid.state.rows {
                return Err(frame_error(format!(
                    "frame crop row band {}..{} is outside the {}-row grid",
                    band.start, band.end, grid.state.rows
                )));
            }

            total = total
                .checked_add(u32::from(band.end - band.start))
                .ok_or_else(|| return frame_error("frame crop row count overflow"))?;
        }

        if total == 0 {
            return Err(frame_error("frame crop selected no rows"));
        }

        plan.bands = bands.to_vec();
        plan.rows = total;
    }

    if let Some(columns) = columns {
        let end = columns.end.min(grid.state.cols);
        let start = columns.start.min(end);

        if start == end {
            return Err(frame_error("frame crop selected no columns"));
        }

        plan.columns = start..end;
    }

    let geometry = grid.geometry;
    if geometry.cell_width == 0 || geometry.cell_height == 0 {
        return Err(frame_error("frame grid cell size must be nonzero"));
    }

    let cell_width = u32::from(geometry.cell_width);
    let cell_height = u32::from(geometry.cell_height);
    let columns = plan.columns.end - plan.columns.start;

    if columns == 0 || plan.rows == 0 {
        return Err(frame_error("frame crop selected no cells"));
    }

    let content_width = u32::from(columns)
        .checked_mul(cell_width)
        .ok_or_else(|| return frame_error("frame crop width overflow"))?;

    let content_height = plan
        .rows
        .checked_mul(cell_height)
        .ok_or_else(|| return frame_error("frame crop height overflow"))?;

    let padding_x = geometry.left;
    let padding_y = geometry.top;
    let width = content_width
        .checked_add(padding_x.saturating_mul(2))
        .ok_or_else(|| return frame_error("frame crop width overflow"))?;

    let height = content_height
        .checked_add(padding_y.saturating_mul(2))
        .ok_or_else(|| return frame_error("frame crop height overflow"))?;

    let source_width = u32::from(grid.state.cols)
        .checked_mul(cell_width)
        .ok_or_else(|| return frame_error("frame grid width overflow"))?;

    let source_height = u32::from(grid.state.rows)
        .checked_mul(cell_height)
        .ok_or_else(|| return frame_error("frame grid height overflow"))?;

    if padding_x.saturating_add(source_width) > capture.width()
        || padding_y.saturating_add(source_height) > capture.height()
    {
        return Err(frame_error(format!(
            "native capture {}x{} is smaller than its recorded {}x{} grid plus {}x{} padding",
            capture.width(),
            capture.height(),
            grid.state.cols,
            grid.state.rows,
            padding_x,
            padding_y
        )));
    }

    let mut output = Pixmap::new(width, height)
        .ok_or_else(|| return frame_error("allocate cropped frame surface"))?;
    output.fill(Color::from_rgba8(
        background.r,
        background.g,
        background.b,
        255,
    ));

    let source_stride = usize::try_from(capture.width())
        .ok()
        .and_then(|width| return width.checked_mul(4))
        .ok_or_else(|| return frame_error("frame crop stride overflow"))?;

    let destination_stride = usize::try_from(width)
        .ok()
        .and_then(|width| return width.checked_mul(4))
        .ok_or_else(|| return frame_error("frame crop stride overflow"))?;

    let copy_width = usize::try_from(content_width)
        .ok()
        .and_then(|width| return width.checked_mul(4))
        .ok_or_else(|| return frame_error("frame crop row overflow"))?;

    let source_x = to_usize(padding_x, "frame crop origin")?
        .checked_add(
            usize::from(plan.columns.start)
                .checked_mul(usize::from(geometry.cell_width))
                .ok_or_else(|| return frame_error("frame crop origin overflow"))?,
        )
        .ok_or_else(|| return frame_error("frame crop origin overflow"))?;
    let source_x = source_x
        .checked_mul(4)
        .ok_or_else(|| return frame_error("frame crop origin overflow"))?;

    let destination_x = to_usize(padding_x, "frame crop origin")?
        .checked_mul(4)
        .ok_or_else(|| return frame_error("frame crop origin overflow"))?;

    let mut destination_row = to_usize(padding_y, "frame crop origin")?;

    for band in &plan.bands {
        let source_y = to_usize(padding_y, "frame crop origin")?
            .checked_add(
                usize::from(band.start)
                    .checked_mul(usize::from(geometry.cell_height))
                    .ok_or_else(|| return frame_error("frame crop row overflow"))?,
            )
            .ok_or_else(|| return frame_error("frame crop row overflow"))?;
        let rows = usize::from(band.end - band.start)
            .checked_mul(usize::from(geometry.cell_height))
            .ok_or_else(|| return frame_error("frame crop row overflow"))?;

        let source_rows = capture
            .data()
            .chunks_exact(source_stride)
            .skip(source_y)
            .take(rows);

        let destination_rows = output
            .data_mut()
            .chunks_exact_mut(destination_stride)
            .skip(destination_row)
            .take(rows);

        for (source, destination) in source_rows.zip(destination_rows) {
            let source_end = source_x
                .checked_add(copy_width)
                .ok_or_else(|| return frame_error("frame crop row overflow"))?;
            let destination_end = destination_x
                .checked_add(copy_width)
                .ok_or_else(|| return frame_error("frame crop row overflow"))?;

            let source = source
                .get(source_x..source_end)
                .ok_or_else(|| return frame_error("frame crop read outside the capture"))?;

            let destination = destination
                .get_mut(destination_x..destination_end)
                .ok_or_else(|| return frame_error("frame crop write outside the frame"))?;
            destination.copy_from_slice(source);
        }

        destination_row = destination_row
            .checked_add(rows)
            .ok_or_else(|| return frame_error("frame crop row overflow"))?;
    }

    return Ok(output);
}

fn crop_is_noop(crop: &FrameCrop) -> bool {
    return !crop.trim && !crop.balance && crop.collapse_blank.is_none() && crop.rows.is_none();
}

#[derive(Debug)]
struct GridCropPlan {
    columns: Range<u16>,
    bands: Vec<Range<u16>>,
    rows: u32,
}

impl GridCropPlan {
    fn new(state: &SemanticState, crop: &FrameCrop) -> Result<Self> {
        if state.rows == 0 || state.cols == 0 {
            return Err(frame_error(
                "frame crop requires a non-empty recording grid",
            ));
        }

        let mut rows = Range {
            start: 0,
            end: state.rows,
        };

        if let Some(range) = crop.rows {
            let end = range.end.min(state.rows);
            let start = range.start.min(end);
            if start == end {
                return Err(frame_error(format!(
                    "frame rows {}..{} are outside the {}-row recording grid",
                    range.start, range.end, state.rows
                )));
            }

            rows = start..end;
        }

        let mut columns = Range {
            start: 0,
            end: state.cols,
        };

        if crop.trim || crop.balance {
            let Some(bounds) = content_bounds(state, rows.clone()) else {
                return Err(frame_error(
                    "frame crop found no non-empty cells in the recording grid",
                ));
            };

            if crop.trim {
                rows = bounds.top..bounds.bottom;
                columns = bounds.left..bounds.right;
            } else {
                let horizontal = bounds.left.min(state.cols - bounds.right);
                columns = bounds.left - horizontal..bounds.right + horizontal;
                let vertical = (bounds.top - rows.start).min(rows.end - bounds.bottom);
                rows = bounds.top - vertical..bounds.bottom + vertical;
            }
        }

        let bands = row_bands(state, rows, crop.collapse_blank);
        let row_count = bands
            .iter()
            .try_fold(0u32, |total, band| {
                return total.checked_add(u32::from(band.end - band.start));
            })
            .ok_or_else(|| return frame_error("frame crop row count overflow"))?;

        return Ok(Self {
            columns,
            bands,
            rows: row_count,
        });
    }
}

struct ContentBounds {
    left: u16,
    right: u16,
    top: u16,
    bottom: u16,
}

fn content_bounds(state: &SemanticState, rows: Range<u16>) -> Option<ContentBounds> {
    let mut left = state.cols;
    let mut right = 0u16;
    let mut top = state.rows;

    let mut bottom = 0u16;

    for row in state
        .grid
        .iter()
        .filter(|row| return rows.contains(&row.row))
    {
        let mut row_has_content = false;

        for cell in row.cells.iter().filter(|cell| return !cell_is_empty(cell)) {
            row_has_content = true;
            left = left.min(cell.column);
            right = right.max(cell.column.saturating_add(1));
        }

        if row_has_content {
            top = top.min(row.row);
            bottom = bottom.max(row.row.saturating_add(1));
        }
    }

    if top >= bottom || left >= right {
        return None;
    }

    right = right.min(state.cols);
    left = left.min(right);

    return Some(ContentBounds {
        left,
        right,
        top,
        bottom,
    });
}

pub(crate) fn cell_is_empty(cell: &CellState) -> bool {
    let default_background = cell.style.background == ColorSpec::None
        && cell.resolved_background.is_none()
        && !cell.style.inverse;
    return cell.wide_kind == WideKind::Narrow
        && cell.grapheme.is_empty()
        && default_background
        && !cell.selected;
}

fn row_bands(
    state: &SemanticState,
    rows: Range<u16>,
    collapse_blank: Option<u16>,
) -> Vec<Range<u16>> {
    let Some(limit) = collapse_blank else {
        return vec![rows];
    };

    let mut bands = Vec::new();
    let mut band_start: Option<u16> = None;
    let mut blank_run = 0u16;
    let rows_end = rows.end;

    for row in rows {
        let empty = state
            .grid
            .iter()
            .find(|candidate| return candidate.row == row)
            .is_none_or(|candidate| return candidate.cells.iter().all(cell_is_empty));

        if empty {
            blank_run = blank_run.saturating_add(1);
        } else {
            blank_run = 0;
        }

        let keep = !empty || blank_run <= limit;
        if keep {
            if band_start.is_none() {
                band_start = Some(row);
            }
        } else if let Some(start) = band_start.take() {
            bands.push(start..row);
        }
    }

    if let Some(start) = band_start {
        let end = state.rows.min(rows_end);

        if start < end {
            bands.push(start..end);
        }
    }

    return bands;
}

#[derive(Clone, Copy, Debug)]
struct FrameGeometry {
    canvas_width: u32,
    canvas_height: u32,
    window_x: f32,
    window_y: f32,
    window_width: f32,
    window_height: f32,
    bar_height: f32,
    content_width: f32,
    content_height: f32,
}

impl FrameGeometry {
    fn new(
        settings: &ResolvedSettings,
        content_width: u32,
        content_height: u32,
        title_width: Option<f32>,
    ) -> Result<Self> {
        let bar_height = match settings.window {
            FrameWindow::Macos | FrameWindow::MacosRings => (28.0 * settings.scale).round(),
            FrameWindow::None => 0.0,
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
        let window_width = content_width.max(minimum_window_width(title_width, settings.scale));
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

fn to_usize(value: u32, field: &str) -> Result<usize> {
    return usize::try_from(value)
        .map_err(|_error| return frame_error(format!("{field} does not fit usize")));
}

fn build_svg(settings: &ResolvedSettings, geometry: &FrameGeometry) -> Result<String> {
    let mut svg = String::new();
    let width = geometry.canvas_width;
    let height = geometry.canvas_height;
    let x = geometry.window_x;
    let y = geometry.window_y;
    let window_width = geometry.window_width;
    let window_height = geometry.window_height;
    let radius = settings.radius;

    write!(
        svg,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}">"#
    )?;
    write!(svg, "<defs>")?;
    if radius > 0.0 {
        write!(
            svg,
            r#"<clipPath id="card"><rect x="{x}" y="{y}" width="{window_width}" height="{window_height}" rx="{radius}"/></clipPath>"#
        )?;
    } else {
        write!(
            svg,
            r#"<clipPath id="card"><rect x="{x}" y="{y}" width="{window_width}" height="{window_height}"/></clipPath>"#
        )?;
    }

    for (index, shadow) in settings.shadows.iter().enumerate() {
        write!(
            svg,
            r#"<filter id="shadow{index}" filterUnits="userSpaceOnUse" x="0" y="0" width="{width}" height="{height}"><feGaussianBlur stdDeviation="{}"/></filter>"#,
            shadow.sigma
        )?;
    }

    let cutout = !settings.shadows.is_empty();
    if cutout {
        // Chrome leaves the terminal area transparent for video pixels drawn beneath it; the
        // shadow must not darken them, just as opaque capture pixels hide it in a still frame.
        write!(
            svg,
            r##"<mask id="terminal-cutout" maskUnits="userSpaceOnUse" x="0" y="0" width="{width}" height="{height}"><rect x="0" y="0" width="{width}" height="{height}" fill="#ffffff"/><g clip-path="url(#card)"><rect x="{x}" y="{}" width="{}" height="{}" fill="#000000"/></g></mask>"##,
            y + geometry.bar_height,
            geometry.content_width,
            geometry.content_height
        )?;
    }

    write!(svg, "</defs>")?;

    if cutout {
        write!(svg, r#"<g mask="url(#terminal-cutout)">"#)?;
    }

    for (index, shadow) in settings.shadows.iter().enumerate() {
        write!(
            svg,
            r##"<rect x="{x}" y="{}" width="{window_width}" height="{window_height}" rx="{radius}" fill="#000000" fill-opacity="{}" filter="url(#shadow{index})"/>"##,
            y + shadow.offset_y,
            shadow.opacity
        )?;
    }

    if cutout {
        write!(svg, "</g>")?;
    }

    if settings.window != FrameWindow::None {
        write!(
            svg,
            r##"<rect x="{}" y="{}" width="{}" height="{}" rx="{}" fill="none" stroke="#000000" stroke-opacity="0.55" stroke-width="1"/>"##,
            x - 0.5,
            y - 0.5,
            window_width + 1.0,
            window_height + 1.0,
            radius + 0.5
        )?;
    }

    write!(svg, r#"<g clip-path="url(#card)">"#)?;

    let titlebar = rgb(&settings.titlebar);
    let titlebar_opacity = settings.titlebar.opacity();
    write!(
        svg,
        r#"<rect x="{x}" y="{y}" width="{window_width}" height="{}" fill="{titlebar}" fill-opacity="{titlebar_opacity}"/>"#,
        geometry.bar_height
    )?;

    if window_width > geometry.content_width {
        write!(
            svg,
            r#"<rect x="{}" y="{}" width="{}" height="{}" fill="{titlebar}" fill-opacity="{titlebar_opacity}"/>"#,
            x + geometry.content_width,
            y + geometry.bar_height,
            window_width - geometry.content_width,
            geometry.content_height
        )?;
    }

    write!(svg, "</g>")?;

    if let Some((edge, edge_width)) = settings.edge {
        if edge_width > window_width / 2.0 || edge_width > window_height / 2.0 {
            return Err(frame_error(format!(
                "edge width {edge_width} is larger than half the {window_width}x{window_height} window"
            )));
        }

        let inset = edge_width / 2.0;
        write!(
            svg,
            r#"<rect x="{}" y="{}" width="{}" height="{}" rx="{}" fill="none" stroke="{}" stroke-opacity="{}" stroke-width="{edge_width}"/>"#,
            x + inset,
            y + inset,
            window_width - edge_width,
            window_height - edge_width,
            (radius - inset).max(0.0),
            rgb(&edge),
            edge.opacity()
        )?;
    }

    if settings.window != FrameWindow::None {
        draw_buttons(&mut svg, settings, geometry)?;
        draw_title(&mut svg, settings, geometry)?;
    }

    write!(svg, "</svg>")?;
    return Ok(svg);
}

fn draw_buttons(
    svg: &mut String,
    settings: &ResolvedSettings,
    geometry: &FrameGeometry,
) -> Result<()> {
    let radius = 6.0 * settings.scale;
    let spacing = 20.0 * settings.scale;
    let first = 20.0 * settings.scale;
    let center_y = geometry.window_y + geometry.bar_height / 2.0;

    match settings.window {
        FrameWindow::Macos => {
            let fills = [
                (
                    Rgba {
                        r: 255,
                        g: 95,
                        b: 86,
                        a: 255,
                    },
                    Rgba {
                        r: 224,
                        g: 68,
                        b: 62,
                        a: 255,
                    },
                ),
                (
                    Rgba {
                        r: 255,
                        g: 189,
                        b: 46,
                        a: 255,
                    },
                    Rgba {
                        r: 222,
                        g: 161,
                        b: 35,
                        a: 255,
                    },
                ),
                (
                    Rgba {
                        r: 39,
                        g: 201,
                        b: 63,
                        a: 255,
                    },
                    Rgba {
                        r: 26,
                        g: 171,
                        b: 41,
                        a: 255,
                    },
                ),
            ];
            for (index, (fill, stroke)) in fills.iter().enumerate() {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "the button index is one of three values"
                )]
                let offset = spacing * index as f32;
                write!(
                    svg,
                    r#"<circle cx="{}" cy="{center_y}" r="{radius}" fill="{}" stroke="{}" stroke-width="{}"/>"#,
                    geometry.window_x + first + offset,
                    rgb(fill),
                    rgb(stroke),
                    0.5 * settings.scale
                )?;
            }
        }
        FrameWindow::MacosRings => {
            let ring = Rgba {
                r: 90,
                g: 90,
                b: 96,
                a: 255,
            };
            for index in 0..3u8 {
                let offset = spacing * f32::from(index);
                write!(
                    svg,
                    r#"<circle cx="{}" cy="{center_y}" r="{radius}" fill="none" stroke="{}" stroke-width="{}"/>"#,
                    geometry.window_x + first + offset,
                    rgb(&ring),
                    1.5 * settings.scale
                )?;
            }
        }
        FrameWindow::None => {}
    }

    return Ok(());
}

fn draw_title(
    svg: &mut String,
    settings: &ResolvedSettings,
    geometry: &FrameGeometry,
) -> Result<()> {
    let Some(title) = settings
        .title
        .as_deref()
        .filter(|title| return !title.is_empty())
    else {
        return Ok(());
    };

    let center_x = geometry.window_x + geometry.window_width / 2.0;
    let center_y = geometry.window_y + geometry.bar_height / 2.0 + 1.0;
    let font = &settings.title_font;
    write!(
        svg,
        r#"<text x="{center_x}" y="{center_y}" font-family="{}" font-size="{}" font-weight="{}" fill="{}" fill-opacity="{}" text-anchor="middle" dominant-baseline="central">"#,
        escape_attribute(&font.family),
        font.size_points * settings.scale,
        font.weight,
        rgb(&font.color),
        font.color.opacity()
    )?;
    push_escaped_text(svg, title);
    write!(svg, "</text>")?;
    return Ok(());
}

fn rgb(color: &Rgba) -> String {
    return format!("rgb({},{},{})", color.r, color.g, color.b);
}

fn escape_attribute(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    push_escaped_text(&mut escaped, value);
    return escaped;
}

fn push_escaped_text(output: &mut String, text: &str) {
    for character in text.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&apos;"),
            character if character >= '\u{20}' || character == '\t' => output.push(character),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use resvg::tiny_skia::IntSize;
    use termtrace_model::artifact::frame::{
        FrameAspect, FrameEdge, FrameGradient, FrameRowRange, FrameShadow, FrameShadowLayer,
        FrameTitleFont,
    };
    use termtrace_terminal::GhosttyVt;

    /// Failure cases these tests cover:
    ///
    /// Frame: missing font falls back, output is nondeterministic, transparent corners become
    /// opaque, `none` still draws chrome, rings get fills, the titlebar color is not sampled,
    /// DPI does not scale point geometry, canvas aspect or position is wrong, edge width is
    /// scaled, invalid colors are accepted, or crop settings are ignored without a grid.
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
    /// wrong frame size is accepted, or composition is nondeterministic.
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
        assert_eq!(framed.width(), 624);
        assert_eq!(framed.height(), 380);
        assert_eq!(rgba(&framed, 0, 0)[3], 0, "canvas corner stays transparent");
        assert_eq!(
            rgba(&framed, 312, 140),
            BACKGROUND,
            "the title bar samples the capture background"
        );
        assert_eq!(
            rgba(&framed, 312, 180),
            BACKGROUND,
            "the capture is placed below the bar"
        );
        assert_ne!(
            rgba(&framed, 312, 112),
            BACKGROUND,
            "the inside edge row is highlighted"
        );

        interpolate(
            rgba(&framed, 312, 113),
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
        assert_eq!(
            rgba(&framed, 152, 140),
            BACKGROUND,
            "ring centers stay unfilled"
        );

        let mut saw_ring = false;
        for x in 136..169 {
            let pixel = rgba(&framed, x, 140);
            if pixel != BACKGROUND && pixel[0].abs_diff(pixel[2]) < 16 {
                saw_ring = true;
            }
        }

        assert!(saw_ring, "a gray ring outline is drawn");
    }

    #[test]
    fn macos_preset_fills_traffic_lights_in_carbon_colors() {
        let framed =
            pixmap(&frame(&standard_capture(), &settings(FramePreset::Macos)).expect("frame"));
        let red = rgba(&framed, 152, 140);
        assert!(red[0] > 200 && red[1] < 140 && red[2] < 140, "{red:?}");
        let yellow = rgba(&framed, 192, 140);
        assert!(
            yellow[0] > 200 && yellow[1] > 150 && yellow[2] < 100,
            "{yellow:?}"
        );
        let green = rgba(&framed, 232, 140);
        assert!(green[1] > 150 && green[0] < 120, "{green:?}");
    }

    #[test]
    fn dpi_scales_points_but_not_the_edge_width() {
        let png = standard_capture();
        let mut low = settings(FramePreset::Macos);
        low.dpi = Some(72);
        let low = pixmap(&frame(&png, &low).expect("frame capture at 1x"));
        let mut high = settings(FramePreset::Macos);
        high.dpi = Some(144);
        let high = pixmap(&frame(&png, &high).expect("frame capture at 2x"));

        assert_eq!((low.width(), low.height()), (512, 240));
        assert_eq!((high.width(), high.height()), (624, 380));
        assert_ne!(
            rgba(&high, 312, 112),
            BACKGROUND,
            "the 2x edge occupies the first window row"
        );

        interpolate(
            rgba(&high, 312, 113),
            BACKGROUND,
            1,
            "the edge stays one pixel wide at 2x",
        );

        assert_ne!(
            rgba(&low, 256, 56),
            BACKGROUND,
            "the 1x edge occupies the first window row"
        );

        interpolate(
            rgba(&low, 256, 57),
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
        assert_eq!(framed.height(), 380);
        assert_eq!(rgba(&framed, 120, 140), BACKGROUND);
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

        assert!((ratio - 16.0 / 9.0).abs() < 0.01, "{ratio}");
        assert!(framed.width() > 624);
    }

    #[test]
    fn background_gradient_fills_the_canvas() {
        let mut settings = settings(FramePreset::Macos);
        settings.background = Some(FrameBackground::Gradient(FrameGradient {
            top: "#ffffff".to_owned(),
            bottom: "#000000".to_owned(),
        }));
        let framed = pixmap(&frame(&standard_capture(), &settings).expect("frame"));
        let top = rgba(&framed, 6, 6);
        let bottom = rgba(&framed, 6, framed.height() - 6);

        assert!(top[0] > 230, "{top:?}");
        assert!(bottom[0] < 20, "{bottom:?}");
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
        let window_left = 112u32;
        let content_right = window_left + 100;

        assert!(
            framed.width() > content_right + 112,
            "the window widened past the content"
        );
        assert_eq!(
            rgba(&framed, content_right + 1, window_left + 20),
            BACKGROUND,
            "the widened title bar is terminal background"
        );
        assert_eq!(
            rgba(&framed, content_right + 1, window_left + 70),
            BACKGROUND,
            "the widened body is terminal background"
        );

        let button_end = window_left + u32::try_from(66 * 2).expect("button edge");
        let clearance = u32::try_from(12 * 2).expect("title clearance");
        let mut title_left = None;
        for y in (window_left + 8)..(window_left + 48) {
            for x in (button_end + clearance)..(framed.width() - 114) {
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
            title_left >= button_end + clearance - 2,
            "title starts at {title_left}, before {}",
            button_end + clearance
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
        for x in (center - 40)..(center + 40) {
            for y in 118..160 {
                let pixel = rgba(&framed, x, y);
                if pixel[0] > 40 && pixel[0] > BACKGROUND[0] + 10 {
                    saw_glyph = true;
                }
            }
        }

        assert!(saw_glyph, "the title text is drawn in the title bar");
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
        assert_eq!(rgba(&framed, 312, 112), BACKGROUND);
    }

    #[test]
    fn custom_shadow_is_optional_and_visible() {
        let png = standard_capture();
        let mut settings = settings(FramePreset::Macos);
        settings.shadow = Some(FrameShadow::Custom(FrameShadowLayer {
            blur_points: 10.0,
            offset_y_points: 8.0,
            opacity: 0.8,
        }));
        let framed = pixmap(&frame(&png, &settings).expect("frame capture"));
        let below = rgba(&framed, 312, 276);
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
    fn video_frame_canvas_matches_the_still_frame() {
        let settings = settings(FramePreset::Macos);
        let still = pixmap(&frame(&standard_capture(), &settings).expect("still frame"));
        let video = framed_video((WIDTH, HEIGHT), &settings);
        assert_eq!(
            (video.width(), video.height()),
            (still.width(), still.height())
        );

        for (x, y) in [(312, 140), (312, 218), (120, 260), (500, 200)] {
            assert_eq!(rgba(&video, x, y), rgba(&still, x, y), "pixel {x},{y}");
        }

        assert_eq!(rgba(&video, 0, 0)[3], 0, "canvas corner stays transparent");
    }

    #[test]
    fn video_frame_shadow_stays_behind_the_terminal() {
        let mut settings = settings(FramePreset::Macos);
        settings.shadow = Some(FrameShadow::Strong);
        let video = framed_video((WIDTH, HEIGHT), &settings);

        for (x, y) in [(113, 169), (312, 218), (500, 260)] {
            assert_eq!(rgba(&video, x, y), VIDEO, "pixel {x},{y}");
        }

        assert!(
            rgba(&video, 312, 290)[3] > 0,
            "the shadow paints below the window"
        );
    }

    #[test]
    fn video_frame_masks_rounded_corners() {
        let video = framed_video((WIDTH, HEIGHT), &settings(FramePreset::Macos));
        let bottom = 112 + 56 + HEIGHT - 1;
        assert_ne!(rgba(&video, 112, bottom), VIDEO, "the corner is cut");
        assert_eq!(rgba(&video, 112 + 20, bottom - 20), VIDEO);
    }

    #[test]
    fn video_frame_samples_or_overrides_the_title_bar() {
        let sampled = framed_video((WIDTH, HEIGHT), &settings(FramePreset::Macos));
        assert_eq!(rgba(&sampled, 312, 140), VIDEO);

        let mut explicit = settings(FramePreset::Macos);
        explicit.titlebar_color = Some("#ff0000".to_owned());
        let explicit = framed_video((WIDTH, HEIGHT), &explicit);
        assert_eq!(rgba(&explicit, 312, 140), [255, 0, 0, 255]);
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
        assert_eq!((video.width(), video.height()), (802, 380));
        assert_eq!(rgba(&video, 113, 169), VIDEO);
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
            rgba(&framed, 150, 200),
            [0x11, 0x22, 0x33, 255],
            "transparent capture reveals card backing, not outer canvas"
        );

        let semi = rgba(&framed, 350, 200);

        assert_eq!(semi[3], 255);
        assert!(
            semi[0] > 0x60 && semi[1] < 0x22 && semi[2] < 0x33,
            "semi-transparent capture blends over card backing, not outer green: {semi:?}"
        );

        let bottom_corner_y = 112 + 56 + HEIGHT - 1;

        assert_ne!(
            rgba(&framed, 112, bottom_corner_y),
            [0x11, 0x22, 0x33, 255],
            "rounded corner outside card mask must not show card backing"
        );
        assert_eq!(
            rgba(&framed, 312, 112),
            [255, 0, 255, 255],
            "edge stroke renders on top of card"
        );
    }
}
