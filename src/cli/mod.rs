//! Command-line entry point for Termtrace.

use clap::{ArgMatches, CommandFactory as _, FromArgMatches as _};
use encore_cli::{
    completion::{Completion, Shell},
    run::{App, BrokenPipePolicy, Context, Failure},
    term::color_enabled,
    version::VersionInfo,
};
use std::{
    io::{self, IsTerminal as _},
    process::ExitCode,
};
use tracing_subscriber::{
    fmt, layer::SubscriberExt, registry as tracing_registry, util::SubscriberInitExt, EnvFilter,
};

mod analysis;
mod artifacts;
mod command;
mod compare;
mod control;
mod dispatch;
mod frame;
mod integrity;
mod mcp;
mod output;
mod owned;
mod parsers;
mod recording;
mod registry;
mod scenario;
mod sdk_server;
mod session_helpers;
mod tmux;
mod tooling;

use command::Cli;
use output::{ResponseMode, ResponseWriter};

fn init_diagnostics(level: tracing::Level) {
    let filter = EnvFilter::default().add_directive(level.into());

    let layer = fmt::layer()
        .with_target(false)
        .with_writer(io::stderr)
        .with_ansi(color_enabled(io::stderr().is_terminal()));

    tracing_registry()
        .with(filter)
        .with(tracing_error::ErrorLayer::default())
        .with(layer)
        .init();
}

// A closed standard output must not end a recording or skip cleanup, so every writer
// handles its own broken pipe.
fn app() -> App<ArgMatches> {
    return App::command(Cli::command())
        .version(
            VersionInfo::new(env!("TERMTRACE_BUILD_VERSION"))
                .commit(env!("TERMTRACE_BUILD_REVISION"))
                .dirty(!env!("TERMTRACE_BUILD_DIRTY_SUFFIX").is_empty()),
        )
        .completion(Completion::Command)
        .completion_shells(&[
            Shell::Bash,
            Shell::Elvish,
            Shell::Fish,
            Shell::PowerShell,
            Shell::Zsh,
        ])
        .broken_pipe(BrokenPipePolicy::Ignore);
}

pub(crate) fn run() -> ExitCode {
    return app().run(handle);
}

fn handle(matches: ArgMatches, _context: &Context) -> Result<(), Failure> {
    let mut cli = Cli::from_arg_matches(&matches)?;

    if let command::Command::Record(arguments) = &mut cli.command
        && let Some((_name, record)) = matches.subcommand()
    {
        recording::args::note_explicit_geometry(arguments, record);
    }

    cli.validate()?;
    let quiet = cli.is_quiet();
    let response_mode = if quiet { ResponseMode::Quiet } else { ResponseMode::Human };
    let mut response = ResponseWriter::new(response_mode);

    if !quiet {
        init_diagnostics(cli.log);
    }

    return dispatch::dispatch(&mut response, cli.command);
}

#[cfg(test)]
mod tests {
    use super::app;
    use encore_cli::testing::Rule;

    #[test]
    fn command_line_follows_the_cli_contract() {
        // `--format` picks among several screen representations; `--json` is the spelling every
        // other command shares and the MCP server passes.
        app().contract().allow(Rule::JsonAndFormat).assert();
    }
}
