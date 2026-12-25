//! Task-oriented public CLI workflow tests.

use crate::support::*;
use termtrace_engine::{analysis::last_action, registry::SessionRegistry};
use termtrace_evidence::event_log::EventLog;

#[test]
fn start_act_and_screen_form_one_state_safe_workflow() {
    let temporary = TempDir::new().expect("temporary directory");
    let state = temporary.path().join("state");
    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    let output = start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record",
            "-d",
            "--json",
            "--until-screen",
            "READY",
            "--timeout",
            "5s",
            "workflow",
            "--",
            "/bin/sh",
            "-c",
            "trap 'exit 0' TERM; stty -icanon; printf READY; dd bs=1 count=4 of=/dev/null 2>/dev/null; printf PONG; while :; do sleep 0.1; done",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let started: serde_json::Value =
        serde_json::from_slice(&output).expect("start response should be JSON");

    assert_eq!(started["postcondition"]["matched"], true);
    assert_eq!(started["postcondition"]["kind"], "screen");

    let request_id = "019fddda-17c8-7000-87da-8785e71ab5c8";
    let mut act = Command::cargo_bin("termtrace").expect("binary should build");
    let output = act
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "send",
            "--json",
            "workflow",
            "text:PING",
            "--request-id",
            request_id,
            "--until-screen",
            "PONG",
            "--timeout",
            "5s",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let action: serde_json::Value =
        serde_json::from_slice(&output).expect("action response should be JSON");
    assert_eq!(action["request_id"], request_id);
    assert_eq!(action["input"]["effect"]["kind"], "applied");
    assert_eq!(action["input"]["atoms"], 1);
    assert_eq!(action["input"]["bytes"], 4);
    assert_eq!(action["postcondition"]["matched"], true);
    assert_eq!(action["postcondition"]["outcome"], "matched_unsettled");
    assert_eq!(
        action["observation"]["state"].as_str().map(str::len),
        Some(64)
    );
    assert!(action["screen"].is_string());

    let mut retry = Command::cargo_bin("termtrace").expect("binary should build");
    let retry_output = retry
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "send",
            "--json",
            "workflow",
            "text:PING",
            "--request-id",
            request_id,
            "--until-screen",
            "PONG",
            "--timeout",
            "5s",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let retried_action: serde_json::Value =
        serde_json::from_slice(&retry_output).expect("retried action response should be JSON");
    assert_eq!(retried_action, action);
    assert_eq!(action["ended"], false);

    let mut unmet = Command::cargo_bin("termtrace").expect("binary should build");
    let output = unmet
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "send",
            "--json",
            "workflow",
            "text:X",
            "--until-screen",
            "NEVER_APPEARS",
            "--timeout",
            "20ms",
        ])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();

    let unmet: serde_json::Value =
        serde_json::from_slice(&output).expect("failed postcondition response should be JSON");

    assert_eq!(unmet["input"]["effect"]["kind"], "applied");
    assert_eq!(unmet["input"]["atoms"], 1);
    assert_eq!(unmet["input"]["bytes"], 1);
    assert_eq!(unmet["postcondition"]["matched"], false);
    assert_eq!(unmet["postcondition"]["outcome"], "deadline");
    assert_eq!(unmet["code"], "postcondition_failed");
    assert_eq!(
        unmet["observation"]["state"].as_str().map(str::len),
        Some(64)
    );
    assert!(unmet["request_id"].as_str().is_some());
    assert!(unmet["screen"].is_string());
    assert_eq!(unmet["ended"], false);

    let mut explicit_wait = Command::cargo_bin("termtrace").expect("binary should build");
    explicit_wait
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "wait",
            "--json",
            "workflow",
            "--screen",
            "PONG",
            "--timeout",
            "1s",
        ])
        .assert()
        .success();

    let mut screen = Command::cargo_bin("termtrace").expect("binary should build");
    let output = screen
        .env("TERMTRACE_STATE_DIR", &state)
        .args(["screen", "--json", "workflow", "--screen", "sparse"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let observed: serde_json::Value =
        serde_json::from_slice(&output).expect("screen response should be JSON");

    assert_eq!(observed["screen"]["encoding"], "rows");
    assert_eq!(observed["lifecycle"], "live");
    assert!(observed["screen"]["rows"]
        .as_array()
        .is_some_and(|rows| return !rows.is_empty()));

    let state_hash = observed["state"].as_str().expect("presented state hash");
    let mut unchanged = Command::cargo_bin("termtrace").expect("binary should build");
    unchanged
        .env("TERMTRACE_STATE_DIR", &state)
        .args(["screen", "--json", "workflow", "--since", state_hash])
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""unchanged": true"#));

    let mut show = Command::cargo_bin("termtrace").expect("binary should build");
    show.env("TERMTRACE_STATE_DIR", &state)
        .args(["screen", "workflow", "--format", "json-compact"])
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""source_kind":"live_session""#));

    let mut send = Command::cargo_bin("termtrace").expect("binary should build");
    let sent = send
        .env("TERMTRACE_STATE_DIR", &state)
        .args(["send", "workflow", "--json", "--text", "Y"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let sent: serde_json::Value = serde_json::from_slice(&sent).expect("send JSON");

    assert_eq!(sent["input"]["bytes"], 1);
    assert_eq!(sent["input"]["effect"]["kind"], "applied");

    let mut wait = Command::cargo_bin("termtrace").expect("binary should build");
    wait.env("TERMTRACE_STATE_DIR", &state)
        .args([
            "wait",
            "--json",
            "workflow",
            "--screen",
            "Y",
            "--stable-for",
            "20ms",
            "--timeout",
            "2s",
        ])
        .assert()
        .success();

    let mut changed = Command::cargo_bin("termtrace").expect("binary should build");
    changed
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "screen", "--json", "workflow", "--screen", "diff", "--since", state_hash,
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""encoding": "diff_rows""#));

    let mut wait_idle = Command::cargo_bin("termtrace").expect("binary should build");
    wait_idle
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "wait",
            "--json",
            "workflow",
            "--idle=10ms",
            "--timeout",
            "1s",
        ])
        .assert()
        .success();

    let mut stop = Command::cargo_bin("termtrace").expect("binary should build");
    stop.env("TERMTRACE_STATE_DIR", &state)
        .args(["stop", "workflow", "--wait"])
        .assert()
        .success();

    let mut completed_screen = Command::cargo_bin("termtrace").expect("binary should build");
    completed_screen
        .env("TERMTRACE_STATE_DIR", &state)
        .args(["screen", "--json", "workflow"])
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""lifecycle": "completed""#))
        .stdout(predicate::str::contains(r#""ended": true"#));
}

#[test]
fn child_completed_wait_returns_the_output_drained_frame() {
    let temporary = TempDir::new().expect("temporary directory");
    let state = temporary.path().join("state");
    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record",
            "-d",
            "--json",
            "drained-frame",
            "--",
            "/bin/sh",
            "-c",
            "sleep 3.5; dd if=/dev/zero bs=16384 count=8 2>/dev/null | tr '\\0' X; printf TAIL_SENTINEL",
        ])
        .assert()
        .success();

    let mut wait = Command::cargo_bin("termtrace").expect("binary should build");
    let result = wait
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "wait",
            "--json",
            "drained-frame",
            "--screen",
            "NEVER_APPEARS",
            "--timeout",
            "15s",
        ])
        .assert()
        .code(1)
        .get_output()
        .clone();

    let output = &result.stdout;
    let waited: serde_json::Value = serde_json::from_slice(output).unwrap_or_else(|error| {
        panic!(
            "child-completed wait response: {error}; stderr: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    });

    assert_eq!(waited["outcome"], "child_completed");
    assert!(
        String::from_utf8_lossy(output).contains("TAIL_SENTINEL"),
        "terminating wait frame omitted queued PTY output: {waited}"
    );

    let mut completed = Command::cargo_bin("termtrace").expect("binary should build");
    let output = completed
        .env("TERMTRACE_STATE_DIR", &state)
        .args(["screen", "--json", "drained-frame"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let completed: serde_json::Value =
        serde_json::from_slice(&output).expect("completed screen response");
    assert_eq!(waited["state"], completed["state"]);
    assert!(
        String::from_utf8_lossy(&output).contains("TAIL_SENTINEL"),
        "completed frame omitted sentinel: {completed}"
    );

    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record",
            "-d",
            "--json",
            "--until-screen",
            "READY",
            "drained-action",
            "--",
            "/usr/bin/python3",
            "-c",
            "import os,sys,tty; tty.setraw(0); os.write(1,b'READY'); os.read(0,1); sys.stdout.buffer.write(b'Y'*131072+b'ACTION_TAIL'); sys.stdout.buffer.flush()",
        ])
        .assert()
        .success();

    let mut action = Command::cargo_bin("termtrace").expect("binary should build");
    let output = action
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "send",
            "--json",
            "--verbose",
            "drained-action",
            "text:Z",
            "--until-screen",
            "NEVER_APPEARS",
            "--timeout",
            "5s",
        ])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();

    let action: serde_json::Value =
        serde_json::from_slice(&output).expect("child-completed action response");

    assert_eq!(action["postcondition"]["outcome"], "child_completed");
    assert!(
        String::from_utf8_lossy(&output).contains("ACTION_TAIL"),
        "terminating action frame omitted queued PTY output: {action}"
    );
}

