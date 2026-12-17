//! Before/after comparison of two native terminal captures.

use crate::{
    error::{frame_error, frame_error_with_source, Result},
    frame::{
        cell_is_empty, point_scale, prepare_content_with_bands, render_canvas_background,
        render_chrome, render_frame, FrameCard, FrameGrid, PreparedContent, DEFAULT_FRAME_DPI,
    },
    raster::encode_pixmap_png,
    video::{
        even_dimension, hex, round_i32, video_pane, VideoCanvas, VideoFrame, VideoLayout,
        VideoPaneSpec,
    },
};
use resvg::tiny_skia::{Color, Pixmap, PixmapPaint, Transform};
use std::{cmp, ops::Range};
use termtrace_model::{
    artifact::{
        compare::{CompareCrop, CompareLayout, CompareSettings},
        frame::{FrameBackground, FrameCanvas, FramePosition, FrameSettings},
    },
    terminal::state::{RowState, SemanticState},
};

/// Stable before/after comparison renderer identity.
pub const COMPARE_PNG_RENDERER: &str = "termtrace-compare-png-resvg-v1";

/// One capture side of a comparison.
#[derive(Clone, Copy, Debug)]
pub struct ComparePane<'pane> {
    /// Native PNG bytes.
    pub capture_png: &'pane [u8],
    /// Recording grid and its position inside the capture.
    pub grid: Option<FrameGrid<'pane>>,
}

/// One before/after comparison request.
#[derive(Clone, Copy, Debug)]
pub struct CompareRequest<'request> {
    /// First capture.
    pub before: ComparePane<'request>,
    /// Second capture.
    pub after: ComparePane<'request>,
    /// Comparison settings.
    pub settings: &'request CompareSettings,
}

/// Rasterize one before/after comparison into PNG bytes.
///
/// # Errors
///
/// Returns an error when `crop: changed` has no recording grids, the grids differ in size or rows,
/// no rows differ, `frame.crop` is set, a capture cannot be decoded or cropped, a frame cannot be
/// rendered, a gap is invalid, or the shared canvas exceeds 32768 pixels.
pub fn compare_captures(request: CompareRequest<'_>) -> Result<Vec<u8>> {
    if request.settings.frame.crop.is_some() {
        return Err(frame_error(
            "compare manages its own crop; leave frame.crop unset",
        ));
    }

    let needs_rows =
        request.settings.crop == CompareCrop::Changed || request.settings.collapse_blank.is_some();

    let bands = if needs_rows {
        let (Some(before_grid), Some(after_grid)) = (request.before.grid, request.after.grid)
        else {
            return Err(frame_error(
                "compare crop requires two sessions with recording grids; capture both inputs from sessions",
            ));
        };
        equal_grids(before_grid.state, after_grid.state)?;
        let rows = match request.settings.crop {
            CompareCrop::None => 0..before_grid.state.rows,
            CompareCrop::Changed => context_row_range(
                before_grid.state,
                after_grid.state,
                request.settings.context,
            )?,
        };

        Some(collapse_blank_rows(
            before_grid.state,
            after_grid.state,
            rows,
            request.settings.collapse_blank,
        ))
    } else {
        None
    };

    let columns = if request.settings.trim_columns {
        Some(content_columns(request.before.grid, request.after.grid)?)
    } else {
        None
    };

    let before_settings = pane_settings(request.settings, &request.settings.before_title);
    let after_settings = pane_settings(request.settings, &request.settings.after_title);
    let before = prepare_content_with_bands(
        request.before.capture_png,
        &before_settings,
        request.before.grid,
        bands.as_deref(),
        columns.clone(),
    )?;

    let after = prepare_content_with_bands(
        request.after.capture_png,
        &after_settings,
        request.after.grid,
        bands.as_deref(),
        columns,
    )?;

    let (before, after) = match_height(before, after, request.settings.match_height)?;
    let before_frame = render_frame(&before, &before_settings)?;
    let after_frame = render_frame(&after, &after_settings)?;
    let placement = layout(
        (&before_frame.pixmap, &before_frame.card),
        (&after_frame.pixmap, &after_frame.card),
        request.settings,
    )?;

    let mut canvas =
        render_canvas_background(placement.width, placement.height, &request.settings.frame)?;
    draw_frame(&mut canvas, &before_frame.pixmap, placement.before);
    draw_frame(&mut canvas, &after_frame.pixmap, placement.after);
    return encode_pixmap_png(&canvas)
        .map_err(|error| return frame_error_with_source("encode compare PNG", error));
}

