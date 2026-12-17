//! Shared pieces of framed video composition: decoded frames, pane placement, and masking.

use crate::{
    error::{frame_error, frame_error_with_source, Result},
    frame::{sample_background, ChromeLayer},
    raster::encode_pixmap_png,
};
use resvg::tiny_skia::{
    FillRule, IntRect, IntSize, Mask, Path, PathBuilder, Pixmap, PixmapPaint, Rect, Transform,
};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_LAYOUT_ID: AtomicU64 = AtomicU64::new(1);

/// One terminal pane of a framed video.
#[derive(Clone, Copy, Debug)]
pub struct VideoPaneSpec {
    /// Capture content width in pixels.
    pub content_width: u32,
    /// Capture content height in pixels.
    pub content_height: u32,
    /// Terminal background RGB sampled from the capture.
    pub background: [u8; 3],
}

/// One decoded video frame in premultiplied RGBA.
pub struct VideoFrame(pub(crate) Pixmap);

impl VideoFrame {
    /// Build one opaque RGBA video frame.
    ///
    /// # Errors
    ///
    /// Returns an error when the buffer size or dimensions are invalid or a pixel is transparent.
    pub fn from_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<Self> {
        return Self::from_rgba_owned(width, height, rgba.to_vec());
    }

    /// Build one opaque RGBA video frame that takes ownership of its buffer.
    ///
    /// # Errors
    ///
    /// Returns an error when the buffer size or dimensions are invalid or a pixel is transparent.
    pub fn from_rgba_owned(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self> {
        let expected = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|pixels| return pixels.checked_mul(4))
            .ok_or_else(|| return frame_error("video frame size overflow"))?;

        if u64::try_from(rgba.len()).ok() != Some(expected) {
            return Err(frame_error(format!(
                "video frame has {} bytes, expected {expected} for {width}x{height}",
                rgba.len()
            )));
        }

        if rgba
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| return pixel.get(3) != Some(&255))
        {
            return Err(frame_error("video frames must be opaque RGBA"));
        }

        let size = IntSize::from_wh(width, height)
            .ok_or_else(|| return frame_error("video frame dimensions must be nonzero"))?;
        let pixmap = Pixmap::from_vec(rgba, size)
            .ok_or_else(|| return frame_error("allocate video frame"))?;
        return Ok(Self(pixmap));
    }

    /// Frame width in pixels.
    #[must_use]
    pub fn width(&self) -> u32 {
        return self.0.width();
    }

    /// Frame height in pixels.
    #[must_use]
    pub fn height(&self) -> u32 {
        return self.0.height();
    }

    /// Terminal background RGB, sampled where a still capture samples it.
    #[must_use]
    pub fn background(&self) -> [u8; 3] {
        return sample_background(&self.0).rgb();
    }

    /// Raw premultiplied RGBA bytes for an encoder.
    #[must_use]
    pub fn rgba(&self) -> &[u8] {
        return self.0.data();
    }

    /// Encode this frame as a PNG.
    ///
    /// # Errors
    ///
    /// Returns an error when PNG encoding fails.
    pub fn png(&self) -> Result<Vec<u8>> {
        return encode_pixmap_png(&self.0)
            .map_err(|error| return frame_error_with_source("encode video frame PNG", error));
    }
}

/// Reusable output surface for composed video frames.
#[derive(Default)]
pub struct VideoCanvas {
    pixmap: Option<Pixmap>,
    layout: u64,
}

impl VideoCanvas {
    /// Create an empty canvas; the first composition allocates it.
    #[must_use]
    pub fn new() -> Self {
        return Self::default();
    }

    /// Canvas width in pixels, or zero before the first composition.
    #[must_use]
    pub fn width(&self) -> u32 {
        return self.pixmap.as_ref().map_or(0, Pixmap::width);
    }

    /// Canvas height in pixels, or zero before the first composition.
    #[must_use]
    pub fn height(&self) -> u32 {
        return self.pixmap.as_ref().map_or(0, Pixmap::height);
    }

    /// Raw premultiplied RGBA bytes of the last composed frame for an encoder.
    #[must_use]
    pub fn rgba(&self) -> &[u8] {
        return self.pixmap.as_ref().map_or(&[], Pixmap::data);
    }

