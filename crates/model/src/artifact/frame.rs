//! Window frame settings for framed terminal captures.

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{
    de::{self, value::MapAccessDeserializer, MapAccess, Unexpected, Visitor},
    Deserialize, Deserializer, Serialize,
};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fmt, marker::PhantomData};

const SHORTHAND_EXTENSION: &str = "x-termtrace-shorthand";

/// Preset that supplies the default frame chrome, colors, and spacing.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum FramePreset {
    /// macOS window with filled traffic lights.
    Macos,
    /// macOS window with hollow traffic-light rings.
    MacosRings,
    /// macOS window with muted monochrome traffic lights.
    MacosMuted,
    /// macOS window with traffic lights and an active title tab pill.
    MacosTab,
    /// GNOME Libadwaita header bar with a right-side circular close button.
    Adwaita,
    /// Windows 11 Fluent header bar with left title and right window controls.
    Windows,
    /// KDE Breeze title bar with right chevron and close controls.
    Breeze,
    /// KDE Klassy Fluent title bar with bold centered title, right controls, and contrast outline.
    Klassy,
    /// OS-neutral slim header bar with no window buttons.
    Minimal,
    /// Frameless tiling-WM card with a crisp accent border.
    Tiling,
    /// No window chrome or decoration.
    None,
}

/// Window chrome drawn around one capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum FrameWindow {
    /// Title bar with filled macOS traffic lights.
    Macos,
    /// Title bar with hollow traffic-light rings.
    MacosRings,
    /// Title bar with monochrome muted traffic lights.
    MacosMuted,
    /// Title bar with macOS traffic lights and an active title tab pill.
    MacosTab,
    /// GNOME Libadwaita header bar with a right circular close button.
    Adwaita,
    /// Windows 11 Fluent header bar with right minimize, maximize, and close icons.
    Windows,
    /// KDE Breeze header bar with right minimize, maximize, and close icons.
    Breeze,
    /// KDE Klassy Fluent header bar with bold centered title and right controls.
    Klassy,
    /// Slim header bar with no window buttons.
    Minimal,
    /// No title bar and no buttons.
    None,
}

/// Title horizontal alignment inside the title bar.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum FrameTitleAlign {
    /// Center the title across the window width.
    Center,
    /// Align the title to the left after any left-side controls.
    Left,
}

/// Title text font.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FrameTitleFont {
    /// Installed font family; the renderer fails when it is missing.
    #[serde(default)]
    pub family: Option<String>,
    /// Font size in points.
    #[serde(default)]
    pub size_points: Option<f32>,
    /// CSS font weight from 1 through 1000.
    #[serde(default)]
    pub weight: Option<u16>,
    /// `#RRGGBB` or `#RRGGBBAA` text color.
    #[serde(default)]
    pub color: Option<String>,
}

/// Thin highlight drawn inside the window edge.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FrameEdge {
    /// `#RRGGBB` or `#RRGGBBAA` edge color.
    #[serde(default)]
    pub color: Option<String>,
    /// Edge width in pixels; zero disables the edge.
    #[serde(default)]
    pub width_px: Option<f32>,
}

/// One custom shadow layer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FrameShadowLayer {
    /// Gaussian blur radius in points; zero renders a hard offset shadow.
    pub blur_points: f32,
    /// Horizontal offset in points; defaults to zero.
    #[serde(default)]
    pub offset_x_points: f32,
    /// Downward offset in points.
    pub offset_y_points: f32,
    /// Shadow opacity from 0 through 1.
    pub opacity: f32,
    /// `#RRGGBB` or `#RRGGBBAA` shadow color; defaults to `#000000`.
    #[serde(default)]
    pub color: Option<String>,
}

/// Shadow cast by the window.
///
/// Input also accepts the bare strings `"none"`, `"soft"`, and `"strong"`.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum FrameShadow {
    /// No shadow.
    None,
    /// Wide, soft shadow with a tight second layer.
    Soft,
    /// Wider and darker shadow with a tight second layer.
    Strong,
    /// One explicit layer.
    Custom(FrameShadowLayer),
}