#[test]
fn act_excludes_concurrent_mutations_until_its_postcondition_finishes() {
    let temporary = TempDir::new().expect("temporary directory");
    let session = temporary.path().join("atomic-action");
    let binary = env!("CARGO_BIN_EXE_termtrace");
    let child = StdCommand::new(binary)
        .args(["record", "--no-input", "--out"])
        .arg(&session)
        .args([
            "--",
            "/usr/bin/python3",
            "-c",
            "import os,tty; tty.setraw(0); os.write(1,b'READY'); a=os.read(0,1); os.write(1,b'FIRST:'+a.hex().encode()); b=os.read(0,1); os.write(1,b'SECOND:'+b.hex().encode())",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atomic action fixture");

    wait_for_control(&session);
    wait_for_output(&session, b"READY", Duration::from_secs(5)).expect("fixture ready");

    let action = StdCommand::new(binary)
        .args(["send", "--json"])
        .arg(&session)
        .args([
            "raw:A",
            "--until-screen",
            "NEVER_APPEARS",
            "--timeout",
            "5s",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn actor-ordered action");

    wait_for_output(&session, b"FIRST:41", Duration::from_secs(5))
        .expect("first action input reached fixture");

    let observed = StdCommand::new(binary)
        .args(["screen", "--json"])
        .arg(&session)
        .output()
        .expect("observe pending action");

    let mut interleaved = Command::cargo_bin("termtrace").expect("binary should build");
    let rejected = interleaved
        .args(["send", "--json"])
        .arg(&session)
        .arg("raw:B")
        .assert()
        .failure()
        .get_output()
        .stdout
        .clone();

    let rejected: serde_json::Value =
        serde_json::from_slice(&rejected).expect("concurrent rejection JSON");

    assert_eq!(rejected["code"], "action_busy");
    assert_eq!(rejected["input"]["effect"]["kind"], "not_applied");
    assert_eq!(rejected["input"]["retry"], "new_request");

    let action_output = action.wait_with_output().expect("atomic action response");
    assert_eq!(action_output.status.code(), Some(1));

    let action: serde_json::Value =
        serde_json::from_slice(&action_output.stdout).expect("atomic action JSON");

    assert_eq!(action["input"]["effect"]["kind"], "applied");
    assert_eq!(action["input"]["atoms"], 1);
    assert_eq!(action["input"]["bytes"], 1);
    assert_eq!(action["postcondition"]["matched"], false);
    assert_eq!(action["postcondition"]["outcome"], "deadline");
    assert_eq!(action["ended"], false);
    assert!(observed.status.success(), "{observed:?}");
    assert!(action["screen"]
        .as_str()
        .is_some_and(|text| return text.contains("FIRST:41")));
    assert!(action["observation"]["state"].as_str().is_some());
    assert!(action["screen"].is_string());

    let mut after = Command::cargo_bin("termtrace").expect("binary should build");
    after
        .args(["send", "--json"])
        .arg(&session)
        .arg("raw:B")
        .assert()
        .success();

    let child_output = child.wait_with_output().expect("atomic action fixture");
    assert!(
        child_output.status.success(),
        "atomic action fixture failed: {child_output:?}"
    );

    wait_for_output(&session, b"SECOND:42", Duration::from_secs(5))
        .expect("post-action input reached fixture");
}

#[test]
fn debug_and_handoff_facades_cover_the_last_canonical_action() {
    let temporary = TempDir::new().expect("temporary directory");
    let session = temporary.path().join("facade-session");
    let mut record = Command::cargo_bin("termtrace").expect("binary should build");
    record
        .args(["record", "--out"])
        .arg(&session)
        .args([
            "--",
            "/bin/sh",
            "-c",
            "IFS= read -r line; printf '\\033[2J\\033[Hresult:%s' \"$line\"",
        ])
        .write_stdin("hello\n")
        .assert()
        .success();

    let mut inspect = Command::cargo_bin("termtrace").expect("binary should build");
    let inspection_bytes = inspect
        .args(["last-action", "--json"])
        .arg(&session)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let inspection: serde_json::Value =
        serde_json::from_slice(&inspection_bytes).expect("last-action inspection JSON");

    assert_eq!(inspection["format"], "termtrace-last-action");
    assert!(inspection["rows_changed"]
        .as_array()
        .is_some_and(|rows| return !rows.is_empty()));
    assert!(
        inspection["output_generated"]["byte_count"]
            .as_u64()
            .unwrap_or_default()
            > 0
    );
    assert!(inspection["presentation_eligible"]
        .as_bool()
        .unwrap_or(false));
    assert!(inspection["warnings"].as_array().is_some());

    let mut diagnose = Command::cargo_bin("termtrace").expect("binary should build");
    let diagnostics_bytes = diagnose
        .args(["analyze", "diagnose", "--last-action", "--json"])
        .arg(&session)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let diagnostics: serde_json::Value =
        serde_json::from_slice(&diagnostics_bytes).expect("last-action diagnostics JSON");

    assert_eq!(diagnostics["format"], "termtrace-last-action-diagnostics");
    assert_eq!(
        diagnostics["action"]["operation_ids"],
        inspection["action"]["operation_ids"]
    );
    assert!(diagnostics["findings"].as_array().is_some());

    let screenshot = temporary.path().join("screenshot");
    let mut screenshot_command = Command::cargo_bin("termtrace").expect("binary should build");
    screenshot_command
        .arg("screenshot")
        .arg(&session)
        .args(["-o"])
        .arg(&screenshot)
        .assert()
        .success();
    assert!(fs_err::read(screenshot.join("screen.png"))
        .expect("screenshot bytes")
        .starts_with(b"\x89PNG\r\n\x1a\n"));

    let bundle = temporary.path().join("facade-bundle");
    let mut bundle_command = Command::cargo_bin("termtrace").expect("binary should build");
    bundle_command
        .arg("bundle")
        .arg(&session)
        .args(["-o"])
        .arg(&bundle)
        .assert()
        .success();

    let bundle_manifest: serde_json::Value = serde_json::from_slice(
        &fs_err::read(bundle.join("manifest.json")).expect("bundle manifest"),
    )
    .expect("bundle manifest JSON");

    assert_eq!(bundle_manifest["profile"], "screen");
    assert_eq!(bundle_manifest["includes_canonical_evidence"], false);

    let bug_report = temporary.path().join("bug-report");
    let mut bug_report_command = Command::cargo_bin("termtrace").expect("binary should build");
    bug_report_command
        .args(["bundle", "--profile", "debug"])
        .arg(&session)
        .args(["-o"])
        .arg(&bug_report)
        .assert()
        .success();

    for member in [
        "metadata.json",
        "last-screen.txt",
        "last-action.json",
        "diagnostics.json",
        "session-reference.json",
        "manifest.json",
    ] {
        assert!(bug_report.join(member).is_file(), "missing {member}");
    }

    assert!(!bug_report.join("events.jsonl").exists());
    assert!(!bug_report.join("screenshot.png").exists());

    let report_manifest: serde_json::Value = serde_json::from_slice(
        &fs_err::read(bug_report.join("manifest.json")).expect("bug-report manifest"),
    )
    .expect("bug-report manifest JSON");

    assert_eq!(report_manifest["format"], "termtrace-bug-report");
    assert_eq!(report_manifest["includes_raw_streams"], false);
    assert_eq!(report_manifest["includes_screenshot"], false);
    assert_eq!(report_manifest["includes_last_action"], true);
    assert_eq!(report_manifest["members"].as_array().map_or(0, Vec::len), 5);

    let bug_report_with_screenshot = temporary.path().join("bug-report-with-screenshot");
    let mut screenshot_report = Command::cargo_bin("termtrace").expect("binary should build");
    screenshot_report
        .args(["bundle", "--profile", "debug", "--screenshot"])
        .arg(&session)
        .args(["-o"])
        .arg(&bug_report_with_screenshot)
        .assert()
        .success();
    assert!(
        fs_err::read(bug_report_with_screenshot.join("screenshot.png"))
            .expect("bug-report screenshot")
            .starts_with(b"\x89PNG\r\n\x1a\n")
    );
}

#[test]
fn bug_report_supports_completed_sessions_without_input_actions() {
    let temporary = TempDir::new().expect("temporary directory");
    let session = temporary.path().join("no-action-session");
    let mut record = Command::cargo_bin("termtrace").expect("binary should build");
    record
        .args(["record", "--no-input", "--out"])
        .arg(&session)
        .args(["--", "/bin/sh", "-c", "printf STARTUP_FAILURE"])
        .assert()
        .success();

    let report = temporary.path().join("no-action-report");
    let mut bug_report = Command::cargo_bin("termtrace").expect("binary should build");
    bug_report
        .args(["bundle", "--profile", "debug"])
        .arg(&session)
        .args(["-o"])
        .arg(&report)
        .assert()
        .success();

    for member in [
        "metadata.json",
        "last-screen.txt",
        "session-reference.json",
        "manifest.json",
    ] {
        assert!(report.join(member).is_file(), "missing {member}");
    }

    assert!(!report.join("last-action.json").exists());
    assert!(!report.join("diagnostics.json").exists());

    let manifest: serde_json::Value = serde_json::from_slice(
        &fs_err::read(report.join("manifest.json")).expect("no-action bug-report manifest"),
    )
    .expect("no-action bug-report manifest JSON");

    assert_eq!(manifest["includes_last_action"], false);
    assert_eq!(manifest["members"].as_array().map_or(0, Vec::len), 3);
}

#[test]
fn last_action_uses_the_full_journaled_multi_atom_request_boundary() {
    let temporary = TempDir::new().expect("temporary directory");
    let state = temporary.path().join("state");
    let request_id = "019fddda-17c8-7000-87da-8785e71ab5d8";
    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record",
            "-d",
            "--json",
            "--until-screen",
            "READY",
            "--timeout",
            "5s",
            "sequence",
            "--",
            "/bin/sh",
            "-c",
            "trap 'exit 0' TERM; printf READY; while IFS= read -r line; do printf '\\033]133;C\\007\\r\\nRESULT:%s\\033]133;D;7\\007' \"$line\"; done",
        ])
        .assert()
        .success();

    let mut act = Command::cargo_bin("termtrace").expect("binary should build");
    act.env("TERMTRACE_STATE_DIR", &state)
        .args([
            "send",
            "--json",
            "sequence",
            "text:hello",
            "enter",
            "--request-id",
            request_id,
            "--until-screen",
            "RESULT:hello",
            "--timeout",
            "5s",
        ])
        .assert()
        .success();

    let mut stop = Command::cargo_bin("termtrace").expect("binary should build");
    stop.env("TERMTRACE_STATE_DIR", &state)
        .args(["stop", "sequence", "--wait"])
        .assert()
        .success();

    let mut inspect = Command::cargo_bin("termtrace").expect("binary should build");
    let output = inspect
        .env("TERMTRACE_STATE_DIR", &state)
        .args(["last-action", "--json", "sequence"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let report: serde_json::Value =
        serde_json::from_slice(&output).expect("multi-atom last-action report");

    let session = SessionRegistry::open(&state)
        .expect("registry")
        .resolve("sequence")
        .expect("recording")
        .session_path();

    let log = EventLog::read(session.join("events.jsonl")).expect("canonical source");
    let legacy =
        last_action::analyze(&session, &log, 50).expect("materialized last-action analysis");
    let streamed =
        last_action::analyze_session(&session, 50).expect("streamed last-action analysis");
    assert_eq!(
        serde_json::to_value(&streamed).expect("streamed JSON"),
        serde_json::to_value(&legacy).expect("materialized JSON")
    );
    assert_eq!(
        report,
        serde_json::to_value(&legacy.inspection).expect("inspection JSON")
    );
    assert_eq!(report["action"]["request_id"], request_id);
    assert_eq!(report["action"]["atom_count"], 2);
    assert_eq!(report["action"]["intended_bytes"], 6);
    assert_eq!(
        report["action"]["operation_ids"]
            .as_array()
            .map_or(0, Vec::len),
        2
    );
    assert!(report["action"]["request_event_start_seq"]
        .as_u64()
        .zip(report["action"]["intent_event_seq"].as_u64())
        .is_some_and(|(start, intent)| return start <= intent));
    assert!(report["action"]["result_event_seq"]
        .as_u64()
        .zip(report["action"]["request_event_end_seq"].as_u64())
        .is_some_and(|(result, end)| return result < end));
    assert!(report["rows_changed"]
        .as_array()
        .is_some_and(|rows| return !rows.is_empty()));
    assert_eq!(report["shell_command"]["exit_code"], 7);
    assert!(report["shell_command"]["started"]["event_seq"]
        .as_u64()
        .zip(report["action"]["intent_event_seq"].as_u64())
        .is_some_and(|(started, intent)| return started > intent));
    assert!(report["warnings"].as_array().is_some_and(|warnings| {
        return warnings
            .iter()
            .any(|warning| return warning["code"] == "shell_command_failed");
    }));
}

#[test]
fn last_action_uses_the_full_journaled_multi_atom_action_boundary() {
    let temporary = TempDir::new().expect("temporary directory");
    let state = temporary.path().join("state");
    let request_id = "019fddda-17c8-7000-87da-8785e71ab5d9";
    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record",
            "-d",
            "--json",
            "--until-screen",
            "READY",
            "--timeout",
            "5s",
            "sequence-send",
            "--",
            "/bin/sh",
            "-c",
            "trap 'exit 0' TERM; printf READY; while IFS= read -r line; do printf '\\r\\nRESULT:%s' \"$line\"; done",
        ])
        .assert()
        .success();

    let mut send = Command::cargo_bin("termtrace").expect("binary should build");
    send.env("TERMTRACE_STATE_DIR", &state)
        .args([
            "send",
            "--json",
            "sequence-send",
            "text:world",
            "enter",
            "--request-id",
            request_id,
        ])
        .assert()
        .success();

    let mut wait = Command::cargo_bin("termtrace").expect("binary should build");
    wait.env("TERMTRACE_STATE_DIR", &state)
        .args([
            "wait",
            "--json",
            "sequence-send",
            "--screen",
            "RESULT:world",
            "--timeout",
            "5s",
        ])
        .assert()
        .success();

    let mut stop = Command::cargo_bin("termtrace").expect("binary should build");
    stop.env("TERMTRACE_STATE_DIR", &state)
        .args(["stop", "sequence-send", "--wait"])
        .assert()
        .success();

    let mut inspect = Command::cargo_bin("termtrace").expect("binary should build");
    let output = inspect
        .env("TERMTRACE_STATE_DIR", &state)
        .args(["last-action", "--json", "sequence-send"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let report: serde_json::Value =
        serde_json::from_slice(&output).expect("multi-atom action last-action report");
    assert_eq!(report["action"]["request_id"], request_id);
    assert_eq!(report["action"]["atom_count"], 2);
    assert_eq!(report["action"]["intended_bytes"], 6);
    assert_eq!(
        report["action"]["operation_ids"]
            .as_array()
            .map_or(0, Vec::len),
        2
    );
    assert!(report["action"]["intent_event_seq"]
        .as_u64()
        .zip(report["action"]["result_event_seq"].as_u64())
        .is_some_and(|(intent, result)| return intent < result));
}

#[test]
fn send_wait_atom_blocks_until_the_screen_shows_the_text() {
    let temporary = TempDir::new().expect("temporary directory");
    let state = temporary.path().join("state");
    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record",
            "-d",
            "--json",
            "--until-screen",
            "READY",
            "--timeout",
            "5s",
            "waiting",
            "--",
            "/bin/sh",
            "-c",
            "trap 'exit 0' TERM; printf READY; sleep 0.7; printf 'LATE\\n'; while :; do sleep 0.1; done",
        ])
        .assert()
        .success();

    let mut send = Command::cargo_bin("termtrace").expect("binary should build");
    let output = send
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "send",
            "--json",
            "waiting",
            "--timeout",
            "5s",
            "--",
            "text:first",
            "wait:LATE",
            "text:second",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let sent: serde_json::Value = serde_json::from_slice(&output).expect("send JSON");

    assert_eq!(sent["ok"], true);
    assert!(
        sent["screen"]
            .as_str()
            .is_some_and(|text| return text.contains("LATE")),
        "{sent}"
    );

    let mut reached = Command::cargo_bin("termtrace").expect("binary should build");
    reached
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "wait",
            "--json",
            "waiting",
            "--screen",
            "second",
            "--timeout",
            "5s",
        ])
        .assert()
        .success();

    let mut timeout = Command::cargo_bin("termtrace").expect("binary should build");
    let output = timeout
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "send",
            "--json",
            "waiting",
            "--timeout",
            "700ms",
            "--",
            "text:skipped",
            "wait:NEVER_SHOWN",
            "text:unreached",
        ])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();

    let failed: serde_json::Value = serde_json::from_slice(&output).expect("wait atom JSON");

    assert_eq!(failed["code"], "wait_atom_failed");
    assert_eq!(failed["atom"], "wait:NEVER_SHOWN");
    assert_eq!(failed["atom_index"], 1);
    assert_eq!(failed["outcome"], "deadline");
    assert_eq!(failed["state"].as_str().map(str::len), Some(64));
    assert_eq!(failed["size"].as_array().map(Vec::len), Some(2));
    assert!(failed["screen"].is_string());
    assert!(!failed["screen"]
        .as_str()
        .is_some_and(|text| return text.contains("unreached")));

    let mut stop = Command::cargo_bin("termtrace").expect("binary should build");
    stop.env("TERMTRACE_STATE_DIR", &state)
        .args(["stop", "waiting", "--wait"])
        .assert()
        .success();
}