    /// Encode the last composed frame as a PNG.
    ///
    /// # Errors
    ///
    /// Returns an error when the canvas was never composed or PNG encoding fails.
    pub fn png(&self) -> Result<Vec<u8>> {
        let pixmap = self
            .pixmap
            .as_ref()
            .ok_or_else(|| return frame_error("video canvas was never composed"))?;
        return encode_pixmap_png(pixmap)
            .map_err(|error| return frame_error_with_source("encode video frame PNG", error));
    }

    pub(crate) fn into_frame(self) -> Result<VideoFrame> {
        return self
            .pixmap
            .map(VideoFrame)
            .ok_or_else(|| return frame_error("video canvas was never composed"));
    }
}

pub(crate) struct VideoPanePlan {
    chrome: ChromeLayer,
    at: (i32, i32),
    content: (i32, i32),
    content_width: u32,
    content_height: u32,
    mask: Option<Mask>,
}

pub(crate) fn video_pane(
    chrome: ChromeLayer,
    spec: VideoPaneSpec,
    at: (i32, i32),
    canvas_width: u32,
    canvas_height: u32,
) -> Result<VideoPanePlan> {
    let card_x = pixels_i32(at.0) + chrome.card.x;
    let card_y = pixels_i32(at.1) + chrome.card.y;
    let content = (round_i32(card_x)?, round_i32(card_y + chrome.bar_height)?);
    let mask = if chrome.radius > 0.0 {
        let rect = Rect::from_xywh(card_x, card_y, chrome.card.width, chrome.card.height)
            .ok_or_else(|| return frame_error("video card bounds are invalid"))?;
        let path = rounded_rect_path(rect, chrome.radius)
            .ok_or_else(|| return frame_error("video card path is invalid"))?;

        let mut mask = Mask::new(canvas_width, canvas_height)
            .ok_or_else(|| return frame_error("allocate video card mask"))?;
        mask.fill_path(&path, FillRule::Winding, true, Transform::default());

        Some(mask)
    } else {
        None
    };

    return Ok(VideoPanePlan {
        chrome,
        at,
        content,
        content_width: spec.content_width,
        content_height: spec.content_height,
        mask,
    });
}

pub(crate) fn check_frame_size(
    label: &str,
    frame: &VideoFrame,
    pane: &VideoPanePlan,
) -> Result<()> {
    if frame.0.width() != pane.content_width || frame.0.height() != pane.content_height {
        return Err(frame_error(format!(
            "{label} video frame is {}x{}, expected {}x{}",
            frame.0.width(),
            frame.0.height(),
            pane.content_width,
            pane.content_height
        )));
    }
    return Ok(());
}

pub(crate) fn draw_framed_pane(canvas: &mut Pixmap, pane: &VideoPanePlan, content: &Pixmap) {
    canvas.draw_pixmap(
        pane.content.0,
        pane.content.1,
        content.as_ref(),
        &PixmapPaint::default(),
        Transform::default(),
        pane.mask.as_ref(),
    );
    canvas.draw_pixmap(
        pane.at.0,
        pane.at.1,
        pane.chrome.pixmap.as_ref(),
        &PixmapPaint::default(),
        Transform::default(),
        None,
    );
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "channel values are clamped to 0..=255 before casting to u8"
)]
fn round_channel(value: f32) -> u8 {
    return (value * 255.0).round().clamp(0.0, 255.0) as u8;
}