/// Two-color linear background gradient.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FrameGradient {
    /// Start `#RRGGBB` or `#RRGGBBAA` color.
    pub top: String,
    /// End `#RRGGBB` or `#RRGGBBAA` color.
    pub bottom: String,
    /// CSS linear-gradient angle in degrees (`180` is top-to-bottom, `90` is left-to-right).
    #[serde(default)]
    pub angle_degrees: Option<f32>,
}

/// Canvas fill around the window.
///
/// Input also accepts the bare string `"transparent"` or a `#RRGGBB`/`#RRGGBBAA` color.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum FrameBackground {
    /// Leave the canvas transparent.
    Transparent,
    /// Solid `#RRGGBB` or `#RRGGBBAA` color.
    Color(String),
    /// Two-color linear gradient.
    Gradient(FrameGradient),
}

/// Canvas aspect ratio in whole units.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FrameAspect {
    /// Aspect width.
    pub width: u16,
    /// Aspect height.
    pub height: u16,
}

/// Canvas sizing rule.
///
/// Input also accepts `"auto"`, a `"W:H"` aspect ratio, or a pixel width as an integer or a
/// decimal string.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum FrameCanvas {
    /// Window plus padding on every side.
    Auto,
    /// Window plus padding, expanded to this aspect ratio.
    Aspect(FrameAspect),
    /// Fixed canvas width in pixels.
    Width(u16),
}

/// Window placement on a canvas larger than the window.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum FramePosition {
    /// Center on both axes.
    Center,
    /// Top-left corner.
    TopLeft,
    /// Top-right corner.
    TopRight,
    /// Bottom-left corner.
    BottomLeft,
    /// Bottom-right corner.
    BottomRight,
}

/// Half-open inclusive-start, exclusive-end row range.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FrameRowRange {
    /// First kept row.
    pub start: u16,
    /// First dropped row.
    pub end: u16,
}

/// Recording grid cropped before framing.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FrameCrop {
    /// Drop empty rows and columns at all four edges.
    #[serde(default)]
    pub trim: bool,
    /// Crop the larger empty margin on each axis to the smaller one.
    #[serde(default)]
    pub balance: bool,
    /// Keep at most this many rows from a run of empty rows.
    #[serde(default)]
    pub collapse_blank: Option<u16>,
    /// Restrict the frame to this recorded row range.
    #[serde(default)]
    pub rows: Option<FrameRowRange>,
}

/// Capture renderer used when framing a session.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum FrameRenderer {
    /// Capture real Ghostty pixels on a headless display.
    #[default]
    Native,
    /// Render deterministically from the recorded semantic grid without Ghostty.
    Semantic,
}

/// Reusable user defaults and named presets loaded from `frame.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FrameUserConfig {
    /// Base frame settings applied before named presets and explicit overrides.
    #[serde(default)]
    pub defaults: Option<FrameSettings>,
    /// Named user presets selectable by name.
    #[serde(default)]
    pub presets: BTreeMap<String, FrameSettings>,
}