fn content_columns(
    before: Option<FrameGrid<'_>>,
    after: Option<FrameGrid<'_>>,
) -> Result<Range<u16>> {
    let (Some(before), Some(after)) = (before, after) else {
        return Err(frame_error(
            "compare trim_columns requires two sessions with recording grids",
        ));
    };
    if before.state.cols != after.state.cols {
        return Err(frame_error(format!(
            "compare trim_columns requires equal grid widths, got {} and {}",
            before.state.cols, after.state.cols
        )));
    }

    let end = cmp::max(
        last_content_column(before.state),
        last_content_column(after.state),
    );

    if end == 0 {
        return Ok(0..before.state.cols);
    }
    return Ok(0..end);
}

fn last_content_column(state: &SemanticState) -> u16 {
    let mut end = 0u16;
    for row in &state.grid {
        for cell in row.cells.iter() {
            if !cell_is_empty(cell) {
                end = end.max(cell.column.saturating_add(1));
            }
        }
    }

    return end;
}

fn pane_settings(settings: &CompareSettings, title: &str) -> FrameSettings {
    let mut frame = settings.frame.clone();
    frame.title = Some(title.to_owned());
    frame.canvas = Some(FrameCanvas::Auto);
    frame.position = Some(FramePosition::Center);
    frame.background = Some(FrameBackground::Transparent);
    frame.crop = None;
    return frame;
}

fn equal_grids(before: &SemanticState, after: &SemanticState) -> Result<()> {
    if before.cols != after.cols || before.rows != after.rows {
        return Err(frame_error(format!(
            "compare crop requires equal grids, got {}x{} and {}x{}",
            before.cols, before.rows, after.cols, after.rows
        )));
    }
    return Ok(());
}

fn context_row_range(
    before: &SemanticState,
    after: &SemanticState,
    context: u16,
) -> Result<Range<u16>> {
    equal_grids(before, after)?;

    let mut first = None;
    let mut last = 0u16;
    for (left, right) in before.grid.iter().zip(after.grid.iter()) {
        if left.row != right.row {
            return Err(frame_error(format!(
                "compare grids list different rows: {} and {}",
                left.row, right.row
            )));
        }

        if row_differs(left, right) {
            first.get_or_insert(left.row);
            last = left.row;
        }
    }

    let Some(first) = first else {
        return Err(frame_error(
            "compare crop changed found no differing rows between the two grids",
        ));
    };
    let start = context_start(before, after, first, context);
    let end = context_end(before, after, last, before.rows, context);
    return Ok(start..end);
}

fn context_start(before: &SemanticState, after: &SemanticState, first: u16, context: u16) -> u16 {
    if context == 0 {
        return first;
    }

    let mut found = 0u16;
    let mut start = first;
    let mut row = first;
    while row > 0 {
        row -= 1;

        if row_has_content(before, row) || row_has_content(after, row) {
            found = found.saturating_add(1);
            start = row;
            if found >= context {
                return start;
            }
        }
    }

    return start;
}

fn context_end(
    before: &SemanticState,
    after: &SemanticState,
    last: u16,
    rows: u16,
    context: u16,
) -> u16 {
    let mut end = last.saturating_add(1).min(rows);

    if context == 0 {
        return end;
    }

    let mut found = 0u16;
    let mut row = end;
    while row < rows {
        if row_has_content(before, row) || row_has_content(after, row) {
            found = found.saturating_add(1);
            end = row.saturating_add(1).min(rows);
            if found >= context {
                return end;
            }
        }

        row += 1;
    }

    return end;
}

fn row_has_content(state: &SemanticState, row: u16) -> bool {
    return state
        .grid
        .iter()
        .find(|candidate| return candidate.row == row)
        .is_some_and(|candidate| {
            return candidate
                .cells
                .iter()
                .any(|cell| return !cell_is_empty(cell));
        });
}

fn collapse_blank_rows(
    before: &SemanticState,
    after: &SemanticState,
    rows: Range<u16>,
    limit: Option<u16>,
) -> Vec<Range<u16>> {
    let Some(limit) = limit else {
        if rows.is_empty() {
            return Vec::new();
        }
        return vec![rows];
    };

    let mut bands = Vec::new();
    let mut band_start = None;
    let mut run = 0u16;

    for row in rows.clone() {
        let empty = !row_has_content(before, row) && !row_has_content(after, row);
        let keep = if empty {
            run = run.saturating_add(1);

            run <= limit
        } else {
            run = 0;
            true
        };

        if keep {
            if band_start.is_none() {
                band_start = Some(row);
            }
        } else if let Some(start) = band_start.take() {
            bands.push(start..row);
        }
    }

    if let Some(start) = band_start {
        bands.push(start..rows.end);
    }

    return bands;
}

