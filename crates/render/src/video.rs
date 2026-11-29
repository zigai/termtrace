//! Shared pieces of framed video composition: decoded frames, pane placement, and masking.

use crate::{
    error::{frame_error, Result},
    frame::{sample_background, ChromeLayer},
};
use resvg::tiny_skia::{
    FillRule, IntSize, Mask, Path, PathBuilder, Pixmap, PixmapPaint, Rect, Transform,
};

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
        let pixmap = Pixmap::from_vec(rgba.to_vec(), size)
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
        return self
            .0
            .encode_png()
            .map_err(|error| return frame_error(format!("encode video frame PNG: {error}")));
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

pub(crate) fn new_video_canvas(background: &Pixmap) -> Result<Pixmap> {
    let mut canvas = Pixmap::new(background.width(), background.height())
        .ok_or_else(|| return frame_error("allocate video frame canvas"))?;
    canvas.draw_pixmap(
        0,
        0,
        background.as_ref(),
        &PixmapPaint::default(),
        Transform::default(),
        None,
    );
    return Ok(canvas);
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

pub(crate) fn draw_framed_pane(canvas: &mut Pixmap, pane: &VideoPanePlan, frame: &VideoFrame) {
    canvas.draw_pixmap(
        pane.content.0,
        pane.content.1,
        frame.0.as_ref(),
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
