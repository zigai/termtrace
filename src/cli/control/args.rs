use crate::cli::{
    analysis::args::ShowFormat,
    parsers::{
        parse_bounded_screen_regex, parse_idle_interval, parse_pace_duration,
        parse_stability_duration, parse_state_hash, parse_time_offset_ns,
        parse_wait_deadline_duration,
    },
};
use clap::{ArgGroup, Args, ValueEnum};
use std::{path::PathBuf, time::Duration};
use termtrace_model::{protocol::control::ScreenMode, terminal::state::CursorStyle};
use termtrace_sdk::defaults;

/// Resolve an optional millisecond flag against its shared default.
pub(in crate::cli) fn millis_or(value: Option<u64>, default: Duration) -> Duration {
    return value.map_or(default, Duration::from_millis);
}

#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("predicate")
        .required(true)
        .multiple(false)
        .args([
            "screen",
            "output",
            "idle",
            "screen_absent",
            "screen_regex",
            "row_contains",
            "region_contains",
            "cursor_at",
            "cursor_visible",
            "cursor_shape",
            "mode",
            "mode_disabled",
            "state_changed",
            "state_unchanged"
        ])
))]
// Require the group so another predicate's conflict cannot waive the idle requirement.
#[command(group(ArgGroup::new("idle_selection").args(["idle"])))]
#[command(group(ArgGroup::new("text_selection").args(["screen", "screen_absent"])))]
#[command(override_usage = "termtrace wait [OPTIONS] <SESSION>")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "Screen, cursor, and incomplete predicates are independent wait flags"
)]
pub(in crate::cli) struct WaitArgs {
    /// Live session name or canonical path.
    #[arg(index = 1)]
    pub(in crate::cli) session: PathBuf,
    /// Exact UTF-8 text required in the latest presented viewport.
    #[arg(long)]
    pub(in crate::cli) screen: Option<String>,
    /// Exact UTF-8 text to find in canonical output history.
    #[arg(long)]
    pub(in crate::cli) output: Option<String>,
    /// Atomically return the exact presented snapshot after it remains unchanged for this
    /// duration, or for the default idle interval when no value is given.
    #[arg(
        long,
        value_parser = parse_idle_interval,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = ""
    )]
    pub(in crate::cli) idle: Option<Duration>,
    /// Exact UTF-8 text required to be absent from the presented viewport.
    #[arg(long)]
    pub(in crate::cli) screen_absent: Option<String>,
    /// Match `--screen` or `--screen-absent` text across soft wraps and application row breaks,
    /// where a row break and its indentation read as one space.
    #[arg(long, requires = "text_selection")]
    pub(in crate::cli) unwrap: bool,
    /// Bounded linear-time regular expression required in the viewport.
    #[arg(long, value_parser = parse_bounded_screen_regex)]
    pub(in crate::cli) screen_regex: Option<String>,
    /// Required row substring as `ROW:TEXT`, with a zero-based row.
    #[arg(long)]
    pub(in crate::cli) row_contains: Option<String>,
    /// Required region substring as `LEFT,TOP,RIGHT,BOTTOM:TEXT` with half-open bounds.
    #[arg(long)]
    pub(in crate::cli) region_contains: Option<String>,
    /// Require the cursor at zero-based `COLUMN,ROW`.
    #[arg(long)]
    pub(in crate::cli) cursor_at: Option<String>,
    /// Require visible (`true`) or hidden (`false`) cursor state.
    #[arg(long)]
    pub(in crate::cli) cursor_visible: Option<bool>,
    /// Require one cursor shape.
    #[arg(long, value_enum)]
    pub(in crate::cli) cursor_shape: Option<CursorShapeArg>,
    /// Require one stable terminal mode to be enabled.
    #[arg(long, value_enum)]
    pub(in crate::cli) mode: Option<ScreenModeArg>,
    /// Require one stable terminal mode to be disabled.
    #[arg(long, value_enum)]
    pub(in crate::cli) mode_disabled: Option<ScreenModeArg>,
    /// Require the presented state to differ from this BLAKE3 hash.
    #[arg(long)]
    pub(in crate::cli) state_changed: Option<String>,
    /// Require the presented state to equal this BLAKE3 hash.
    #[arg(long)]
    pub(in crate::cli) state_unchanged: Option<String>,
    /// Result content reported for the wait: screen text, only the state, or the full frame.
    #[arg(long, value_enum, default_value_t = WaitReport::Text)]
    pub(in crate::cli) report: WaitReport,
    /// Require an unchanged matching presented state for this duration.
    #[arg(
        long,
        value_parser = parse_stability_duration,
        default_value = "0ms",
        conflicts_with = "idle"
    )]
    pub(in crate::cli) stable_for: Duration,
    /// Maximum wait duration; defaults to the shared wait timeout.
    #[arg(long, value_parser = parse_wait_deadline_duration)]
    pub(in crate::cli) timeout: Option<Duration>,
    /// Return typed completed/output-closed/deadline snapshots instead of rejecting them.
    #[arg(long, requires = "idle_selection")]
    pub(in crate::cli) allow_incomplete: bool,
    /// Require the stable interval to complete while the recorder is still live.
    #[arg(long, requires = "idle_selection", conflicts_with = "allow_incomplete")]
    pub(in crate::cli) require_live_stability: bool,
    /// Include the compressed complete semantic state in the response.
    #[arg(long, requires = "idle_selection")]
    pub(in crate::cli) full_state: bool,
    /// Emit stable structured output as JSON.
    #[arg(long)]
    pub(in crate::cli) json: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(in crate::cli) enum ScreenEncoding {
    /// Complete screen text including trailing blank cells and whitespace.
    Exact,
    /// Plain trimmed text lines suitable for human inspection.
    Text,
    /// Compact non-empty row text indexed by row numbers.
    Sparse,
    /// Visual text diff against a prior presented state.
    Diff,
    /// Omit screen text from the response payload.
    None,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(in crate::cli) enum WaitReport {
    /// Trimmed screen text with the state and size.
    Text,
    /// Only the state hash and size.
    State,
    /// Complete frame with capture timestamps and hashes.
    Frame,
}

#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("screen_state_selector")
        .multiple(false)
        .args(["state", "state_hash", "event_seq", "at", "at_marker"])
))]
#[expect(clippy::struct_excessive_bools, reason = "Independent CLI flags")]
pub(in crate::cli) struct ScreenArgs {
    /// Live session name or canonical completed session path.
    pub(in crate::cli) session: PathBuf,
    /// Screen representation included in the compact response.
    #[arg(long, value_enum, default_value_t = ScreenEncoding::Text)]
    pub(in crate::cli) screen: ScreenEncoding,
    /// Prior presented-state hash; returns `unchanged` when it is still current.
    #[arg(long, value_parser = parse_state_hash)]
    pub(in crate::cli) since: Option<String>,
    /// Exact sequential state identifier.
    #[arg(long)]
    pub(in crate::cli) state: Option<u64>,
    /// Exact presented state BLAKE3 hash.
    #[arg(long, value_parser = parse_state_hash)]
    pub(in crate::cli) state_hash: Option<String>,
    /// Sequential canonical event sequence.
    #[arg(long)]
    pub(in crate::cli) event_seq: Option<u64>,
    /// Latest state at or before this session offset.
    #[arg(long, value_parser = parse_time_offset_ns)]
    pub(in crate::cli) at: Option<u64>,
    /// State at the given marker label.
    #[arg(long)]
    pub(in crate::cli) at_marker: Option<String>,
    /// Output representation format.
    #[arg(long, value_enum)]
    pub(in crate::cli) format: Option<ShowFormat>,
    /// Permit an explicitly selected synchronized-output hidden state.
    #[arg(long)]
    pub(in crate::cli) include_hidden: bool,
    /// Explicitly observe an integrity-checked incomplete event prefix offline.
    #[arg(long)]
    pub(in crate::cli) recover_prefix: bool,
    /// Require an unchanged live presented state for this duration.
    #[arg(long, value_parser = parse_stability_duration, default_value = "0ms")]
    pub(in crate::cli) stable_for: Duration,
    /// Maximum live stability wait; defaults to the shared wait timeout.
    #[arg(long, value_parser = parse_wait_deadline_duration)]
    pub(in crate::cli) timeout: Option<Duration>,
    /// Write a concise provenance header to standard error.
    #[arg(long)]
    pub(in crate::cli) metadata: bool,
    /// Emit stable structured output as JSON.
    #[arg(long)]
    pub(in crate::cli) json: bool,
}