fn row_differs(left: &RowState, right: &RowState) -> bool {
    if left.cells.len() != right.cells.len() {
        return true;
    }

    for (left, right) in left.cells.iter().zip(right.cells.iter()) {
        if left.column != right.column
            || left.grapheme != right.grapheme
            || left.wide_kind != right.wide_kind
            || left.style != right.style
            || left.resolved_foreground != right.resolved_foreground
            || left.resolved_background != right.resolved_background
            || left.selected != right.selected
        {
            return true;
        }
    }

    return false;
}

fn match_height(
    before: PreparedContent,
    after: PreparedContent,
    enabled: bool,
) -> Result<(PreparedContent, PreparedContent)> {
    if !enabled {
        return Ok((before, after));
    }

    let height = cmp::max(before.pixmap.height(), after.pixmap.height());
    return Ok((pad_content(before, height)?, pad_content(after, height)?));
}

fn pad_content(content: PreparedContent, height: u32) -> Result<PreparedContent> {
    if content.pixmap.height() >= height {
        return Ok(content);
    }

    let [red, green, blue] = content.background.rgb();
    let mut pixmap = Pixmap::new(content.pixmap.width(), height)
        .ok_or_else(|| return frame_error("allocate matched compare pane"))?;
    pixmap.fill(Color::from_rgba8(red, green, blue, 255));
    pixmap.draw_pixmap(
        0,
        0,
        content.pixmap.as_ref(),
        &PixmapPaint::default(),
        Transform::default(),
        None,
    );

    return Ok(PreparedContent {
        pixmap,
        background: content.background,
    });
}

struct Placement {
    width: u32,
    height: u32,
    before: (i32, i32),
    after: (i32, i32),
}

fn layout(
    before: (&Pixmap, &FrameCard),
    after: (&Pixmap, &FrameCard),
    settings: &CompareSettings,
) -> Result<Placement> {
    let scale = point_scale(settings.frame.dpi.unwrap_or(DEFAULT_FRAME_DPI))?;
    if !settings.gap_points.is_finite() || settings.gap_points < 0.0 {
        return Err(frame_error(format!(
            "compare gap must be a non-negative finite number of points, got {}",
            settings.gap_points
        )));
    }

    let gap = (settings.gap_points * scale).round();
    let side = side_layout(before, after, gap)?;
    let placement = match settings.layout {
        CompareLayout::Side => side,
        CompareLayout::Stack => stack_layout(before, after, gap)?,
        CompareLayout::Auto => {
            if settings.max_width == 0 {
                return Err(frame_error("compare max_width must be nonzero"));
            }

            if side.width > settings.max_width {
                stack_layout(before, after, gap)?
            } else {
                side
            }
        }
    };
    return Ok(placement);
}

fn side_layout(
    (before_pixmap, before_card): (&Pixmap, &FrameCard),
    (after_pixmap, after_card): (&Pixmap, &FrameCard),
    gap: f32,
) -> Result<Placement> {
    let card_left_before = before_card.x;
    let card_left_after = card_left_before + before_card.width + gap;
    let right_after = pixels(after_pixmap.width()) - (after_card.x + after_card.width);
    let width = card_left_after + after_card.width + right_after;
    let height = before_pixmap.height().max(after_pixmap.height());

    return Ok(Placement {
        width: whole_dimension(width, "compare canvas width")?,
        height,
        before: (0, 0),
        after: (round_i32(card_left_after - after_card.x)?, 0),
    });
}

fn stack_layout(
    (before_pixmap, before_card): (&Pixmap, &FrameCard),
    (after_pixmap, after_card): (&Pixmap, &FrameCard),
    gap: f32,
) -> Result<Placement> {
    let width = before_pixmap.width().max(after_pixmap.width());
    let card_top_after = before_card.y + before_card.height + gap;
    let bottom_after = pixels(after_pixmap.height()) - (after_card.y + after_card.height);
    let height = card_top_after + after_card.height + bottom_after;
    let card_left_before = (pixels(width) - before_card.width) / 2.0;
    let card_left_after = (pixels(width) - after_card.width) / 2.0;

    return Ok(Placement {
        width,
        height: whole_dimension(height, "compare canvas height")?,
        before: (round_i32(card_left_before - before_card.x)?, 0),
        after: (
            round_i32(card_left_after - after_card.x)?,
            round_i32(card_top_after - after_card.y)?,
        ),
    });
}