pub(crate) fn static_overlay_rgba(
    background: &Pixmap,
    pane: &VideoPanePlan,
) -> Result<Option<(Vec<u8>, u32, u32)>> {
    let width = background.width();
    let height = background.height();
    let Ok(content_x) = u32::try_from(pane.content.0) else {
        return Ok(None);
    };

    let Ok(content_y) = u32::try_from(pane.content.1) else {
        return Ok(None);
    };

    let Some(content_x_end) = content_x.checked_add(pane.content_width) else {
        return Ok(None);
    };

    let Some(content_y_end) = content_y.checked_add(pane.content_height) else {
        return Ok(None);
    };
    if content_x_end > width || content_y_end > height {
        return Ok(None);
    }

    let pixel_count = usize::try_from(width)
        .ok()
        .and_then(|w| return w.checked_mul(usize::try_from(height).ok()?))
        .and_then(|pixels| return pixels.checked_mul(4))
        .ok_or_else(|| return frame_error("static video overlay size overflow"))?;

    let mut rgba = Vec::with_capacity(pixel_count);
    let mask_data = pane.mask.as_ref().map(Mask::data);
    let mask_stride = pane
        .mask
        .as_ref()
        .and_then(|mask| return usize::try_from(mask.width()).ok())
        .unwrap_or(0);

    for y in 0..height {
        let in_content_y = y >= content_y && y < content_y_end;
        let row_offset = usize::try_from(y).unwrap_or(0).saturating_mul(mask_stride);
        let chrome_y = i32::try_from(y)
            .ok()
            .and_then(|yi| return u32::try_from(yi.saturating_sub(pane.at.1)).ok());

        for x in 0..width {
            let bg = background
                .pixel(x, y)
                .ok_or_else(|| return frame_error("overlay background pixel out of bounds"))?;

            let chrome = chrome_y.and_then(|cy| {
                let cx = i32::try_from(x)
                    .ok()
                    .and_then(|xi| return u32::try_from(xi.saturating_sub(pane.at.0)).ok())?;
                return pane.chrome.pixmap.pixel(cx, cy);
            });

            let mask_coverage = if in_content_y && x >= content_x && x < content_x_end {
                mask_data.map_or(1.0, |data| {
                    let raw = data
                        .get(row_offset + usize::try_from(x).unwrap_or(0))
                        .copied()
                        .unwrap_or(0);
                    return f32::from(raw) / 255.0;
                })
            } else {
                0.0
            };

            let (cr, cg, cb, ca) = chrome.map_or((0.0, 0.0, 0.0, 0.0), |pixel| {
                return (
                    f32::from(pixel.red()) / 255.0,
                    f32::from(pixel.green()) / 255.0,
                    f32::from(pixel.blue()) / 255.0,
                    f32::from(pixel.alpha()) / 255.0,
                );
            });

            let inv_ca = 1.0 - ca;
            let alpha_out = 1.0 - inv_ca * mask_coverage;
            if alpha_out <= 0.0 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }

            let bg_weight = inv_ca * (1.0 - mask_coverage);
            let pr = cr + bg_weight * (f32::from(bg.red()) / 255.0);
            let pg = cg + bg_weight * (f32::from(bg.green()) / 255.0);
            let pb = cb + bg_weight * (f32::from(bg.blue()) / 255.0);

            if alpha_out >= 1.0 {
                rgba.extend_from_slice(&[
                    round_channel(pr),
                    round_channel(pg),
                    round_channel(pb),
                    u8::MAX,
                ]);
            } else {
                rgba.extend_from_slice(&[
                    round_channel(pr / alpha_out),
                    round_channel(pg / alpha_out),
                    round_channel(pb / alpha_out),
                    round_channel(alpha_out),
                ]);
            }
        }
    }

    return Ok(Some((rgba, content_x, content_y)));
}

struct Interior {
    x: usize,
    frame_x: usize,
    width: usize,
    rows: Vec<(usize, usize)>,
}

struct Strip {
    x: i32,
    y: i32,
    base: Pixmap,
    masks: Vec<Option<Mask>>,
}

pub(crate) struct VideoLayout {
    id: u64,
    base: Pixmap,
    panes: Vec<VideoPanePlan>,
    interiors: Vec<Option<Interior>>,
    strips: Vec<Strip>,
}

impl VideoLayout {
    pub(crate) fn new(background: Pixmap, panes: Vec<VideoPanePlan>) -> Result<Self> {
        let mut base = background.clone();
        for pane in &panes {
            base.draw_pixmap(
                pane.at.0,
                pane.at.1,
                pane.chrome.pixmap.as_ref(),
                &PixmapPaint::default(),
                Transform::default(),
                None,
            );
        }

        let mut interiors = Vec::with_capacity(panes.len());
        let mut strips = Vec::new();

        for index in 0..panes.len() {
            let (interior, rects) = plan_pane(&panes, index, base.width(), base.height());
            interiors.push(interior);

            for rect in rects {
                let base = background
                    .clone_rect(rect)
                    .ok_or_else(|| return frame_error("allocate video strip"))?;

                let masks = panes
                    .iter()
                    .map(|pane| {
                        return pane
                            .mask
                            .as_ref()
                            .and_then(|mask| return crop_mask(mask, rect));
                    })
                    .collect();
                strips.push(Strip {
                    x: rect.x(),
                    y: rect.y(),
                    base,
                    masks,
                });
            }
        }

        return Ok(Self {
            id: NEXT_LAYOUT_ID.fetch_add(1, Ordering::Relaxed),
            base,
            panes,
            interiors,
            strips,
        });
    }

