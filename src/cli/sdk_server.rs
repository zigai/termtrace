//! JSON-RPC server that SDK clients in other languages start as a child process.

use encore_cli::cli::EXIT_OK;
use miette::{IntoDiagnostic as _, Result};
use std::io;

pub(in crate::cli) fn run_sdk_server() -> Result<i32> {
    termtrace_sdk_server::serve(io::stdin().lock(), io::stdout()).into_diagnostic()?;

    return Ok(EXIT_OK);
}