#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("send_postcondition")
        .multiple(false)
        .args([
            "until_idle",
            "until_screen",
            "until_screen_absent",
            "until_screen_regex",
            "until_output"
        ])
))]
#[command(group(
    ArgGroup::new("send_screen_postcondition")
        .args(["until_screen", "until_screen_absent", "until_screen_regex"])
))]
pub(in crate::cli) struct SendArgs {
    /// Live session name or canonical path.
    #[arg(index = 1)]
    pub(in crate::cli) session: PathBuf,
    /// Keys, text:, paste:, sleep:, wait:, click:, hover:, scroll:, drag:, activate:, resize:,
    /// signal:, mark:, raw:, or raw-file:.
    #[arg(index = 2, value_name = "INPUT", num_args = 0..)]
    pub(in crate::cli) atoms: Vec<String>,
    /// Read raw bytes or atoms from standard input.
    #[arg(long)]
    pub(in crate::cli) stdin: bool,
    /// UTF-8 text to write directly to the child PTY.
    #[arg(long)]
    pub(in crate::cli) text: Option<String>,
    /// File whose exact bytes are written directly to the child PTY.
    #[arg(long)]
    pub(in crate::cli) file: Option<PathBuf>,
    /// Terminal resize as `WxH` or `COLSxROWS`.
    #[arg(long)]
    pub(in crate::cli) resize: Option<String>,
    /// Signal to deliver to child process (e.g. INT, TERM, HUP).
    #[arg(long)]
    pub(in crate::cli) signal: Option<String>,
    /// Marker label to append to session timeline.
    #[arg(long)]
    pub(in crate::cli) mark: Option<String>,
    /// Wait until the presented screen contains this exact text.
    #[arg(long)]
    pub(in crate::cli) until_screen: Option<String>,
    /// Wait until the presented screen no longer contains this exact text.
    #[arg(long)]
    pub(in crate::cli) until_screen_absent: Option<String>,
    /// Wait until the presented screen matches this bounded regular expression.
    #[arg(long, value_parser = parse_bounded_screen_regex)]
    pub(in crate::cli) until_screen_regex: Option<String>,
    /// Wait until the program's output history contains this exact text.
    #[arg(long)]
    pub(in crate::cli) until_output: Option<String>,
    /// Wait until the resulting presented screen remains unchanged for this duration, or for
    /// the default idle interval when no value is given.
    #[arg(
        long,
        value_parser = parse_idle_interval,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = ""
    )]
    pub(in crate::cli) until_idle: Option<Duration>,
    /// Maximum postcondition wait duration; defaults to the shared wait timeout.
    #[arg(long, value_parser = parse_wait_deadline_duration)]
    pub(in crate::cli) timeout: Option<Duration>,
    /// Require an unchanged screen for this interval after a screen match.
    #[arg(long, value_parser = parse_stability_duration, requires = "send_screen_postcondition")]
    pub(in crate::cli) settle: Option<Duration>,
    /// How long `--until-idle` waits for output or a changed screen before reporting
    /// `unchanged`; defaults to 2s and is never shorter than the idle interval.
    #[arg(long, value_parser = parse_wait_deadline_duration, requires = "until_idle")]
    pub(in crate::cli) reaction_timeout: Option<Duration>,
    /// Delay between atoms; paced text is split by Unicode scalar.
    #[arg(long, value_parser = parse_pace_duration, default_value = "0ms")]
    pub(in crate::cli) pace: Duration,
    /// Human-readable reason retained with the input event.
    #[arg(long)]
    pub(in crate::cli) intent: Option<String>,
    /// Apply input only if the latest presented state has this BLAKE3 hash.
    #[arg(long = "if-state")]
    pub(in crate::cli) if_state: Option<String>,
    /// Caller-owned identifier for idempotent retries.
    #[arg(long)]
    pub(in crate::cli) request_id: Option<uuid::Uuid>,
    /// Include per-atom operation and canonical event identifiers.
    #[arg(long)]
    pub(in crate::cli) verbose: bool,
    /// Screen reported after the send.
    #[arg(long, value_enum, default_value_t = SendScreen::Text)]
    pub(in crate::cli) screen: SendScreen,
    /// Emit stable structured output as JSON.
    #[arg(long)]
    pub(in crate::cli) json: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(in crate::cli) enum SendScreen {
    /// Complete trimmed screen text.
    Text,
    /// Only the resulting state hash.
    State,
    /// Moved row blocks and changed rows since just before the send; the complete screen
    /// when the geometry, the alternate screen, or most rows changed.
    Diff,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(in crate::cli) enum CursorShapeArg {
    /// Vertical bar cursor.
    Bar,
    /// Full cell block cursor.
    Block,
    /// Horizontal underline cursor.
    Underline,
    /// Outlined hollow box cursor.
    HollowBlock,
}

impl From<CursorShapeArg> for CursorStyle {
    fn from(value: CursorShapeArg) -> Self {
        return match value {
            CursorShapeArg::Bar => Self::Bar,
            CursorShapeArg::Block => Self::Block,
            CursorShapeArg::Underline => Self::Underline,
            CursorShapeArg::HollowBlock => Self::HollowBlock,
        };
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(in crate::cli) enum ScreenModeArg {
    /// Terminal alternate screen buffer mode (DEC 1049).
    AlternateScreen,
    /// Bracketed paste mode (DEC 2004).
    BracketedPaste,
    /// Automatic terminal line wraparound mode (DEC 7).
    Wraparound,
    /// Synchronized output atomic batch rendering mode (DEC 2026).
    SynchronizedOutput,
}

impl From<ScreenModeArg> for ScreenMode {
    fn from(value: ScreenModeArg) -> Self {
        return match value {
            ScreenModeArg::AlternateScreen => Self::AlternateScreen,
            ScreenModeArg::BracketedPaste => Self::BracketedPaste,
            ScreenModeArg::Wraparound => Self::Wraparound,
            ScreenModeArg::SynchronizedOutput => Self::SynchronizedOutput,
        };
    }
}

#[derive(Debug, Args)]
pub(in crate::cli) struct SessionArgs {
    /// Live session name or canonical path.
    pub(in crate::cli) session: PathBuf,
}

#[derive(Debug, Args)]
pub(in crate::cli) struct StatusArgs {
    /// Session name or canonical path.
    #[arg(index = 1)]
    pub(in crate::cli) session: Option<PathBuf>,
    /// Wait for durable completion instead of returning live counters.
    #[arg(long)]
    pub(in crate::cli) wait_complete: bool,
    /// Maximum completion wait in milliseconds; defaults to the shared stop timeout.
    #[arg(long)]
    pub(in crate::cli) timeout_ms: Option<u64>,
    /// Run session garbage collection.
    #[arg(long)]
    pub(in crate::cli) gc: bool,
    /// Delete completed sessions older than this many days during gc.
    #[arg(long, default_value_t = defaults::GC_OLDER_THAN_DAYS)]
    pub(in crate::cli) older_than_days: u64,
    /// Retain at least this many completed sessions during gc.
    #[arg(long, default_value_t = defaults::GC_KEEP_LATEST)]
    pub(in crate::cli) keep_latest: u64,
    /// Remove alias name from registry.
    #[arg(long)]
    pub(in crate::cli) rm: Option<String>,
    /// Emit stable structured output as JSON.
    #[arg(long)]
    pub(in crate::cli) json: bool,
}

#[derive(Debug, Args)]
pub(in crate::cli) struct StopArgs {
    /// Live session name or canonical path.
    pub(in crate::cli) session: PathBuf,
    /// Wait for and validate durable completion after stop is acknowledged.
    #[arg(long)]
    pub(in crate::cli) wait: bool,
    /// Maximum completion wait in milliseconds; defaults to the shared stop timeout.
    #[arg(long)]
    pub(in crate::cli) timeout_ms: Option<u64>,
    /// Apply only if the actor's latest presented state has this BLAKE3 hash.
    #[arg(long = "if-state")]
    pub(in crate::cli) expected_presented_state_hash: Option<String>,
    /// Caller-owned identifier for idempotent retries.
    #[arg(long)]
    pub(in crate::cli) request_id: Option<uuid::Uuid>,
    /// Emit stable structured output as JSON.
    #[arg(long)]
    pub(in crate::cli) json: bool,
}
