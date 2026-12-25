//! recording basics CLI integration tests.

use crate::support::*;

#[test]
fn record_mirrors_output_persists_events_and_propagates_exit_code() {
    let temporary = TempDir::new().expect("temporary directory");
    let session = temporary.path().join("session");
    let mut command = Command::cargo_bin("termtrace").expect("binary should build");
    command
        .args(["record", "--out"])
        .arg(&session)
        .args(["--viewport", "800x600"])
        .args(["--", "/bin/sh", "-c", "printf recorded; exit 7"])
        .assert()
        .code(7)
        .stdout("recorded")
        .stderr(predicate::str::contains("recording:"));

    let event_log = session.join("events.jsonl");
    assert!(event_log.is_file(), "event log should be persisted");

    let recording = EventLog::read(event_log).expect("valid event log");
    assert!(matches!(
        recording.events.last().map(|record| return &record.event),
        Some(Event::Exit { code: Some(7), .. })
    ));

    let manifest = read_manifest(&session).expect("session manifest");
    assert_eq!(manifest.geometry_provenance.source, GeometrySource::Manual);
    assert_eq!(
        manifest.geometry_provenance.capture_target,
        Some(CaptureTarget::new(800, 600))
    );
}

#[test]
fn record_in_a_supervised_terminal_leaves_queries_to_that_terminal() {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};

    let temporary = TempDir::new().expect("temporary directory");
    let pty = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 720,
            pixel_height: 432,
        })
        .expect("outer terminal PTY");

    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_termtrace"));
    command.args(["record", "--outer-resize-socket", "unused", "--out"]);
    command.arg(temporary.path().join("session"));
    command.args([
        "--",
        "/usr/bin/python3",
        "-c",
        "import os,tty; tty.setraw(0); os.write(1,b'\\x1b[c'); r=b''\nwhile not r.endswith(b'c'): r+=os.read(0,64)\nos.write(1,b'GOT:'+r.hex().encode()+b':END')",
    ]);
    let mut child = pty.slave.spawn_command(command).expect("spawn recorder");
    drop(pty.slave);

    let mut reader = pty.master.try_clone_reader().expect("clone PTY reader");
    let mut writer = pty.master.take_writer().expect("take PTY writer");
    let mut output = Vec::new();
    let mut buffer = [0_u8; 256];

    let mut answered = false;

    while let Ok(length @ 1..) = reader.read(&mut buffer) {
        output.extend_from_slice(&buffer[..length]);

        if !answered && output.windows(3).any(|bytes| return bytes == b"\x1b[c") {
            writer
                .write_all(b"\x1b[?62;22;52c")
                .expect("answer the device attributes query");

            answered = true;
        }
    }

    assert!(child.wait().expect("wait for recorder").success());

    let output = String::from_utf8_lossy(&output);
    assert!(
        output.contains("GOT:1b5b3f36323b32323b353263:END"),
        "the command must receive only the outer terminal's reply: {output:?}"
    );
}

#[test]
fn record_keeps_probe_replies_in_query_order() {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};

    let temporary = TempDir::new().expect("temporary directory");
    let pty = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 720,
            pixel_height: 432,
        })
        .expect("outer terminal PTY");

    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_termtrace"));
    command.args(["record", "--out"]);
    command.arg(temporary.path().join("session"));
    command.args([
        "--",
        "/usr/bin/python3",
        "-c",
        "import os,tty; tty.setraw(0); os.write(1,b'\\x1b_25a1;r;cp=e000;upm=1000;AAAA\\x1b\\\\\\x1b_Gi=1,a=T,f=24,s=1,v=1;AAAA\\x1b\\\\\\x1b[c'); r=b''\nwhile not r.endswith(b'c'): r+=os.read(0,64)\nos.write(1,b'GOT:'+r.hex().encode()+b':END')",
    ]);
    let mut child = pty.slave.spawn_command(command).expect("spawn recorder");
    drop(pty.slave);

    let mut reader = pty.master.try_clone_reader().expect("clone PTY reader");
    let mut writer = pty.master.take_writer().expect("take PTY writer");
    let mut output = Vec::new();
    let mut buffer = [0_u8; 256];

    let mut answered = false;

    while let Ok(length @ 1..) = reader.read(&mut buffer) {
        output.extend_from_slice(&buffer[..length]);

        // The glyph and graphics replies, a keystroke, then the recorder's own query's reply.
        if !answered && output.windows(3).any(|bytes| return bytes == b"\x1b[c") {
            writer
                .write_all(b"\x1b_25a1;r;cp=e000;status=0\x1b\\\x1b_Gi=1;OK\x1b\\k\x1b[?62;52c")
                .expect("answer the queries");

            answered = true;
        }
    }

    assert!(child.wait().expect("wait for recorder").success());

    let output = String::from_utf8_lossy(&output);
    // The outer terminal's two replies, the keystroke, then the VT's device attributes.
    let expected = concat!(
        "GOT:",
        "1b5f323561313b723b63703d653030303b7374617475733d301b5c1b5f47693d313b4f4b1b5c6b",
        "1b5b3f36323b323263:END",
    );

    assert!(
        output.contains(expected),
        "replies must follow query order: {output:?}"
    );
}

