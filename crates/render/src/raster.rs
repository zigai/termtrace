//! Deterministic PNG and opaque RGBA rasterization.

use crate::error::{render_error, render_error_with_source, Result};
use crate::font::{is_variation_selector, semantic_font_set, SemanticFontSet};
use crate::semantic_svg::{
    font_geometry, is_terminal_graphic, render_svg_scene, resolve_color, select_font_role,
    SEMANTIC_CELL_HEIGHT, SEMANTIC_CELL_WIDTH,
};
use resvg::tiny_skia::{
    BlendMode, Color, FillRule, FilterQuality, Paint, PathBuilder, Pixmap, PixmapPaint, Rect,
    Stroke, Transform,
};
use resvg::usvg::{Options, Tree};
use std::{
    cell::RefCell,
    collections::HashMap,
    io::Write,
    mem,
    rc::Rc,
    sync::{Arc, LazyLock},
};
use termtrace_model::artifact::save::{SemanticFontRole, SemanticRasterProfile};
use termtrace_model::terminal::state::supported_geometry_cell_count;
use termtrace_model::terminal::state::{
    CellState, CursorStyle, Rgb, RowState, SemanticState, WideKind, MAX_TERMINAL_COLUMNS,
    MAX_TERMINAL_ROWS,
};

const GLYPH_MASK_CACHE_LIMIT: usize = 8192;

type GlyphKey = (u8, u16, u16, bool);

thread_local! {
    static INTERMEDIATE_SURFACE: RefCell<Option<Pixmap>> = const { RefCell::new(None) };
    static GLYPH_MASKS: RefCell<HashMap<GlyphKey, Option<Rc<GlyphMask>>>> =
        RefCell::new(HashMap::new());
}

struct GlyphMask {
    x_off: i32,
    y_off: i32,
    width: u32,
    height: u32,
    alpha: Vec<u8>,
}

struct GlyphPathBuilder {
    builder: PathBuilder,
    scale: f32,
}

impl ttf_parser::OutlineBuilder for GlyphPathBuilder {
    fn move_to(&mut self, x: f32, y: f32) {
        self.builder.move_to(x * self.scale, -y * self.scale);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.builder.line_to(x * self.scale, -y * self.scale);
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.builder.quad_to(
            x1 * self.scale,
            -y1 * self.scale,
            x * self.scale,
            -y * self.scale,
        );
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.builder.cubic_to(
            x1 * self.scale,
            -y1 * self.scale,
            x2 * self.scale,
            -y2 * self.scale,
            x * self.scale,
            -y * self.scale,
        );
    }

    fn close(&mut self) {
        self.builder.close();
    }
}

struct ParsedFaces {
    faces: [Option<ttf_parser::Face<'static>>; 5],
}

impl ParsedFaces {
    fn new() -> Self {
        let Ok(font_set) = semantic_font_set() else {
            return Self {
                faces: [const { None }; 5],
            };
        };

        return Self {
            faces: [
                ttf_parser::Face::parse(font_set.face_bytes(SemanticFontRole::Regular), 0).ok(),
                ttf_parser::Face::parse(font_set.face_bytes(SemanticFontRole::Bold), 0).ok(),
                ttf_parser::Face::parse(font_set.face_bytes(SemanticFontRole::Italic), 0).ok(),
                ttf_parser::Face::parse(font_set.face_bytes(SemanticFontRole::BoldItalic), 0).ok(),
                ttf_parser::Face::parse(font_set.face_bytes(SemanticFontRole::SymbolsFallback), 0)
                    .ok(),
            ],
        };
    }

    fn face(&self, role: SemanticFontRole) -> Option<&ttf_parser::Face<'static>> {
        let index = match role {
            SemanticFontRole::Regular => 0,
            SemanticFontRole::Bold => 1,
            SemanticFontRole::Italic => 2,
            SemanticFontRole::BoldItalic => 3,
            SemanticFontRole::SymbolsFallback => 4,
        };

        return self.faces.get(index).and_then(Option::as_ref);
    }
}

fn whole_i32(value: f32) -> Option<i32> {
    if !value.is_finite() || value.abs() > 2_000_000.0 {
        return None;
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "checked above to be finite and within 2 million, and `round` makes it whole"
    )]
    let whole = value.round() as i32;
    return Some(whole);
}

fn build_glyph_mask(
    face: &ttf_parser::Face<'_>,
    glyph_id: ttf_parser::GlyphId,
    font_size: u16,
    anti_alias: bool,
) -> Option<GlyphMask> {
    let scale = f32::from(font_size) / f32::from(face.units_per_em());
    let mut builder = GlyphPathBuilder {
        builder: PathBuilder::new(),
        scale,
    };
    face.outline_glyph(glyph_id, &mut builder)?;
    let path = builder.builder.finish()?;
    let bounds = path.bounds();
    let left = bounds.left().floor();
    let top = bounds.top().floor();
    let x_off = whole_i32(left)?;
    let y_off = whole_i32(top)?;
    let width = u32::try_from(whole_i32(bounds.right().ceil() - left)?).ok()?;
    let height = u32::try_from(whole_i32(bounds.bottom().ceil() - top)?).ok()?;
    let mut surface = Pixmap::new(width, height)?;
    let mut paint = Paint::default();
    paint.set_color_rgba8(0, 0, 0, u8::MAX);
    paint.anti_alias = anti_alias;
    surface.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::from_translate(-left, -top),
        None,
    );
    let alpha = surface
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|[_, _, _, alpha]| return *alpha)
        .collect();

    return Some(GlyphMask {
        x_off,
        y_off,
        width,
        height,
        alpha,
    });
}

fn glyph_mask(
    face: &ttf_parser::Face<'_>,
    role: SemanticFontRole,
    glyph_id: ttf_parser::GlyphId,
    font_size: u16,
    anti_alias: bool,
) -> Option<Rc<GlyphMask>> {
    let key = (role as u8, glyph_id.0, font_size, anti_alias);

    return GLYPH_MASKS.with(|cache| {
        let mut map = cache.borrow_mut();
        if let Some(mask) = map.get(&key) {
            return mask.as_ref().map(Rc::clone);
        }

        if map.len() >= GLYPH_MASK_CACHE_LIMIT {
            map.clear();
        }

        let mask = build_glyph_mask(face, glyph_id, font_size, anti_alias).map(Rc::new);
        map.insert(key, mask.as_ref().map(Rc::clone));
        return mask;
    });
}

/// Scale a cell or font measure to whole pixels, rejecting results the cast would saturate.
fn scaled_pixels(base: u16, scale: f32) -> Result<u16> {
    let scaled = (f32::from(base) * scale).round();
    if !scaled.is_finite() || scaled < 0.0 || scaled > f32::from(u16::MAX) {
        return Err(render_error(format!(
            "scaled semantic geometry {scaled} does not fit 16-bit pixels"
        )));
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "checked above to be finite and within `0..=u16::MAX`, and `round` makes it \
                  whole, so the cast is exact; std has no checked float-to-integer conversion"
    )]
    let pixels = scaled as u16;
    return Ok(pixels);
}

fn pixel_span(origin: i32, extent: u32, limit: u32) -> Option<(usize, usize, usize)> {
    return pixel_span_clipped(origin, extent, limit, None);
}

fn pixel_span_clipped(
    origin: i32,
    extent: u32,
    limit: u32,
    bounds: Option<(i32, i32)>,
) -> Option<(usize, usize, usize)> {
    let end = origin.saturating_add(i32::try_from(extent).ok()?);
    let limit = i32::try_from(limit).ok()?;
    let (min_bound, max_bound) = match bounds {
        Some((band_top, band_bottom)) => (band_top.max(0), band_bottom.min(limit)),
        None => (0, limit),
    };
    let start = origin.max(min_bound);
    let end = end.min(max_bound);

    if end <= start {
        return None;
    }
    return Some((
        usize::try_from(start.saturating_sub(origin)).ok()?,
        usize::try_from(start).ok()?,
        usize::try_from(end.saturating_sub(start)).ok()?,
    ));
}

fn narrow(value: u32) -> u8 {
    return u8::try_from(value.min(u32::from(u8::MAX))).unwrap_or(u8::MAX);
}

fn div255(value: u32) -> u32 {
    return value.saturating_add(127) / 255;
}

fn blend_pixel(pixel: &mut [u8], color: Rgb, alpha: u32) {
    let [red, green, blue, coverage] = pixel else {
        return;
    };

    let inverse = u32::from(u8::MAX) - alpha;
    *red = narrow(div255(u32::from(color.r) * alpha) + div255(u32::from(*red) * inverse));
    *green = narrow(div255(u32::from(color.g) * alpha) + div255(u32::from(*green) * inverse));
    *blue = narrow(div255(u32::from(color.b) * alpha) + div255(u32::from(*blue) * inverse));
    *coverage = narrow(alpha + div255(u32::from(*coverage) * inverse));
}

