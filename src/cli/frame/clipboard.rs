use miette::{IntoDiagnostic as _, Result, WrapErr as _};
use std::{
    env,
    io::Write as _,
    process::{Command, Stdio},
    thread,
};

pub(in crate::cli) fn copy_png_to_clipboard(png: &[u8]) -> Result<&'static str> {
    if env::var_os("WAYLAND_DISPLAY").is_some_and(|value| return !value.is_empty()) {
        run_clipboard_command("wl-copy", &["--type", "image/png"], png)?;
        return Ok("wl-copy");
    }

    if env::var_os("DISPLAY").is_some_and(|value| return !value.is_empty()) {
        run_clipboard_command(
            "xclip",
            &["-selection", "clipboard", "-t", "image/png", "-i"],
            png,
        )?;
        return Ok("xclip");
    }
    return Err(miette::miette!(
        "--clipboard requires WAYLAND_DISPLAY (wl-copy) or DISPLAY (xclip) to be set"
    ));
}

fn run_clipboard_command(program: &str, args: &[&str], png: &[u8]) -> Result<()> {
    // Discard stdout/stderr so background clipboard-owning forks (wl-copy, xclip) do not keep
    // parent pipes open and block completion.
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .into_diagnostic()
        .wrap_err_with(|| return format!("spawn `{program}` for --clipboard"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| return miette::miette!("`{program}` stdin unavailable for --clipboard"))?;

    let (write_result, status_result) = thread::scope(|scope| {
        let writer = scope.spawn(move || {
            let result = stdin.write_all(png);
            drop(stdin);
            return result;
        });

        let status = child.wait();
        let written = writer.join();
        return (written, status);
    });

    let status = status_result
        .into_diagnostic()
        .wrap_err_with(|| return format!("wait for `{program}` during --clipboard"))?;

    if !status.success() {
        return Err(miette::miette!(
            "`{program}` exited with {status} during --clipboard"
        ));
    }

    if let Ok(Err(error)) = write_result {
        return Err(error)
            .into_diagnostic()
            .wrap_err_with(|| return format!("write PNG bytes to `{program}`"));
    }
    return Ok(());
}
