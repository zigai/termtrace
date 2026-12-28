use super::*;
use encore_cli::cli::EXIT_OK;

pub(in crate::cli) fn write_progress(response: &ResponseWriter, message: impl Display) {
    if response.mode() == ResponseMode::Quiet {
        return;
    }

    // Progress is advisory, and standard error has no fallback channel to report its own failure.
    let stderr = io::stderr();
    let mut stderr = stderr.lock();
    drop(writeln!(stderr, "{message}"));
}

pub(super) fn direct_stdout(output: &[u8]) -> Result<i32> {
    let stdout = io::stdout();
    let mut stdout = stdout.lock();

    match stdout
        .write_all(output)
        .and_then(|()| return stdout.flush())
    {
        Ok(()) => return Ok(EXIT_OK),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
            return Ok(EXIT_OK);
        }
        Err(error) => return Err(error).into_diagnostic(),
    }
}

pub(super) fn direct_stderr(message: &str) {
    // Standard error is the last-resort diagnostic channel; its own failure has nowhere to go.
    let stderr = io::stderr();
    let mut stderr = stderr.lock();
    drop(writeln!(stderr, "termtrace: {message}"));
}