fn blend_mask(
    pixmap: &mut Pixmap,
    mask: &GlyphMask,
    left: i32,
    top: i32,
    color: Rgb,
    opacity: u8,
    y_bounds: Option<(i32, i32)>,
) {
    let width = pixmap.width();
    let height = pixmap.height();
    let Some((skip_x, destination_x, length_x)) = pixel_span(left, mask.width, width) else {
        return;
    };

    let Some((skip_y, destination_y, length_y)) =
        pixel_span_clipped(top, mask.height, height, y_bounds)
    else {
        return;
    };

    let (Ok(stride), Ok(mask_stride)) = (usize::try_from(width), usize::try_from(mask.width))
    else {
        return;
    };
    let stride = stride * 4;
    let data = pixmap.data_mut();

    for row in 0..length_y {
        let destination_start = (destination_y + row) * stride + destination_x * 4;
        let source_start = (skip_y + row) * mask_stride + skip_x;
        let (Some(destination), Some(source)) = (
            data.get_mut(destination_start..destination_start + length_x * 4),
            mask.alpha.get(source_start..source_start + length_x),
        ) else {
            continue;
        };

        for (pixel, coverage) in destination.as_chunks_mut::<4>().0.iter_mut().zip(source) {
            let alpha = div255(u32::from(*coverage) * u32::from(opacity));
            match alpha {
                0 => {}
                255 => pixel.copy_from_slice(&[color.r, color.g, color.b, u8::MAX]),
                _ => blend_pixel(pixel, color, alpha),
            }
        }
    }
}

fn fill_opaque_rect(pixmap: &mut Pixmap, left: i32, top: i32, right: i32, bottom: i32, color: Rgb) {
    let (Ok(width), Ok(height)) = (
        u32::try_from(right.saturating_sub(left)),
        u32::try_from(bottom.saturating_sub(top)),
    ) else {
        return;
    };

    let canvas_width = pixmap.width();
    let Some((_, destination_x, length_x)) = pixel_span(left, width, canvas_width) else {
        return;
    };

    let Some((_, destination_y, length_y)) = pixel_span(top, height, pixmap.height()) else {
        return;
    };

    let Ok(stride) = usize::try_from(canvas_width) else {
        return;
    };
    let stride = stride * 4;
    let data = pixmap.data_mut();

    for row in 0..length_y {
        let start = (destination_y + row) * stride + destination_x * 4;
        let Some(destination) = data.get_mut(start..start + length_x * 4) else {
            continue;
        };

        for pixel in destination.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[color.r, color.g, color.b, u8::MAX]);
        }
    }
}

fn fill_decoration_rect(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    band: Option<(i32, i32)>,
    paint: &Paint<'_>,
) {
    let (top, clamped_height) = if let Some((band_top, band_bottom)) = band {
        #[expect(
            clippy::cast_precision_loss,
            reason = "band coordinates come from validated pixmap dimensions"
        )]
        let (band_top, band_bottom) = (band_top as f32, band_bottom as f32);
        let top = y.max(band_top);
        let bottom = (y + height).min(band_bottom);
        (top, bottom - top)
    } else {
        (y, height)
    };

    if clamped_height <= 0.0 {
        return;
    }

    if let Some(rect) = Rect::from_xywh(x, top, width, clamped_height) {
        pixmap.fill_rect(rect, paint, Transform::identity(), None);
    }
}

struct GridRenderer<'state> {
    state: &'state SemanticState,
    faces: &'static ParsedFaces,
    font_set: &'static SemanticFontSet,
    scale: f32,
    cell_height: i32,
    clip_rows: bool,
}

impl<'state> GridRenderer<'state> {
    fn new(state: &'state SemanticState, scale: f32, clip_rows: bool) -> Result<Self> {
        static FACES: LazyLock<ParsedFaces> = LazyLock::new(ParsedFaces::new);

        return Ok(Self {
            state,
            faces: &FACES,
            font_set: semantic_font_set()?,
            scale,
            cell_height: i32::from(scaled_pixels(SEMANTIC_CELL_HEIGHT, scale)?),
            clip_rows,
        });
    }

    fn row_band(&self, row: u16, pixmap_height: u32) -> Option<(i32, i32)> {
        if row >= self.state.rows {
            return None;
        }

        let top = whole_i32(self.row_y(row))?;
        let max_height = i32::try_from(pixmap_height).unwrap_or(i32::MAX);
        let mut bottom = top.saturating_add(self.cell_height).min(max_height);

        if row.saturating_add(1) < self.state.rows
            && let Some(next_top) = whole_i32(self.row_y(row.saturating_add(1)))
        {
            bottom = bottom.min(next_top);
        }

        if bottom <= top {
            return None;
        }
        return Some((top, bottom));
    }

    fn clip_band(&self, row: u16, pixmap_height: u32) -> Option<(i32, i32)> {
        if !self.clip_rows {
            return None;
        }
        return self.row_band(row, pixmap_height);
    }

    fn decoration_y(&self, row_y: f32, base_offset: f32, thickness: f32) -> f32 {
        if self.scale <= 1.0 {
            return row_y + (base_offset * self.scale).round();
        }
        return row_y + base_offset * self.scale - thickness / 2.0;
    }

    fn colors(&self, cell: &CellState) -> (Rgb, Rgb) {
        let mut foreground = cell.resolved_foreground.unwrap_or_else(|| {
            return resolve_color(
                cell.style.foreground,
                self.state.colors.foreground,
                &self.state.colors.palette,
            );
        });

        let mut background = cell.resolved_background.unwrap_or_else(|| {
            return resolve_color(
                cell.style.background,
                self.state.colors.background,
                &self.state.colors.palette,
            );
        });

        if cell.style.inverse {
            mem::swap(&mut foreground, &mut background);
        }

        return (foreground, background);
    }

    fn row_y(&self, row: u16) -> f32 {
        return (f32::from(row) * f32::from(SEMANTIC_CELL_HEIGHT) * self.scale).round();
    }

    fn cell_x(&self, column: u16) -> f32 {
        return (f32::from(column) * f32::from(SEMANTIC_CELL_WIDTH) * self.scale).round();
    }

    fn span(&self, wide_kind: WideKind) -> Option<f32> {
        return match wide_kind {
            WideKind::Narrow => Some(f32::from(SEMANTIC_CELL_WIDTH) * self.scale),
            WideKind::Wide => Some(f32::from(SEMANTIC_CELL_WIDTH) * 2.0 * self.scale),
            WideKind::SpacerTail | WideKind::SpacerHead => None,
        };
    }

    fn render_row(&self, pixmap: &mut Pixmap, row: &RowState) -> Result<()> {
        self.fill_backgrounds(pixmap, row);
        self.draw_text(pixmap, row)?;
        self.draw_decorations(pixmap, row);
        return Ok(());
    }

    fn fill_backgrounds(&self, pixmap: &mut Pixmap, row: &RowState) {
        let Some((top, bottom)) = self.row_band(row.row, pixmap.height()) else {
            return;
        };

        let mut run: Option<(i32, i32, Rgb)> = None;
        for cell in row.cells.iter() {
            let Some(span) = self.span(cell.wide_kind) else {
                continue;
            };

            let (_, background) = self.colors(cell);

            if background == self.state.colors.background && !cell.style.inverse {
                if let Some((left, right, color)) = run.take() {
                    fill_opaque_rect(pixmap, left, top, right, bottom, color);
                }

                continue;
            }

            let (Some(left), Some(width)) = (whole_i32(self.cell_x(cell.column)), whole_i32(span))
            else {
                continue;
            };
            let right = left.saturating_add(width);

            match run.as_mut() {
                Some((_, run_right, color)) if *run_right == left && *color == background => {
                    *run_right = right;
                }
                _ => {
                    if let Some((run_left, run_right, color)) =
                        run.replace((left, right, background))
                    {
                        fill_opaque_rect(pixmap, run_left, top, run_right, bottom, color);
                    }
                }
            }
        }

        if let Some((left, right, color)) = run {
            fill_opaque_rect(pixmap, left, top, right, bottom, color);
        }
    }

