use clap::{builder::PossibleValuesParser, Args};
use encore_cli::doctor::DoctorArgs as ReportArgs;
use std::path::PathBuf;
use termtrace_model::protocol::capability::CAPABILITY_IDS;

#[derive(Debug, Args)]
pub(in crate::cli) struct VersionArgs {
    /// Emit stable structured component/build metadata.
    #[arg(long)]
    pub(in crate::cli) json: bool,
}

#[derive(Debug, Args)]
pub(in crate::cli) struct DoctorArgs {
    #[command(flatten)]
    pub(in crate::cli) report: ReportArgs<true>,
    /// Comma-separated capabilities that must be ready; any other result fails the run.
    #[arg(
        long,
        value_name = "ID,...",
        value_delimiter = ',',
        value_parser = PossibleValuesParser::new(CAPABILITY_IDS)
    )]
    pub(in crate::cli) require: Vec<String>,
}

#[derive(Debug, Args)]
pub(in crate::cli) struct SchemaArgs {
    /// existing files with generated schema names are replaced.
    #[arg(long)]
    pub(in crate::cli) out: PathBuf,
}
