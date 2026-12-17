use super::{await_ready, client_error, LaunchSpec, Readiness, Session, SessionTarget};
use crate::{Error, Result};
use std::{
    collections::HashMap,
    env,
    fs::{self, OpenOptions},
    io::Write as _,
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{atomic::AtomicBool, Mutex, OnceLock},
    time::{Instant, SystemTime},
};
use termtrace_engine::recording::resolve_visual_profile;
use termtrace_media::native_capture::preflight_visual_profile;
use termtrace_model::error::JsonError;
use termtrace_model::{
    artifact::original::CellGrid,
    execution::visual_profile::{VisualProfile, VisualProfileReport},
};
use termtrace_process::find_executable;
use uuid::Uuid;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct BinaryIdentity {
    path: PathBuf,
    len: u64,
    modified: SystemTime,
}

static REPORTED_VERSIONS: OnceLock<Mutex<HashMap<BinaryIdentity, Option<String>>>> =
    OnceLock::new();

/// Termtrace executable and the caller-owned root for fresh canonical sessions.
#[derive(Clone, Debug)]
pub struct Terminal {
    binary: PathBuf,
    evidence_root: PathBuf,
}

impl Terminal {
    /// Launch and attach through `binary`, publishing fresh sessions under `evidence_root`.
    pub fn new(binary: impl Into<PathBuf>, evidence_root: impl Into<PathBuf>) -> Self {
        return Self {
            binary: binary.into(),
            evidence_root: evidence_root.into(),
        };
    }

    /// Typed recorder executable selected by this launcher.
    #[must_use]
    pub fn binary(&self) -> &Path {
        return &self.binary;
    }

    /// Caller-owned parent directory used for fresh canonical sessions.
    #[must_use]
    pub fn evidence_root(&self) -> &Path {
        return &self.evidence_root;
    }

    /// Clone this launcher with a different caller-owned evidence root.
    #[must_use]
    pub fn with_evidence_root(&self, evidence_root: impl Into<PathBuf>) -> Self {
        return Self {
            binary: self.binary.clone(),
            evidence_root: evidence_root.into(),
        };
    }

    /// Spawn a recorder for `spec` and return its owned session once it is reachable.
    ///
    /// A native visual profile is resolved and its fonts checked before anything is spawned;
    /// the recorder resolves it again and commits its own result.
    ///
    /// # Errors
    ///
    /// Returns an error when the spec is invalid, the binary reports a different Termtrace
    /// version than this library, a native visual profile does not resolve, the recorder
    /// cannot be spawned, or it exits or misses the startup deadline without
    /// becoming reachable.
    pub fn start(&self, spec: LaunchSpec) -> Result<Session> {
        spec.validate()?;
        check_binary_version(&self.binary, env!("CARGO_PKG_VERSION"))?;
        if let Some(profile) = &spec.visual_profile {
            resolve_visual_profile(profile, &AtomicBool::new(false))?;
        }

        let visual_profile = spec
            .visual_profile
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|source| {
                return Error::InvalidJson {
                    path: PathBuf::from("<visual-profile>"),
                    json_path: "$".to_owned(),
                    source: JsonError::new(source),
                };
            })?;

        fs_err::create_dir_all(&self.evidence_root).map_err(|source| {
            return Error::Filesystem {
                path: self.evidence_root.clone(),
                source,
            };
        })?;

        let path = self
            .evidence_root
            .join(format!("{}.tt", Uuid::now_v7().simple()));
        let log_path = self
            .evidence_root
            .join(format!(".{}.driver.log", Uuid::now_v7()));

        let environment = serde_json::to_vec(&spec.environment).map_err(|source| {
            return Error::InvalidJson {
                path: PathBuf::from("<environment-spec-stdin>"),
                json_path: "$".to_owned(),
                source: JsonError::new(source),
            };
        })?;

