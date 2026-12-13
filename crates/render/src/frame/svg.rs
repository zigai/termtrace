use super::{FrameGeometry, ResolvedSettings, Rgba};
use crate::error::{frame_error, Result};
use std::fmt::Write as _;
use termtrace_model::artifact::frame::{FrameTitleAlign, FrameWindow};

pub(super) fn default_bar_height_points(window: FrameWindow) -> f32 {
    return match window {
        FrameWindow::Macos
        | FrameWindow::MacosRings
        | FrameWindow::MacosMuted
        | FrameWindow::Breeze
        | FrameWindow::Klassy => 28.0,
        FrameWindow::MacosTab | FrameWindow::Adwaita => 32.0,
        FrameWindow::Windows => 30.0,
        FrameWindow::Minimal => 26.0,
        FrameWindow::None => 0.0,
    };
}

pub(super) fn default_title_align(window: FrameWindow) -> FrameTitleAlign {
    return match window {
        FrameWindow::Windows | FrameWindow::Klassy | FrameWindow::Minimal => FrameTitleAlign::Left,
        FrameWindow::Macos
        | FrameWindow::MacosRings
        | FrameWindow::MacosMuted
        | FrameWindow::MacosTab
        | FrameWindow::Adwaita
        | FrameWindow::Breeze
        | FrameWindow::None => FrameTitleAlign::Center,
    };
}

pub(super) fn default_title_weight(window: FrameWindow) -> u16 {
    return match window {
        FrameWindow::Adwaita | FrameWindow::Klassy => 600,
        FrameWindow::Macos
        | FrameWindow::MacosRings
        | FrameWindow::MacosMuted
        | FrameWindow::MacosTab
        | FrameWindow::Windows
        | FrameWindow::Breeze
        | FrameWindow::Minimal
        | FrameWindow::None => 500,
    };
}

pub(super) fn control_clearances_points(window: FrameWindow) -> (f32, f32) {
    return match window {
        FrameWindow::Macos | FrameWindow::MacosRings | FrameWindow::MacosMuted => (76.0, 14.0),
        FrameWindow::MacosTab => (78.0, 18.0),
        FrameWindow::Adwaita => (16.0, 42.0),
        FrameWindow::Windows => (14.0, 114.0),
        FrameWindow::Breeze => (14.0, 84.0),
        FrameWindow::Klassy => (12.0, 212.0),
        FrameWindow::Minimal => (14.0, 14.0),
        FrameWindow::None => (0.0, 0.0),
    };
}

pub(super) fn minimum_window_width(
    window: FrameWindow,
    align: FrameTitleAlign,
    title_width: Option<f32>,
    scale: f32,
) -> f32 {
    if window == FrameWindow::None {
        return 0.0;
    }

    let (left_pt, right_pt) = control_clearances_points(window);
    let left = left_pt * scale;
    let right = right_pt * scale;

    let Some(title_width) = title_width else {
        return (left + right).ceil();
    };

    let tab_extra = if window == FrameWindow::MacosTab { 28.0 * scale } else { 0.0 };
    let effective_title = title_width + tab_extra;

    let width = match align {
        FrameTitleAlign::Center => 2.0 * left.max(right) + effective_title,
        FrameTitleAlign::Left => left + effective_title + right,
    };
    return width.ceil();
}

