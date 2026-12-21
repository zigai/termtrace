//! The pinned Ghostty terminfo entry, installed for recorded programs.

use crate::{Error, Result};
use directories::BaseDirs;
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use termtrace_terminal::{GHOSTTY_TERMINFO, GHOSTTY_TERMINFO_NAMES};

/// Install the entry and return its terminfo directory, or `None` when `term` names another
/// terminal.
pub(in crate::recording) fn ghostty_terminfo_directory(term: &str) -> Result<Option<PathBuf>> {
    if !GHOSTTY_TERMINFO_NAMES.contains(&term) {
        return Ok(None);
    }

    let cache = BaseDirs::new()
        .map(|directories| return directories.cache_dir().to_path_buf())
        .ok_or_else(|| {
            return Error::terminal(
                "install terminfo",
                "platform user cache directory is unavailable",
            );
        })?;

    let digest = blake3::hash(GHOSTTY_TERMINFO).to_hex();
    let directory = cache
        .join("termtrace")
        .join("terminfo")
        .join(digest.as_str().get(..16).unwrap_or(digest.as_str()));

    for name in GHOSTTY_TERMINFO_NAMES {
        install_entry(&directory, name)?;
    }

    return Ok(Some(directory));
}

fn install_entry(directory: &Path, name: &str) -> Result<()> {
    // ncurses looks entries up in a subdirectory named by their first character.
    let parent = directory.join(name.get(..1).unwrap_or(name));
    let path = parent.join(name);
    if fs::read(&path).is_ok_and(|bytes| return bytes == GHOSTTY_TERMINFO) {
        return Ok(());
    }

    fs::create_dir_all(&parent).map_err(filesystem(&parent))?;
    let staged = parent.join(format!(".{name}.{}", uuid::Uuid::now_v7()));
    let result = (|| {
        fs::write(&staged, GHOSTTY_TERMINFO).map_err(filesystem(&staged))?;
        return fs::rename(&staged, &path).map_err(filesystem(&path));
    })();

    if result.is_err() {
        let _removed = fs::remove_file(&staged);
    }

    return result;
}

fn filesystem(path: &Path) -> impl FnOnce(io::Error) -> Error + '_ {
    return |source| {
        return Error::Filesystem {
            path: path.to_path_buf(),
            source,
        };
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn failed_install_cleans_up_staged_entry() {
        let temporary = TempDir::new().expect("temporary directory");
        let parent = temporary.path().join("x");
        let destination = parent.join("xterm-ghostty");
        fs::create_dir_all(&destination).expect("seed destination as directory");

        let result = install_entry(temporary.path(), "xterm-ghostty");
        assert!(result.is_err(), "rename onto a directory must fail");

        let entries: Vec<_> = fs::read_dir(&parent)
            .expect("read parent")
            .map(|entry| return entry.expect("entry").file_name())
            .collect();
        assert_eq!(entries.len(), 1, "staged files leaked: {entries:?}");
    }
}