    pub(crate) fn compose(
        &self,
        canvas: &mut VideoCanvas,
        frames: &[(&str, &VideoFrame)],
    ) -> Result<()> {
        for (pane, (label, frame)) in self.panes.iter().zip(frames) {
            check_frame_size(label, frame, pane)?;
        }

        match canvas.pixmap.as_mut() {
            Some(pixmap)
                if pixmap.width() == self.base.width() && pixmap.height() == self.base.height() =>
            {
                if canvas.layout != self.id {
                    pixmap.data_mut().copy_from_slice(self.base.data());
                }
            }
            _ => canvas.pixmap = Some(self.base.clone()),
        }

        canvas.layout = self.id;

        let pixmap = canvas
            .pixmap
            .as_mut()
            .ok_or_else(|| return frame_error("allocate video frame canvas"))?;

        let stride = usize::try_from(pixmap.width())
            .map_err(|_error| return frame_error("video canvas width does not fit usize"))?
            * 4;

        for (interior, (_, frame)) in self.interiors.iter().zip(frames) {
            let Some(interior) = interior else {
                continue;
            };

            let frame_stride = usize::try_from(frame.0.width())
                .map_err(|_error| return frame_error("video frame width does not fit usize"))?
                * 4;

            let length = interior.width * 4;

            for (canvas_y, frame_y) in &interior.rows {
                let source_start = frame_y * frame_stride + interior.frame_x * 4;
                let destination_start = canvas_y * stride + interior.x * 4;
                let (Some(source), Some(destination)) = (
                    frame.0.data().get(source_start..source_start + length),
                    pixmap
                        .data_mut()
                        .get_mut(destination_start..destination_start + length),
                ) else {
                    return Err(frame_error("video interior lies outside its buffers"));
                };
                destination.copy_from_slice(source);
            }
        }

        for strip in &self.strips {
            strip.compose(&self.panes, frames, pixmap, stride)?;
        }

        return Ok(());
    }
}

impl Strip {
    fn compose(
        &self,
        panes: &[VideoPanePlan],
        frames: &[(&str, &VideoFrame)],
        canvas: &mut Pixmap,
        canvas_stride: usize,
    ) -> Result<()> {
        let mut scratch = self.base.clone();

        for ((pane, mask), (_, frame)) in panes.iter().zip(&self.masks).zip(frames) {
            scratch.draw_pixmap(
                pane.content.0 - self.x,
                pane.content.1 - self.y,
                frame.0.as_ref(),
                &PixmapPaint::default(),
                Transform::default(),
                mask.as_ref(),
            );
            scratch.draw_pixmap(
                pane.at.0 - self.x,
                pane.at.1 - self.y,
                pane.chrome.pixmap.as_ref(),
                &PixmapPaint::default(),
                Transform::default(),
                None,
            );
        }

        let width = usize::try_from(scratch.width())
            .map_err(|_error| return frame_error("video strip width does not fit usize"))?;

        let x = usize::try_from(self.x)
            .map_err(|_error| return frame_error("video strip lies outside the canvas"))?;

        let y = usize::try_from(self.y)
            .map_err(|_error| return frame_error("video strip lies outside the canvas"))?;

        for (row, source) in scratch.data().chunks_exact(width * 4).enumerate() {
            let start = (y + row) * canvas_stride + x * 4;
            let destination = canvas
                .data_mut()
                .get_mut(start..start + width * 4)
                .ok_or_else(|| return frame_error("video strip lies outside the canvas"))?;
            destination.copy_from_slice(source);
        }

        return Ok(());
    }
}

