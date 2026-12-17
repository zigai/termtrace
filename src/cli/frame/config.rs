use miette::{IntoDiagnostic as _, Result, WrapErr as _};
use serde_json::Value;
use std::{
    env, io,
    path::{Path, PathBuf},
};
use termtrace_model::artifact::frame::{FrameCrop, FrameSettings, FrameTitleFont, FrameUserConfig};

pub(in crate::cli) struct ParsedFrameJson {
    pub(in crate::cli) settings: FrameSettings,
    pub(in crate::cli) has_preset: bool,
}

pub(in crate::cli) fn parse_frame_json_arg(raw: &str) -> Result<ParsedFrameJson> {
    let text = if let Some(path) = raw.strip_prefix('@') {
        if path.is_empty() {
            return Err(miette::miette!(
                "frame settings file path after `@` must not be empty"
            ));
        }

        fs_err::read_to_string(path)
            .into_diagnostic()
            .wrap_err_with(|| return format!("read frame settings `{path}`"))?
    } else {
        raw.to_owned()
    };
    return parse_frame_json_str(&text, "frame settings");
}

fn parse_frame_json_str(text: &str, label: &str) -> Result<ParsedFrameJson> {
    let value: Value = serde_json::from_str(text)
        .into_diagnostic()
        .wrap_err_with(|| return format!("invalid {label} JSON"))?;
    let has_preset = value
        .as_object()
        .is_some_and(|object| return object.contains_key("preset"));

    let settings: FrameSettings = serde_json::from_value(value)
        .into_diagnostic()
        .wrap_err_with(|| return format!("invalid {label}"))?;

    return Ok(ParsedFrameJson {
        settings,
        has_preset,
    });
}

pub(in crate::cli) fn user_config_path() -> Option<PathBuf> {
    let root = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| return path.is_absolute())
        .or_else(|| {
            return env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| return path.is_absolute())
                .map(|home| return home.join(".config"));
        })?;
    return Some(root.join("termtrace").join("frame.json"));
}

pub(in crate::cli) fn resolve_user_config_settings(
    no_config: bool,
    user_preset: Option<&str>,
) -> Result<FrameSettings> {
    return resolve_user_config_from_path(user_config_path().as_deref(), no_config, user_preset);
}

pub(in crate::cli) fn resolve_user_config_from_path(
    path: Option<&Path>,
    no_config: bool,
    user_preset: Option<&str>,
) -> Result<FrameSettings> {
    if no_config {
        if user_preset.is_some() {
            return Err(miette::miette!(
                "--user-preset cannot be combined with --no-config"
            ));
        }
        return Ok(FrameSettings::default());
    }

    let Some(path) = path else {
        if let Some(name) = user_preset {
            return Err(miette::miette!(
                "cannot resolve --user-preset `{name}`: neither XDG_CONFIG_HOME nor HOME is set"
            ));
        }
        return Ok(FrameSettings::default());
    };
    let raw = match fs_err::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(name) = user_preset {
                return Err(miette::miette!(
                    "user preset `{name}` not found because {} does not exist",
                    path.display()
                ));
            }
            return Ok(FrameSettings::default());
        }
        Err(error) => {
            return Err(error)
                .into_diagnostic()
                .wrap_err_with(|| return format!("read frame config {}", path.display()));
        }
    };

    let raw_value: Value = serde_json::from_str(&raw)
        .into_diagnostic()
        .wrap_err_with(|| return format!("parse frame config {}", path.display()))?;
    let config: FrameUserConfig = serde_json::from_value(raw_value.clone())
        .into_diagnostic()
        .wrap_err_with(|| return format!("invalid frame config {}", path.display()))?;

    let mut resolved = FrameSettings::default();

    if let Some(defaults) = config.defaults {
        let has_preset = raw_value
            .get("defaults")
            .and_then(Value::as_object)
            .is_some_and(|object| return object.contains_key("preset"));
        merge_frame_settings(&mut resolved, defaults, has_preset);
    }

    if let Some(name) = user_preset {
        let Some(preset) = config.presets.get(name) else {
            let available = config
                .presets
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>();

            if available.is_empty() {
                return Err(miette::miette!(
                    "user preset `{name}` is not defined in {} (no presets configured)",
                    path.display()
                ));
            }
            return Err(miette::miette!(
                "user preset `{name}` is not defined in {} (available: {})",
                path.display(),
                available.join(", ")
            ));
        };

        let has_preset = raw_value
            .get("presets")
            .and_then(Value::as_object)
            .and_then(|presets| return presets.get(name))
            .and_then(Value::as_object)
            .is_some_and(|object| return object.contains_key("preset"));
        merge_frame_settings(&mut resolved, preset.clone(), has_preset);
    }

    return Ok(resolved);
}

