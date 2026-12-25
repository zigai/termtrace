//! One-shot PTY recording with byte-exact event persistence.

mod actor;
/// Live-session control protocol helpers and screen predicates.
pub mod control;
mod degraded;
mod environment;
mod inbox;
mod input;
mod lifecycle;
mod model;
mod outer_resize;
mod presentation;
mod process;
mod queries;
mod raw_terminal;
mod reply_fence;
mod runtime;
mod support;
mod termination;
mod terminfo;

pub use crate::analysis::profile::ResolvedGhosttyProfile;
pub use control::control_socket_name;
pub use environment::EffectiveEnvironment;
pub use lifecycle::{record, record_with_output, record_with_resize_authority};
pub use model::{RecordOptions, RecordOutcome};
pub use outer_resize::ResizeAuthority;
pub use reply_fence::OUTER_REPLY_TIMEOUT;
pub use support::{
    inherited_geometry, parse_environment_spec, read_environment_spec, resolve_ghostty_profile,
    resolve_visual_profile, resolved_terminal_colors, restore_ghostty_profile,
    verify_profile_fonts, NativeProfileResolution,
};