fn crop_mask(mask: &Mask, rect: IntRect) -> Option<Mask> {
    let stride = usize::try_from(mask.width()).ok()?;
    let x = usize::try_from(rect.x()).ok()?;
    let y = usize::try_from(rect.y()).ok()?;
    let width = usize::try_from(rect.width()).ok()?;
    let height = usize::try_from(rect.height()).ok()?;

    let mut data = Vec::with_capacity(width * height);

    for row in y..y + height {
        let start = row * stride + x;
        data.extend_from_slice(mask.data().get(start..start + width)?);
    }

    return Mask::from_vec(data, IntSize::from_wh(rect.width(), rect.height())?);
}

fn visible_content(pane: &VideoPanePlan, canvas_width: u32, canvas_height: u32) -> Option<IntRect> {
    let left = pane.content.0.max(0);
    let top = pane.content.1.max(0);
    let right = pane
        .content
        .0
        .saturating_add(i32::try_from(pane.content_width).ok()?)
        .min(i32::try_from(canvas_width).ok()?);

    let bottom = pane
        .content
        .1
        .saturating_add(i32::try_from(pane.content_height).ok()?)
        .min(i32::try_from(canvas_height).ok()?);

    return IntRect::from_xywh(
        left,
        top,
        u32::try_from(right.checked_sub(left)?).ok()?,
        u32::try_from(bottom.checked_sub(top)?).ok()?,
    );
}

fn pixel_is_static(panes: &[VideoPanePlan], index: usize, x: i32, y: i32) -> bool {
    for (other_index, other) in panes.iter().enumerate() {
        if other_index != index && visible_contains(other, x, y) {
            return false;
        }

        if other_index >= index {
            let chrome_pixel = u32::try_from(x - other.at.0)
                .ok()
                .zip(u32::try_from(y - other.at.1).ok())
                .and_then(|(chrome_x, chrome_y)| {
                    return other.chrome.pixmap.pixel(chrome_x, chrome_y);
                });

            if chrome_pixel.is_some_and(|pixel| return pixel.alpha() != 0) {
                return false;
            }
        }
    }

    let Some(pane) = panes.get(index) else {
        return false;
    };
    let Some(mask) = pane.mask.as_ref() else {
        return true;
    };

    let covered = usize::try_from(x)
        .ok()
        .zip(usize::try_from(y).ok())
        .and_then(|(x, y)| {
            let width = usize::try_from(mask.width()).ok()?;
            return mask.data().get(y * width + x).copied();
        });

    return covered == Some(u8::MAX);
}

fn visible_contains(pane: &VideoPanePlan, x: i32, y: i32) -> bool {
    let width = i32::try_from(pane.content_width).unwrap_or(i32::MAX);
    let height = i32::try_from(pane.content_height).unwrap_or(i32::MAX);

    return x >= pane.content.0
        && y >= pane.content.1
        && x < pane.content.0.saturating_add(width)
        && y < pane.content.1.saturating_add(height);
}

