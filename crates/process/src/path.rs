use nix::{
    fcntl::{AtFlags, AT_FDCWD},
    unistd::{faccessat, AccessFlags},
};
use std::{
    env,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

/// Every executable regular file named `program` in `PATH`, in search order.
#[must_use]
pub fn executables_on_path(program: impl AsRef<OsStr>) -> Vec<PathBuf> {
    let program = program.as_ref();
    let Some(path) = env::var_os("PATH") else {
        return Vec::new();
    };
    return env::split_paths(&path)
        .map(|directory| return directory.join(program))
        .filter(|candidate| return is_executable(candidate))
        .collect();
}

/// The executable a shell would run for `program`, resolved through `PATH`.
#[must_use]
pub fn find_executable(program: impl AsRef<OsStr>) -> Option<PathBuf> {
    let program = program.as_ref();
    let path = env::var_os("PATH")?;
    return env::split_paths(&path)
        .map(|directory| return directory.join(program))
        .find(|candidate| return is_executable(candidate));
}

/// Whether the calling process has execute access to the regular file at `candidate`.
#[must_use]
pub fn is_executable(candidate: &Path) -> bool {
    return fs::metadata(candidate).is_ok_and(|metadata| return metadata.is_file())
        && faccessat(AT_FDCWD, candidate, AccessFlags::X_OK, AtFlags::AT_EACCESS).is_ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::unistd::geteuid;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn executable_lookup_respects_the_callers_permission_class() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let tool = temporary.path().join("tool");
        fs::write(&tool, "#!/bin/sh\nexit 0\n").expect("tool script");
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).expect("owner executable");

        assert!(is_executable(&tool));
        assert!(!is_executable(temporary.path()));

        fs::set_permissions(&tool, fs::Permissions::from_mode(0o010)).expect("group executable");
        assert_eq!(is_executable(&tool), geteuid().is_root());

        fs::set_permissions(&tool, fs::Permissions::from_mode(0o600)).expect("not executable");
        assert!(!is_executable(&tool));
    }
}