pub(in crate::cli) fn merge_frame_settings(
    base: &mut FrameSettings,
    overlay: FrameSettings,
    override_preset: bool,
) {
    if override_preset {
        base.preset = overlay.preset;
    }

    if let Some(window) = overlay.window {
        base.window = Some(window);
    }

    if let Some(title) = overlay.title {
        base.title = Some(title);
    }

    if overlay.auto_title {
        base.auto_title = true;
    }

    if let Some(title_align) = overlay.title_align {
        base.title_align = Some(title_align);
    }

    if let Some(font) = overlay.title_font {
        base.title_font = Some(merge_title_font(base.title_font.take(), font));
    }

    if let Some(color) = overlay.titlebar_color {
        base.titlebar_color = Some(color);
    }

    if let Some(height) = overlay.titlebar_height_points {
        base.titlebar_height_points = Some(height);
    }

    if let Some(divider) = overlay.titlebar_divider {
        base.titlebar_divider = Some(divider);
    }

    if let Some(radius) = overlay.radius_points {
        base.radius_points = Some(radius);
    }

    if let Some(edge) = overlay.edge {
        base.edge = Some(edge);
    }

    if let Some(outer_edge) = overlay.outer_edge {
        base.outer_edge = Some(outer_edge);
    }

    if let Some(shadow) = overlay.shadow {
        base.shadow = Some(shadow);
    }

    if let Some(padding) = overlay.padding_points {
        base.padding_points = Some(padding);
    }

    if let Some(inner_padding) = overlay.inner_padding_points {
        base.inner_padding_points = Some(inner_padding);
    }

    if let Some(background) = overlay.background {
        base.background = Some(background);
    }

    if let Some(canvas) = overlay.canvas {
        base.canvas = Some(canvas);
    }

    if let Some(position) = overlay.position {
        base.position = Some(position);
    }

    if let Some(dpi) = overlay.dpi {
        base.dpi = Some(dpi);
    }

    if let Some(crop) = overlay.crop {
        base.crop = Some(merge_crop(base.crop.take(), crop));
    }

    if overlay.hide_cursor {
        base.hide_cursor = true;
    }

    if let Some(highlight_rows) = overlay.highlight_rows {
        base.highlight_rows = Some(highlight_rows);
    }
}

fn merge_title_font(base: Option<FrameTitleFont>, overlay: FrameTitleFont) -> FrameTitleFont {
    let Some(mut base) = base else {
        return overlay;
    };

    if let Some(family) = overlay.family {
        base.family = Some(family);
    }

    if let Some(size) = overlay.size_points {
        base.size_points = Some(size);
    }

    if let Some(weight) = overlay.weight {
        base.weight = Some(weight);
    }

    if let Some(color) = overlay.color {
        base.color = Some(color);
    }

    return base;
}

fn merge_crop(base: Option<FrameCrop>, overlay: FrameCrop) -> FrameCrop {
    let Some(mut base) = base else {
        return overlay;
    };

    if overlay.trim {
        base.trim = true;
    }

    if overlay.balance {
        base.balance = true;
    }

    if let Some(collapse) = overlay.collapse_blank {
        base.collapse_blank = Some(collapse);
    }

    if let Some(rows) = overlay.rows {
        base.rows = Some(rows);
    }

    return base;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use termtrace_model::artifact::frame::FramePreset;

    #[test]
    fn user_config_merges_defaults_and_named_presets() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("frame.json");
        fs_err::write(
            &path,
            r#"{
                "defaults": {
                    "preset": "klassy",
                    "padding_points": 24,
                    "hide_cursor": true
                },
                "presets": {
                    "docs": {
                        "padding_points": 40,
                        "auto_title": true
                    }
                }
            }"#,
        )
        .expect("write config");

        let from_defaults =
            resolve_user_config_from_path(Some(&path), false, None).expect("defaults");
        assert_eq!(from_defaults.preset, FramePreset::Klassy);
        assert_eq!(from_defaults.padding_points, Some(24.0));
        assert!(from_defaults.hide_cursor);
        assert!(!from_defaults.auto_title);

        let from_preset =
            resolve_user_config_from_path(Some(&path), false, Some("docs")).expect("docs preset");
        assert_eq!(
            from_preset.preset,
            FramePreset::Klassy,
            "named preset without explicit preset key inherits defaults.preset"
        );
        assert_eq!(from_preset.padding_points, Some(40.0));
        assert!(from_preset.hide_cursor);
        assert!(from_preset.auto_title);

        let missing = resolve_user_config_from_path(Some(&path), false, Some("nope"))
            .expect_err("unknown preset must fail");
        assert!(missing.to_string().contains("docs"), "{missing}");
        let disabled = resolve_user_config_from_path(Some(&path), true, None).expect("no-config");
        assert_eq!(disabled.preset, FramePreset::Macos);
        assert!(!disabled.hide_cursor);
    }
}