        let log_error = |source| {
            return Error::Filesystem {
                path: log_path.clone(),
                source,
            };
        };
        let log = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&log_path)
            .map_err(log_error)?;

        let mut process = Command::new(&self.binary);
        process
            .args(["record", "--no-input", "--cols"])
            .arg(spec.cols.to_string())
            .arg("--rows")
            .arg(spec.rows.to_string())
            .arg("--out")
            .arg(&path)
            .arg("--environment-spec-stdin");

        if let Some(profile) = &visual_profile {
            process.arg("--visual-profile").arg(profile);
        }

        if let Some(limit) = spec.output_byte_budget {
            process.arg("--output-byte-budget").arg(limit.to_string());
        }

        if let Some(limit) = spec.max_duration {
            process
                .arg("--max-duration")
                .arg(format!("{}ms", limit.as_millis()));
        }

        if let Some(limit) = spec.idle_timeout {
            process
                .arg("--idle-timeout")
                .arg(format!("{}ms", limit.as_millis()));
        }

        process
            .arg("--")
            .args(&spec.command)
            .stdin(Stdio::piped())
            .stdout(Stdio::from(log.try_clone().map_err(log_error)?))
            .stderr(Stdio::from(log));

        if let Some(directory) = &spec.working_directory {
            process.current_dir(directory);
        }

        let mut recorder = process.spawn().map_err(|source| {
            return Error::Filesystem {
                path: self.binary.clone(),
                source,
            };
        })?;
        let written = recorder
            .stdin
            .take()
            .ok_or_else(|| return client_error("recorder environment pipe was not created"))
            .and_then(|mut stdin| {
                return stdin.write_all(&environment).map_err(|error| {
                    return Error::invalid_operation_with_source("write environment pipe", error);
                });
            });

        let deadline = Instant::now() + spec.startup_timeout;
        let readiness = written.and_then(|()| return await_ready(&path, &mut recorder, deadline));

        let failure = match readiness {
            Ok(Readiness::Live | Readiness::Completed(_)) => {
                return Session::open(path, self.binary.clone(), Some(recorder));
            }
            Ok(Readiness::Exited(status)) => {
                return Err(Error::RecorderStartup {
                    reason: format!(
                        "recorder exited before readiness with {status}; diagnostics: {}",
                        log_path.display()
                    ),
                    source: None,
                });
            }
            Ok(Readiness::TimedOut) => Error::RecorderStartup {
                reason: format!(
                    "recorder readiness timed out; diagnostics: {}",
                    log_path.display()
                ),
                source: None,
            },
            Err(error) => error,
        };

        let _kill = recorder.kill();
        let _wait = recorder.wait();

        return Err(failure);
    }

    /// Validate `profile` and report the identity of everything a launch with it would use,
    /// solving the exact `cols` by `rows` grid at the profile's DPI when it selects native
    /// pixels. A semantic-only profile runs no native program. The report is advisory.
    ///
    /// # Errors
    ///
    /// Returns an error when the binary reports a different Termtrace version than this
    /// library, the classified visual-profile failure, or a media error when no viewport
    /// reproduces the grid.
    pub fn preflight_visual_profile(
        &self,
        profile: &VisualProfile,
        cols: u16,
        rows: u16,
    ) -> Result<VisualProfileReport> {
        check_binary_version(&self.binary, env!("CARGO_PKG_VERSION"))?;

        return preflight_visual_profile(&self.binary, profile, CellGrid { cols, rows }).map_err(
            |error| match error {
                termtrace_media::Error::Engine(source) => return Error::Engine(source),
                other => return Error::Media(other),
            },
        );
    }

    /// Attach to an existing session without taking ownership of its recorder.
    ///
    /// # Errors
    ///
    /// Returns an error when the directory is missing or has no valid manifest.
    pub fn attach(&self, session: impl AsRef<Path>) -> Result<Session> {
        return Session::attach(session, self.binary.clone());
    }

    /// Attach to a session named by path or registry alias.
    ///
    /// # Errors
    ///
    /// Returns an error when the target does not resolve or cannot be attached.
    pub fn attach_target(&self, target: &SessionTarget) -> Result<Session> {
        return self.attach(target.path()?);
    }
}

// The version is queried once per distinct executable file, so a rebuilt binary at the same
// path is checked again. A binary that does not report `termtrace <version>` is not checked.
pub(super) fn check_binary_version(binary: &Path, expected: &str) -> Result<()> {
    let Some(identity) = binary_identity(binary) else {
        return Ok(());
    };
    // The running executable links this library, so it reports this library's version.
    if expected == env!("CARGO_PKG_VERSION") && running_executable() == Some(&identity) {
        return Ok(());
    }

    let reported = {
        let mut versions = REPORTED_VERSIONS
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|error| return error.into_inner());
        versions
            .entry(identity)
            .or_insert_with(|| return reported_version(binary))
            .clone()
    };
    let Some(reported) = reported else {
        return Ok(());
    };

    if version_core(&reported) == version_core(expected) {
        return Ok(());
    }
    return Err(client_error(format!(
        "termtrace binary at {} reports version {reported}, but this library expects \
         {expected}; rebuild the binary or point TERMTRACE_BIN at a matching one",
        binary.display()
    )));
}