    fn draw_text(&self, pixmap: &mut Pixmap, row: &RowState) -> Result<()> {
        let row_y = self.row_y(row.row);
        let y_bounds = self.clip_band(row.row, pixmap.height());

        for cell in row.cells.iter() {
            if cell.style.invisible || cell.grapheme.is_empty() || cell.grapheme == " " {
                continue;
            }

            if matches!(cell.wide_kind, WideKind::SpacerTail | WideKind::SpacerHead) {
                continue;
            }

            let (foreground, _) = self.colors(cell);
            let opacity = if cell.style.faint { 153 } else { u8::MAX };
            let anti_alias = !is_terminal_graphic(&cell.grapheme);
            self.draw_glyphs(
                pixmap,
                cell,
                (self.cell_x(cell.column), row_y),
                (foreground, opacity),
                anti_alias,
                y_bounds,
            )?;
        }

        return Ok(());
    }

    fn draw_glyphs(
        &self,
        pixmap: &mut Pixmap,
        cell: &CellState,
        (cell_x, row_y): (f32, f32),
        (color, opacity): (Rgb, u8),
        anti_alias: bool,
        y_bounds: Option<(i32, i32)>,
    ) -> Result<()> {
        let role = select_font_role(self.font_set, &cell.style, &cell.grapheme);
        let Some(face) = self.faces.face(role) else {
            return Ok(());
        };

        let (base_size, base_line) = font_geometry(role);
        let size = scaled_pixels(base_size, self.scale)?;
        let baseline_y = row_y + (f32::from(base_line) * self.scale).round();
        let Some(origin_y) = whole_i32(baseline_y) else {
            return Ok(());
        };

        let font_scale = f32::from(size) / f32::from(face.units_per_em());

        let mut pen_x = cell_x;

        for character in cell.grapheme.chars() {
            if is_variation_selector(character) {
                continue;
            }

            let glyph_id = face
                .glyph_index(character)
                .unwrap_or(ttf_parser::GlyphId(0));

            if let Some(mask) = glyph_mask(face, role, glyph_id, size, anti_alias)
                && let Some(origin_x) = whole_i32(pen_x)
            {
                blend_mask(
                    pixmap,
                    &mask,
                    origin_x.saturating_add(mask.x_off),
                    origin_y.saturating_add(mask.y_off),
                    color,
                    opacity,
                    y_bounds,
                );
            }

            if let Some(advance) = face.glyph_hor_advance(glyph_id) {
                pen_x += f32::from(advance) * font_scale;
            }
        }

        return Ok(());
    }

    fn draw_decorations(&self, pixmap: &mut Pixmap, row: &RowState) {
        let scale = self.scale;
        let row_y = self.row_y(row.row);
        let band = self.clip_band(row.row, pixmap.height());
        let thickness = (1.0 * scale).round().max(1.0);

        for cell in row.cells.iter() {
            if cell.style.underline == 0 && !cell.style.strikethrough && !cell.style.overline {
                continue;
            }

            let cell_x = self.cell_x(cell.column);
            let Some(span) = self.span(cell.wide_kind) else {
                continue;
            };

            let (fg_color, _) = self.colors(cell);
            let underline_color = resolve_color(
                cell.style.underline_color,
                fg_color,
                &self.state.colors.palette,
            );

            let opacity = if cell.style.faint { 153 } else { 255 };

            let mut u_paint = Paint::default();
            u_paint.set_color_rgba8(
                underline_color.r,
                underline_color.g,
                underline_color.b,
                opacity,
            );

            match cell.style.underline {
                1 => {
                    let y = self.decoration_y(row_y, 23.0, thickness);
                    fill_decoration_rect(pixmap, cell_x, y, span, thickness, band, &u_paint);
                }
                2 => {
                    let y1 = self.decoration_y(row_y, 21.0, thickness);
                    let y2 = self.decoration_y(row_y, 23.0, thickness);
                    fill_decoration_rect(pixmap, cell_x, y1, span, thickness, band, &u_paint);
                    fill_decoration_rect(pixmap, cell_x, y2, span, thickness, band, &u_paint);
                }
                3 => {
                    let mut y = row_y + (22.0 * scale).round();
                    let mut upper_y = y - 1.0 * scale;
                    let mut lower_y = y + 1.0 * scale;

                    if let Some((band_top, band_bottom)) = band {
                        #[expect(
                            clippy::cast_precision_loss,
                            reason = "band coordinates come from validated pixmap dimensions"
                        )]
                        let (band_top, band_bottom) = (band_top as f32, band_bottom as f32);
                        let half = thickness / 2.0;
                        let min_y = band_top + half;
                        let max_y = band_bottom - half;

                        if min_y > max_y {
                            fill_decoration_rect(
                                pixmap,
                                cell_x,
                                band_top,
                                span,
                                band_bottom - band_top,
                                band,
                                &u_paint,
                            );
                            continue;
                        }

                        y = y.clamp(min_y, max_y);
                        upper_y = upper_y.clamp(min_y, max_y);
                        lower_y = lower_y.clamp(min_y, max_y);
                    }

                    let mut pb = PathBuilder::new();
                    pb.move_to(cell_x, y);

                    let step = (3.0 * scale).max(1.0);
                    let mut start = cell_x;

                    while start < cell_x + span {
                        pb.quad_to(start + 0.75 * scale, upper_y, start + 1.5 * scale, y);
                        pb.quad_to(start + 2.25 * scale, lower_y, start + 3.0 * scale, y);
                        start += step;
                    }

                    if let Some(path) = pb.finish() {
                        let stroke = Stroke {
                            width: thickness,
                            ..Stroke::default()
                        };
                        pixmap.stroke_path(&path, &u_paint, &stroke, Transform::identity(), None);
                    }
                }
                4 => {
                    let y = self.decoration_y(row_y, 23.0, thickness);
                    let mut start = cell_x;
                    while start < cell_x + span {
                        fill_decoration_rect(
                            pixmap,
                            start,
                            y,
                            1.0 * scale,
                            thickness,
                            band,
                            &u_paint,
                        );

                        start += 3.0 * scale;
                    }
                }
                5 => {
                    let y = self.decoration_y(row_y, 23.0, thickness);
                    let mut start = cell_x;
                    while start < cell_x + span {
                        let dash_w = (4.0 * scale).min(cell_x + span - start);
                        fill_decoration_rect(pixmap, start, y, dash_w, thickness, band, &u_paint);
                        start += 6.0 * scale;
                    }
                }
                _ => {}
            }

            if cell.style.strikethrough {
                let mut s_paint = Paint::default();
                s_paint.set_color_rgba8(fg_color.r, fg_color.g, fg_color.b, opacity);

                let y = self.decoration_y(row_y, 14.0, thickness);
                fill_decoration_rect(pixmap, cell_x, y, span, thickness, band, &s_paint);
            }

