use crate::{Error, Result};
use rustix::termios::tcgetwinsize;
use std::io;
use termtrace_model::{
    execution::session::SessionGeometry,
    terminal::state::{supported_geometry_cell_count, terminal_geometry_limits},
};

const GEOMETRY_OPERATION: &str = "resolve terminal geometry";

/// Measure the controlling terminal through the kernel window-size record.
///
/// Pixel dimensions are used when present. Otherwise the supplied cell dimensions
/// are used as the deterministic fallback recorded by the caller's provenance.
///
/// # Errors
///
/// Returns an error when standard input has no valid terminal geometry.
pub fn inherited_geometry(
    fallback_cell_width: u16,
    fallback_cell_height: u16,
) -> Result<SessionGeometry> {
    let size = tcgetwinsize(io::stdin()).map_err(|error| {
        return Error::terminal_with_source(GEOMETRY_OPERATION, "read terminal size", error);
    })?;

    if size.ws_col == 0 || size.ws_row == 0 {
        return Err(Error::terminal(
            GEOMETRY_OPERATION,
            "controlling terminal has no usable grid size",
        ));
    }

    if supported_geometry_cell_count(size.ws_col, size.ws_row).is_none() {
        return Err(Error::terminal(
            GEOMETRY_OPERATION,
            format!(
                "controlling terminal is {}x{}; the supported limits are {}",
                size.ws_col,
                size.ws_row,
                terminal_geometry_limits()
            ),
        ));
    }

    let cell_width = size
        .ws_xpixel
        .checked_div(size.ws_col)
        .filter(|value| return *value > 0)
        .unwrap_or(fallback_cell_width);

    let cell_height = size
        .ws_ypixel
        .checked_div(size.ws_row)
        .filter(|value| return *value > 0)
        .unwrap_or(fallback_cell_height);

    if cell_width == 0 || cell_height == 0 {
        return Err(Error::terminal(
            GEOMETRY_OPERATION,
            "controlling terminal has invalid cell dimensions",
        ));
    }

    let pixel_width = size.ws_col.checked_mul(cell_width).ok_or_else(|| {
        return Error::terminal(
            GEOMETRY_OPERATION,
            format!(
                "inherited cell width {cell_width}px is too wide for {} columns",
                size.ws_col
            ),
        );
    })?;
    let pixel_height = size.ws_row.checked_mul(cell_height).ok_or_else(|| {
        return Error::terminal(
            GEOMETRY_OPERATION,
            format!(
                "inherited cell height {cell_height}px is too tall for {} rows",
                size.ws_row
            ),
        );
    })?;

    return Ok(SessionGeometry {
        cols: size.ws_col,
        rows: size.ws_row,
        pixel_width,
        pixel_height,
    });
}
