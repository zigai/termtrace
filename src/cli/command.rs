use crate::cli::{
    analysis::args::{AnalyzeArgs, InspectFacadeArgs, PlaybackArgs, PlaybackWorkerArgs},
    artifacts::args::{
        ArtifactArgs, BundleArgs, BundleProfileArg, ScreenshotArgs, VideoFacadeArgs,
    },
    compare::args::CompareArgs,
    control::args::{ScreenArgs, ScreenEncoding, SendArgs, StatusArgs, StopArgs, WaitArgs},
    frame::args::FrameArgs,
    integrity::args::IntegrityArgs,
    owned::OwnedProcessArgs,
    recording::args::{
        DurabilityModeArg, GeometryProbeArgs, ProvenancePolicyArg, RecordArgs, RecordingArgs,
        RestartArgs,
    },
    registry::args::RegistryArgs,
    scenario::args::TestArgs,
    tmux::TmuxArgs,
    tooling::args::{DoctorArgs, SchemaArgs, VersionArgs},
};
use clap::{Parser, Subcommand};
use encore_cli::run::Failure;
use termtrace_media::helper_protocol;
use termtrace_process::owned;

#[derive(Debug, Parser)]
#[command(
    name = "termtrace",
    about = "Record native terminal pixels and every semantic terminal state",
    disable_help_flag = true
)]
pub(super) struct Cli {
    /// Print help.
    #[arg(long, global = true, action = clap::ArgAction::Help)]
    help: Option<bool>,

    /// Suppress standard output and communicate only via exit codes.
    #[arg(short = 'q', long, global = true)]
    pub(super) quiet: bool,

    /// Diagnostic log level threshold (error, warn, info, debug, trace).
    #[arg(long, global = true, env = "TERMTRACE_LOG", default_value = "warn")]
    pub(super) log: tracing::Level,

    #[command(subcommand)]
    pub(super) command: Command,
}

#[derive(Debug, Subcommand)]
#[expect(clippy::large_enum_variant, reason = "Top-level command dispatch enum")]
pub(super) enum Command {
    /// Record a terminal command (use -d/--detach for a background session).
    Record(RecordArgs),
    /// View the live or historical presented terminal viewport.
    Screen(ScreenArgs),
    /// Send terminal input (keys, text, clicks, resize) and await screen state.
    Send(SendArgs),
    /// Wait for screen text, output bytes, or idle stability.
    Wait(WaitArgs),
    /// Show live session status or list registered sessions (--gc to prune).
    Status(StatusArgs),
    /// Request graceful termination of a running background session.
    Stop(StopArgs),
    /// Atomically stop and restart a background session.
    Restart(RestartArgs),
    /// Inspect session forensics (default: triage last action).
    #[command(subcommand_negates_reqs = true)]
    Analyze(AnalyzeArgs),
    /// Capture a rendered PNG/SVG screenshot of a session.
    Screenshot(ScreenshotArgs),
    /// Draw a window frame around a native terminal capture or session video.
    Frame(FrameArgs),
    /// Compare two native terminal captures or session videos side by side.
    Compare(CompareArgs),
    /// Export a presentation MP4, GIF, or VP9 `WebM` from a completed session.
    Video(VideoFacadeArgs),
    /// Create an evidence bundle (supports --profile debug and --screenshot).
    Bundle(BundleArgs),
    /// Execute strict evidence-native terminal scenario tests.
    Test(TestArgs),
    /// Record managed tmux panes for their full lifetime.
    Tmux(TmuxArgs),
    /// Serve the session workflow as Model Context Protocol tools and resources over stdio.
    Mcp,
    /// Diagnose the installation, dependencies, state, and capabilities.
    Doctor(DoctorArgs),

    /// Generate JSON Schemas for public events, controls, and artifacts.
    #[command(name = "schema", hide = true)]
    Schema(SchemaArgs),
    /// Report build and runtime component versions.
    #[command(hide = true)]
    Version(VersionArgs),
    /// Serve the SDK as JSON-RPC over stdio for clients in other languages.
    #[command(name = "sdk-server", hide = true)]
    SdkServer,

    /// Internal timed event playback used as Ghostty's child process.
    #[command(hide = true, name = helper_protocol::playback::SUBCOMMAND)]
    Playback(PlaybackArgs),
    /// Internal persistent endpoint replay used as Ghostty's child process.
    #[command(hide = true, name = helper_protocol::playback_worker::SUBCOMMAND)]
    PlaybackWorker(PlaybackWorkerArgs),
    /// Supervise one private native process group against parent process identity.
    #[command(hide = true, name = owned::SUBCOMMAND)]
    OwnedProcess(OwnedProcessArgs),
    /// Internal live terminal geometry probe.
    #[command(hide = true, name = helper_protocol::geometry_probe::SUBCOMMAND)]
    GeometryProbe(GeometryProbeArgs),
    /// Internal artifact operations.
    #[command(hide = true)]
    Artifact(ArtifactArgs),
    /// Internal session registry operations.
    #[command(hide = true)]
    Session(RegistryArgs),
    /// Internal integrity operations.
    #[command(hide = true)]
    Integrity(IntegrityArgs),
    /// Internal last-action shortcut.
    #[command(name = "last-action", hide = true)]
    LastAction(InspectFacadeArgs),
}