#[test]
fn send_until_output_waits_for_program_output() {
    let temporary = TempDir::new().expect("temporary directory");
    let state = temporary.path().join("state");
    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record",
            "-d",
            "--json",
            "--until-screen",
            "READY",
            "--timeout",
            "5s",
            "output",
            "--",
            "/bin/sh",
            "-c",
            "trap 'exit 0' TERM; stty -icanon; printf READY; read line; printf 'REPLY:%s\\n' \"$line\"; while :; do sleep 0.1; done",
        ])
        .assert()
        .success();

    let mut send = Command::cargo_bin("termtrace").expect("binary should build");
    let output = send
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "send",
            "--json",
            "output",
            "--until-output",
            "REPLY:hello",
            "--timeout",
            "5s",
            "--",
            "text:hello",
            "enter",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let sent: serde_json::Value = serde_json::from_slice(&output).expect("send JSON");

    assert_eq!(sent["postcondition"]["kind"], "output");
    assert_eq!(sent["postcondition"]["matched"], true);
    assert_eq!(sent["postcondition"]["outcome"], "matched");

    let mut missing = Command::cargo_bin("termtrace").expect("binary should build");
    let output = missing
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "send",
            "--json",
            "output",
            "--until-output",
            "NEVER_PRINTED",
            "--timeout",
            "300ms",
            "--",
            "text:later",
        ])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();

    let unmet: serde_json::Value = serde_json::from_slice(&output).expect("unmet output JSON");

    assert_eq!(unmet["postcondition"]["kind"], "output");
    assert_eq!(unmet["postcondition"]["matched"], false);
    assert_eq!(unmet["postcondition"]["outcome"], "deadline");
    assert_eq!(unmet["code"], "postcondition_failed");

    let mut stop = Command::cargo_bin("termtrace").expect("binary should build");
    stop.env("TERMTRACE_STATE_DIR", &state)
        .args(["stop", "output", "--wait"])
        .assert()
        .success();
}