            if cell.style.overline {
                let mut o_paint = Paint::default();
                o_paint.set_color_rgba8(fg_color.r, fg_color.g, fg_color.b, opacity);

                let y = self.decoration_y(row_y, 1.0, thickness);
                fill_decoration_rect(pixmap, cell_x, y, span, thickness, band, &o_paint);
            }
        }
    }

    fn draw_cursor(&self, pixmap: &mut Pixmap, only_row: Option<u16>) -> Result<()> {
        let state = self.state;
        let scale = self.scale;

        if !state.cursor.visible || !state.cursor.in_viewport {
            return Ok(());
        }

        let (Some(col), Some(row)) = (state.cursor.column, state.cursor.row) else {
            return Ok(());
        };

        if only_row.is_some_and(|only| return only != row) {
            return Ok(());
        }

        let is_wide_tail = state.cursor.wide_tail == Some(true);
        let col = if is_wide_tail { col.saturating_sub(1) } else { col };
        let Some(cell) = state
            .grid
            .iter()
            .find(|r| return r.row == row)
            .and_then(|r| return r.cells.iter().find(|c| return c.column == col))
        else {
            return Ok(());
        };

        let band = self.clip_band(row, pixmap.height());
        let x = self.cell_x(col);
        let y = self.row_y(row);
        let cursor_color = state.colors.cursor.unwrap_or(state.colors.foreground);
        let mut paint = Paint::default();
        paint.set_color_rgba8(cursor_color.r, cursor_color.g, cursor_color.b, u8::MAX);

        match state.cursor.style {
            CursorStyle::Bar => {
                let w = (2.0 * scale).round().max(1.0);
                let h = f32::from(SEMANTIC_CELL_HEIGHT) * scale;
                fill_decoration_rect(pixmap, x, y, w, h, band, &paint);
            }
            CursorStyle::Underline => {
                let w = f32::from(SEMANTIC_CELL_WIDTH) * scale;
                let h = (2.0 * scale).round().max(1.0);
                let cur_y = y + (22.0 * scale).round();
                fill_decoration_rect(pixmap, x, cur_y, w, h, band, &paint);
            }
            CursorStyle::Block => {
                let w = if is_wide_tail || cell.wide_kind == WideKind::Wide {
                    f32::from(SEMANTIC_CELL_WIDTH) * 2.0 * scale
                } else {
                    f32::from(SEMANTIC_CELL_WIDTH) * scale
                };

                let h = f32::from(SEMANTIC_CELL_HEIGHT) * scale;
                fill_decoration_rect(pixmap, x, y, w, h, band, &paint);

                if !cell.grapheme.is_empty() && !cell.style.invisible {
                    let (_, cell_background) = self.colors(cell);
                    let opacity = if cell.style.faint { 153 } else { u8::MAX };
                    let anti_alias = !is_terminal_graphic(&cell.grapheme);
                    self.draw_glyphs(
                        pixmap,
                        cell,
                        (x, y),
                        (cell_background, opacity),
                        anti_alias,
                        band,
                    )?;
                }
            }
            CursorStyle::HollowBlock => {
                let stroke_width = (1.0 * scale).round().max(1.0);
                let inset = stroke_width / 2.0;
                let cell_w = if is_wide_tail || cell.wide_kind == WideKind::Wide {
                    f32::from(SEMANTIC_CELL_WIDTH) * 2.0 * scale
                } else {
                    f32::from(SEMANTIC_CELL_WIDTH) * scale
                };

                let cell_h = band.map_or_else(
                    || return f32::from(SEMANTIC_CELL_HEIGHT) * scale,
                    |(top, bottom)| {
                        #[expect(
                            clippy::cast_precision_loss,
                            reason = "band coordinates come from validated pixmap dimensions"
                        )]
                        return (bottom - top) as f32;
                    },
                );

                let w = cell_w - stroke_width;
                let h = cell_h - stroke_width;

                if w > 0.0
                    && h > 0.0
                    && let Some(rect) = Rect::from_xywh(x + inset, y + inset, w, h)
                {
                    let stroke = Stroke {
                        width: stroke_width,
                        ..Stroke::default()
                    };

                    let path = PathBuilder::from_rect(rect);
                    pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                } else {
                    fill_decoration_rect(pixmap, x, y, cell_w, cell_h, band, &paint);
                }
            }
        }

        return Ok(());
    }
}

fn surface_size(canvas_cols: u16, canvas_rows: u16, scale: f32) -> Result<(u32, u32)> {
    let cell_w = u32::from(scaled_pixels(SEMANTIC_CELL_WIDTH, scale)?);
    let cell_h = u32::from(scaled_pixels(SEMANTIC_CELL_HEIGHT, scale)?);

    return Ok((
        u32::from(canvas_cols).saturating_mul(cell_w),
        u32::from(canvas_rows).saturating_mul(cell_h),
    ));
}

fn render_grid_into(
    pixmap: &mut Pixmap,
    state: &SemanticState,
    scale: f32,
    background: Rgb,
    clip_rows: bool,
) -> Result<()> {
    let renderer = GridRenderer::new(state, scale, clip_rows)?;

    pixmap.fill(Color::from_rgba8(
        background.r,
        background.g,
        background.b,
        u8::MAX,
    ));

    for row in &state.grid {
        renderer.render_row(pixmap, row)?;
    }

    return renderer.draw_cursor(pixmap, None);
}

fn render_grid_direct(
    state: &SemanticState,
    canvas_cols: u16,
    canvas_rows: u16,
    scale: f32,
    opaque_background: Option<Rgb>,
) -> Result<Pixmap> {
    let (width, height) = surface_size(canvas_cols, canvas_rows, scale)?;
    let mut pixmap = Pixmap::new(width, height)
        .ok_or_else(|| return render_error("allocate semantic PNG surface"))?;
    render_grid_into(
        &mut pixmap,
        state,
        scale,
        opaque_background.unwrap_or(state.colors.background),
        true,
    )?;
    return Ok(pixmap);
}

/// Reusable opaque surface for direct terminal rasterization with row-level redraw.
pub struct DirectRasterSurface {
    pixmap: Pixmap,
    scale: f32,
    background: Rgb,
    state_background: Rgb,
    state_cols: u16,
    state_rows: u16,
}

impl DirectRasterSurface {
    /// Render the whole state at `scale` into a new surface.
    ///
    /// # Errors
    ///
    /// Returns an error when the geometry is outside the supported bounds or the surface
    /// cannot be allocated.
    pub fn new(
        state: &SemanticState,
        canvas_cols: u16,
        canvas_rows: u16,
        scale: f32,
        opaque_background: Option<Rgb>,
    ) -> Result<Self> {
        validate_geometry(state.cols, state.rows, "semantic state")?;

        validate_canvas_geometry(canvas_cols, canvas_rows)?;
        if canvas_cols < state.cols || canvas_rows < state.rows {
            return Err(render_error(format!(
                "semantic canvas {canvas_cols}x{canvas_rows} is smaller than state {}x{}",
                state.cols, state.rows
            )));
        }
        return Ok(Self {
            pixmap: render_grid_direct(state, canvas_cols, canvas_rows, scale, opaque_background)?,
            scale,
            background: opaque_background.unwrap_or(state.colors.background),
            state_background: state.colors.background,
            state_cols: state.cols,
            state_rows: state.rows,
        });
    }

    /// Redraw only `rows` (and the cursor when it sits on one of them).
    ///
    /// `rows` must include the old and new cursor rows when the cursor changed.
    ///
    /// # Errors
    ///
    /// Returns an error when the state's geometry or default background differs from the
    /// state the surface was created with.
    pub fn redraw_rows(&mut self, state: &SemanticState, rows: &[u16]) -> Result<()> {
        if state.cols != self.state_cols
            || state.rows != self.state_rows
            || state.colors.background != self.state_background
        {
            return Err(render_error(
                "semantic geometry or default background changed; create a new surface",
            ));
        }

        let renderer = GridRenderer::new(state, self.scale, true)?;
        let right = i32::try_from(self.pixmap.width()).unwrap_or(i32::MAX);

        for row in rows {
            let Some((top, bottom)) = renderer.row_band(*row, self.pixmap.height()) else {
                continue;
            };
            fill_opaque_rect(&mut self.pixmap, 0, top, right, bottom, self.background);

            if let Some(row_state) = state
                .grid
                .iter()
                .find(|candidate| return candidate.row == *row)
            {
                renderer.render_row(&mut self.pixmap, row_state)?;
            }

            renderer.draw_cursor(&mut self.pixmap, Some(*row))?;
        }

        return Ok(());
    }

    /// Surface width in pixels.
    #[must_use]
    pub fn width(&self) -> u32 {
        return self.pixmap.width();
    }

    /// Surface height in pixels.
    #[must_use]
    pub fn height(&self) -> u32 {
        return self.pixmap.height();
    }

    /// Opaque RGBA bytes, row-major.
    #[must_use]
    pub fn rgba(&self) -> &[u8] {
        return self.pixmap.data();
    }
}

fn needs_svg_shaping(state: &SemanticState) -> Result<bool> {
    let renderer = GridRenderer::new(state, 1.0, false)?;

    for row in &state.grid {
        for cell in row.cells.iter() {
            if cell.style.underline > 2 {
                return Ok(true);
            }

            if cell.style.invisible || cell.grapheme.is_empty() || cell.grapheme == " " {
                continue;
            }

            let mut shaped = cell
                .grapheme
                .chars()
                .filter(|character| return !is_variation_selector(*character));
            let (Some(first), None) = (shaped.next(), shaped.next()) else {
                return Ok(true);
            };

            let role = select_font_role(renderer.font_set, &cell.style, &cell.grapheme);
            let has_glyph = renderer
                .faces
                .face(role)
                .is_some_and(|face| return face.glyph_index(first).is_some());

            if !has_glyph {
                return Ok(true);
            }
        }
    }

    return Ok(false);
}

/// Options controlling semantic PNG and SVG rendering.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SemanticRenderOptions {
    /// Integer output scale factor (`1..=4`; `1` renders at `12x24` px cells).
    pub scale: u16,
    /// Symmetric inner padding around the terminal grid in 1x pixels.
    pub padding_px: u16,
    /// Omit the recorded terminal cursor from the rendered image.
    pub hide_cursor: bool,
    /// Allow installed host fonts to supply glyphs missing from the bundled font set.
    pub system_font_fallback: bool,
    /// Raster quality profile.
    pub profile: SemanticRasterProfile,
}

impl Default for SemanticRenderOptions {
    fn default() -> Self {
        return Self {
            scale: 1,
            padding_px: 0,
            hide_cursor: false,
            system_font_fallback: false,
            profile: SemanticRasterProfile::Supersampled2x,
        };
    }
}