fn binary_identity(binary: &Path) -> Option<BinaryIdentity> {
    let resolved = if binary.components().count() > 1 {
        binary.to_path_buf()
    } else {
        find_executable(binary)?
    };

    let path = fs::canonicalize(resolved).ok()?;
    let metadata = fs::metadata(&path).ok()?;

    return Some(BinaryIdentity {
        path,
        len: metadata.len(),
        modified: metadata.modified().ok()?,
    });
}

// The running image, never a file rebuilt at its path since this process started.
fn running_executable() -> Option<&'static BinaryIdentity> {
    static RUNNING: OnceLock<Option<BinaryIdentity>> = OnceLock::new();
    return RUNNING
        .get_or_init(|| {
            let path = env::current_exe().and_then(fs::canonicalize).ok()?;
            let metadata = fs::metadata("/proc/self/exe").ok()?;

            return Some(BinaryIdentity {
                path,
                len: metadata.len(),
                modified: metadata.modified().ok()?,
            });
        })
        .as_ref();
}

fn reported_version(binary: &Path) -> Option<String> {
    let output = Command::new(binary)
        .arg("version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8(output.stdout).ok()?;
    let version = stdout
        .lines()
        .next()?
        .strip_prefix("termtrace ")?
        .split_whitespace()
        .next()?;
    let parts = version_core(version).split('.').collect::<Vec<_>>();
    let semver = parts.len() == 3
        && parts.iter().all(|part| {
            return !part.is_empty() && part.bytes().all(|byte| return byte.is_ascii_digit());
        });
    return semver.then(|| return version.to_owned());
}

fn version_core(version: &str) -> &str {
    let version = version.strip_prefix('v').unwrap_or(version);
    return version.split(['-', '+']).next().unwrap_or(version);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use tempfile::TempDir;

    fn fake_binary(directory: &TempDir, name: &str, script: &str) -> PathBuf {
        let path = directory.path().join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        return path;
    }

    #[test]
    fn a_binary_reporting_this_version_passes() {
        let directory = TempDir::new().unwrap();
        let expected = env!("CARGO_PKG_VERSION");
        let binary = fake_binary(
            &directory,
            "termtrace",
            &format!("printf 'termtrace {expected}\\nbuild abc\\n'"),
        );

        check_binary_version(&binary, expected).unwrap();
    }

    #[test]
    fn a_binary_reporting_another_version_names_both_versions_and_its_path() {
        let directory = TempDir::new().unwrap();
        let binary = fake_binary(&directory, "termtrace", "echo 'termtrace 9.9.9'");

        let error = check_binary_version(&binary, "0.1.2")
            .unwrap_err()
            .to_string();
        assert!(error.contains("9.9.9"), "{error}");
        assert!(error.contains("0.1.2"), "{error}");
        assert!(error.contains(&binary.display().to_string()), "{error}");
        assert!(error.contains("TERMTRACE_BIN"), "{error}");
    }

    #[test]
    fn prerelease_and_build_suffixes_do_not_count_as_a_mismatch() {
        let directory = TempDir::new().unwrap();
        let binary = fake_binary(&directory, "termtrace", "echo 'termtrace 0.1.2-dirty+abc'");
        check_binary_version(&binary, "0.1.2").unwrap();
    }

    #[test]
    fn binaries_that_do_not_report_a_termtrace_version_are_not_checked() {
        let directory = TempDir::new().unwrap();
        for (name, script) in [
            ("failing", "exit 3"),
            ("silent", "true"),
            ("foreign", "echo 'other 9.9.9'"),
            ("unparsed", "echo 'termtrace 05b4b62'"),
        ] {
            let binary = fake_binary(&directory, name, script);
            check_binary_version(&binary, "0.1.2").unwrap();
        }

        check_binary_version(&directory.path().join("missing"), "0.1.2").unwrap();
    }

    #[test]
    fn the_version_is_queried_once_per_binary_file() {
        let directory = TempDir::new().unwrap();
        let calls = directory.path().join("calls");
        let binary = fake_binary(
            &directory,
            "termtrace",
            &format!("echo call >> '{}'\necho 'termtrace 9.9.9'", calls.display()),
        );

        for _ in 0..3 {
            check_binary_version(&binary, "0.1.2").unwrap_err();
        }

        assert_eq!(fs::read_to_string(&calls).unwrap(), "call\n");

        fs::write(
            &binary,
            format!(
                "#!/bin/sh\necho call >> '{}'\necho 'termtrace 0.1.2 (rebuilt)'\n",
                calls.display()
            ),
        )
        .unwrap();

        check_binary_version(&binary, "0.1.2").unwrap();

        assert_eq!(fs::read_to_string(&calls).unwrap(), "call\ncall\n");
    }
}