#[test]
fn exact_and_sparse_screens_account_for_every_viewport_cell() {
    let temporary = TempDir::new().expect("temporary directory");
    let state = temporary.path().join("state");
    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record",
            "-d",
            "grid",
            "--cols",
            "12",
            "--rows",
            "4",
            "--until-screen",
            "日本",
            "--",
            "/bin/sh",
            "-c",
            "printf 'ready 日本'; sleep 30",
        ])
        .assert()
        .success();

    let screen = |encoding: &str| {
        let mut screen = Command::cargo_bin("termtrace").expect("binary should build");
        let output = screen
            .env("TERMTRACE_STATE_DIR", &state)
            .args(["screen", "--json", "grid", "--screen", encoding])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let observed: serde_json::Value =
            serde_json::from_slice(&output).expect("screen response should be JSON");
        return observed["screen"].clone();
    };

    let blank = " ".repeat(12);
    assert_eq!(
        screen("exact"),
        serde_json::json!(["ready 日本  ", &blank, &blank, &blank].join("\n"))
    );
    assert_eq!(screen("sparse")["blank_rows_omitted"], 3);

    let mut stop = Command::cargo_bin("termtrace").expect("binary should build");
    stop.env("TERMTRACE_STATE_DIR", &state)
        .args(["stop", "grid", "--wait"])
        .assert()
        .success();
}