/// Stable semantic PNG rasterizer identity.
pub const SEMANTIC_PNG_RENDERER: &str = "termtrace-semantic-png-resvg-v5";

/// Rasterize the exact deterministic SVG scene with only the bundled font.
///
/// # Errors
///
/// Returns an error when the semantic geometry is outside the supported bounds,
/// the SVG cannot be parsed, or the PNG cannot be encoded.
pub fn render_png(state: &SemanticState) -> Result<Vec<u8>> {
    return render_png_with_profile(state, SemanticRasterProfile::Supersampled2x);
}

/// Rasterize a semantic state with an explicit deterministic quality profile.
///
/// # Errors
///
/// Returns an error when the semantic geometry is outside the supported bounds,
/// the SVG cannot be parsed, an intermediate surface cannot be allocated, or
/// the PNG cannot be encoded.
pub fn render_png_with_profile(
    state: &SemanticState,
    profile: SemanticRasterProfile,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    write_png(state, profile, &mut bytes)?;
    return Ok(bytes);
}

/// Rasterize a semantic state with custom scale, padding, cursor visibility, and font fallback.
///
/// # Errors
///
/// Returns an error when `scale` is outside `1..=4`, the geometry is unsupported,
/// the SVG cannot be parsed, a surface cannot be allocated, or PNG encoding fails.
pub fn render_png_with_options(
    state: &SemanticState,
    options: &SemanticRenderOptions,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    write_png_with_options(state, options, &mut bytes)?;
    return Ok(bytes);
}

/// Encode a semantic screenshot directly into a fallible streaming destination.
///
/// # Errors
///
/// Returns rendering, encoding, or destination write errors without materializing the PNG.
pub fn write_png(
    state: &SemanticState,
    profile: SemanticRasterProfile,
    writer: impl Write,
) -> Result<()> {
    let options = SemanticRenderOptions {
        profile,
        ..SemanticRenderOptions::default()
    };
    return write_png_with_options(state, &options, writer);
}

/// Encode a semantic screenshot with custom options directly into a streaming destination.
///
/// # Errors
///
/// Returns rendering, encoding, or destination write errors.
pub fn write_png_with_options(
    state: &SemanticState,
    options: &SemanticRenderOptions,
    writer: impl Write,
) -> Result<()> {
    if !(1..=4).contains(&options.scale) {
        return Err(render_error(format!(
            "semantic scale must be between 1 and 4, got {}",
            options.scale
        )));
    }

    validate_geometry(state.cols, state.rows, "semantic state")?;

    let mut hidden_copy;
    let effective = if options.hide_cursor && state.cursor.visible {
        hidden_copy = state.clone();
        hidden_copy.cursor.visible = false;

        &hidden_copy
    } else {
        state
    };

    let grid = render_semantic_pixmap_with_options(
        effective,
        effective.cols,
        effective.rows,
        options,
        Some(effective.colors.background),
    )?;

    let pixmap = pad_pixmap(
        grid,
        options.padding_px,
        options.scale,
        effective.colors.background,
    )?;

    return write_rgba_png(writer, pixmap.width(), pixmap.height(), pixmap.data());
}

fn pad_pixmap(pixmap: Pixmap, padding_px: u16, scale: u16, background: Rgb) -> Result<Pixmap> {
    if padding_px == 0 {
        return Ok(pixmap);
    }

    let pad = u32::from(padding_px)
        .checked_mul(u32::from(scale))
        .ok_or_else(|| return render_error("semantic padding overflow"))?;
    let width = pixmap
        .width()
        .checked_add(pad.saturating_mul(2))
        .ok_or_else(|| return render_error("semantic padded width overflow"))?;
    let height = pixmap
        .height()
        .checked_add(pad.saturating_mul(2))
        .ok_or_else(|| return render_error("semantic padded height overflow"))?;
    let offset = i32::try_from(pad)
        .map_err(|_error| return render_error("semantic padding does not fit i32"))?;

    let mut padded = Pixmap::new(width, height)
        .ok_or_else(|| return render_error("allocate padded semantic PNG surface"))?;
    padded.fill(Color::from_rgba8(
        background.r,
        background.g,
        background.b,
        u8::MAX,
    ));
    padded.draw_pixmap(
        offset,
        offset,
        pixmap.as_ref(),
        &PixmapPaint::default(),
        Transform::default(),
        None,
    );
    return Ok(padded);
}