#[test]
fn durability_thresholds_are_only_accepted_in_bounded_mode() {
    let temporary = TempDir::new().expect("temporary directory");

    for (mode, threshold, value) in [
        ("strict", "--durability-max-interval-ms", "1"),
        ("throughput", "--durability-max-uncommitted-bytes", "1024"),
    ] {
        let session = temporary.path().join(format!("{mode}-rejected"));
        let mut command = Command::cargo_bin("termtrace").expect("binary should build");
        command
            .args(["record", "--no-input", "--out"])
            .arg(&session)
            .args(["--durability", mode, threshold, value, "--", "/bin/true"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("require --durability bounded"));
        assert!(
            !session.exists(),
            "invalid durability options created evidence"
        );
    }

    let session = temporary.path().join("bounded-defaults");
    let mut bounded = Command::cargo_bin("termtrace").expect("binary should build");
    bounded
        .args(["record", "--no-input", "--out"])
        .arg(&session)
        .args(["--durability", "bounded", "--", "/bin/true"])
        .assert()
        .success();

    let manifest = read_manifest(&session).expect("bounded manifest");
    assert_eq!(manifest.durability_policy.maximum_interval_ms, Some(50));
    assert_eq!(
        manifest.durability_policy.maximum_uncommitted_bytes,
        Some(65_536)
    );
}

#[test]
fn output_budget_exhaustion_returns_failure_after_fast_child_exit() {
    let temporary = TempDir::new().expect("temporary directory");
    let session = temporary.path().join("budget");
    Command::cargo_bin("termtrace")
        .expect("binary should build")
        .args([
            "record",
            "--no-input",
            "--output-byte-budget",
            "4095",
            "--out",
        ])
        .arg(&session)
        .args([
            "--",
            "/usr/bin/python3",
            "-c",
            "import os; os.write(1, b'x' * 4096)",
        ])
        .assert()
        .failure();

    let completion: serde_json::Value =
        serde_json::from_slice(&fs_err::read(session.join("completion.json")).expect("completion"))
            .expect("completion JSON");

    assert_eq!(completion["resource_limit"]["kind"], "output_bytes");
    assert_eq!(completion["resource_limit"]["limit"], 4095);
    assert!(completion["resource_limit"]["observed"]
        .as_u64()
        .is_some_and(|observed| return observed >= 4096));
}

#[test]
fn max_duration_ends_a_never_exiting_foreground_recording() {
    let temporary = TempDir::new().expect("temporary directory");
    let session = temporary.path().join("bounded");
    let pid_file = temporary.path().join("member.pid");
    let started = Instant::now();

    Command::cargo_bin("termtrace")
        .expect("binary should build")
        .args(["record", "--no-input", "--max-duration", "500ms", "--out"])
        .arg(&session)
        .args([
            "--",
            "/bin/sh",
            "-c",
            "trap '' TERM; sleep 60 & echo $! > \"$1\"; printf 'Ready\\n'; wait",
            "sh",
        ])
        .arg(&pid_file)
        .timeout(Duration::from_secs(20))
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "recording stopped at its maximum duration limit of 500ms",
        ));

    assert!(
        started.elapsed() < Duration::from_secs(10),
        "recording outlived its limit: {:?}",
        started.elapsed()
    );

    let member = fs_err::read_to_string(&pid_file).expect("group member pid");
    let stat = fs::read_to_string(format!("/proc/{}/stat", member.trim()));
    assert!(
        stat.as_deref()
            .map_or(true, |stat| return stat.contains(") Z ")),
        "process group member survived: {stat:?}"
    );

    let completion: serde_json::Value =
        serde_json::from_slice(&fs_err::read(session.join("completion.json")).expect("completion"))
            .expect("completion JSON");

    assert_eq!(completion["resource_limit"]["kind"], "max_duration");
    assert_eq!(completion["resource_limit"]["limit"], 500);

    Command::cargo_bin("termtrace")
        .expect("binary should build")
        .arg("screen")
        .arg(&session)
        .assert()
        .success()
        .stdout(predicate::str::contains("Ready"));
}