/// Everything that controls one framed capture.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FrameSettings {
    /// Preset applied before every explicit setting.
    #[serde(default)]
    pub preset: FramePreset,
    /// Window chrome, overriding the preset's chrome.
    #[serde(default)]
    pub window: Option<FrameWindow>,
    /// Title text; omitted draws no title unless `auto_title` is set.
    #[serde(default)]
    pub title: Option<String>,
    /// Populate the title from the session's recorded OSC window title when `title` is omitted.
    #[serde(default)]
    pub auto_title: bool,
    /// Title horizontal alignment inside the title bar.
    #[serde(default)]
    pub title_align: Option<FrameTitleAlign>,
    /// Title font, overriding the preset's font.
    #[serde(default)]
    pub title_font: Option<FrameTitleFont>,
    /// Title bar fill; omitted samples the capture background.
    #[serde(default)]
    pub titlebar_color: Option<String>,
    /// Title bar height in points, overriding the window style's default.
    #[serde(default)]
    pub titlebar_height_points: Option<f32>,
    /// Horizontal divider line between the title bar and terminal content.
    #[serde(default)]
    pub titlebar_divider: Option<FrameEdge>,
    /// Window corner radius in points.
    #[serde(default)]
    pub radius_points: Option<f32>,
    /// Inside edge highlight.
    #[serde(default)]
    pub edge: Option<FrameEdge>,
    /// Outer hairline border around the window perimeter.
    #[serde(default)]
    pub outer_edge: Option<FrameEdge>,
    /// Shadow under the window.
    #[serde(default)]
    #[schemars(schema_with = "shadow_input")]
    pub shadow: Option<FrameShadow>,
    /// Extra terminal-background padding added around the capture before framing, in points.
    #[serde(default)]
    pub inner_padding_points: Option<f32>,
    /// Empty canvas margin in points.
    #[serde(default)]
    pub padding_points: Option<f32>,
    /// Canvas fill.
    #[serde(default)]
    #[schemars(schema_with = "background_input")]
    pub background: Option<FrameBackground>,
    /// Canvas sizing rule.
    #[serde(default)]
    #[schemars(schema_with = "canvas_input")]
    pub canvas: Option<FrameCanvas>,
    /// Window placement on a fixed canvas.
    #[serde(default)]
    pub position: Option<FramePosition>,
    /// Capture DPI used to turn points into pixels.
    #[serde(default)]
    pub dpi: Option<u32>,
    /// Hide or mask the terminal cursor using canonical cursor geometry.
    #[serde(default)]
    pub hide_cursor: bool,
    /// Dim recorded rows outside this half-open range; requires a session grid.
    #[serde(default)]
    pub highlight_rows: Option<FrameRowRange>,
    /// Recording grid crop.
    #[serde(default)]
    pub crop: Option<FrameCrop>,
}

impl Default for FramePreset {
    fn default() -> Self {
        return Self::Macos;
    }
}

// Input schemas list the shorthand forms the `Deserialize` impls accept, marked so generators
// for clients that only send the tagged forms can drop them.
fn with_shorthand<T: JsonSchema>(generator: &mut SchemaGenerator, shorthand: Vec<Value>) -> Schema {
    if !generator.contract().is_deserialize() {
        return generator.subschema_for::<Option<T>>();
    }

    let mut branches = shorthand
        .into_iter()
        .map(|mut branch| {
            if let Value::Object(fields) = &mut branch {
                fields.insert(SHORTHAND_EXTENSION.to_owned(), Value::Bool(true));
            }

            return branch;
        })
        .collect::<Vec<_>>();
    branches.push(generator.subschema_for::<T>().to_value());
    branches.push(json!({ "type": "null" }));

    return json_schema!({ "anyOf": branches });
}

fn shadow_input(generator: &mut SchemaGenerator) -> Schema {
    return with_shorthand::<FrameShadow>(
        generator,
        vec![json!({ "enum": ["none", "soft", "strong"] })],
    );
}

fn background_input(generator: &mut SchemaGenerator) -> Schema {
    return with_shorthand::<FrameBackground>(
        generator,
        vec![
            json!({ "const": "transparent" }),
            json!({ "type": "string", "pattern": "^#" }),
        ],
    );
}

fn canvas_input(generator: &mut SchemaGenerator) -> Schema {
    return with_shorthand::<FrameCanvas>(
        generator,
        vec![
            json!({ "const": "auto" }),
            json!({ "type": "string", "pattern": "^[0-9]+(:[0-9]+)?$" }),
            json!({ "type": "integer", "minimum": 0, "maximum": u16::MAX }),
        ],
    );
}

#[derive(Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
enum TaggedShadow {
    None,
    Soft,
    Strong,
    Custom(FrameShadowLayer),
}

#[derive(Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
enum TaggedBackground {
    Transparent,
    Color(String),
    Gradient(FrameGradient),
}

#[derive(Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
enum TaggedCanvas {
    Auto,
    Aspect(FrameAspect),
    Width(u16),
}

trait Shorthand: Sized {
    type Tagged: for<'de> Deserialize<'de> + Into<Self>;

    const EXPECTING: &'static str;

    fn parse(text: &str) -> Result<Self, String>;

    fn width(_value: u64) -> Option<Result<Self, String>> {
        return None;
    }
}

struct ShorthandVisitor<T>(PhantomData<T>);

