use super::*;
use encore_cli::cli::EXIT_OK;

pub(in crate::cli) struct ResponseOutput<'response> {
    response: &'response mut ResponseWriter,
}

impl io::Write for ResponseOutput<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        return match self.response.mode() {
            ResponseMode::Quiet => Ok(buf.len()),
            ResponseMode::Human => {
                let stdout = io::stdout();
                let mut stdout = stdout.lock();
                stdout.write_all(buf)?;
                stdout.flush()?;

                Ok(buf.len())
            }
        };
    }

    fn flush(&mut self) -> io::Result<()> {
        return Ok(());
    }
}

pub(in crate::cli) fn response_output(response: &mut ResponseWriter) -> ResponseOutput<'_> {
    return ResponseOutput { response };
}

pub(in crate::cli) fn write_follow_stdout(
    response: &mut ResponseWriter,
    output: &[u8],
) -> Result<bool> {
    match response.mode() {
        ResponseMode::Quiet => return Ok(true),
        ResponseMode::Human => {}
    }

    let stdout = io::stdout();
    let mut stdout = stdout.lock();

    return match stdout
        .write_all(output)
        .and_then(|()| return stdout.flush())
    {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(error) => Err(error).into_diagnostic(),
    };
}

pub(in crate::cli) fn write_follow_json_line(
    response: &mut ResponseWriter,
    value: &impl serde::Serialize,
) -> Result<bool> {
    if response.mode() == ResponseMode::Quiet {
        return Ok(true);
    }

    let mut encoded = serde_json::to_vec(value).into_diagnostic()?;
    encoded.push(b'\n');

    return write_follow_stdout(response, &encoded);
}

pub(in crate::cli) fn write_json_line(
    response: &mut ResponseWriter,
    value: &impl serde::Serialize,
) -> Result<i32> {
    if response.mode() == ResponseMode::Quiet {
        return Ok(EXIT_OK);
    }

    let mut encoded = serde_json::to_vec(value).into_diagnostic()?;
    encoded.push(b'\n');

    return emit(response, &encoded);
}

pub(in crate::cli) fn write_json_pretty(
    response: &mut ResponseWriter,
    value: &impl serde::Serialize,
) -> Result<i32> {
    if response.mode() == ResponseMode::Quiet {
        return Ok(EXIT_OK);
    }

    let mut encoded = serde_json::to_vec_pretty(value).into_diagnostic()?;
    encoded.push(b'\n');

    return emit(response, &encoded);
}

pub(in crate::cli) fn write_stdout(
    response: &mut ResponseWriter,
    output: impl AsRef<[u8]>,
) -> Result<i32> {
    return emit(response, output.as_ref());
}

fn emit(response: &mut ResponseWriter, output: &[u8]) -> Result<i32> {
    return match response.mode() {
        ResponseMode::Quiet => Ok(EXIT_OK),
        ResponseMode::Human => direct_stdout(output),
    };
}

pub(in crate::cli) fn write_stderr(response: &ResponseWriter, message: &str) {
    if response.mode() == ResponseMode::Human {
        direct_stderr(message);
    }
}