pub(crate) fn write_rgba_png(
    writer: impl Write,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<()> {
    let mut encoder = png::Encoder::new(writer, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Default);
    let mut png = encoder
        .write_header()
        .map_err(|error| return render_error_with_source("encode semantic PNG", error))?;
    let mut stream = png
        .stream_writer()
        .map_err(|error| return render_error_with_source("encode semantic PNG", error))?;
    stream
        .write_all(rgba)
        .map_err(|error| return render_error_with_source("write semantic PNG", error))?;
    stream
        .finish()
        .map_err(|error| return render_error_with_source("finish semantic PNG", error))?;

    return png
        .finish()
        .map_err(|error| return render_error_with_source("finish semantic PNG", error));
}

pub(crate) fn encode_pixmap_png(pixmap: &Pixmap) -> Result<Vec<u8>> {
    let straight: Vec<u8> = pixmap
        .pixels()
        .iter()
        .flat_map(|pixel| {
            let color = pixel.demultiply();
            return [color.red(), color.green(), color.blue(), color.alpha()];
        })
        .collect();

    let mut bytes = Vec::new();
    write_rgba_png(&mut bytes, pixmap.width(), pixmap.height(), &straight)?;
    return Ok(bytes);
}

fn render_semantic_pixmap(
    state: &SemanticState,
    canvas_cols: u16,
    canvas_rows: u16,
    profile: SemanticRasterProfile,
    opaque_background: Option<Rgb>,
) -> Result<Pixmap> {
    let options = SemanticRenderOptions {
        profile,
        ..SemanticRenderOptions::default()
    };
    return render_semantic_pixmap_with_options(
        state,
        canvas_cols,
        canvas_rows,
        &options,
        opaque_background,
    );
}

fn render_semantic_pixmap_with_options(
    state: &SemanticState,
    canvas_cols: u16,
    canvas_rows: u16,
    options: &SemanticRenderOptions,
    opaque_background: Option<Rgb>,
) -> Result<Pixmap> {
    let needs_svg = options.system_font_fallback || needs_svg_shaping(state)?;

    if options.scale == 1 && !needs_svg {
        return match options.profile {
            SemanticRasterProfile::Direct => {
                render_grid_direct(state, canvas_cols, canvas_rows, 1.0, opaque_background)
            }
            SemanticRasterProfile::Supersampled2x => match opaque_background {
                Some(background) => {
                    render_supersampled_direct(state, canvas_cols, canvas_rows, background)
                }
                None => rasterize_svg_pixmap_scaled(
                    &render_svg_scene(state, canvas_cols, canvas_rows, false)?,
                    options.profile,
                    1,
                    false,
                    None,
                ),
            },
        };
    }

    if !needs_svg && options.profile == SemanticRasterProfile::Direct {
        return render_grid_direct(
            state,
            canvas_cols,
            canvas_rows,
            f32::from(options.scale),
            opaque_background,
        );
    }
    return rasterize_svg_pixmap_scaled(
        &render_svg_scene(state, canvas_cols, canvas_rows, false)?,
        options.profile,
        options.scale,
        options.system_font_fallback,
        opaque_background,
    );
}

/// The returned bytes are an opaque RGBA frame. The canvas may be larger than
/// the state's current grid so recordings containing PTY resizes can retain a
/// stable encoded-video geometry.
///
/// # Errors
///
/// Returns an error when the canvas is smaller than the semantic viewport,
/// either geometry is outside the supported bounds, or the SVG scene cannot be
/// rasterized.
pub fn render_video_rgba(
    state: &SemanticState,
    canvas_cols: u16,
    canvas_rows: u16,
    profile: SemanticRasterProfile,
) -> Result<Vec<u8>> {
    validate_geometry(state.cols, state.rows, "semantic state")?;

    validate_canvas_geometry(canvas_cols, canvas_rows)?;
    if canvas_cols < state.cols || canvas_rows < state.rows {
        return Err(render_error(format!(
            "semantic video canvas {canvas_cols}x{canvas_rows} is smaller than state {}x{}",
            state.cols, state.rows
        )));
    }

    let pixmap = render_semantic_pixmap(
        state,
        canvas_cols,
        canvas_rows,
        profile,
        Some(state.colors.background),
    )?;

    return Ok(pixmap.take());
}

pub(super) fn rasterize_svg(svg: &[u8]) -> Result<Vec<u8>> {
    return encode_pixmap_png(&rasterize_svg_pixmap(
        svg,
        SemanticRasterProfile::Direct,
        None,
    )?);
}

fn rasterize_svg_pixmap(
    svg: &[u8],
    profile: SemanticRasterProfile,
    opaque_background: Option<Rgb>,
) -> Result<Pixmap> {
    return rasterize_svg_pixmap_scaled(svg, profile, 1, false, opaque_background);
}

fn rasterize_svg_pixmap_scaled(
    svg: &[u8],
    profile: SemanticRasterProfile,
    scale: u16,
    system_font_fallback: bool,
    opaque_background: Option<Rgb>,
) -> Result<Pixmap> {
    let font_set = semantic_font_set()?;
    let fontdb = if system_font_fallback {
        Arc::clone(font_set.database_with_system())
    } else {
        Arc::clone(font_set.database())
    };

    let options = Options {
        fontdb,
        ..Options::default()
    };
    let tree = Tree::from_data(svg, &options)
        .map_err(|error| return render_error_with_source("parse deterministic SVG", error))?;
    let size = tree.size().to_int_size();
    let scale_u32 = u32::from(scale);
    let scale_f32 = f32::from(scale);

    if profile == SemanticRasterProfile::Direct {
        let width = size
            .width()
            .checked_mul(scale_u32)
            .ok_or_else(|| return render_error("allocate semantic PNG surface"))?;
        let height = size
            .height()
            .checked_mul(scale_u32)
            .ok_or_else(|| return render_error("allocate semantic PNG surface"))?;
        let mut pixmap = Pixmap::new(width, height)
            .ok_or_else(|| return render_error("allocate semantic PNG surface"))?;

        if let Some(background) = opaque_background {
            pixmap.fill(Color::from_rgba8(
                background.r,
                background.g,
                background.b,
                u8::MAX,
            ));
        }

        resvg::render(
            &tree,
            Transform::from_scale(scale_f32, scale_f32),
            &mut pixmap.as_mut(),
        );
        return Ok(pixmap);
    }

    let super_scale = scale_u32
        .checked_mul(2)
        .ok_or_else(|| return render_error("allocate semantic PNG surface"))?;
    let width = size
        .width()
        .checked_mul(super_scale)
        .ok_or_else(|| return render_error("allocate semantic PNG surface"))?;
    let height = size
        .height()
        .checked_mul(super_scale)
        .ok_or_else(|| return render_error("allocate semantic PNG surface"))?;

    let mut intermediate = take_intermediate_surface(width, height)?;

    if let Some(background) = opaque_background {
        intermediate.fill(Color::from_rgba8(
            background.r,
            background.g,
            background.b,
            u8::MAX,
        ));
    } else {
        intermediate.fill(Color::TRANSPARENT);
    }

    let super_f32 = scale_f32 * 2.0;
    resvg::render(
        &tree,
        Transform::from_scale(super_f32, super_f32),
        &mut intermediate.as_mut(),
    );

    return downscale_intermediate(intermediate, opaque_background.is_some());
}

fn take_intermediate_surface(width: u32, height: u32) -> Result<Pixmap> {
    return INTERMEDIATE_SURFACE
        .with(|cell| {
            let mut slot = cell.borrow_mut();

            if let Some(surface) = slot.take()
                && surface.width() == width
                && surface.height() == height
            {
                return Some(surface);
            }
            return Pixmap::new(width, height);
        })
        .ok_or_else(|| return render_error("allocate semantic PNG surface"));
}

fn downscale_intermediate(intermediate: Pixmap, opaque: bool) -> Result<Pixmap> {
    let mut target = Pixmap::new(intermediate.width() / 2, intermediate.height() / 2)
        .ok_or_else(|| return render_error("allocate semantic PNG surface"))?;

    let paint = PixmapPaint {
        quality: FilterQuality::Bicubic,
        blend_mode: if opaque { BlendMode::Source } else { BlendMode::SourceOver },
        ..PixmapPaint::default()
    };
    target.draw_pixmap(
        0,
        0,
        intermediate.as_ref(),
        &paint,
        Transform::from_scale(0.5, 0.5),
        None,
    );

    INTERMEDIATE_SURFACE.with(|cell| {
        *cell.borrow_mut() = Some(intermediate);
    });

    return Ok(target);
}

fn render_supersampled_direct(
    state: &SemanticState,
    canvas_cols: u16,
    canvas_rows: u16,
    background: Rgb,
) -> Result<Pixmap> {
    let (width, height) = surface_size(canvas_cols, canvas_rows, 2.0)?;
    let mut intermediate = take_intermediate_surface(width, height)?;
    render_grid_into(&mut intermediate, state, 2.0, background, false)?;
    return downscale_intermediate(intermediate, true);
}

pub(super) fn validate_geometry(cols: u16, rows: u16, label: &str) -> Result<()> {
    if supported_geometry_cell_count(cols, rows).is_none() {
        return Err(render_error(format!(
            "{label} geometry {cols}x{rows} exceeds terminal rendering bounds"
        )));
    }
    return Ok(());
}

fn validate_canvas_geometry(cols: u16, rows: u16) -> Result<()> {
    if cols == 0 || rows == 0 || cols > MAX_TERMINAL_COLUMNS || rows > MAX_TERMINAL_ROWS {
        return Err(render_error(format!(
            "semantic video canvas geometry {cols}x{rows} exceeds terminal rendering bounds"
        )));
    }
    return Ok(());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic_svg::render_svg_scene;
    use resvg::tiny_skia::PremultipliedColorU8;
    use termtrace_model::terminal::state::CursorStyle;
    use termtrace_terminal::GhosttyVt;

    fn rasterize_state(state: &SemanticState) -> Pixmap {
        let svg =
            render_svg_scene(state, state.cols, state.rows, false).expect("render raster test SVG");
        return rasterize_svg_pixmap(
            &svg,
            SemanticRasterProfile::Direct,
            Some(state.colors.background),
        )
        .expect("rasterize test SVG");
    }

    fn is_background(pixel: PremultipliedColorU8, background: Rgb) -> bool {
        return pixel.red() == background.r
            && pixel.green() == background.g
            && pixel.blue() == background.b;
    }

    fn rasterize_text(text: &str) -> Pixmap {
        let mut terminal = GhosttyVt::new(3, 1, 0).expect("create text terminal");
        terminal.write(text.as_bytes());
        let mut state = terminal.snapshot().expect("snapshot text terminal");
        state.cursor.visible = false;
        return rasterize_state(&state);
    }

    #[test]
    fn neighbouring_cells_render_as_separate_glyphs_without_ligatures() {
        for (joined, first, second) in [("=>", "=", " >"), ("==>", "==", "  >"), ("!=", "!", " =")]
        {
            let joined = rasterize_text(joined);
            let first = rasterize_text(first);
            let second = rasterize_text(second);

            let differing = joined
                .pixels()
                .iter()
                .zip(first.pixels().iter().zip(second.pixels()))
                .filter(|(pixel, (left, right))| {
                    let channel = |value: u8, left: u8, right: u8| {
                        return value.abs_diff(left.max(right)) > 32;
                    };

                    return channel(pixel.red(), left.red(), right.red())
                        || channel(pixel.green(), left.green(), right.green())
                        || channel(pixel.blue(), left.blue(), right.blue());
                })
                .count();
            assert!(differing <= 4, "{differing} pixels differ");
        }
    }

    #[test]
    fn terminal_graphics_cross_their_authoritative_cell_boundaries() {
        let mut terminal = GhosttyVt::new(4, 4, 0).expect("create graphics terminal");
        terminal.write("──\x1b[2;1H│\x1b[3;1H│\x1b[4;1H██".as_bytes());
        let mut state = terminal.snapshot().expect("snapshot graphics terminal");
        state.cursor.visible = false;
        let pixmap = rasterize_state(&state);
        let background = state.colors.background;

        assert!((0..24).any(|y| {
            return pixmap
                .pixel(12, y)
                .is_some_and(|pixel| return !is_background(pixel, background));
        }));
        assert!((0..12).any(|x| {
            let above = pixmap
                .pixel(x, 47)
                .is_some_and(|pixel| return !is_background(pixel, background));
            let below = pixmap
                .pixel(x, 48)
                .is_some_and(|pixel| return !is_background(pixel, background));
            return above && below;
        }));
        assert!((72..96).all(|y| {
            return pixmap
                .pixel(12, y)
                .is_some_and(|pixel| return !is_background(pixel, background));
        }));
    }

    #[test]
    fn symbols_fallback_stays_inside_the_canvas_edges() {
        let mut terminal = GhosttyVt::new(4, 1, 0).expect("create symbols terminal");
        terminal.write(" ".as_bytes());
        let mut state = terminal.snapshot().expect("snapshot symbols terminal");
        state.cursor.visible = false;
        let pixmap = rasterize_state(&state);
        let background = state.colors.background;
        let painted_rows: Vec<u32> = (0..pixmap.height())
            .filter(|y| {
                return (0..pixmap.width()).any(|x| {
                    return pixmap
                        .pixel(x, *y)
                        .is_some_and(|pixel| return !is_background(pixel, background));
                });
            })
            .collect();

        let first = painted_rows.first().copied().expect("icons paint pixels");
        let last = painted_rows.last().copied().expect("icons paint pixels");

        assert!(first > 0);
        assert!(last < pixmap.height().saturating_sub(1));
    }

    #[test]
    fn prompt_and_cli_glyphs_render_cleanly() {
        let mut terminal = GhosttyVt::new(10, 1, 0).expect("create terminal");
        terminal.write("   ❯ ".as_bytes());
        let mut state = terminal.snapshot().expect("snapshot terminal");
        state.cursor.visible = false;
        let pixmap = rasterize_state(&state);
        let background = state.colors.background;

        for (i, glyph) in ["", " ", "", " ", "", " ", "❯", " ", ""]
            .iter()
            .enumerate()
        {
            if *glyph == " " {
                continue;
            }

            let col = u32::try_from(i).expect("glyph column fits u32");
            let has_pixels = (col * 12..(col + 1) * 12).any(|x| {
                return (0..24).any(|y| {
                    return pixmap
                        .pixel(x, y)
                        .is_some_and(|p| return !is_background(p, background));
                });
            });
            assert!(has_pixels, "glyph {glyph} must paint non-background pixels");
        }
    }

    #[test]
    fn truecolor_and_ansi256_render_exact_palette_colors() {
        let mut terminal = GhosttyVt::new(8, 2, 0).expect("create terminal");
        // TrueColor RGB (123, 45, 67) background and ANSI-256 color index 196 (red: 255, 0, 0) background
        terminal.write(b"\x1b[48;2;123;45;67m  \x1b[48;5;196m  ");
        let mut state = terminal.snapshot().expect("snapshot");
        state.cursor.visible = false;
        let pixmap = rasterize_state(&state);

        // Cells 0 and 1 have background (123, 45, 67)
        for x in 0..24 {
            for y in 0..24 {
                let pixel = pixmap.pixel(x, y).expect("pixel exists");
                assert_eq!(pixel.red(), 123);
                assert_eq!(pixel.green(), 45);
                assert_eq!(pixel.blue(), 67);
            }
        }

        // Cells 2 and 3 have ANSI-256 index 196 background (255, 0, 0)
        for x in 24..48 {
            for y in 0..24 {
                let pixel = pixmap.pixel(x, y).expect("pixel exists");
                assert_eq!(pixel.red(), 255);
                assert_eq!(pixel.green(), 0);
                assert_eq!(pixel.blue(), 0);
            }
        }
    }

    #[test]
    fn hollow_and_block_cursors_preserve_terminal_cell_composition() {
        let mut terminal = GhosttyVt::new(1, 1, 0).expect("create cursor terminal");
        terminal.write(b"A");
        let mut state = terminal.snapshot().expect("snapshot cursor terminal");
        state.cursor.visible = true;
        state.cursor.in_viewport = true;
        state.cursor.column = Some(0);
        state.cursor.row = Some(0);
        state.cursor.wide_tail = Some(false);
        state.cursor.style = CursorStyle::HollowBlock;
        let hollow = rasterize_state(&state);
        state.cursor.visible = false;
        let hidden = rasterize_state(&state);

        for y in 2..22 {
            for x in 2..10 {
                assert_eq!(hollow.pixel(x, y), hidden.pixel(x, y));
            }
        }

        state.cursor.visible = true;
        state.cursor.style = CursorStyle::Block;
        let block = rasterize_state(&state);
        let cursor = state.colors.cursor.unwrap_or(state.colors.foreground);
        let background = state.colors.background;

        assert!((0..block.height()).any(|y| {
            return (0..block.width()).any(|x| {
                return block.pixel(x, y).is_some_and(|pixel| {
                    return pixel.red() == cursor.r
                        && pixel.green() == cursor.g
                        && pixel.blue() == cursor.b;
                });
            });
        }));
        assert!((0..block.height()).any(|y| {
            return (0..block.width()).any(|x| {
                return block
                    .pixel(x, y)
                    .is_some_and(|pixel| return is_background(pixel, background));
            });
        }));
    }

    fn with_cursor(state: &mut SemanticState, column: u16, row: u16) {
        state.cursor.visible = true;
        state.cursor.in_viewport = true;
        state.cursor.column = Some(column);
        state.cursor.row = Some(row);
        state.cursor.wide_tail = Some(false);
        state.cursor.style = CursorStyle::Block;
    }

    /// Failure cases: a changed row keeps stale pixels, the previous cursor row is not
    /// cleared, the new cursor is not drawn, or untouched rows are disturbed.
    #[test]
    fn redrawing_dirty_rows_matches_a_full_render() {
        let mut terminal = GhosttyVt::new(6, 4, 0).expect("create terminal");
        terminal.write(b"one\r\ntwo\r\nthree");
        let mut before = terminal.snapshot().expect("snapshot before");
        with_cursor(&mut before, 2, 2);

        terminal.write(b"\x1b[2;1H\x1b[1;31mTWO\x1b[0m");
        let mut after = terminal.snapshot().expect("snapshot after");
        with_cursor(&mut after, 1, 3);

        let mut surface =
            DirectRasterSurface::new(&before, 6, 4, 1.0, None).expect("create surface");
        surface
            .redraw_rows(&after, &[1, 2, 3])
            .expect("redraw rows");
        let expected = render_grid_direct(&after, 6, 4, 1.0, None).expect("render after");
        assert_eq!(surface.rgba(), expected.data());
    }

    #[test]
    fn redraw_rows_rejects_smaller_or_changed_state_geometry() {
        let mut before_vt = GhosttyVt::new(6, 4, 0).expect("create terminal");
        before_vt.write(b"row0\r\nrow1\r\nrow2\r\nrow3");
        let before = before_vt.snapshot().expect("snapshot before");
        let mut smaller_vt = GhosttyVt::new(4, 2, 0).expect("create smaller terminal");
        smaller_vt.write(b"row0\r\nrow1");
        let smaller = smaller_vt.snapshot().expect("snapshot smaller");

        let mut surface =
            DirectRasterSurface::new(&before, 6, 4, 1.0, None).expect("create surface");
        let error = surface
            .redraw_rows(&smaller, &[0, 1])
            .expect_err("smaller state geometry must be rejected");
        assert!(
            error.to_string().contains("geometry"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn fractional_scale_redraw_rows_matches_full_render() {
        let mut vt = GhosttyVt::new(10, 6, 0).expect("create terminal");
        vt.write(
            concat!(
                "\x1b[4:1msingle\x1b[0m \x1b[4:2mdbl\x1b[0m\r\n",
                "\x1b[4:3mcurly\x1b[0m \x1b[9mstrike\x1b[0m\r\n",
                "\x1b[53mover\x1b[0m \x1b[4:4mdot\x1b[0m\r\n",
                "\x1b[4:5mdash\x1b[0m\r\n",
                "plain"
            )
            .as_bytes(),
        );
        let mut before = vt.snapshot().expect("snapshot before");
        with_cursor(&mut before, 1, 0);

        vt.write(b"\x1b[2;1H\x1b[4:1mUPDATED\x1b[0m\x1b[4;1H\x1b[48;2;20;80;140mBG\x1b[0m");
        let mut after = vt.snapshot().expect("snapshot after");
        after.cursor.visible = true;
        after.cursor.in_viewport = true;
        after.cursor.column = Some(2);
        after.cursor.row = Some(4);
        after.cursor.wide_tail = Some(false);
        after.cursor.style = CursorStyle::Underline;

        for scale in [0.1_f32, 0.35, 0.7] {
            let mut surface =
                DirectRasterSurface::new(&before, 10, 6, scale, None).expect("create surface");
            surface
                .redraw_rows(&after, &[0, 1, 3, 4])
                .expect("redraw fractional scale rows");
            let expected =
                render_grid_direct(&after, 10, 6, scale, None).expect("full fractional render");
            assert_eq!(
                surface.rgba(),
                expected.data(),
                "fractional scale {scale} redraw differs from full render"
            );
        }
    }

    #[test]
    fn supersampled_direct_matches_svg_on_decorations_styles_colors_and_cursors() {
        let mut vt = GhosttyVt::new(24, 5, 0).expect("create terminal");
        vt.write(
            concat!(
                "\x1b[1mB\x1b[0m \x1b[3mI\x1b[0m \x1b[1;3mBI\x1b[0m ",
                "\x1b[38;2;220;80;40;48;2;20;40;60mC\x1b[0m\r\n",
                "\x1b[58;2;255;0;255;4:1mu1\x1b[0m ",
                "\x1b[4:2mu2\x1b[0m ",
                "\x1b[9mst\x1b[0m ",
                "\x1b[53mov\x1b[0m\r\n",
                "\x1b[2;38;2;180;200;220mfaint\x1b[0m \x1b[7minv\x1b[0m\r\n",
                "cursor target"
            )
            .as_bytes(),
        );

        for style in [
            CursorStyle::Bar,
            CursorStyle::Underline,
            CursorStyle::Block,
            CursorStyle::HollowBlock,
        ] {
            let mut state = vt.snapshot().expect("snapshot");
            state.cursor.visible = true;
            state.cursor.in_viewport = true;
            state.cursor.column = Some(2);
            state.cursor.row = Some(3);
            state.cursor.wide_tail = Some(false);
            state.cursor.style = style;
            assert!(
                !needs_svg_shaping(&state).expect("eligibility"),
                "eligible cells should use direct Supersampled2x"
            );
            let direct =
                render_supersampled_direct(&state, state.cols, state.rows, state.colors.background)
                    .expect("direct supersampled");

            let svg = render_svg_scene(&state, state.cols, state.rows, false).expect("svg scene");
            let svg_pixmap = rasterize_svg_pixmap(
                &svg,
                SemanticRasterProfile::Supersampled2x,
                Some(state.colors.background),
            )
            .expect("svg supersampled");
            assert_eq!(direct.width(), svg_pixmap.width());
            assert_eq!(direct.height(), svg_pixmap.height());
            let max_channel_diff = direct
                .data()
                .iter()
                .zip(svg_pixmap.data())
                .map(|(a, b)| return a.abs_diff(*b))
                .max()
                .unwrap_or(0);
            assert!(
                max_channel_diff <= 4,
                "cursor {style:?}: direct vs SVG max channel diff = {max_channel_diff}"
            );
        }
    }

    #[test]
    fn render_png_with_options_validates_scale_and_applies_padding_and_hide_cursor() {
        let mut vt = GhosttyVt::new(10, 4, 0).expect("create terminal");
        vt.write(b"hello");
        let mut state = vt.snapshot().expect("snapshot");
        state.cursor.visible = true;
        state.cursor.in_viewport = true;
        state.cursor.column = Some(6);
        state.cursor.row = Some(0);
        state.cursor.style = CursorStyle::Block;

        for invalid_scale in [0u16, 5] {
            let err = render_png_with_options(
                &state,
                &SemanticRenderOptions {
                    scale: invalid_scale,
                    ..SemanticRenderOptions::default()
                },
            )
            .expect_err("invalid scale must fail");
            assert!(err.to_string().contains("scale"), "{err}");
        }

        let with_cursor = render_png_with_options(
            &state,
            &SemanticRenderOptions {
                scale: 2,
                padding_px: 10,
                hide_cursor: false,
                system_font_fallback: false,
                ..SemanticRenderOptions::default()
            },
        )
        .expect("render with cursor");

        let without_cursor = render_png_with_options(
            &state,
            &SemanticRenderOptions {
                scale: 2,
                padding_px: 10,
                hide_cursor: true,
                system_font_fallback: true,
                ..SemanticRenderOptions::default()
            },
        )
        .expect("render without cursor");

        let px_with = Pixmap::decode_png(&with_cursor).expect("decode with cursor");
        let px_without = Pixmap::decode_png(&without_cursor).expect("decode without cursor");
        let scaled_pad = 10 * 2;

        assert_eq!(
            px_with.width(),
            10 * u32::from(SEMANTIC_CELL_WIDTH) * 2 + scaled_pad * 2
        );
        assert_eq!(
            px_with.height(),
            4 * u32::from(SEMANTIC_CELL_HEIGHT) * 2 + scaled_pad * 2
        );
        assert_eq!(px_with.width(), px_without.width());
        assert_eq!(px_with.height(), px_without.height());

        // Center of cursor cell at col 6, row 0 (offset by scaled_pad=20, cell 24x48 at 2x).
        let cx = scaled_pad + 6 * 24 + 12;
        let cy = scaled_pad + 24;
        let p_with = px_with.pixel(cx, cy).expect("pixel with cursor");
        let p_without = px_without.pixel(cx, cy).expect("pixel without cursor");
        assert_ne!(p_with, p_without, "hide_cursor must remove cursor pixels");

        let bg = state.colors.background;

        assert_eq!(
            (p_without.red(), p_without.green(), p_without.blue()),
            (bg.r, bg.g, bg.b)
        );
    }

    #[test]
    fn direct_combining_mark_renders_over_its_base_cell() {
        let render = |input: &str| {
            let mut terminal = GhosttyVt::new(8, 1, 0).expect("create terminal");
            terminal.write(input.as_bytes());
            let mut state = terminal.snapshot().expect("snapshot");
            state.cursor.visible = false;
            return render_video_rgba(&state, 8, 1, SemanticRasterProfile::Direct)
                .expect("direct frame");
        };
        let combined = render("e\u{301}x");
        let plain = render("ex");
        assert_ne!(combined, plain);

        let row_bytes = 8 * usize::from(SEMANTIC_CELL_WIDTH) * 4;
        let cell_bytes = usize::from(SEMANTIC_CELL_WIDTH) * 4;
        let cell0_differs = (0..usize::from(SEMANTIC_CELL_HEIGHT)).any(|y| {
            let start = y * row_bytes;
            return combined[start..start + cell_bytes] != plain[start..start + cell_bytes];
        });
        assert!(
            cell0_differs,
            "combining mark must render inside cell 0 rather than clipping"
        );
    }

    #[test]
    fn direct_and_supersampled_agree_on_unsupported_grapheme_ink() {
        let mut terminal = GhosttyVt::new(8, 1, 0).expect("create terminal");
        terminal.write("\u{1f600}".as_bytes());
        let mut state = terminal.snapshot().expect("snapshot");
        state.cursor.visible = false;
        let direct =
            render_video_rgba(&state, 8, 1, SemanticRasterProfile::Direct).expect("direct frame");

        let super_ = render_video_rgba(&state, 8, 1, SemanticRasterProfile::Supersampled2x)
            .expect("supersampled frame");

        let bg = [
            state.colors.background.r,
            state.colors.background.g,
            state.colors.background.b,
            u8::MAX,
        ];

        let has_ink = |rgba: &[u8]| {
            return rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|&pixel| return pixel != bg);
        };

        assert!(has_ink(&super_));
        assert_eq!(has_ink(&direct), has_ink(&super_));
    }

    #[test]
    fn hollow_cursor_spans_both_cells_of_wide_grapheme() {
        let mut terminal = GhosttyVt::new(6, 1, 0).expect("create terminal");
        terminal.write("\u{4e2d}x".as_bytes());
        let mut state = terminal.snapshot().expect("snapshot");
        state.cursor.visible = true;
        state.cursor.in_viewport = true;
        state.cursor.column = Some(0);
        state.cursor.row = Some(0);
        state.cursor.wide_tail = Some(false);
        state.cursor.style = CursorStyle::HollowBlock;
        let svg = String::from_utf8(crate::render_svg(&state).expect("svg")).expect("utf8");
        assert!(
            svg.contains("width=\"23\""),
            "hollow box must span wide cell: {svg}"
        );

        let cursor = state.colors.cursor.unwrap_or(state.colors.foreground);
        let width = usize::from(state.cols) * usize::from(SEMANTIC_CELL_WIDTH);

        for profile in [
            SemanticRasterProfile::Direct,
            SemanticRasterProfile::Supersampled2x,
        ] {
            let rgba =
                render_video_rgba(&state, state.cols, state.rows, profile).expect("cursor frame");

            let right_edge_x = usize::from(SEMANTIC_CELL_WIDTH) * 2 - 1;
            let right_edge_painted = (0..usize::from(SEMANTIC_CELL_HEIGHT)).any(|y| {
                let px = &rgba[(y * width + right_edge_x) * 4..][..4];
                return (px[0], px[1], px[2]) == (cursor.r, cursor.g, cursor.b);
            });
            assert!(
                right_edge_painted,
                "hollow cursor right edge at x={right_edge_x} missing in {profile:?}"
            );
        }
    }
}