#[test]
fn exact_screen_reads_a_continuously_repainting_screen_at_once() {
    let temporary = TempDir::new().expect("temporary directory");
    let state = temporary.path().join("state");
    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record",
            "-d",
            "ticker",
            "--cols",
            "12",
            "--rows",
            "2",
            "--until-screen",
            "tick",
            "--",
            "/usr/bin/python3",
            "-c",
            "import itertools, os, time\nfor i in itertools.count():\n    os.write(1, b'\\rtick %d' % i)\n    time.sleep(0.0002)",
        ])
        .assert()
        .success();

    for _ in 0..5 {
        let mut screen = Command::cargo_bin("termtrace").expect("binary should build");
        let output = screen
            .env("TERMTRACE_STATE_DIR", &state)
            .args(["screen", "--json", "ticker", "--screen", "exact"])
            .timeout(Duration::from_secs(10))
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let observed: serde_json::Value =
            serde_json::from_slice(&output).expect("screen response should be JSON");
        let exact = observed["screen"].as_str().expect("exact screen text");
        assert!(exact.starts_with("tick "), "{exact:?}");
        assert_eq!(exact.split('\n').count(), 2, "{exact:?}");
    }

    let mut stop = Command::cargo_bin("termtrace").expect("binary should build");
    stop.env("TERMTRACE_STATE_DIR", &state)
        .args(["stop", "ticker", "--wait"])
        .assert()
        .success();
}