impl<'de, T: Shorthand> Visitor<'de> for ShorthandVisitor<T> {
    type Value = T;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        return formatter.write_str(T::EXPECTING);
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<T, E> {
        return T::parse(v).map_err(E::custom);
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<T, E> {
        return T::width(v).map_or_else(
            || return Err(E::invalid_type(Unexpected::Unsigned(v), &self)),
            |parsed| return parsed.map_err(E::custom),
        );
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<T, E> {
        return match u64::try_from(v) {
            Ok(value) => self.visit_u64(value),
            Err(_negative) => Err(E::invalid_type(Unexpected::Signed(v), &self)),
        };
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
        return T::Tagged::deserialize(MapAccessDeserializer::new(map)).map(Into::into);
    }
}

fn deserialize_shorthand<'de, D: Deserializer<'de>, T: Shorthand>(
    deserializer: D,
) -> Result<T, D::Error> {
    return deserializer.deserialize_any(ShorthandVisitor(PhantomData));
}

impl From<TaggedShadow> for FrameShadow {
    fn from(tagged: TaggedShadow) -> Self {
        return match tagged {
            TaggedShadow::None => Self::None,
            TaggedShadow::Soft => Self::Soft,
            TaggedShadow::Strong => Self::Strong,
            TaggedShadow::Custom(layer) => Self::Custom(layer),
        };
    }
}

impl Shorthand for FrameShadow {
    type Tagged = TaggedShadow;

    const EXPECTING: &'static str =
        r#""none", "soft", "strong", or a {"kind": ...} frame shadow object"#;

    fn parse(text: &str) -> Result<Self, String> {
        return match text {
            "none" => Ok(Self::None),
            "soft" => Ok(Self::Soft),
            "strong" => Ok(Self::Strong),
            _ => Err(format!(
                r#"frame shadow must be "none", "soft", "strong", or a {{"kind": "custom", "value": {{...}}}} object, got `{text}`"#
            )),
        };
    }
}

impl<'de> Deserialize<'de> for FrameShadow {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        return deserialize_shorthand(deserializer);
    }
}

impl From<TaggedBackground> for FrameBackground {
    fn from(tagged: TaggedBackground) -> Self {
        return match tagged {
            TaggedBackground::Transparent => Self::Transparent,
            TaggedBackground::Color(color) => Self::Color(color),
            TaggedBackground::Gradient(gradient) => Self::Gradient(gradient),
        };
    }
}

impl Shorthand for FrameBackground {
    type Tagged = TaggedBackground;

    const EXPECTING: &'static str = r##""transparent", a "#RRGGBB" or "#RRGGBBAA" color, or a {"kind": ...} frame background object"##;

    fn parse(text: &str) -> Result<Self, String> {
        if text == "transparent" {
            return Ok(Self::Transparent);
        }

        if text.starts_with('#') {
            return Ok(Self::Color(text.to_owned()));
        }
        return Err(format!(
            r##"frame background must be "transparent", "#RRGGBB", "#RRGGBBAA", or a {{"kind": ...}} object, got `{text}`"##
        ));
    }
}

impl<'de> Deserialize<'de> for FrameBackground {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        return deserialize_shorthand(deserializer);
    }
}

impl From<TaggedCanvas> for FrameCanvas {
    fn from(tagged: TaggedCanvas) -> Self {
        return match tagged {
            TaggedCanvas::Auto => Self::Auto,
            TaggedCanvas::Aspect(aspect) => Self::Aspect(aspect),
            TaggedCanvas::Width(width) => Self::Width(width),
        };
    }
}

fn canvas_width(value: u64) -> Result<FrameCanvas, String> {
    return u16::try_from(value)
        .map(FrameCanvas::Width)
        .map_err(|_overflow| {
            return format!(
                "frame canvas width must be at most {}, got {value}",
                u16::MAX
            );
        });
}

fn aspect_side(text: &str, side: &str, shorthand: &str) -> Result<u16, String> {
    return match text.parse::<u16>() {
        Ok(value) if value > 0 => Ok(value),
        _ => Err(format!(
            "frame canvas aspect {side} must be a positive integer up to {}, got `{shorthand}`",
            u16::MAX
        )),
    };
}