impl Cli {
    pub(super) fn is_quiet(&self) -> bool {
        return self.quiet;
    }

    pub(super) fn validate(&self) -> Result<(), Failure> {
        match &self.command {
            Command::Record(record_args) => {
                validate_detached_only_args(record_args)?;
                validate_recording_args(&record_args.recording)?;
            }

            Command::Restart(restart_args) => {
                if !restart_args.provenance_environment.is_empty()
                    && !matches!(restart_args.provenance, Some(ProvenancePolicyArg::Custom))
                {
                    return Err(
                        Failure::usage("--provenance-env requires --provenance custom").hint(
                            "specify `--provenance custom` when supplying custom environment rules",
                        ),
                    );
                }

                if (restart_args.durability_max_interval_ms.is_some()
                    || restart_args.durability_max_uncommitted_bytes.is_some())
                    && !matches!(restart_args.durability, Some(DurabilityModeArg::Bounded))
                {
                    return Err(Failure::usage("--durability-max-interval-ms and --durability-max-uncommitted-bytes require --durability bounded").hint("specify `--durability bounded` when supplying durability thresholds"));
                }
            }
            Command::Bundle(bundle_args)
                if bundle_args.screenshot
                    && (bundle_args.profile != BundleProfileArg::Debug || bundle_args.archive) =>
            {
                return Err(Failure::usage(
                    "--screenshot requires --profile debug without --archive",
                ));
            }
            Command::Screen(screen_args)
                if screen_args.screen == ScreenEncoding::Diff && screen_args.since.is_none() =>
            {
                return Err(Failure::usage("--screen diff requires --since STATE_HASH").hint("specify `--since <STATE_HASH>` to compare the latest presented screen against"));
            }

            _ => {}
        }

        return Ok(());
    }
}

fn validate_detached_only_args(record: &RecordArgs) -> Result<(), Failure> {
    if record.detach.is_some() {
        return Ok(());
    }

    let flag = [
        ("--timeout", record.timeout.is_some()),
        ("--startup-timeout-ms", record.startup_timeout_ms.is_some()),
        ("--until-idle", record.until_idle.is_some()),
        ("--until-screen", record.until_screen.is_some()),
        (
            "--until-screen-absent",
            record.until_screen_absent.is_some(),
        ),
        ("--until-screen-regex", record.until_screen_regex.is_some()),
        ("--until-output", record.until_output.is_some()),
    ]
    .into_iter()
    .find_map(|(flag, present)| return present.then_some(flag));
    let Some(flag) = flag else {
        return Ok(());
    };

    return Err(Failure::usage(format!("{flag} requires --detach; a foreground recording runs until its command exits")).hint("bound a foreground recording with `--max-duration <DURATION>` or `--idle-timeout <DURATION>`"));
}

fn validate_recording_args(recording: &RecordingArgs) -> Result<(), Failure> {
    if !recording.provenance_environment.is_empty()
        && !matches!(recording.provenance, ProvenancePolicyArg::Custom)
    {
        return Err(
            Failure::usage("--provenance-env requires --provenance custom")
                .hint("specify `--provenance custom` when supplying custom environment rules"),
        );
    }

    if (recording.durability_max_interval_ms.is_some()
        || recording.durability_max_uncommitted_bytes.is_some())
        && !matches!(recording.durability, DurabilityModeArg::Bounded)
    {
        return Err(Failure::usage("--durability-max-interval-ms and --durability-max-uncommitted-bytes require --durability bounded").hint("specify `--durability bounded` when supplying durability thresholds"));
    }
    return Ok(());
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory as _;

    #[test]
    fn hidden_helpers_preserve_subcommand_and_flag_contracts() {
        let command = Cli::command();

        for (name, mut expected_flags) in [
            (
                "playback",
                vec![
                    "session",
                    "timing-file",
                    "error-file",
                    "geometry-file",
                    "ready-file",
                    "start-delay-ms",
                    "final-hold-ms",
                    "done-file",
                    "from-ns",
                    "to-ns",
                    "endpoint-event-seq",
                    "endpoint-event-byte-offset",
                    "instant",
                ],
            ),
            (
                "playback-worker",
                vec!["session", "socket", "geometry-file", "error-file"],
            ),
            ("geometry-probe", vec!["out"]),
            ("owned-process", vec!["parent-pid", "parent-start-ticks"]),
        ] {
            let helper = command
                .find_subcommand(name)
                .unwrap_or_else(|| panic!("missing helper subcommand {name}"));
            assert!(helper.is_hide_set(), "{name} must stay hidden");
            let mut flags = helper
                .get_arguments()
                .filter(|argument| return !argument.is_global_set())
                .filter_map(clap::Arg::get_long)
                .collect::<Vec<_>>();
            flags.sort_unstable();
            expected_flags.sort_unstable();
            assert_eq!(flags, expected_flags, "{name}");
        }
    }
}