#[test]
fn exact_screen_reads_the_largest_viewport_and_completed_and_recovered_sessions() {
    let temporary = TempDir::new().expect("temporary directory");
    let state = temporary.path().join("state");
    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record",
            "-d",
            "large",
            "--cols",
            "500",
            "--rows",
            "500",
            "--until-screen",
            "corner",
            "--",
            "/bin/sh",
            "-c",
            "printf 'top\\033[500;495Hcorner'; sleep 30",
        ])
        .assert()
        .success();

    let exact = |arguments: &[&OsStr]| {
        let mut screen = Command::cargo_bin("termtrace").expect("binary should build");
        let output = screen
            .env("TERMTRACE_STATE_DIR", &state)
            .args(["screen", "--json", "--screen", "exact"])
            .args(arguments)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let observed: serde_json::Value =
            serde_json::from_slice(&output).expect("screen response should be JSON");
        return observed["screen"]
            .as_str()
            .expect("exact screen text")
            .to_owned();
    };

    let expect_large = |exact: &str| {
        let rows = exact.split('\n').collect::<Vec<_>>();
        assert_eq!(rows.len(), 500);
        assert!(rows.iter().all(|row| return row.chars().count() == 500));
        assert!(rows
            .first()
            .is_some_and(|row| return row.starts_with("top ")));
        assert!(rows
            .last()
            .is_some_and(|row| return row.ends_with("corner")));
    };
    expect_large(&exact(&[OsStr::new("large")]));

    let mut stop = Command::cargo_bin("termtrace").expect("binary should build");
    stop.env("TERMTRACE_STATE_DIR", &state)
        .args(["stop", "large", "--wait"])
        .assert()
        .success();

    let session = SessionRegistry::open(&state)
        .expect("registry")
        .resolve("large")
        .expect("recording")
        .session_path();

    expect_large(&exact(&[session.as_os_str()]));

    fs_err::remove_file(session.join("completion.json")).expect("remove completion fixture");
    expect_large(&exact(&[
        session.as_os_str(),
        OsStr::new("--recover-prefix"),
    ]));
}

#[test]
fn row_and_region_waits_outside_the_viewport_fail_at_once() {
    let temporary = TempDir::new().expect("temporary directory");
    let state = temporary.path().join("state");
    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record", "-d", "bounds", "--cols", "12", "--rows", "4", "--", "/bin/sh", "-c",
            "sleep 30",
        ])
        .assert()
        .success();

    for (flag, value, message) in [
        (
            "--row-contains",
            "4:x",
            "row 4 lies outside the 12x4 viewport",
        ),
        (
            "--region-contains",
            "0,0,13,2:x",
            "region 0,0,13,2 lies outside the 12x4 viewport",
        ),
    ] {
        let mut wait = Command::cargo_bin("termtrace").expect("binary should build");
        wait.env("TERMTRACE_STATE_DIR", &state)
            .args(["wait", "bounds", flag, value, "--timeout", "30s"])
            .timeout(Duration::from_secs(10))
            .assert()
            .failure()
            .stderr(predicate::str::contains(message));
    }

    let mut stop = Command::cargo_bin("termtrace").expect("binary should build");
    stop.env("TERMTRACE_STATE_DIR", &state)
        .args(["stop", "bounds", "--wait"])
        .assert()
        .success();
}

