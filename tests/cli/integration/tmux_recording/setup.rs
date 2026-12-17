use super::*;
use termtrace_tmux::{
    artifact::{TmuxRecordingCoverage, TmuxSocket},
    client::TmuxClient,
    scope::TmuxScopePolicy,
    setup::{GhosttyProfileMode, PaneRetention, PreparedTmuxSetup},
};

#[test]
fn watchdog_keeps_tmux_format_expressions_in_executable_paths() {
    let temporary = TempDir::new().expect("temporary directory");
    let server = PrivateTmux::unmanaged(&temporary, "/bin/sh");
    let root = temporary.path().join("case");
    fs_err::create_dir(&root).expect("case directory");
    let executable = root.join("literal-#{pid}-");
    fs_err::write(
        &executable,
        b"#!/bin/sh\nprintf '%s\\000' \"$TERMTRACE_TMUX_BINARY\" \"$@\" > \"$0.result\"\n",
    )
    .expect("write capture executable");

    fs_err::set_permissions(&executable, Permissions::from_mode(0o700))
        .expect("executable permissions");

    let setup = PreparedTmuxSetup {
        termtrace: executable.clone(),
        tmux: executable,
        output_root: root.clone(),
        profile_mode: GhosttyProfileMode::Off,
        ghostty_config: None,
        coverage: TmuxRecordingCoverage::Warn,
        aggregate_manifest: None,
        cell_width: 8,
        cell_height: 16,
        term: String::new(),
        scope: TmuxScopePolicy::all(),
        retention: PaneRetention::default(),
    };

    let client = TmuxClient::new(
        server.binary.clone(),
        TmuxSocket::Path(server.socket_path()),
    );

    client
        .run_shell_background(&setup.watchdog_command())
        .expect("consume watchdog command");
    let mut expected = setup.tmux.as_os_str().as_bytes().to_vec();
    expected.extend_from_slice(b"\0tmux\0watchdog\0-q\0");

    let result = root.join("literal-#{pid}-.result");
    let deadline = Instant::now() + Duration::from_secs(5);

    while fs_err::read(&result).ok().as_ref() != Some(&expected) {
        assert!(Instant::now() < deadline, "literal executable did not run");

        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn tmux_commands_reject_tmux_older_than_3_7() {
    let temporary = TempDir::new().expect("temporary directory");
    let tmux = temporary.path().join("tmux");
    fs_err::write(&tmux, b"#!/bin/sh\nprintf 'tmux 3.6a\\n'\n").expect("write old tmux");
    fs_err::set_permissions(&tmux, Permissions::from_mode(0o700)).expect("executable permissions");

    termtrace_in(temporary.path())
        .args(["tmux", "status", "--json", "--tmux"])
        .arg(&tmux)
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "tmux 3.6a is too old; Termtrace needs tmux 3.7 or newer",
        ));
}