#[test]
fn foreground_record_rejects_detached_wait_options() {
    let temporary = TempDir::new().expect("temporary directory");

    for options in [
        &["--timeout", "1s"][..],
        &["--until-screen", "Ready"],
        &["--startup-timeout-ms", "100"],
    ] {
        let session = temporary.path().join("rejected");
        Command::cargo_bin("termtrace")
            .expect("binary should build")
            .args(["record", "--no-input"])
            .args(options)
            .arg("--out")
            .arg(&session)
            .args(["--", "/bin/sleep", "60"])
            .timeout(Duration::from_secs(20))
            .assert()
            .code(2)
            .stderr(predicate::str::contains(format!(
                "{} requires --detach",
                options[0]
            )))
            .stderr(predicate::str::contains("--max-duration"));
        assert!(!session.exists(), "{options:?} created evidence");
    }
}

#[test]
fn semantic_record_without_ghostty_has_stable_nonwarning_stderr() {
    let temporary = TempDir::new().expect("temporary directory");
    let session = temporary.path().join("semantic-only-session");
    let mut command = Command::cargo_bin("termtrace").expect("binary should build");
    let recorded = command
        .env("PATH", "")
        .args(["record", "--no-input", "--out"])
        .arg(&session)
        .args(["--", "/bin/sh", "-c", "printf SEMANTIC_ONLY"])
        .assert()
        .success();

    let stderr = String::from_utf8_lossy(&recorded.get_output().stderr);
    assert!(
        stderr.contains("recording:"),
        "missing success diagnostic: {stderr}"
    );
    assert!(!stderr.contains("WARN"), "unexpected warning: {stderr}");
    assert!(
        !stderr.contains("Ghostty is unavailable"),
        "unexpected optional-host warning: {stderr}"
    );
    assert!(
        !stderr.lines().any(has_rfc3339_log_prefix),
        "unexpected timestamped log line: {stderr}"
    );

    let log = EventLog::read(session.join("events.jsonl")).expect("event log");

    assert_eq!(log.header.colors.source, "libghostty_builtin");
}

