use super::{FrameGrid, Rgba};
use crate::error::{frame_error, Result};
use resvg::tiny_skia::{Color, Paint, Pixmap, PixmapPaint, Rect, Transform};
use std::ops::Range;
use termtrace_model::{
    artifact::frame::{FrameCrop, FrameRowRange, FrameSettings},
    terminal::state::{CellState, ColorSpec, CursorStyle, SemanticState, WideKind},
};

pub(super) struct CroppedContent {
    pub(super) pixmap: Pixmap,
    pub(super) bands: Option<Vec<Range<u16>>>,
    pub(super) grid_top: u32,
}

pub(super) fn mask_cursor_pixmap(
    capture: &mut Pixmap,
    grid: FrameGrid<'_>,
    fallback_background: Rgba,
) -> Result<()> {
    let cursor = &grid.state.cursor;
    if !cursor.visible || !cursor.in_viewport {
        return Ok(());
    }

    let (Some(column), Some(row)) = (cursor.column, cursor.row) else {
        return Ok(());
    };

    let geometry = grid.geometry;
    if geometry.cell_width == 0 || geometry.cell_height == 0 {
        return Err(frame_error("frame grid cell size must be nonzero"));
    }

    let cell_w = u32::from(geometry.cell_width);
    let cell_h = u32::from(geometry.cell_height);
    let x = geometry
        .left
        .saturating_add(u32::from(column).saturating_mul(cell_w));

    let mut y = geometry
        .top
        .saturating_add(u32::from(row).saturating_mul(cell_h));

    let mut width = cell_w;
    let mut height = cell_h;
    match cursor.style {
        CursorStyle::Bar => width = (cell_w / 8).max(2),
        CursorStyle::Underline => {
            let underline_h = (cell_h / 8).max(2);
            y = y.saturating_add(cell_h.saturating_sub(underline_h));
            height = underline_h;
        }
        CursorStyle::Block | CursorStyle::HollowBlock => {}
    }

    let capture_w = capture.width();
    let capture_h = capture.height();
    let end_x = x.saturating_add(width).min(capture_w);
    let end_y = y.saturating_add(height).min(capture_h);

    if x >= end_x || y >= end_y {
        return Ok(());
    }

    let fill_color = cell_background(grid.state, row, column).unwrap_or(fallback_background);
    let mut paint = Paint {
        anti_alias: false,
        ..Paint::default()
    };
    paint.set_color_rgba8(fill_color.r, fill_color.g, fill_color.b, fill_color.a);

    #[expect(
        clippy::cast_precision_loss,
        reason = "capture coordinates stay well below 2^24"
    )]
    if let Some(rect) = Rect::from_xywh(x as f32, y as f32, (end_x - x) as f32, (end_y - y) as f32)
    {
        capture.fill_rect(rect, &paint, Transform::identity(), None);
    }

    return Ok(());
}

fn cell_background(state: &SemanticState, row: u16, column: u16) -> Option<Rgba> {
    let row_state = state
        .grid
        .iter()
        .find(|candidate| return candidate.row == row)?;
    let cell = row_state
        .cells
        .iter()
        .find(|candidate| return candidate.column == column)?;

    let rgb = cell.resolved_background?;
    return Some(Rgba::new(rgb.r, rgb.g, rgb.b, 255));
}

