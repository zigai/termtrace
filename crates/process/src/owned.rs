//! The owned-process helper: a separate process that runs one command in a private
//! process group for as long as the process that launched it is alive.
//!
//! Watching the owner's identity, including zombie state, from a separate process
//! survives abrupt owner death without tying the group to one of the owner's threads.
//! [`command`] builds the helper invocation; the helper's argument parser names its
//! subcommand and flags with the constants here, so both sides share one contract.

use crate::{poll::poll, ProcessIdentity, SupervisedChild};
use std::{
    ffi::OsStr,
    io,
    os::unix::process::parent_id,
    path::Path,
    process::{Command, ExitStatus},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

/// Subcommand of the Termtrace executable that runs the helper.
pub const SUBCOMMAND: &str = "owned-process";
/// Long flag carrying the owner's process ID.
pub const PARENT_PID: &str = "parent-pid";
/// Long flag carrying the owner's kernel start ticks.
pub const PARENT_START_TICKS: &str = "parent-start-ticks";
/// How long the helper's group has to exit after `SIGTERM` before `SIGKILL`.
///
/// Callers terminating the helper itself must allow at least this plus one owner poll.
pub const GROUP_GRACE: Duration = Duration::from_millis(100);
const OWNER_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Build a `helper` invocation that runs `program` for as long as the calling process
/// lives. Append `program`'s arguments to the returned command.
///
/// # Errors
///
/// Returns an error when the calling process cannot be identified.
pub fn command(helper: &Path, program: impl AsRef<OsStr>) -> io::Result<Command> {
    let owner = ProcessIdentity::current()?;
    let mut command = Command::new(helper);
    command
        .arg(SUBCOMMAND)
        .arg(format!("--{PARENT_PID}"))
        .arg(owner.pid.to_string())
        .arg(format!("--{PARENT_START_TICKS}"))
        .arg(owner.start_ticks.to_string())
        .arg("--")
        .arg(program);
    return Ok(command);
}

/// Run `command` in a private process group until it exits, `owner` stops running, or
/// `cancelled` is set, then terminate whatever remains of the group.
///
/// Returns the command's exit status, or `None` when it was stopped early.
///
/// # Errors
///
/// Returns an error when the command cannot be spawned or waited on.
pub fn supervise(
    owner: ProcessIdentity,
    command: &mut Command,
    cancelled: &AtomicBool,
) -> io::Result<Option<ExitStatus>> {
    let Some(owner) = OwnerWatch::start(owner) else {
        return Ok(None);
    };

    let mut child = SupervisedChild::spawn(command)?;
    let outcome = poll(OWNER_POLL_INTERVAL, || {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(Some(status)));
        }

        if cancelled.load(Ordering::Relaxed) || !owner.is_running() {
            return Ok(Some(None));
        }
        return Ok(None);
    });

    let _termination = child.terminate(GROUP_GRACE);

    return outcome;
}

#[derive(Clone, Copy)]
enum OwnerWatch {
    // A process reparents its children as it exits, before it becomes a zombie, so an
    // unchanged parent PID proves the owner runs without reading `/proc` every poll.
    Parent(u32),
    Identity(ProcessIdentity),
}

impl OwnerWatch {
    fn start(owner: ProcessIdentity) -> Option<Self> {
        if !owner.is_running() {
            return None;
        }

        // Read after the identity check: a parent that still has the owner's PID then
        // cannot be a later process reusing it.
        if parent_id() == owner.pid {
            return Some(Self::Parent(owner.pid));
        }
        return Some(Self::Identity(owner));
    }