#[test]
fn last_action_stops_at_the_next_resize() {
    let temporary = TempDir::new().expect("temporary directory");
    let state = temporary.path().join("state");
    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record",
            "-d",
            "resized",
            "--cols",
            "80",
            "--rows",
            "24",
            "--until-screen",
            "READY",
            "--",
            "/bin/sh",
            "-c",
            "trap 'exit 0' TERM; printf READY; while IFS= read -r line; do printf 'RESULT:%s' \"$line\"; done",
        ])
        .assert()
        .success();

    let run = |arguments: &[&str]| {
        let mut command = Command::cargo_bin("termtrace").expect("binary should build");
        command
            .env("TERMTRACE_STATE_DIR", &state)
            .args(arguments)
            .assert()
            .success();
    };
    run(&[
        "send",
        "resized",
        "text:hello",
        "enter",
        "--until-screen",
        "RESULT:hello",
    ]);

    run(&["send", "resized", "--resize", "40x5"]);
    run(&["stop", "resized", "--wait"]);

    let session = SessionRegistry::open(&state)
        .expect("registry")
        .resolve("resized")
        .expect("recording")
        .session_path();
    let log = EventLog::read(session.join("events.jsonl")).expect("canonical source");
    let materialized =
        last_action::analyze(&session, &log, 50).expect("materialized last-action analysis");

    let streamed =
        last_action::analyze_session(&session, 50).expect("streamed last-action analysis");
    let report = serde_json::to_value(&streamed).expect("streamed JSON");
    assert_eq!(
        report,
        serde_json::to_value(&materialized).expect("materialized JSON")
    );

    let report = &report["inspection"];

    assert_eq!(report["rows_changed"], serde_json::json!([0, 1]));
    assert!(report["warnings"]
        .as_array()
        .expect("warnings")
        .iter()
        .all(|warning| return warning["code"] != "broad_repaint"));
}

#[test]
fn last_action_diagnostics_leave_out_evidence_from_after_the_next_resize() {
    let temporary = TempDir::new().expect("temporary directory");
    let state = temporary.path().join("state");
    let script = r"import os, signal, sys, time

def churn(*_):
    os.write(1, b'\x1b[3J')
    for _ in range(3):
        os.write(1, b'\x1b[?25l')
        time.sleep(0.05)
        os.write(1, b'\x1b[?25h')
        time.sleep(0.05)

signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
signal.signal(signal.SIGWINCH, churn)
os.write(1, b'READY')
line = sys.stdin.readline().strip()
churn()
os.write(1, b'RESULT:' + line.encode())
while True:
    signal.pause()
";

    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record",
            "-d",
            "churned",
            "--until-screen",
            "READY",
            "--",
            "/usr/bin/python3",
            "-c",
            script,
        ])
        .assert()
        .success();

    let run = |arguments: &[&str]| {
        let mut command = Command::cargo_bin("termtrace").expect("binary should build");
        command
            .env("TERMTRACE_STATE_DIR", &state)
            .args(arguments)
            .assert()
            .success();
    };
    run(&[
        "send",
        "churned",
        "text:hello",
        "enter",
        "--until-screen",
        "RESULT:hello",
    ]);

    run(&["send", "churned", "--resize", "40x5"]);
    run(&["wait", "churned", "--idle=1s", "--timeout", "10s"]);
    run(&["stop", "churned", "--wait"]);

    let session = SessionRegistry::open(&state)
        .expect("registry")
        .resolve("churned")
        .expect("recording")
        .session_path();
    let log = EventLog::read(session.join("events.jsonl")).expect("canonical source");
    let materialized =
        last_action::analyze(&session, &log, 50).expect("materialized last-action analysis");
    let streamed =
        last_action::analyze_session(&session, 50).expect("streamed last-action analysis");
    assert_eq!(
        serde_json::to_value(&streamed).expect("streamed JSON"),
        serde_json::to_value(&materialized).expect("materialized JSON")
    );

    let diagnostics = &streamed.diagnostics;
    for finding in &diagnostics.findings {
        assert!(
            finding
                .state_ids
                .iter()
                .all(|state_id| return *state_id <= diagnostics.to_state_id),
            "{finding:?}"
        );
    }

    let scrollback = diagnostics
        .findings
        .iter()
        .find(|finding| return finding.code == "clear_scrollback")
        .expect("the action cleared scrollback");
    assert_eq!(scrollback.token_ids.len(), 1, "{scrollback:?}");
    assert!(diagnostics
        .findings
        .iter()
        .any(|finding| return finding.code == "mode_churn"));
}

#[test]
fn last_action_diagnostics_leave_out_a_sequence_completed_after_the_next_resize() {
    let temporary = TempDir::new().expect("temporary directory");
    let state = temporary.path().join("state");
    let script = r"import os, signal, sys

signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
signal.signal(signal.SIGWINCH, lambda *_: os.write(1, b'J'))
os.write(1, b'READY')
line = sys.stdin.readline().strip()
os.write(1, b'RESULT:' + line.encode() + b'\x1b[3')
while True:
    signal.pause()
";

    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record",
            "-d",
            "split",
            "--until-screen",
            "READY",
            "--",
            "/usr/bin/python3",
            "-c",
            script,
        ])
        .assert()
        .success();

    let run = |arguments: &[&str]| {
        let mut command = Command::cargo_bin("termtrace").expect("binary should build");
        command
            .env("TERMTRACE_STATE_DIR", &state)
            .args(arguments)
            .assert()
            .success();
    };
    run(&[
        "send",
        "split",
        "text:hello",
        "enter",
        "--until-screen",
        "RESULT:hello",
    ]);

    run(&["wait", "split", "--idle=300ms", "--timeout", "10s"]);
    run(&["send", "split", "--resize", "40x5"]);
    run(&["wait", "split", "--idle=300ms", "--timeout", "10s"]);
    run(&["stop", "split", "--wait"]);

    let session = SessionRegistry::open(&state)
        .expect("registry")
        .resolve("split")
        .expect("recording")
        .session_path();
    let log = EventLog::read(session.join("events.jsonl")).expect("canonical source");
    let materialized =
        last_action::analyze(&session, &log, 50).expect("materialized last-action analysis");
    let streamed =
        last_action::analyze_session(&session, 50).expect("streamed last-action analysis");
    assert_eq!(
        serde_json::to_value(&streamed).expect("streamed JSON"),
        serde_json::to_value(&materialized).expect("materialized JSON")
    );
    assert!(
        streamed
            .diagnostics
            .findings
            .iter()
            .all(|finding| return finding.code != "clear_scrollback"),
        "{:?}",
        streamed.diagnostics.findings
    );
}

