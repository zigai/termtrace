//! Deterministic semantic terminal image rendering.

#![deny(unsafe_code)]

pub mod compare;
pub mod diff;
mod error;
pub mod font;
pub mod frame;
#[cfg(test)]
mod quality_corpus;
pub mod raster;
pub mod semantic_svg;
mod video;

pub use compare::{
    compare_captures, compose_video_frame, compose_video_frame_into, plan_video_compare,
    ComparePane, CompareRequest, VideoComparePlan, COMPARE_PNG_RENDERER,
};
pub use diff::{render_diff_png, render_diff_svg, SEMANTIC_DIFF_SVG_RENDERER};
pub use error::{Error, FontFaceError, Result};
pub use font::{semantic_font_set, SemanticFontSet};
pub use frame::{
    compose_single_video_frame, compose_single_video_frame_into, frame_png, mask_native_cursor_png,
    plan_video_frame, png_background, png_dimensions, video_frame_static_overlay, FrameGrid,
    FrameGridGeometry, FrameRequest, StaticVideoFrameOverlay, VideoFramePlan, FRAME_PNG_RENDERER,
};
pub use raster::{
    render_png, render_png_with_options, render_png_with_profile, render_video_rgba,
    write_png_with_options, DirectRasterSurface, SemanticRenderOptions, SEMANTIC_PNG_RENDERER,
};
pub use semantic_svg::{
    render_svg, render_svg_with_options, SEMANTIC_CELL_HEIGHT, SEMANTIC_CELL_WIDTH,
    SEMANTIC_FONT_SIZE, SEMANTIC_SVG_RENDERER, SEMANTIC_SYMBOLS_BASELINE,
    SEMANTIC_SYMBOLS_FONT_SIZE, SEMANTIC_TEXT_BASELINE,
};
pub use video::{VideoCanvas, VideoFrame, VideoPaneSpec};