    fn is_running(self) -> bool {
        return match self {
            Self::Parent(pid) => parent_id() == pid,
            Self::Identity(owner) => owner.is_running(),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::poll_until;
    use nix::{
        sys::signal::{kill, Signal},
        unistd::Pid,
    };
    use std::{convert::Infallible, env, fs, path::PathBuf, process::Child, time::Instant};
    use tempfile::TempDir;

    const OWNED_PID_FILE: &str = "OWNED_TEST_PID_FILE";

    struct OwnedTestCleanup {
        owner: Option<Child>,
        pid_file: PathBuf,
    }

    impl Drop for OwnedTestCleanup {
        fn drop(&mut self) {
            if let Some(mut owner) = self.owner.take() {
                if let Ok(None) = owner.try_wait() {
                    let _kill = owner.kill();
                }

                let _wait = owner.wait();
            }

            if let Ok(contents) = fs::read_to_string(&self.pid_file)
                && let Ok(pid) = contents.trim().parse::<u32>()
                && ProcessIdentity::of(pid).is_ok()
                && let Ok(raw) = i32::try_from(pid)
            {
                let _kill = kill(Pid::from_raw(raw), Signal::SIGKILL);
            }
        }
    }

    #[test]
    fn helper_invocation_names_the_calling_process() {
        let command = command(Path::new("/helper"), "program").expect("identity");
        let owner = ProcessIdentity::current().expect("identity");
        let arguments = command.get_args().collect::<Vec<_>>();
        assert_eq!(
            arguments,
            [
                OsStr::new(SUBCOMMAND),
                OsStr::new("--parent-pid"),
                OsStr::new(&owner.pid.to_string()),
                OsStr::new("--parent-start-ticks"),
                OsStr::new(&owner.start_ticks.to_string()),
                OsStr::new("--"),
                OsStr::new("program"),
            ]
        );
    }

    #[test]
    fn supervision_stops_when_the_owner_is_gone() {
        let gone = ProcessIdentity {
            start_ticks: ProcessIdentity::current().expect("identity").start_ticks + 1,
            ..ProcessIdentity::current().expect("identity")
        };
        let status = supervise(
            gone,
            Command::new("/bin/sleep").arg("60"),
            &AtomicBool::new(false),
        )
        .expect("supervise");
        assert_eq!(status, None);
    }

    #[test]
    fn supervision_reports_the_command_status() {
        let owner = ProcessIdentity::current().expect("identity");
        let status = supervise(
            owner,
            Command::new("/bin/sh").args(["-c", "exit 3"]),
            &AtomicBool::new(false),
        )
        .expect("supervise");
        assert_eq!(status.and_then(|status| return status.code()), Some(3));
    }

    #[test]
    fn supervision_stops_when_the_parent_owner_exits() {
        if let Some(pid_file) = env::var_os(OWNED_PID_FILE) {
            // The re-executed helper: its parent shell is the owner.
            let owner = ProcessIdentity::of(parent_id()).expect("owner identity");
            let status = supervise(
                owner,
                Command::new("/bin/sh")
                    .args(["-c", "echo $$ > \"$0\"; exec sleep 60"])
                    .arg(pid_file),
                &AtomicBool::new(false),
            )
            .expect("supervise");
            assert_eq!(status, None);
            return;
        }

        let temporary = TempDir::new().expect("temporary directory");
        let pid_file = temporary.path().join("pid");
        let helper = env::current_exe().expect("test executable");
        let script = "\"$0\" --exact owned::tests::supervision_stops_when_the_parent_owner_exits \
                      >/dev/null 2>&1 & hp=$!; \
                      n=0; while [ ! -s \"$1\" ]; do \
                      kill -0 \"$hp\" 2>/dev/null || exit 1; \
                      n=$((n + 1)); [ \"$n\" -lt 500 ] || exit 1; \
                      sleep 0.01; done";

        let child = Command::new("/bin/sh")
            .args([OsStr::new("-c"), OsStr::new(script), helper.as_os_str()])
            .arg(&pid_file)
            .env(OWNED_PID_FILE, &pid_file)
            .spawn()
            .expect("owner shell");

        let mut cleanup = OwnedTestCleanup {
            owner: Some(child),
            pid_file: pid_file.clone(),
        };

        let owner_status = poll_until(
            Instant::now() + Duration::from_secs(5),
            Duration::from_millis(10),
            || {
                let Some(child) = cleanup.owner.as_mut() else {
                    return Ok::<_, Infallible>(None);
                };
                return Ok(child.try_wait().expect("poll owner shell"));
            },
        )
        .expect("poll owner shell")
        .expect("owner shell timed out waiting for supervised helper");
        assert!(
            owner_status.success(),
            "owner shell exited with {owner_status}"
        );

        let _reaped = cleanup.owner.take();

        let supervised = fs::read_to_string(&pid_file)
            .expect("supervised pid")
            .trim()
            .parse::<u32>()
            .expect("numeric pid");

        let gone = poll_until(
            Instant::now() + Duration::from_secs(5),
            Duration::from_millis(5),
            || {
                return Ok::<_, Infallible>(ProcessIdentity::of(supervised).is_err().then_some(()));
            },
        );
        assert_eq!(gone, Ok(Some(())), "supervised command outlived its owner");
    }
}