#[test]
fn until_screen_matches_output_of_a_program_that_does_not_echo() {
    let temporary = TempDir::new().expect("temporary directory");
    let state = temporary.path().join("state");
    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record",
            "-d",
            "quiet",
            "--until-screen",
            "pw:",
            "--",
            "/bin/sh",
            "-c",
            "stty -echo; printf 'pw:'; read x; printf '\\n%s\\n' \"$x\"; sleep 30",
        ])
        .assert()
        .success();

    let mut send = Command::cargo_bin("termtrace").expect("binary should build");
    let output = send
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "send",
            "--json",
            "quiet",
            "text:ready",
            "enter",
            "--until-screen",
            "ready",
            "--timeout",
            "5s",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let sent: serde_json::Value = serde_json::from_slice(&output).expect("send JSON");

    assert_eq!(sent["postcondition"]["matched"], true);

    let mut stop = Command::cargo_bin("termtrace").expect("binary should build");
    stop.env("TERMTRACE_STATE_DIR", &state)
        .args(["stop", "quiet", "--wait"])
        .assert()
        .success();
}

#[test]
fn multi_step_until_screen_settles_on_a_match_produced_after_the_send() {
    let temporary = TempDir::new().expect("temporary directory");
    let state = temporary.path().join("state");
    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record",
            "-d",
            "settling",
            "--until-screen",
            "ready 0",
            "--",
            "/bin/sh",
            "-c",
            "printf 'ready 0\\n'; read x; printf 'ready 1'; sleep 0.2; printf '\\r\\033[K'; sleep 1; printf 'ready 2\\n'; sleep 30",
        ])
        .assert()
        .success();

    let mut send = Command::cargo_bin("termtrace").expect("binary should build");
    let output = send
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "send",
            "--json",
            "settling",
            "text:go",
            "enter",
            "mark:sent",
            "--until-screen",
            "ready",
            "--settle",
            "500ms",
            "--timeout",
            "5s",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let sent: serde_json::Value = serde_json::from_slice(&output).expect("send JSON");

    assert_eq!(sent["postcondition"]["matched"], true);
    assert!(
        sent["screen"]
            .as_str()
            .is_some_and(|screen| return screen.contains("ready 2")),
        "{sent}"
    );

    let mut stop = Command::cargo_bin("termtrace").expect("binary should build");
    stop.env("TERMTRACE_STATE_DIR", &state)
        .args(["stop", "settling", "--wait"])
        .assert()
        .success();
}

#[test]
fn output_wait_timeout_emits_structured_json_report() {
    let temporary = TempDir::new().expect("temporary directory");
    let state = temporary.path().join("state");
    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record",
            "-d",
            "wait-out",
            "--until-screen",
            "STARTED",
            "--timeout",
            "5s",
            "--",
            "/bin/sh",
            "-c",
            "trap 'exit 0' TERM; printf 'STARTED\\n'; while :; do sleep 0.1; done",
        ])
        .assert()
        .success();

    let mut wait = Command::cargo_bin("termtrace").expect("binary should build");
    let output = wait
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "wait",
            "wait-out",
            "--output",
            "ZZZQQQ",
            "--timeout",
            "200ms",
            "--json",
        ])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();

    let report: serde_json::Value = serde_json::from_slice(&output).expect("wait failure JSON");

    assert_eq!(report["matched"], false);
    assert_eq!(report["outcome"], "deadline");
    assert_eq!(
        report["predicate"],
        serde_json::json!({"predicate": "output", "text": "ZZZQQQ"})
    );
    assert!(report["state"].as_str().is_some());

    let mut stop = Command::cargo_bin("termtrace").expect("binary should build");
    stop.env("TERMTRACE_STATE_DIR", &state)
        .args(["stop", "wait-out", "--wait"])
        .assert()
        .success();
}

#[test]
fn live_screenshot_includes_the_output_a_wait_just_matched() {
    let temporary = TempDir::new().expect("temporary directory");
    let state = temporary.path().join("state");
    let image = temporary.path().join("screen.svg");
    let mut start = Command::cargo_bin("termtrace").expect("binary should build");
    start
        .env("TERMTRACE_STATE_DIR", &state)
        .args([
            "record",
            "-d",
            "lagging",
            "--durability",
            "bounded",
            "--durability-max-interval-ms",
            "600000",
            "--until-screen",
            "Q",
            "--timeout",
            "5s",
            "--",
            "/bin/sh",
            "-c",
            "trap 'exit 0' TERM; printf Q; while :; do sleep 0.1; done",
        ])
        .assert()
        .success();

    let mut screenshot = Command::cargo_bin("termtrace").expect("binary should build");
    screenshot
        .env("TERMTRACE_STATE_DIR", &state)
        .args(["screenshot", "lagging", "--renderer", "semantic", "--out"])
        .arg(&image)
        .assert()
        .success();

    let svg = fs::read_to_string(&image).expect("screenshot image");
    assert!(svg.contains(">Q</tspan>"), "matched output is missing");

    let mut stop = Command::cargo_bin("termtrace").expect("binary should build");
    stop.env("TERMTRACE_STATE_DIR", &state)
        .args(["stop", "lagging", "--wait"])
        .assert()
        .success();
}