impl Shorthand for FrameCanvas {
    type Tagged = TaggedCanvas;

    const EXPECTING: &'static str =
        r#""auto", a "W:H" aspect ratio, a pixel width, or a {"kind": ...} frame canvas object"#;

    fn parse(text: &str) -> Result<Self, String> {
        if text == "auto" {
            return Ok(Self::Auto);
        }

        if let Some((width, height)) = text.split_once(':') {
            return Ok(Self::Aspect(FrameAspect {
                width: aspect_side(width, "width", text)?,
                height: aspect_side(height, "height", text)?,
            }));
        }

        if let Ok(width) = text.parse::<u64>() {
            return canvas_width(width);
        }
        return Err(format!(
            r#"frame canvas must be "auto", a "W:H" aspect ratio such as "16:9", a pixel width, or a {{"kind": ...}} object, got `{text}`"#
        ));
    }

    fn width(value: u64) -> Option<Result<Self, String>> {
        return Some(canvas_width(value));
    }
}

impl<'de> Deserialize<'de> for FrameCanvas {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        return deserialize_shorthand(deserializer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn round_trip<T: Serialize + for<'de> Deserialize<'de> + PartialEq + fmt::Debug>(
        value: &T,
        canonical: &Value,
    ) {
        assert_eq!(&serde_json::to_value(value).unwrap(), canonical);
        assert_eq!(
            &serde_json::from_value::<T>(canonical.clone()).unwrap(),
            value
        );
    }

    fn rejection<T: for<'de> Deserialize<'de> + fmt::Debug>(input: Value) -> String {
        return serde_json::from_value::<T>(input).unwrap_err().to_string();
    }

    #[test]
    fn canonical_tagged_objects_round_trip() {
        round_trip(&FrameShadow::None, &json!({"kind": "none"}));
        round_trip(&FrameShadow::Soft, &json!({"kind": "soft"}));
        round_trip(&FrameShadow::Strong, &json!({"kind": "strong"}));
        round_trip(
            &FrameShadow::Custom(FrameShadowLayer {
                blur_points: 12.0,
                offset_x_points: 2.0,
                offset_y_points: 4.0,
                opacity: 0.5,
                color: Some("#112233".to_owned()),
            }),
            &json!({
                "kind": "custom",
                "value": {
                    "blur_points": 12.0,
                    "offset_x_points": 2.0,
                    "offset_y_points": 4.0,
                    "opacity": 0.5,
                    "color": "#112233",
                },
            }),
        );

        assert_eq!(
            serde_json::from_value::<FrameShadow>(json!({
                "kind": "custom",
                "value": {"blur_points": 12.0, "offset_y_points": 4.0, "opacity": 0.5},
            }))
            .unwrap(),
            FrameShadow::Custom(FrameShadowLayer {
                blur_points: 12.0,
                offset_x_points: 0.0,
                offset_y_points: 4.0,
                opacity: 0.5,
                color: None,
            })
        );

        round_trip(
            &FrameBackground::Transparent,
            &json!({"kind": "transparent"}),
        );

        round_trip(
            &FrameBackground::Color("#161b22".to_owned()),
            &json!({"kind": "color", "value": "#161b22"}),
        );

        round_trip(
            &FrameBackground::Gradient(FrameGradient {
                top: "#000000".to_owned(),
                bottom: "#ffffff".to_owned(),
                angle_degrees: Some(135.0),
            }),
            &json!({
                "kind": "gradient",
                "value": {"top": "#000000", "bottom": "#ffffff", "angle_degrees": 135.0}
            }),
        );

        assert_eq!(
            serde_json::from_value::<FrameBackground>(json!({
                "kind": "gradient",
                "value": {"top": "#000000", "bottom": "#ffffff"},
            }))
            .unwrap(),
            FrameBackground::Gradient(FrameGradient {
                top: "#000000".to_owned(),
                bottom: "#ffffff".to_owned(),
                angle_degrees: None,
            })
        );

        round_trip(&FrameCanvas::Auto, &json!({"kind": "auto"}));
        round_trip(
            &FrameCanvas::Aspect(FrameAspect {
                width: 16,
                height: 9,
            }),
            &json!({"kind": "aspect", "value": {"width": 16, "height": 9}}),
        );

        round_trip(
            &FrameCanvas::Width(1600),
            &json!({"kind": "width", "value": 1600}),
        );
    }

    #[test]
    fn shorthands_deserialize_to_their_variants() {
        let shadow = |input: Value| return serde_json::from_value::<FrameShadow>(input).unwrap();

        assert_eq!(shadow(json!("none")), FrameShadow::None);
        assert_eq!(shadow(json!("soft")), FrameShadow::Soft);
        assert_eq!(shadow(json!("strong")), FrameShadow::Strong);

        let background =
            |input: Value| return serde_json::from_value::<FrameBackground>(input).unwrap();

        assert_eq!(
            background(json!("transparent")),
            FrameBackground::Transparent
        );
        assert_eq!(
            background(json!("#161b22")),
            FrameBackground::Color("#161b22".to_owned())
        );
        assert_eq!(
            background(json!("#161b22cc")),
            FrameBackground::Color("#161b22cc".to_owned())
        );

        let canvas = |input: Value| return serde_json::from_value::<FrameCanvas>(input).unwrap();

        assert_eq!(canvas(json!("auto")), FrameCanvas::Auto);
        assert_eq!(
            canvas(json!("16:9")),
            FrameCanvas::Aspect(FrameAspect {
                width: 16,
                height: 9,
            })
        );
        assert_eq!(canvas(json!(1600)), FrameCanvas::Width(1600));
        assert_eq!(canvas(json!("1600")), FrameCanvas::Width(1600));
    }

    #[test]
    fn shorthands_inside_settings_deserialize() {
        let settings = serde_json::from_value::<FrameSettings>(json!({
            "shadow": "soft",
            "background": "#161b22",
            "canvas": "16:9",
        }))
        .unwrap();
        assert_eq!(settings.shadow, Some(FrameShadow::Soft));
        assert_eq!(
            settings.background,
            Some(FrameBackground::Color("#161b22".to_owned()))
        );
        assert_eq!(
            settings.canvas,
            Some(FrameCanvas::Aspect(FrameAspect {
                width: 16,
                height: 9,
            }))
        );
    }

    #[test]
    fn invalid_shorthands_name_the_accepted_forms() {
        let error = rejection::<FrameBackground>(json!("red"));
        assert!(error.contains(r#""transparent""#), "{error}");
        assert!(error.contains("#RRGGBB"), "{error}");
        assert!(error.contains("`red`"), "{error}");

        let error = rejection::<FrameShadow>(json!("heavy"));
        assert!(error.contains(r#""soft""#), "{error}");
        assert!(error.contains("`heavy`"), "{error}");

        let error = rejection::<FrameCanvas>(json!("0:9"));
        assert!(error.contains("aspect width"), "{error}");
        assert!(error.contains("`0:9`"), "{error}");

        let error = rejection::<FrameCanvas>(json!("16:9:1"));
        assert!(error.contains("aspect height"), "{error}");
        assert!(error.contains("`16:9:1`"), "{error}");

        let error = rejection::<FrameCanvas>(json!("wide"));
        assert!(error.contains(r#""W:H""#), "{error}");

        let error = rejection::<FrameCanvas>(json!(70_000));
        assert!(error.contains("at most 65535"), "{error}");

        let error = rejection::<FrameCanvas>(json!(-5));
        assert!(error.contains("pixel width"), "{error}");

        let error = rejection::<FrameBackground>(json!(1600));
        assert!(error.contains("#RRGGBB"), "{error}");
    }

    #[test]
    fn unknown_tagged_kinds_are_rejected() {
        let error = rejection::<FrameCanvas>(json!({"kind": "bogus"}));
        assert!(error.contains("bogus"), "{error}");

        let error = rejection::<FrameBackground>(json!({"kind": "bogus"}));
        assert!(error.contains("bogus"), "{error}");

        let error = rejection::<FrameShadow>(json!({"kind": "bogus"}));
        assert!(error.contains("bogus"), "{error}");
    }
}