pub(super) fn build_svg(
    settings: &ResolvedSettings,
    geometry: &FrameGeometry,
    title_width: Option<f32>,
) -> Result<String> {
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
        if shadow.sigma > 0.0 {
            write!(
                svg,
                r#"<filter id="shadow{index}" filterUnits="userSpaceOnUse" x="0" y="0" width="{width}" height="{height}"><feGaussianBlur stdDeviation="{}"/></filter>"#,
                shadow.sigma
            )?;
        }
    }

    let has_shadow = !settings.shadows.is_empty();
    if has_shadow {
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

    if settings.window == FrameWindow::Klassy && geometry.bar_height > 0.0 {
        if settings.titlebar.is_light() {
            write!(
                svg,
                r##"<linearGradient id="klassy-bar-grad" x1="0" y1="0" x2="0" y2="1"><stop offset="0%" stop-color="#000000" stop-opacity="0"/><stop offset="100%" stop-color="#000000" stop-opacity="0.035"/></linearGradient>"##
            )?;
        } else {
            write!(
                svg,
                r##"<linearGradient id="klassy-bar-grad" x1="0" y1="0" x2="0" y2="1"><stop offset="0%" stop-color="#ffffff" stop-opacity="0.055"/><stop offset="100%" stop-color="#ffffff" stop-opacity="0"/></linearGradient>"##
            )?;
        }
    }

    write!(svg, "</defs>")?;

    if has_shadow {
        write!(svg, r#"<g mask="url(#terminal-cutout)">"#)?;
        for (index, shadow) in settings.shadows.iter().enumerate() {
            let shadow_x = x + shadow.offset_x;
            let shadow_y = y + shadow.offset_y;
            let color = rgb(&shadow.color);
            let opacity = shadow.opacity * shadow.color.opacity();

            if shadow.sigma > 0.0 {
                write!(
                    svg,
                    r#"<rect x="{shadow_x}" y="{shadow_y}" width="{window_width}" height="{window_height}" rx="{radius}" fill="{color}" fill-opacity="{opacity}" filter="url(#shadow{index})"/>"#
                )?;
            } else {
                write!(
                    svg,
                    r#"<rect x="{shadow_x}" y="{shadow_y}" width="{window_width}" height="{window_height}" rx="{radius}" fill="{color}" fill-opacity="{opacity}"/>"#
                )?;
            }
        }

        write!(svg, "</g>")?;
    }

    if let Some((outer_edge, outer_edge_width)) = settings.outer_edge {
        let inset = outer_edge_width / 2.0;
        let stroke_radius = if radius > 0.0 { radius + inset } else { 0.0 };
        write!(
            svg,
            r#"<rect x="{}" y="{}" width="{}" height="{}" rx="{stroke_radius}" fill="none" stroke="{}" stroke-opacity="{}" stroke-width="{outer_edge_width}"/>"#,
            x - inset,
            y - inset,
            window_width + outer_edge_width,
            window_height + outer_edge_width,
            rgb(&outer_edge),
            outer_edge.opacity()
        )?;
    }

    let has_bar = geometry.bar_height > 0.0;
    let has_extension = window_width > geometry.content_width;
    if has_bar || has_extension {
        let titlebar = rgb(&settings.titlebar);
        let titlebar_opacity = settings.titlebar.opacity();

        write!(svg, r#"<g clip-path="url(#card)">"#)?;

        if has_bar {
            write!(
                svg,
                r#"<rect x="{x}" y="{y}" width="{window_width}" height="{}" fill="{titlebar}" fill-opacity="{titlebar_opacity}"/>"#,
                geometry.bar_height
            )?;

            if settings.window == FrameWindow::Klassy {
                write!(
                    svg,
                    r#"<rect x="{x}" y="{y}" width="{window_width}" height="{}" fill="url(#klassy-bar-grad)"/>"#,
                    geometry.bar_height
                )?;
            }
        }

        if has_extension {
            write!(
                svg,
                r#"<rect x="{}" y="{}" width="{}" height="{}" fill="{titlebar}" fill-opacity="{titlebar_opacity}"/>"#,
                x + geometry.content_width,
                y + geometry.bar_height,
                window_width - geometry.content_width,
                geometry.content_height
            )?;
        }

        if has_bar && let Some((divider, divider_width)) = settings.titlebar_divider {
            if divider_width > geometry.bar_height {
                return Err(frame_error(format!(
                    "titlebar_divider width {divider_width} exceeds the {}-pixel title bar",
                    geometry.bar_height
                )));
            }

            write!(
                svg,
                r#"<rect x="{x}" y="{}" width="{window_width}" height="{divider_width}" fill="{}" fill-opacity="{}"/>"#,
                y + geometry.bar_height - divider_width,
                rgb(&divider),
                divider.opacity()
            )?;
        }

        write!(svg, "</g>")?;
    }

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

    if settings.window != FrameWindow::None && has_bar {
        draw_window_chrome(&mut svg, settings, geometry, title_width)?;
        draw_title(&mut svg, settings, geometry, title_width)?;
    }

    write!(svg, "</svg>")?;
    return Ok(svg);
}

fn draw_window_chrome(
    svg: &mut String,
    settings: &ResolvedSettings,
    geometry: &FrameGeometry,
    title_width: Option<f32>,
) -> Result<()> {
    let scale = settings.scale;
    let center_y = geometry.window_y + geometry.bar_height / 2.0;
    let light_bar = settings.titlebar.is_light();

    match settings.window {
        FrameWindow::Macos => {
            draw_macos_traffic_lights(svg, geometry, scale, 6.0)?;
        }
        FrameWindow::MacosRings => {
            let ring = if light_bar {
                Rgba::new(110, 114, 122, 210)
            } else {
                Rgba::new(130, 134, 144, 210)
            };

            let radius = 6.0 * scale;
            let first = 18.0 * scale;
            let spacing = 20.0 * scale;

            for index in 0..3u8 {
                let cx = geometry.window_x + first + spacing * f32::from(index);
                write!(
                    svg,
                    r#"<circle cx="{cx}" cy="{center_y}" r="{radius}" fill="none" stroke="{}" stroke-opacity="{}" stroke-width="{}"/>"#,
                    rgb(&ring),
                    ring.opacity(),
                    1.0 * scale
                )?;
            }
        }
        FrameWindow::MacosMuted => {
            let (fill, stroke) = if light_bar {
                (Rgba::new(0, 0, 0, 56), Rgba::new(0, 0, 0, 36))
            } else {
                (Rgba::new(255, 255, 255, 52), Rgba::new(255, 255, 255, 34))
            };

            let radius = 6.0 * scale;
            let first = 18.0 * scale;
            let spacing = 20.0 * scale;

            for index in 0..3u8 {
                let cx = geometry.window_x + first + spacing * f32::from(index);
                write!(
                    svg,
                    r#"<circle cx="{cx}" cy="{center_y}" r="{radius}" fill="{}" fill-opacity="{}" stroke="{}" stroke-opacity="{}" stroke-width="{}"/>"#,
                    rgb(&fill),
                    fill.opacity(),
                    rgb(&stroke),
                    stroke.opacity(),
                    0.5 * scale
                )?;
            }
        }
        FrameWindow::MacosTab => {
            draw_macos_traffic_lights(svg, geometry, scale, 5.5)?;
            draw_macos_tab_pill(svg, settings, geometry, title_width, light_bar)?;
        }
        FrameWindow::Adwaita => {
            let button_fill =
                if light_bar { Rgba::new(0, 0, 0, 22) } else { Rgba::new(255, 255, 255, 26) };

            let glyph =
                if light_bar { Rgba::new(0, 0, 0, 190) } else { Rgba::new(255, 255, 255, 200) };

            let cx = geometry.window_x + geometry.window_width - 18.0 * scale;
            let button_r = 9.0 * scale;
            let arm = 3.2 * scale;

            write!(
                svg,
                r#"<circle cx="{cx}" cy="{center_y}" r="{button_r}" fill="{}" fill-opacity="{}"/>"#,
                rgb(&button_fill),
                button_fill.opacity()
            )?;
            write!(
                svg,
                r#"<path d="M {},{} L {},{} M {},{} L {},{}" fill="none" stroke="{}" stroke-opacity="{}" stroke-width="{}" stroke-linecap="round"/>"#,
                cx - arm,
                center_y - arm,
                cx + arm,
                center_y + arm,
                cx + arm,
                center_y - arm,
                cx - arm,
                center_y + arm,
                rgb(&glyph),
                glyph.opacity(),
                1.4 * scale
            )?;
        }
        FrameWindow::Windows => {
            let glyph =
                if light_bar { Rgba::new(0, 0, 0, 185) } else { Rgba::new(255, 255, 255, 190) };
            let stroke = rgb(&glyph);
            let opacity = glyph.opacity();
            let stroke_width = 1.1 * scale;
            let right = geometry.window_x + geometry.window_width;
            let min_x = right - 86.0 * scale;
            let half = 4.5 * scale;
            write!(
                svg,
                r#"<line x1="{}" y1="{center_y}" x2="{}" y2="{center_y}" stroke="{stroke}" stroke-opacity="{opacity}" stroke-width="{stroke_width}"/>"#,
                min_x - half,
                min_x + half
            )?;

            let max_x = right - 52.0 * scale;
            let box_size = 8.5 * scale;
            write!(
                svg,
                r#"<rect x="{}" y="{}" width="{box_size}" height="{box_size}" rx="{}" fill="none" stroke="{stroke}" stroke-opacity="{opacity}" stroke-width="{stroke_width}"/>"#,
                max_x - box_size / 2.0,
                center_y - box_size / 2.0,
                1.0 * scale
            )?;

            let close_x = right - 18.0 * scale;
            let arm = 4.25 * scale;
            write!(
                svg,
                r#"<path d="M {},{} L {},{} M {},{} L {},{}" fill="none" stroke="{stroke}" stroke-opacity="{opacity}" stroke-width="{stroke_width}" stroke-linecap="round"/>"#,
                close_x - arm,
                center_y - arm,
                close_x + arm,
                center_y + arm,
                close_x + arm,
                center_y - arm,
                close_x - arm,
                center_y + arm
            )?;
        }
        FrameWindow::Breeze => {
            let glyph =
                if light_bar { Rgba::new(0, 0, 0, 185) } else { Rgba::new(255, 255, 255, 195) };
            let stroke = rgb(&glyph);
            let opacity = glyph.opacity();
            let stroke_width = 1.3 * scale;
            let right = geometry.window_x + geometry.window_width;
            let min_x = right - 64.0 * scale;
            let cw = 3.5 * scale;
            let ch = 1.8 * scale;
            write!(
                svg,
                r#"<path d="M {},{} L {},{} L {},{}" fill="none" stroke="{stroke}" stroke-opacity="{opacity}" stroke-width="{stroke_width}" stroke-linecap="round" stroke-linejoin="round"/>"#,
                min_x - cw,
                center_y - ch,
                min_x,
                center_y + ch,
                min_x + cw,
                center_y - ch
            )?;

            let max_x = right - 40.0 * scale;
            write!(
                svg,
                r#"<path d="M {},{} L {},{} L {},{}" fill="none" stroke="{stroke}" stroke-opacity="{opacity}" stroke-width="{stroke_width}" stroke-linecap="round" stroke-linejoin="round"/>"#,
                max_x - cw,
                center_y + ch,
                max_x,
                center_y - ch,
                max_x + cw,
                center_y + ch
            )?;

            let close_x = right - 16.0 * scale;
            let arm = 3.5 * scale;
            write!(
                svg,
                r#"<path d="M {},{} L {},{} M {},{} L {},{}" fill="none" stroke="{stroke}" stroke-opacity="{opacity}" stroke-width="{stroke_width}" stroke-linecap="round"/>"#,
                close_x - arm,
                center_y - arm,
                close_x + arm,
                center_y + arm,
                close_x + arm,
                center_y - arm,
                close_x - arm,
                center_y + arm
            )?;
        }
        FrameWindow::Klassy => {
            draw_klassy_chrome(svg, geometry, scale, light_bar)?;
        }
        FrameWindow::Minimal | FrameWindow::None => {}
    }

    return Ok(());
}

fn draw_macos_traffic_lights(
    svg: &mut String,
    geometry: &FrameGeometry,
    scale: f32,
    radius_points: f32,
) -> Result<()> {
    let radius = radius_points * scale;
    let spacing = 20.0 * scale;
    let first = 18.0 * scale;
    let center_y = geometry.window_y + geometry.bar_height / 2.0;

    let fills = [
        (Rgba::new(255, 95, 86, 255), Rgba::new(224, 68, 62, 255)),
        (Rgba::new(255, 189, 46, 255), Rgba::new(222, 161, 35, 255)),
        (Rgba::new(39, 201, 63, 255), Rgba::new(26, 171, 41, 255)),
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
            0.5 * scale
        )?;
    }

    return Ok(());
}

fn draw_macos_tab_pill(
    svg: &mut String,
    settings: &ResolvedSettings,
    geometry: &FrameGeometry,
    title_width: Option<f32>,
    light_bar: bool,
) -> Result<()> {
    let scale = settings.scale;
    let (left_pt, right_pt) = control_clearances_points(FrameWindow::MacosTab);
    let left_bound = geometry.window_x + left_pt * scale;
    let right_bound = geometry.window_x + geometry.window_width - right_pt * scale;
    let available = (right_bound - left_bound).max(0.0);

    if available < 24.0 * scale {
        return Ok(());
    }

    let pad_x = 14.0 * scale;
    let min_pill = (96.0 * scale).min(available);
    let pill_width = title_width
        .map_or(min_pill, |width| return (width + pad_x * 2.0).max(min_pill))
        .min(available);

    let margin_y = (4.5 * scale).min(geometry.bar_height * 0.25);
    let pill_height = (geometry.bar_height - margin_y * 2.0).max(1.0);
    let pill_y = geometry.window_y + margin_y;
    let pill_radius = (6.0 * scale).min(pill_height / 2.0);

    let pill_x = match settings.title_align {
        FrameTitleAlign::Center => {
            let centered = geometry.window_x + (geometry.window_width - pill_width) / 2.0;
            centered.clamp(left_bound, right_bound - pill_width)
        }
        FrameTitleAlign::Left => left_bound,
    };

    let (fill, stroke) = if light_bar {
        (Rgba::new(0, 0, 0, 16), Rgba::new(0, 0, 0, 28))
    } else {
        (Rgba::new(255, 255, 255, 22), Rgba::new(255, 255, 255, 34))
    };

    write!(
        svg,
        r#"<rect x="{pill_x}" y="{pill_y}" width="{pill_width}" height="{pill_height}" rx="{pill_radius}" fill="{}" fill-opacity="{}" stroke="{}" stroke-opacity="{}" stroke-width="{}"/>"#,
        rgb(&fill),
        fill.opacity(),
        rgb(&stroke),
        stroke.opacity(),
        1.0 * scale
    )?;

    return Ok(());
}

fn draw_klassy_chrome(
    svg: &mut String,
    geometry: &FrameGeometry,
    scale: f32,
    light_bar: bool,
) -> Result<()> {
    let glyph = if light_bar { Rgba::new(17, 24, 39, 224) } else { Rgba::new(252, 252, 252, 235) };
    let muted_pin =
        if light_bar { Rgba::new(17, 24, 39, 175) } else { Rgba::new(220, 224, 230, 200) };

    let stroke = rgb(&glyph);
    let opacity = glyph.opacity();
    let center_y = geometry.window_y + geometry.bar_height / 2.0;
    let stroke_width = 1.15 * scale;

    // Right buttons (ButtonsOnRight=SFIAX, StyleFluent + BoldIconsFine + FullHeightWidthMargin=14).
    let right = geometry.window_x + geometry.window_width;

    // On All Desktops (S): diagonal 45-degree pushpin pointing bottom-left.
    let pin_x = right - 195.0 * scale;
    let pin_color = rgb(&muted_pin);
    let pin_opacity = muted_pin.opacity();
    write!(
        svg,
        r#"<path d="M {},{} L {},{} L {},{} L {},{} L {},{} L {},{} L {},{} L {},{} Z" fill="{pin_color}" fill-opacity="{pin_opacity}"/>"#,
        pin_x + 1.45 * scale,
        center_y - 4.15 * scale,
        pin_x + 4.15 * scale,
        center_y - 1.45 * scale,
        pin_x + 1.2 * scale,
        center_y + 1.5 * scale,
        pin_x + 2.15 * scale,
        center_y + 2.45 * scale,
        pin_x + 1.45 * scale,
        center_y + 3.15 * scale,
        pin_x - 3.15 * scale,
        center_y - 1.45 * scale,
        pin_x - 2.45 * scale,
        center_y - 2.15 * scale,
        pin_x - 1.5 * scale,
        center_y - 1.2 * scale
    )?;
    write!(
        svg,
        r#"<line x1="{}" y1="{}" x2="{}" y2="{}" stroke="{pin_color}" stroke-opacity="{pin_opacity}" stroke-width="{}" stroke-linecap="round"/>"#,
        pin_x - 0.7 * scale,
        center_y + 0.7 * scale,
        pin_x - 4.0 * scale,
        center_y + 4.0 * scale,
        1.15 * scale
    )?;

    // Keep Above (F): three stacked bars on the left + upward arrow on the right.
    let above_x = right - 151.0 * scale;
    let bar_h = (1.15 * scale).max(1.0);
    let left_x = above_x - 4.8 * scale;
    write!(
        svg,
        r#"<rect x="{left_x}" y="{}" width="{}" height="{bar_h}" fill="{stroke}" fill-opacity="{opacity}"/>"#,
        center_y - 4.1 * scale,
        7.8 * scale
    )?;
    write!(
        svg,
        r#"<rect x="{left_x}" y="{}" width="{}" height="{bar_h}" fill="{stroke}" fill-opacity="{opacity}"/>"#,
        center_y - 0.6 * scale,
        4.4 * scale
    )?;
    write!(
        svg,
        r#"<rect x="{left_x}" y="{}" width="{}" height="{bar_h}" fill="{stroke}" fill-opacity="{opacity}"/>"#,
        center_y + 2.9 * scale,
        4.4 * scale
    )?;

    let arrow_x = above_x + 2.8 * scale;
    write!(
        svg,
        r#"<line x1="{arrow_x}" y1="{}" x2="{arrow_x}" y2="{}" stroke="{stroke}" stroke-opacity="{opacity}" stroke-width="{stroke_width}" stroke-linecap="round"/>"#,
        center_y + 4.0 * scale,
        center_y - 1.6 * scale
    )?;
    write!(
        svg,
        r#"<polygon points="{},{} {},{} {},{}" fill="{stroke}" fill-opacity="{opacity}"/>"#,
        arrow_x,
        center_y - 2.6 * scale,
        arrow_x - 2.3 * scale,
        center_y + 0.2 * scale,
        arrow_x + 2.3 * scale,
        center_y + 0.2 * scale
    )?;

    // Minimize (I): fine horizontal bar.
    let min_x = right - 107.0 * scale;
    let half = 4.1 * scale;
    write!(
        svg,
        r#"<line x1="{}" y1="{center_y}" x2="{}" y2="{center_y}" stroke="{stroke}" stroke-opacity="{opacity}" stroke-width="{stroke_width}"/>"#,
        min_x - half,
        min_x + half
    )?;

    // Maximize (A): fine rounded square.
    let max_x = right - 63.0 * scale;
    let box_size = 8.2 * scale;
    write!(
        svg,
        r#"<rect x="{}" y="{}" width="{box_size}" height="{box_size}" rx="{}" fill="none" stroke="{stroke}" stroke-opacity="{opacity}" stroke-width="{stroke_width}"/>"#,
        max_x - box_size / 2.0,
        center_y - box_size / 2.0,
        1.2 * scale
    )?;

    // Close (X): fine diagonal cross.
    let close_x = right - 19.0 * scale;
    let arm = 4.1 * scale;
    write!(
        svg,
        r#"<path d="M {},{} L {},{} M {},{} L {},{}" fill="none" stroke="{stroke}" stroke-opacity="{opacity}" stroke-width="{stroke_width}" stroke-linecap="round"/>"#,
        close_x - arm,
        center_y - arm,
        close_x + arm,
        center_y + arm,
        close_x + arm,
        center_y - arm,
        close_x - arm,
        center_y + arm
    )?;

    return Ok(());
}

fn draw_title(
    svg: &mut String,
    settings: &ResolvedSettings,
    geometry: &FrameGeometry,
    title_width: Option<f32>,
) -> Result<()> {
    let Some(title) = settings.title_text() else {
        return Ok(());
    };

    let scale = settings.scale;
    let center_y = geometry.window_y + geometry.bar_height / 2.0 + 0.5 * scale;
    let font = &settings.title_font;
    let (left_pt, right_pt) = control_clearances_points(settings.window);

    let (text_x, anchor) = match settings.title_align {
        FrameTitleAlign::Center => {
            if settings.window == FrameWindow::MacosTab {
                let left_bound = geometry.window_x + left_pt * scale;
                let right_bound = geometry.window_x + geometry.window_width - right_pt * scale;
                let available = (right_bound - left_bound).max(0.0);
                let pad_x = 14.0 * scale;
                let min_pill = (96.0 * scale).min(available);
                let pill_width = title_width
                    .map_or(min_pill, |width| return (width + pad_x * 2.0).max(min_pill))
                    .min(available);

                let centered = geometry.window_x + (geometry.window_width - pill_width) / 2.0;
                let pill_x = centered.clamp(left_bound, (right_bound - pill_width).max(left_bound));
                (pill_x + pill_width / 2.0, "middle")
            } else {
                (geometry.window_x + geometry.window_width / 2.0, "middle")
            }
        }
        FrameTitleAlign::Left => {
            let extra = if settings.window == FrameWindow::MacosTab { 14.0 * scale } else { 0.0 };
            (geometry.window_x + left_pt * scale + extra, "start")
        }
    };

    write!(
        svg,
        r#"<text x="{text_x}" y="{center_y}" font-family="{}" font-size="{}" font-weight="{}" fill="{}" fill-opacity="{}" text-anchor="{anchor}" dominant-baseline="central">"#,
        escape_attribute(&font.family),
        font.size_points * scale,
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