fn plan_pane(
    panes: &[VideoPanePlan],
    index: usize,
    canvas_width: u32,
    canvas_height: u32,
) -> (Option<Interior>, Vec<IntRect>) {
    let Some(pane) = panes.get(index) else {
        return (None, Vec::new());
    };
    let Some(visible) = visible_content(pane, canvas_width, canvas_height) else {
        return (None, Vec::new());
    };

    let mut rects = Vec::new();
    let mut flags = Vec::new();
    let mut good_rows = Vec::new();
    let mut bad_run: Option<(i32, u32)> = None;
    let mut widest_left = 0usize;
    let mut widest_right = 0usize;

    for y in visible.top()..visible.bottom() {
        flags.clear();
        flags.extend(
            (visible.left()..visible.right()).map(|x| return pixel_is_static(panes, index, x, y)),
        );
        let width = flags.len();
        let leading = flags.iter().take_while(|clean| return !**clean).count();
        let trailing = flags
            .iter()
            .rev()
            .take_while(|clean| return !**clean)
            .count();

        let middle_clean = leading < width
            && flags
                .iter()
                .skip(leading)
                .take(width - leading - trailing)
                .all(|clean| return *clean);

        if middle_clean {
            widest_left = widest_left.max(leading);
            widest_right = widest_right.max(trailing);
            good_rows.push(y);

            if let Some((start, rows)) = bad_run.take()
                && let Some(rect) = IntRect::from_xywh(visible.left(), start, visible.width(), rows)
            {
                rects.push(rect);
            }
        } else {
            bad_run = Some(match bad_run {
                Some((start, rows)) => (start, rows + 1),
                None => (y, 1),
            });
        }
    }

    if let Some((start, rows)) = bad_run
        && let Some(rect) = IntRect::from_xywh(visible.left(), start, visible.width(), rows)
    {
        rects.push(rect);
    }

    let Ok(visible_width) = usize::try_from(visible.width()) else {
        return (None, vec![visible]);
    };

    if good_rows.is_empty() {
        return (None, rects);
    }

    if widest_left + widest_right >= visible_width {
        return (None, vec![visible]);
    }

    let (Ok(left), Ok(first_x), Ok(content_y)) = (
        usize::try_from(visible.left()),
        usize::try_from(visible.left() - pane.content.0),
        usize::try_from(pane.content.1),
    ) else {
        return (None, vec![visible]);
    };

    let rows = good_rows
        .iter()
        .filter_map(|y| {
            let canvas_y = usize::try_from(*y).ok()?;
            return Some((canvas_y, canvas_y.checked_sub(content_y)?));
        })
        .collect();

    if let (Ok(left_width), Ok(right_width)) =
        (u32::try_from(widest_left), u32::try_from(widest_right))
    {
        if left_width > 0
            && let Some(rect) =
                IntRect::from_xywh(visible.left(), visible.top(), left_width, visible.height())
        {
            rects.push(rect);
        }

        if right_width > 0
            && let Some(rect) = IntRect::from_xywh(
                visible.right() - i32::try_from(right_width).unwrap_or(0),
                visible.top(),
                right_width,
                visible.height(),
            )
        {
            rects.push(rect);
        }
    }

    return (
        Some(Interior {
            x: left + widest_left,
            frame_x: first_x + widest_left,
            width: visible_width - widest_left - widest_right,
            rows,
        }),
        rects,
    );
}

fn rounded_rect_path(rect: Rect, radius: f32) -> Option<Path> {
    let radius = radius.min(rect.width().min(rect.height()) / 2.0);
    if radius <= 0.0 {
        return Some(PathBuilder::from_rect(rect));
    }

    let kappa = 0.552_284_8 * radius;
    let (left, top, right, bottom) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    let mut builder = PathBuilder::new();
    builder.move_to(left + radius, top);
    builder.line_to(right - radius, top);
    builder.cubic_to(
        right - radius + kappa,
        top,
        right,
        top + radius - kappa,
        right,
        top + radius,
    );
    builder.line_to(right, bottom - radius);
    builder.cubic_to(
        right,
        bottom - radius + kappa,
        right - radius + kappa,
        bottom,
        right - radius,
        bottom,
    );
    builder.line_to(left + radius, bottom);
    builder.cubic_to(
        left + radius - kappa,
        bottom,
        left,
        bottom - radius + kappa,
        left,
        bottom - radius,
    );
    builder.line_to(left, top + radius);
    builder.cubic_to(
        left,
        top + radius - kappa,
        left + radius - kappa,
        top,
        left + radius,
        top,
    );
    builder.close();
    return builder.finish();
}

// H.264 and VP9 `yuv420p` subsample chroma in 2x2 blocks, so encoded canvases must be even.
pub(crate) fn even_dimension(value: u32, field: &str) -> Result<u32> {
    if value.is_multiple_of(2) {
        return Ok(value);
    }
    return value
        .checked_add(1)
        .ok_or_else(|| return frame_error(format!("{field} overflow")));
}

pub(crate) fn hex([red, green, blue]: [u8; 3]) -> String {
    return format!("#{red:02x}{green:02x}{blue:02x}");
}

pub(crate) fn round_i32(value: f32) -> Result<i32> {
    if !value.is_finite() || value.abs() > 32_768.0 {
        return Err(frame_error(format!(
            "pane position {value} does not fit a pixel coordinate"
        )));
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "checked above to be finite and within 32768, and `round` makes it whole"
    )]
    let pixels = value.round() as i32;
    return Ok(pixels);
}