fn whole_dimension(value: f32, field: &str) -> Result<u32> {
    if !value.is_finite() || value < 1.0 || value > 32_768.0 {
        return Err(frame_error(format!(
            "{field} must be between 1 and 32768 pixels, got {value}"
        )));
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "checked above to be finite and within 1..=32768, and `ceil` makes it whole"
    )]
    let pixels = value.ceil() as u32;
    return Ok(pixels);
}

#[expect(
    clippy::cast_precision_loss,
    reason = "compare canvas dimensions are validated to stay at or below 32768, so f32 is exact"
)]
fn pixels(value: u32) -> f32 {
    return value as f32;
}

fn draw_frame(canvas: &mut Pixmap, frame: &Pixmap, at: (i32, i32)) {
    canvas.draw_pixmap(
        at.0,
        at.1,
        frame.as_ref(),
        &PixmapPaint::default(),
        Transform::default(),
        None,
    );
}

/// Planned framed before/after video composition.
pub struct VideoComparePlan {
    width: u32,
    height: u32,
    layout: VideoLayout,
}

impl VideoComparePlan {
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

/// Plan one framed before/after video composition.
///
/// # Errors
///
/// Returns an error for a crop or column trim, invalid frame settings or gaps, a missing title
/// font, or a canvas beyond 32768 pixels.
pub fn plan_video_compare(
    before: VideoPaneSpec,
    after: VideoPaneSpec,
    settings: &CompareSettings,
) -> Result<VideoComparePlan> {
    if settings.trim_columns {
        return Err(frame_error("video compare does not support trim_columns"));
    }

    if settings.frame.crop.is_some() {
        return Err(frame_error(
            "compare manages its own crop; leave frame.crop unset",
        ));
    }

    if settings.crop != CompareCrop::None {
        return Err(frame_error("video compare does not support crop"));
    }

    let mut before_settings = pane_settings(settings, &settings.before_title);
    before_settings.titlebar_color = Some(hex(before.background));
    let mut after_settings = pane_settings(settings, &settings.after_title);
    after_settings.titlebar_color = Some(hex(after.background));

    let before_chrome = render_chrome(
        before.content_width,
        before.content_height,
        &before_settings,
    )?;

    let after_chrome = render_chrome(after.content_width, after.content_height, &after_settings)?;
    let placement = layout(
        (&before_chrome.pixmap, &before_chrome.card),
        (&after_chrome.pixmap, &after_chrome.card),
        settings,
    )?;
    let width = even_dimension(placement.width, "compare video width")?;
    let height = even_dimension(placement.height, "compare video height")?;
    let background = render_canvas_background(width, height, &settings.frame)?;
    let before = video_pane(before_chrome, before, placement.before, width, height)?;
    let after = video_pane(after_chrome, after, placement.after, width, height)?;

    return Ok(VideoComparePlan {
        width,
        height,
        layout: VideoLayout::new(background, vec![before, after])?,
    });
}

/// Compose one output frame from both pane frames.
///
/// # Errors
///
/// Returns an error when a pane frame has the wrong dimensions or the canvas cannot be allocated.
pub fn compose_video_frame(
    plan: &VideoComparePlan,
    before: &VideoFrame,
    after: &VideoFrame,
) -> Result<VideoFrame> {
    let mut canvas = VideoCanvas::new();
    compose_video_frame_into(&mut canvas, plan, before, after)?;
    return canvas.into_frame();
}

/// Compose one output frame from both pane frames into a reusable canvas.
///
/// # Errors
///
/// Returns an error when a pane frame has the wrong dimensions or the canvas cannot be allocated.
pub fn compose_video_frame_into(
    canvas: &mut VideoCanvas,
    plan: &VideoComparePlan,
    before: &VideoFrame,
    after: &VideoFrame,
) -> Result<()> {
    return plan
        .layout
        .compose(canvas, &[("before", before), ("after", after)]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::FrameGridGeometry;
    use resvg::tiny_skia::IntSize;
    use termtrace_model::artifact::compare::CompareSettings;
    use termtrace_model::artifact::frame::{FrameCrop, FramePreset, FrameSettings};
    use termtrace_model::terminal::state::SemanticState;
    use termtrace_terminal::GhosttyVt;

    /// Failure cases these tests cover:
    ///
    /// `crop: changed` without grids is ignored, different grid sizes compare misaligned rows,
    /// a style-only change is missed, context is not clamped at the grid edges, the two panes
    /// crop different rows, `match_height` pads with the shared canvas color or not at all, the
    /// gap is measured between frame canvases, stack centering clips a window, `auto` ignores
    /// `max_width`, the shared background is ignored, a frame crop is silently dropped, an
    /// invalid gap is accepted, or the output is nondeterministic.
    const CELL: u16 = 10;

    fn terminal(cols: u16, rows: u16, writes: &[(u16, u16, &str)]) -> SemanticState {
        let mut terminal = GhosttyVt::new(cols, rows, 0).expect("create test terminal");
        for (row, column, text) in writes {
            terminal.write(format!("\x1b[{};{}H{text}", row + 1, column + 1).as_bytes());
        }

        let mut state = terminal.snapshot().expect("snapshot test terminal");
        state.cursor.visible = false;
        return state;
    }

    fn grid(state: &SemanticState) -> FrameGrid<'_> {
        return FrameGrid {
            state,
            geometry: FrameGridGeometry {
                cell_width: CELL,
                cell_height: CELL,
                left: u32::from(CELL) / 2,
                top: u32::from(CELL) / 2,
            },
        };
    }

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

    fn solid(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
        return capture(width, height, |_, _| return color);
    }

    fn pixmap(png: &[u8]) -> Pixmap {
        return Pixmap::decode_png(png).expect("decode comparison PNG");
    }

    fn rgba(pixmap: &Pixmap, x: u32, y: u32) -> [u8; 4] {
        let pixel = pixmap
            .pixel(x, y)
            .expect("test pixel inside comparison PNG");
        let color = pixel.demultiply();
        return [color.red(), color.green(), color.blue(), color.alpha()];
    }

    fn settings() -> CompareSettings {
        return CompareSettings {
            frame: FrameSettings {
                preset: FramePreset::None,
                ..FrameSettings::default()
            },
            ..CompareSettings::default()
        };
    }

    fn compare(before: &[u8], after: &[u8], settings: &CompareSettings) -> Result<Vec<u8>> {
        return compare_captures(CompareRequest {
            before: ComparePane {
                capture_png: before,
                grid: None,
            },
            after: ComparePane {
                capture_png: after,
                grid: None,
            },
            settings,
        });
    }

    #[test]
    fn changed_crop_requires_two_recording_grids() {
        let settings = CompareSettings {
            crop: CompareCrop::Changed,
            ..settings()
        };
        let error = compare(
            &solid(10, 10, [0, 0, 0, 255]),
            &solid(10, 10, [0, 0, 0, 255]),
            &settings,
        )
        .expect_err("PNG crop changed must fail");
        assert!(
            error.to_string().contains("requires two sessions"),
            "{error}"
        );
    }

    #[test]
    fn changed_crop_rejects_different_grid_sizes() {
        let before = terminal(10, 8, &[(3, 0, "a")]);
        let after = terminal(10, 9, &[(3, 0, "b")]);
        let error = context_row_range(&before, &after, 1).expect_err("different grids must fail");
        assert!(error.to_string().contains("equal grids"), "{error}");
    }

    #[test]
    fn context_counts_content_rows_not_empty_rows() {
        let before = terminal(10, 8, &[(0, 0, "reply"), (3, 0, "footer old")]);
        let after = terminal(10, 8, &[(0, 0, "reply"), (3, 0, "footer new")]);
        let range = context_row_range(&before, &after, 2).expect("footer range");
        assert_eq!((range.start, range.end), (0, 4));
    }

    #[test]
    fn context_keeps_empty_rows_between_content_rows() {
        let before = terminal(10, 8, &[(0, 0, "a"), (3, 0, "b"), (6, 0, "old")]);
        let after = terminal(10, 8, &[(0, 0, "a"), (3, 0, "b"), (6, 0, "new")]);
        let range = context_row_range(&before, &after, 2).expect("context range");
        assert_eq!((range.start, range.end), (0, 7));
    }

    #[test]
    fn context_stops_at_the_last_content_row() {
        let before = terminal(10, 8, &[(2, 0, "a"), (5, 0, "old")]);
        let after = terminal(10, 8, &[(2, 0, "a"), (5, 0, "new")]);
        let range = context_row_range(&before, &after, 2).expect("content boundary");
        assert_eq!((range.start, range.end), (2, 6));
    }

    #[test]
    fn changed_crop_detects_style_only_changes() {
        let plain = terminal(10, 4, &[(2, 0, "same")]);
        let styled = terminal(10, 4, &[(2, 0, "\x1b[41msame\x1b[0m")]);
        assert!(row_differs(&plain.grid[2], &styled.grid[2]));

        let range = context_row_range(&plain, &styled, 0).expect("style change range");
        assert_eq!((range.start, range.end), (2, 3));
    }

    #[test]
    fn changed_crop_fails_when_nothing_differs() {
        let before = terminal(10, 4, &[(1, 0, "same")]);
        let after = terminal(10, 4, &[(1, 0, "same")]);
        let error = context_row_range(&before, &after, 0).expect_err("unchanged grids must fail");
        assert!(error.to_string().contains("no differing rows"), "{error}");
    }

    #[test]
    fn collapse_blank_rows_shrinks_long_runs() {
        let before = terminal(10, 8, &[(0, 0, "reply"), (5, 0, "footer old")]);
        let after = terminal(10, 8, &[(0, 0, "reply"), (5, 0, "footer new")]);
        let bands = collapse_blank_rows(&before, &after, 0..6, Some(1));
        assert_eq!(bands, vec![0..2, 5..6]);
        let bands = collapse_blank_rows(&before, &after, 0..6, None);
        assert_eq!(bands, vec![0..6]);
    }

    #[test]
    fn crop_changed_keeps_the_same_rows_on_both_panes() {
        let before_state = terminal(4, 8, &[(0, 0, "a"), (3, 0, "old")]);
        let after_state = terminal(4, 8, &[(0, 0, "a"), (3, 0, "new")]);
        let cell = u32::from(CELL);
        let padding = cell / 2;
        let width = 4 * cell + padding * 2;
        let height = 8 * cell + padding * 2;

        let row_capture = || {
            return capture(width, height, |x, y| {
                let inside_y = y.checked_sub(padding).filter(|y| return *y < 8 * cell);
                let inside = x >= padding && x < width - padding && inside_y.is_some();
                if !inside {
                    return [0, 0, 0, 255];
                }

                let source_row = (y - padding) / cell;
                let red = u8::try_from(source_row * 20 + 10).expect("test row color");
                return [red, 0, 0, 255];
            });
        };

        let settings = CompareSettings {
            crop: CompareCrop::Changed,
            context: 1,
            ..settings()
        };
        let request = CompareRequest {
            before: ComparePane {
                capture_png: &row_capture(),
                grid: Some(grid(&before_state)),
            },
            after: ComparePane {
                capture_png: &row_capture(),
                grid: Some(grid(&after_state)),
            },
            settings: &settings,
        };
        let framed = pixmap(&compare_captures(request).expect("crop changed comparison"));

        // The reply at row 0 is the only content row above the changed row 3.
        let expected_height = 4 * cell + padding * 2;

        assert_eq!(framed.height(), expected_height);
        assert_eq!(rgba(&framed, padding, padding), [10, 0, 0, 255]);
        assert_eq!(rgba(&framed, padding, padding + cell), [30, 0, 0, 255]);
    }

    #[test]
    fn trim_columns_drops_trailing_columns_empty_in_both_grids() {
        let before = terminal(10, 4, &[(0, 0, "a")]);
        let after = terminal(10, 4, &[(0, 2, "b")]);
        let columns =
            content_columns(Some(grid(&before)), Some(grid(&after))).expect("trimmed column range");
        assert_eq!(columns, 0..3);
    }

    #[test]
    fn trim_columns_keeps_a_column_empty_in_only_one_grid() {
        let before = terminal(10, 4, &[(0, 0, "a")]);
        let after = terminal(10, 4, &[(0, 0, "a"), (1, 5, "b")]);
        let columns =
            content_columns(Some(grid(&before)), Some(grid(&after))).expect("trimmed column range");
        assert_eq!(columns, 0..6);
    }

    #[test]
    fn trim_columns_requires_two_grids_and_equal_widths() {
        let error = content_columns(None, None).expect_err("no grids must fail");
        assert!(
            error.to_string().contains("requires two sessions"),
            "{error}"
        );

        let before = terminal(10, 4, &[(0, 0, "a")]);
        let after = terminal(12, 4, &[(0, 0, "b")]);
        let error = content_columns(Some(grid(&before)), Some(grid(&after)))
            .expect_err("different widths must fail");
        assert!(error.to_string().contains("equal grid widths"), "{error}");
    }

    #[test]
    fn trimmed_columns_keep_the_terminal_padding() {
        let cell = u32::from(CELL);
        let padding = cell / 2;
        let width = 10 * cell + padding * 2;
        let height = 4 * cell + padding * 2;
        let png = capture(width, height, |x, y| {
            let inside_x = x.checked_sub(padding).filter(|x| return *x < 10 * cell);
            let inside_y = y.checked_sub(padding).filter(|y| return *y < 4 * cell);

            return match (inside_x, inside_y) {
                (Some(x), Some(y)) => {
                    let column = u8::try_from(x / cell).expect("test column");
                    let row = u8::try_from(y / cell).expect("test row");
                    [column * 20 + 10, row * 20 + 10, 100, 255]
                }
                _ => [0, 0, 0, 255],
            };
        });

        let before = terminal(10, 4, &[(0, 0, "a")]);
        let after = terminal(10, 4, &[(0, 2, "b")]);
        let settings = CompareSettings {
            trim_columns: true,
            ..settings()
        };
        let request = CompareRequest {
            before: ComparePane {
                capture_png: &png,
                grid: Some(grid(&before)),
            },
            after: ComparePane {
                capture_png: &png,
                grid: Some(grid(&after)),
            },
            settings: &settings,
        };
        let framed = pixmap(&compare_captures(request).expect("trimmed comparison"));
        assert_eq!(framed.width(), (3 * cell + padding * 2) * 2 + 24);
        assert_eq!(framed.height(), 4 * cell + padding * 2);
        assert_eq!(rgba(&framed, 0, 0), [0, 0, 0, 255]);
        assert_eq!(rgba(&framed, padding, padding), [10, 10, 100, 255]);
    }

    fn video_frame(width: u32, height: u32, color: [u8; 4]) -> VideoFrame {
        let mut rgba = Vec::with_capacity(
            usize::try_from(width * height * 4).expect("test video frame fits memory"),
        );
        for _ in 0..width * height {
            rgba.extend_from_slice(&color);
        }
        return VideoFrame::from_rgba(width, height, &rgba).expect("test video frame");
    }

    #[test]
    fn video_compare_places_both_panes_on_an_even_canvas() {
        let settings = CompareSettings {
            max_width: 3840,
            ..settings()
        };
        let plan = plan_video_compare(
            VideoPaneSpec {
                content_width: 99,
                content_height: 49,
                background: [16, 32, 48],
            },
            VideoPaneSpec {
                content_width: 99,
                content_height: 49,
                background: [80, 90, 100],
            },
            &settings,
        )
        .expect("video compare plan");
        assert_eq!((plan.width(), plan.height()), (222, 50));

        let before = video_frame(99, 49, [16, 32, 48, 255]);
        let after = video_frame(99, 49, [80, 90, 100, 255]);
        let composed = compose_video_frame(&plan, &before, &after).expect("compose video frame");
        let canvas = pixmap(&composed.png().expect("encode composed frame"));
        assert_eq!(rgba(&canvas, 0, 0), [16, 32, 48, 255]);
        assert_eq!(rgba(&canvas, 98, 48), [16, 32, 48, 255]);
        assert_eq!(rgba(&canvas, 122, 0)[3], 0, "the gap stays empty");
        assert_eq!(rgba(&canvas, 123, 0), [80, 90, 100, 255]);
        assert_eq!(rgba(&canvas, 0, 49)[3], 0, "the odd row is padded");
    }

    #[test]
    fn video_compare_rejects_crops_and_wrong_frame_sizes() {
        let crop_settings = CompareSettings {
            crop: CompareCrop::Changed,
            ..settings()
        };
        let error = plan_video_compare(
            VideoPaneSpec {
                content_width: 10,
                content_height: 10,
                background: [0, 0, 0],
            },
            VideoPaneSpec {
                content_width: 10,
                content_height: 10,
                background: [0, 0, 0],
            },
            &crop_settings,
        )
        .err()
        .expect("crop must fail");
        assert!(
            error.to_string().contains("does not support crop"),
            "{error}"
        );

        let plan = plan_video_compare(
            VideoPaneSpec {
                content_width: 10,
                content_height: 10,
                background: [0, 0, 0],
            },
            VideoPaneSpec {
                content_width: 10,
                content_height: 10,
                background: [0, 0, 0],
            },
            &settings(),
        )
        .expect("plain video plan");

        let wrong = video_frame(10, 12, [0, 0, 0, 255]);
        let good = video_frame(10, 10, [0, 0, 0, 255]);
        let error = compose_video_frame(&plan, &wrong, &good)
            .err()
            .expect("wrong size must fail");
        assert!(error.to_string().contains("expected 10x10"), "{error}");
    }

    #[test]
    fn video_frames_must_be_opaque_and_sized() {
        let error = VideoFrame::from_rgba(2, 2, &[0; 16])
            .err()
            .expect("transparent frame must fail");
        assert!(error.to_string().contains("opaque"), "{error}");
        let error = VideoFrame::from_rgba(2, 2, &[0; 12])
            .err()
            .expect("short frame must fail");
        assert!(error.to_string().contains("expected 16"), "{error}");
    }

    #[test]
    fn match_height_pads_with_each_pane_background() {
        let before = solid(100, 80, [16, 32, 48, 255]);
        let after = solid(100, 40, [80, 90, 100, 255]);
        let settings = CompareSettings {
            match_height: true,
            ..settings()
        };
        let framed = pixmap(&compare(&before, &after, &settings).expect("matched comparison"));
        assert_eq!(framed.height(), 80);

        let right_card = 100 + 24;

        assert_eq!(rgba(&framed, right_card + 50, 79), [80, 90, 100, 255]);
        assert_eq!(rgba(&framed, 50, 79), [16, 32, 48, 255]);
    }

    #[test]
    fn side_layout_puts_the_gap_between_cards() {
        let before = solid(100, 50, [16, 32, 48, 255]);
        let after = solid(100, 50, [80, 90, 100, 255]);
        let framed = pixmap(&compare(&before, &after, &settings()).expect("side comparison"));
        assert_eq!((framed.width(), framed.height()), (224, 50));
        assert_eq!(rgba(&framed, 0, 0), [16, 32, 48, 255]);
        assert_eq!(rgba(&framed, 123, 0)[3], 0, "the gap is empty");
        assert_eq!(rgba(&framed, 124, 0), [80, 90, 100, 255]);
    }

    #[test]
    fn stack_layout_puts_the_gap_between_cards() {
        let before = solid(60, 50, [16, 32, 48, 255]);
        let after = solid(100, 50, [80, 90, 100, 255]);
        let settings = CompareSettings {
            layout: CompareLayout::Stack,
            ..settings()
        };
        let framed = pixmap(&compare(&before, &after, &settings).expect("stack comparison"));
        assert_eq!((framed.width(), framed.height()), (100, 124));
        assert_eq!(rgba(&framed, 20, 0), [16, 32, 48, 255]);
        assert_eq!(rgba(&framed, 50, 50)[3], 0, "the gap is empty");
        assert_eq!(rgba(&framed, 50, 74), [80, 90, 100, 255]);
    }

    #[test]
    fn auto_layout_stacks_above_the_width_limit() {
        let before = solid(100, 50, [16, 32, 48, 255]);
        let after = solid(100, 50, [80, 90, 100, 255]);
        let narrow = CompareSettings {
            layout: CompareLayout::Auto,
            max_width: 200,
            ..settings()
        };
        let framed = pixmap(&compare(&before, &after, &narrow).expect("narrow auto"));
        assert_eq!((framed.width(), framed.height()), (100, 124));

        let wide = CompareSettings {
            layout: CompareLayout::Auto,
            max_width: 300,
            ..settings()
        };
        let framed = pixmap(&compare(&before, &after, &wide).expect("wide auto"));
        assert_eq!((framed.width(), framed.height()), (224, 50));
    }

    #[test]
    fn shared_background_fills_the_gap() {
        let before = solid(100, 50, [16, 32, 48, 255]);
        let after = solid(100, 50, [80, 90, 100, 255]);
        let settings = CompareSettings {
            frame: FrameSettings {
                preset: FramePreset::None,
                background: Some(FrameBackground::Color("#ff0000".to_owned())),
                ..FrameSettings::default()
            },
            ..CompareSettings::default()
        };
        let framed = pixmap(&compare(&before, &after, &settings).expect("background comparison"));
        assert_eq!(rgba(&framed, 120, 0), [255, 0, 0, 255]);
    }

    #[test]
    fn frame_crop_is_rejected() {
        let settings = CompareSettings {
            frame: FrameSettings {
                preset: FramePreset::None,
                crop: Some(FrameCrop {
                    trim: true,
                    ..FrameCrop::default()
                }),
                ..FrameSettings::default()
            },
            ..CompareSettings::default()
        };
        let error = compare(
            &solid(10, 10, [0, 0, 0, 255]),
            &solid(10, 10, [0, 0, 0, 255]),
            &settings,
        )
        .expect_err("frame crop must fail");
        assert!(
            error.to_string().contains("manages its own crop"),
            "{error}"
        );
    }

    #[test]
    fn negative_gap_is_rejected() {
        let settings = CompareSettings {
            gap_points: -1.0,
            ..settings()
        };
        let error = compare(
            &solid(10, 10, [0, 0, 0, 255]),
            &solid(10, 10, [0, 0, 0, 255]),
            &settings,
        )
        .expect_err("negative gap must fail");
        assert!(error.to_string().contains("non-negative"), "{error}");
    }

    #[test]
    fn same_inputs_produce_identical_bytes() {
        let before = solid(100, 50, [16, 32, 48, 255]);
        let after = solid(100, 50, [80, 90, 100, 255]);
        let settings = settings();
        assert_eq!(
            compare(&before, &after, &settings).expect("first comparison"),
            compare(&before, &after, &settings).expect("second comparison")
        );
    }
}
