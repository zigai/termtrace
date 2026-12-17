use nix::{
    errno::Errno,
    sys::signal::{killpg, Signal},
    unistd::Pid,
};
use std::{error::Error as StdError, fmt};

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