pub(super) fn pad_content(capture: Pixmap, padding_px: u32, background: Rgba) -> Result<Pixmap> {
    if padding_px == 0 {
        return Ok(capture);
    }

    let extra = padding_px
        .checked_mul(2)
        .ok_or_else(|| return frame_error("inner padding width overflow"))?;
    let width = capture
        .width()
        .checked_add(extra)
        .ok_or_else(|| return frame_error("inner padding width overflow"))?;
    let height = capture
        .height()
        .checked_add(extra)
        .ok_or_else(|| return frame_error("inner padding height overflow"))?;

    let offset = i32::try_from(padding_px)
        .map_err(|_error| return frame_error("inner padding offset overflow"))?;

    let mut output = Pixmap::new(width, height)
        .ok_or_else(|| return frame_error("allocate inner-padded frame surface"))?;
    output.fill(Color::from_rgba8(
        background.r,
        background.g,
        background.b,
        255,
    ));
    output.draw_pixmap(
        offset,
        offset,
        capture.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
    return Ok(output);
}

pub(super) fn apply_row_highlight(
    pixmap: &mut Pixmap,
    grid: FrameGrid<'_>,
    bands: &[Range<u16>],
    grid_top: u32,
    range: FrameRowRange,
    background: Rgba,
    scale: f32,
) -> Result<()> {
    if range.start >= range.end || range.end > grid.state.rows {
        return Err(frame_error(format!(
            "frame highlight_rows {}..{} is outside the {}-row grid",
            range.start, range.end, grid.state.rows
        )));
    }

    if grid.geometry.cell_height == 0 {
        return Err(frame_error("frame grid cell height must be nonzero"));
    }

    let cell_h = u32::from(grid.geometry.cell_height);
    let mut highlighted_spans: Vec<Range<u32>> = Vec::new();
    let mut output_row = 0u32;
    for band in bands {
        for source_row in band.start..band.end {
            let y_start = grid_top.saturating_add(output_row.saturating_mul(cell_h));
            let y_end = y_start.saturating_add(cell_h).min(pixmap.height());

            if source_row >= range.start && source_row < range.end && y_start < y_end {
                if let Some(last) = highlighted_spans.last_mut() {
                    if last.end == y_start {
                        last.end = y_end;
                    } else {
                        highlighted_spans.push(y_start..y_end);
                    }
                } else {
                    highlighted_spans.push(y_start..y_end);
                }
            }

            output_row = output_row.saturating_add(1);
        }
    }

    if highlighted_spans.is_empty() {
        return Err(frame_error(format!(
            "frame highlight_rows {}..{} does not overlap any visible rows",
            range.start, range.end
        )));
    }

    let width_f = pixmap.width();
    let height_u = pixmap.height();
    let is_light = background.is_light();

    let mut dim_paint = Paint {
        anti_alias: false,
        ..Paint::default()
    };

    if is_light {
        dim_paint.set_color_rgba8(255, 255, 255, 148);
    } else {
        dim_paint.set_color_rgba8(0, 0, 0, 132);
    }

    let mut cursor_y = 0u32;

    for span in &highlighted_spans {
        if cursor_y < span.start {
            fill_pixel_rect(
                pixmap,
                0,
                cursor_y,
                width_f,
                span.start - cursor_y,
                &dim_paint,
            );
        }

        cursor_y = span.end;
    }

    if cursor_y < height_u {
        fill_pixel_rect(
            pixmap,
            0,
            cursor_y,
            width_f,
            height_u - cursor_y,
            &dim_paint,
        );
    }

    let mut tint_paint = Paint {
        anti_alias: false,
        ..Paint::default()
    };

    if is_light {
        tint_paint.set_color_rgba8(37, 99, 235, 14);
    } else {
        tint_paint.set_color_rgba8(255, 255, 255, 12);
    }

    let mut accent_paint = Paint {
        anti_alias: false,
        ..Paint::default()
    };

    if is_light {
        accent_paint.set_color_rgba8(37, 99, 235, 230);
    } else {
        accent_paint.set_color_rgba8(96, 165, 250, 235);
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "accent bar width is bounded small positive integer"
    )]
    let accent_w = ((3.0 * scale).round().max(2.0) as u32).min(width_f);

    for span in &highlighted_spans {
        let span_h = span.end - span.start;
        fill_pixel_rect(pixmap, 0, span.start, width_f, span_h, &tint_paint);
        fill_pixel_rect(pixmap, 0, span.start, accent_w, span_h, &accent_paint);
    }

    return Ok(());
}

#[expect(
    clippy::cast_precision_loss,
    reason = "pixmap dimensions stay well below 2^24"
)]
fn fill_pixel_rect(
    pixmap: &mut Pixmap,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    paint: &Paint<'_>,
) {
    if width == 0 || height == 0 {
        return;
    }

    if let Some(rect) = Rect::from_xywh(x as f32, y as f32, width as f32, height as f32) {
        pixmap.fill_rect(rect, paint, Transform::identity(), None);
    }
}

pub(super) fn frame_content(
    capture: Pixmap,
    grid: Option<FrameGrid<'_>>,
    settings: &FrameSettings,
    background: Rgba,
    columns: Option<Range<u16>>,
    bands: Option<&[Range<u16>]>,
) -> Result<CroppedContent> {
    let crop = settings.crop.filter(|crop| return !crop_is_noop(crop));
    if crop.is_none() && columns.is_none() && bands.is_none() {
        let grid_top = grid.map_or(0, |value| return value.geometry.top);
        let default_bands = grid.map(|value| {
            return vec![Range {
                start: 0,
                end: value.state.rows,
            }];
        });

        return Ok(CroppedContent {
            pixmap: capture,
            bands: default_bands,
            grid_top,
        });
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

    return Ok(CroppedContent {
        pixmap: output,
        bands: Some(plan.bands),
        grid_top: padding_y,
    });
}

fn crop_is_noop(crop: &FrameCrop) -> bool {
    return !crop.trim && !crop.balance && crop.collapse_blank.is_none() && crop.rows.is_none();
}

#[derive(Debug)]
pub(super) struct GridCropPlan {
    pub(super) columns: Range<u16>,
    pub(super) bands: Vec<Range<u16>>,
    pub(super) rows: u32,
}

impl GridCropPlan {
    pub(super) fn new(state: &SemanticState, crop: &FrameCrop) -> Result<Self> {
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

fn to_usize(value: u32, field: &str) -> Result<usize> {
    return usize::try_from(value)
        .map_err(|_error| return frame_error(format!("{field} does not fit usize")));
}
