//! Before/after comparison settings for two native captures.

use crate::artifact::frame::FrameSettings;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Arrangement of the two compared windows.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CompareLayout {
    /// Place the windows beside each other.
    #[default]
    Side,
    /// Place the windows above each other.
    Stack,
    /// Side unless the canvas would exceed `max_width`.
    Auto,
}

/// Crop applied to both capture grids.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CompareCrop {
    /// Keep every recorded row.
    #[default]
    None,
    /// Keep rows that differ in text or style, plus `context` rows on each side.
    Changed,
}

/// Everything that controls one before/after comparison.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CompareSettings {
    /// Window arrangement.
    pub layout: CompareLayout,
    /// Canvas width above which `auto` switches to stacked windows.
    pub max_width: u32,
    /// Shared grid crop.
    pub crop: CompareCrop,
    /// Rows with content kept above and below changed rows.
    pub context: u16,
    /// Collapse empty-row runs longer than this many rows.
    #[serde(default)]
    pub collapse_blank: Option<u16>,
    /// Drop trailing columns that are empty in both recording grids.
    pub trim_columns: bool,
    /// Pad the shorter window with its own terminal background.
    pub match_height: bool,
    /// Title above the first window.
    pub before_title: String,
    /// Title above the second window.
    pub after_title: String,
    /// Empty space between the two window cards in points.
    pub gap_points: f32,
    /// Frame chrome shared by both windows.
    pub frame: FrameSettings,
}

impl Default for CompareSettings {
    fn default() -> Self {
        return Self {
            layout: CompareLayout::Side,
            max_width: 3840,
            crop: CompareCrop::None,
            context: 2,
            collapse_blank: None,
            trim_columns: false,
            match_height: false,
            before_title: "Before".to_owned(),
            after_title: "After".to_owned(),
            gap_points: 24.0,
            frame: FrameSettings::default(),
        };
    }
}