#[test]
fn semantic_visual_profile_needs_no_native_tools_and_keeps_semantic_pixels() {
    let temporary = TempDir::new().expect("temporary directory");
    let script =
        "printf 'BUNDLED \\033[1mbold\\033[0m \\033[3mitalic\\033[0m \\346\\274\\242e\\314\\201'";

    let record_and_shoot = |name: &str, profile: Option<&str>| {
        let session = temporary.path().join(name);
        let mut record = Command::cargo_bin("termtrace").expect("binary should build");
        record
            .env("PATH", "")
            .args(["record", "--no-input", "--cols", "40", "--rows", "4"]);

        if let Some(profile) = profile {
            record.args(["--visual-profile", profile]);
        }

        record
            .arg("--out")
            .arg(&session)
            .args(["--", "/bin/sh", "-c", script])
            .assert()
            .success();

        let shot = temporary.path().join(format!("{name}-shot"));
        Command::cargo_bin("termtrace")
            .expect("binary should build")
            .env("PATH", "")
            .arg("screenshot")
            .arg(&session)
            .arg("--out")
            .arg(&shot)
            .assert()
            .success();

        return (
            read_manifest(&session).expect("session manifest"),
            fs::read(shot.join("screen.png")).expect("semantic screenshot"),
        );
    };
    let (legacy, legacy_png) = record_and_shoot("legacy", None);
    let (profiled, profiled_png) = record_and_shoot(
        "profiled",
        Some(r#"{"version":1,"semantic":{"preset":"bundled-v1"}}"#),
    );

    assert_eq!(legacy.version, 12);
    assert!(legacy.visual_profile.is_none());
    assert_eq!(profiled.version, 13);
    assert_eq!(
        profiled.visual_profile,
        Some(
            VisualProfile::semantic_bundled()
                .record()
                .expect("valid profile")
        )
    );
    assert!(profiled.ghostty_visual.is_none());
    assert_eq!(legacy_png, profiled_png);
}

#[test]
fn custom_provenance_policy_hashes_without_retaining_values() {
    let temporary = TempDir::new().expect("temporary directory");
    let session = temporary.path().join("custom-provenance");
    let mut command = Command::cargo_bin("termtrace").expect("binary should build");
    command
        .args([
            "record",
            "--no-input",
            "--provenance",
            "custom",
            "--provenance-env",
            "TERM=hash",
            "--provenance-env",
            "PRIVATE_TOKEN=not-captured",
            "--out",
        ])
        .arg(&session)
        .args(["--", "/bin/true"])
        .assert()
        .success();

    let manifest = read_manifest(&session).expect("session manifest");
    assert_eq!(
        manifest.execution_provenance.policy.kind,
        ProvenancePolicyKind::Custom
    );

    let terminal = manifest
        .execution_provenance
        .environment
        .get("TERM")
        .expect("TERM inventory");
    assert_eq!(terminal.capture, ProvenanceCapture::Hash);
    assert!(terminal.value.is_none());
    assert_eq!(
        terminal.value_hash.as_deref(),
        Some(blake3::hash(b"xterm-ghostty").to_hex().as_str())
    );

    let private = manifest
        .execution_provenance
        .environment
        .get("PRIVATE_TOKEN")
        .expect("private inventory");
    assert_eq!(private.capture, ProvenanceCapture::NotCaptured);
    assert_eq!(
        private.sensitivity,
        ProvenanceSensitivity::PotentiallySensitive
    );
    assert!(private.value.is_none() && private.value_hash.is_none());
}

#[test]
fn record_inherits_and_persists_effective_working_directory() {
    let temporary = TempDir::new().expect("temporary directory");
    let workspace = temporary.path().join("workspace");
    fs_err::create_dir_all(&workspace).expect("workspace directory");

    let inherited_session = temporary.path().join("inherited-session");
    let mut inherited = Command::cargo_bin("termtrace").expect("binary should build");
    inherited
        .current_dir(&workspace)
        .args(["record", "--no-input", "--out"])
        .arg(&inherited_session)
        .args(["--", "/bin/pwd"])
        .assert()
        .success()
        .stdout(predicate::str::contains(workspace.display().to_string()));

    let inherited_manifest = read_manifest(&inherited_session).expect("inherited manifest");
    assert_eq!(
        inherited_manifest
            .working_directory
            .expect("effective working directory")
            .as_bytes(),
        workspace.as_os_str().as_bytes()
    );

    let override_directory = temporary.path().join("override");
    fs_err::create_dir_all(&override_directory).expect("override directory");

    let override_session = temporary.path().join("override-session");
    let mut overridden = Command::cargo_bin("termtrace").expect("binary should build");
    overridden
        .current_dir(temporary.path())
        .args(["record", "--no-input", "--cwd", "override", "--out"])
        .arg(&override_session)
        .args(["--", "/bin/pwd"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            override_directory.display().to_string(),
        ));

    let override_manifest = read_manifest(&override_session).expect("override manifest");
    assert_eq!(
        override_manifest
            .working_directory
            .expect("overridden working directory")
            .as_bytes(),
        override_directory.as_os_str().as_bytes()
    );
}

fn has_rfc3339_log_prefix(line: &str) -> bool {
    let bytes = line.as_bytes();
    let Some(prefix) = bytes.get(..19) else {
        return false;
    };

    return prefix.iter().enumerate().all(|(index, byte)| match index {
        4 | 7 => return *byte == b'-',
        10 => return *byte == b'T',
        13 | 16 => return *byte == b':',
        _ => return byte.is_ascii_digit(),
    });
}