#[expect(
    clippy::cast_precision_loss,
    reason = "pane positions are validated to stay at or below 32768, so f32 is exact"
)]
fn pixels_i32(value: i32) -> f32 {
    return value as f32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{render_canvas_background, render_chrome};
    use termtrace_model::artifact::frame::{
        FrameBackground, FramePreset, FrameSettings, FrameShadow,
    };

    /// Failure cases: the copied interior or a border strip differs from drawing the content
    /// and chrome over the whole canvas, a stale pixel from the previous frame survives in a
    /// reused canvas, or overlapping panes composite in the wrong order.
    fn frame(width: u32, height: u32, seed: u8) -> VideoFrame {
        let mut rgba = Vec::new();
        for y in 0..height {
            for x in 0..width {
                let [x, y] = [x, y].map(|value| return u8::try_from(value % 251).unwrap_or(0));
                rgba.extend_from_slice(&[
                    x.wrapping_mul(7).wrapping_add(seed),
                    y.wrapping_mul(5),
                    x ^ y,
                    u8::MAX,
                ]);
            }
        }
        return VideoFrame::from_rgba_owned(width, height, rgba).expect("test video frame");
    }

    fn settings(preset: FramePreset) -> FrameSettings {
        return FrameSettings {
            preset,
            shadow: Some(FrameShadow::Strong),
            background: Some(FrameBackground::Color("#336699".to_owned())),
            radius_points: Some(9.0),
            ..FrameSettings::default()
        };
    }

    type Placement = ((u32, u32), (i32, i32));

    fn panes(
        settings: &FrameSettings,
        canvas: (u32, u32),
        placements: &[Placement],
    ) -> Vec<VideoPanePlan> {
        return placements
            .iter()
            .map(|((width, height), at)| {
                let chrome = render_chrome(*width, *height, settings).expect("test chrome");
                let spec = VideoPaneSpec {
                    content_width: *width,
                    content_height: *height,
                    background: [0, 0, 0],
                };
                return video_pane(chrome, spec, *at, canvas.0, canvas.1).expect("test pane");
            })
            .collect();
    }

    fn assert_matches_whole_canvas_drawing(
        settings: &FrameSettings,
        canvas: (u32, u32),
        placements: &[Placement],
    ) {
        let background = || {
            return render_canvas_background(canvas.0, canvas.1, settings)
                .expect("test background");
        };
        let layout = VideoLayout::new(background(), panes(settings, canvas, placements))
            .expect("test layout");
        let reference_panes = panes(settings, canvas, placements);
        let mut output = VideoCanvas::new();

        for seed in [3u8, 90] {
            let frames: Vec<_> = placements
                .iter()
                .map(|((width, height), _)| return frame(*width, *height, seed))
                .collect();
            let inputs: Vec<_> = frames.iter().map(|frame| return ("pane", frame)).collect();
            layout.compose(&mut output, &inputs).expect("compose frame");

            let mut expected = background();
            for (pane, frame) in reference_panes.iter().zip(&frames) {
                draw_framed_pane(&mut expected, pane, &frame.0);
            }

            assert_eq!(output.rgba(), expected.data());
        }
    }

    #[test]
    fn single_pane_matches_drawing_over_the_whole_canvas() {
        assert_matches_whole_canvas_drawing(
            &settings(FramePreset::Macos),
            (400, 300),
            &[((300, 200), (30, 20))],
        );
    }

    #[test]
    fn windowless_rounded_corners_cut_the_content() {
        assert_matches_whole_canvas_drawing(
            &settings(FramePreset::None),
            (240, 180),
            &[((200, 140), (20, 20))],
        );
    }

    #[test]
    fn overlapping_panes_composite_in_order() {
        assert_matches_whole_canvas_drawing(
            &settings(FramePreset::Macos),
            (520, 260),
            &[((200, 140), (10, 20)), ((200, 140), (240, 50))],
        );
    }

    #[test]
    fn panes_clipped_by_the_canvas_match_whole_canvas_drawing() {
        assert_matches_whole_canvas_drawing(
            &settings(FramePreset::Macos),
            (260, 200),
            &[((220, 160), (-40, -10)), ((220, 160), (150, 90))],
        );
    }
}
