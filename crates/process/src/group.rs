use nix::{
    errno::Errno,
    sys::signal::{killpg, Signal},
    unistd::{setsid, Pid},
};
use std::{
    error::Error as StdError,
    fmt, io,
    os::unix::process::CommandExt as _,
    process::{Child, Command},
};

/// Operating-system error returned when signalling a process group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SignalError(Errno);

impl SignalError {
    /// Error representing a process group that no longer exists (`ESRCH`).
    #[must_use]
    pub const fn no_such_process() -> Self {
        return Self(Errno::ESRCH);
    }

    /// Raw operating-system error number.
    #[must_use]
    pub const fn raw_os_error(self) -> i32 {
        return self.0 as i32;
    }

    /// Whether the target process group no longer exists (`ESRCH`).
    #[must_use]
    pub const fn is_no_such_process(self) -> bool {
        return matches!(self.0, Errno::ESRCH);
    }
}

impl fmt::Display for SignalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        return fmt::Display::fmt(&self.0, f);
    }
}

impl StdError for SignalError {}

/// A process group named by its leader's process ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessGroup {
    leader: Pid,
}

impl ProcessGroup {
    /// The group led by `pid`, or `None` when `pid` cannot name a process group.
    #[must_use]
    pub fn from_leader(pid: u32) -> Option<Self> {
        return i32::try_from(pid)
            .ok()
            .filter(|pid| return *pid > 0)
            .map(|pid| {
                return Self {
                    leader: Pid::from_raw(pid),
                };
            });
    }

    /// Send `signal` to every member of the group.
    ///
    /// # Errors
    ///
    /// Returns the kernel error, `ESRCH` when the group no longer exists.
    pub fn signal(&self, signal: Signal) -> Result<(), SignalError> {
        return killpg(self.leader, signal).map_err(SignalError);
    }

    /// Send `SIGKILL` to every member of the group; a group that is already gone is killed.
    ///
    /// # Errors
    ///
    /// Returns any kernel error other than `ESRCH`.
    pub fn kill(&self) -> Result<(), SignalError> {
        return match killpg(self.leader, Signal::SIGKILL) {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(error) => Err(SignalError(error)),
        };
    }

    /// Whether any process, including an unreaped zombie, is still a member of the group.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        return killpg(self.leader, None) != Err(Errno::ESRCH);
    }
}

/// Spawn `command` as the leader of a new process session without an external `setsid` binary.
///
/// # Errors
///
/// Returns any spawn or `setsid(2)` failure from the child setup.
pub fn spawn_in_new_session(command: &mut Command) -> io::Result<Child> {
    #[allow(
        unsafe_code,
        reason = "pre_exec only invokes async-signal-safe setsid(2) between fork and exec"
    )]
    // SAFETY: The closure runs in the freshly forked child before `exec` and only invokes
    // async-signal-safe `setsid(2)` without touching shared parent state or allocating.
    unsafe {
        command.pre_exec(|| {
            setsid().map_err(io::Error::from)?;
            return Ok(());
        });
    }

    return command.spawn();
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::unistd::{getsid, Pid};
    use std::process::Stdio;

    #[test]
    fn spawns_child_in_its_own_session_without_path() {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "read _"])
            .env("PATH", "/nonexistent")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = spawn_in_new_session(&mut command).expect("spawn detached child");
        assert!(
            child.try_wait().expect("poll child status").is_none(),
            "child exited early instead of staying alive"
        );

        let pid = Pid::from_raw(i32::try_from(child.id()).expect("child pid fits i32"));
        let sid = getsid(Some(pid)).expect("read child session id");

        drop(child.stdin.take());
        let _wait = child.wait().expect("wait for child exit");

        assert_eq!(sid, pid);
    }
}
