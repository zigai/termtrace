use super::{invalid_replay, json_error};
use crate::completion;
use crate::{registry::SessionRegistry, Error, Result};
use nix::{
    errno::Errno,
    fcntl::{open, openat, OFlag},
    sys::stat::Mode,
    unistd::geteuid,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::value::{to_raw_value, RawValue};
use std::{
    collections::BTreeSet,
    fs::{self, File, Metadata},
    io::{Error as IoError, ErrorKind, Read as _, Write as _},
    os::{fd::OwnedFd, unix::fs::MetadataExt as _},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
use termtrace_evidence::{
    artifact::{create_private_directory, secure_file, sync_directory, write_secure},
    event_log::canonical_source_fingerprint,
    session::{read_manifest, validate_completed_session_with_check},
};
use termtrace_model::execution::{
    layout::{self, SessionLayout},
    session::SessionCompletion,
};

/// Owner-only key authenticating the local verification cache, kept outside session evidence.
const VERIFICATION_CACHE_KEY: &str = "verification-cache.key";
const VALIDATION_RECORD: &str = "validation.json";
const VALIDATION_RECORD_VERSION: u32 = 1;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ValidationRecord {
    version: u32,
    completion: SessionCompletion,
}

#[derive(Serialize)]
struct ValidationRecordRef<'record> {
    version: u32,
    completion: &'record SessionCompletion,
}

pub(crate) fn check_cancelled(cancelled: Option<&AtomicBool>) -> Result<()> {
    if cancelled.is_some_and(|flag| return flag.load(Ordering::Relaxed)) {
        return Err(invalid_replay("semantic source query cancelled"));
    }
    return Ok(());
}

/// A completed session whose canonical validation succeeded for its current source identity.
///
/// This is the only way to establish completed-session truth. Local trust records are minted
/// only from a validated session, so a record whose identity still matches the source carries
/// proof that canonical validation succeeded for exactly those bytes.
pub struct ValidatedSession {
    root: PathBuf,
    completion: SessionCompletion,
    source: SourceIdentity,
}

impl ValidatedSession {
    /// Validate a completed session and pin the source identity the validation covered.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is incomplete, invalid, or changes during validation.
    pub fn open(session: &Path) -> Result<Self> {
        return Self::open_cancellable(session, None);
    }

    pub(crate) fn open_cancellable(session: &Path, cancelled: Option<&AtomicBool>) -> Result<Self> {
        if completion::published(session)?.is_none() {
            return Err(Error::SessionIncomplete {
                session: session.to_path_buf(),
            });
        }

        if let Some(validated) = Self::from_record(session) {
            return Ok(validated);
        }

        let source = SourceIdentity::capture(session)?;
        let completion = validate_completed_session_with_check(session, || {
            return check_cancelled(cancelled).map_err(|error| {
                return termtrace_evidence::Error::InvalidEvidence {
                    reason: "session validation cancelled".to_owned(),
                    source: Some(Box::new(error)),
                };
            });
        })?;

        source.check(session)?;

        let validated = Self {
            root: session.to_path_buf(),
            completion,
            source,
        };

        if let Err(error) = validated.publish_record() {
            tracing::warn!(session = %session.display(), %error, "could not record session validation");
        }

        return Ok(validated);
    }

    // A record is only minted after full validation, and `decode` accepts it only while every
    // canonical file keeps the identity it had then, so unchanged bytes are not rehashed.
    fn from_record(session: &Path) -> Option<Self> {
        let path = SessionLayout::new(session)
            .derived_cache()
            .join(VALIDATION_RECORD);

        let bytes = match read_private_file(session, VALIDATION_RECORD) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return None,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "ignored session validation record");

                return None;
            }
        };

        let validated =
            authenticate::<ValidationRecord>(session, &bytes).and_then(|(source, record)| {
                if record.version != VALIDATION_RECORD_VERSION {
                    return Err(invalid_replay("session validation record version differs"));
                }
                return Ok(Self {
                    root: session.to_path_buf(),
                    completion: record.completion,
                    source,
                });
            });

        return match validated {
            Ok(validated) => Some(validated),
            Err(error) => {
                tracing::debug!(path = %path.display(), %error, "session validation record is stale");

                return None;
            }
        };
    }

    fn publish_record(&self) -> Result<()> {
        return publish_private_record(
            self,
            VALIDATION_RECORD,
            &ValidationRecordRef {
                version: VALIDATION_RECORD_VERSION,
                completion: &self.completion,
            },
        );
    }

    /// The validated session directory.
    pub fn root(&self) -> &Path {
        return &self.root;
    }

    /// The validated completion record.
    pub const fn completion(&self) -> &SessionCompletion {
        return &self.completion;
    }

    /// Confirm the source is still the one that was validated.
    ///
    /// # Errors
    ///
    /// Returns an error when any canonical source file changed since validation.
    pub fn check(&self) -> Result<()> {
        return self.source.check(&self.root);
    }
}

/// Local-kernel identities are meaningful only under the local verifier's secret MAC.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct SourceIdentity(Vec<FileIdentity>, String);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct FileIdentity {
    device: u64,
    inode: u64,
    pub(crate) bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl SourceIdentity {
    pub(crate) fn capture(session: &Path) -> Result<Self> {
        let mut source = Self::capture_candidate(session)?;
        source
            .0
            .push(file_identity(&SessionLayout::new(session).completion())?);
        return Ok(source);
    }

    pub(crate) fn capture_candidate(session: &Path) -> Result<Self> {
        let layout = SessionLayout::new(session);
        let mut paths = vec![layout.event_log(), layout.manifest()];

        if read_manifest(session)?.ghostty_visual.is_some() {
            paths.push(layout.ghostty_replay_profile());
        }

        return Ok(Self(
            paths
                .iter()
                .map(|path| return file_identity(path))
                .collect::<Result<_>>()?,
            canonical_source_fingerprint(layout.event_log()).map_err(|source| {
                return Error::Filesystem {
                    path: layout.event_log(),
                    source,
                };
            })?,
        ));
    }

    pub(crate) fn check(&self, session: &Path) -> Result<()> {
        if *self != Self::capture(session)? {
            return Err(invalid_replay(
                "canonical source changed during verification or replay",
            ));
        }
        return Ok(());
    }
}

// Replace one authenticated record in the session's private verification cache.
pub(crate) fn publish_private_record<T: Serialize + ?Sized>(
    validated: &ValidatedSession,
    name: &str,
    payload: &T,
) -> Result<()> {
    let directory = SessionLayout::new(&validated.root).derived_cache();
    ensure_private_cache_directory(&directory)?;

    let bytes = encode(validated, payload)?;
    let path = directory.join(name);

    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(source) => return Err(Error::Filesystem { path, source }),
    }

    write_secure(&path, &bytes)?;

    return Ok(sync_directory(&directory)?);
}

// Read one authenticated record from the session's private verification cache.
pub(crate) fn read_private_record<T: DeserializeOwned>(
    session: &Path,
    name: &str,
) -> Result<Option<T>> {
    return read_private_file(session, name)?
        .map(|bytes| return decode(session, &bytes))
        .transpose();
}

fn file_identity(path: &Path) -> Result<FileIdentity> {
    let (_, identity) = open_regular_nofollow(path)?;
    return Ok(identity);
}

pub(crate) fn open_regular_nofollow(path: &Path) -> Result<(File, FileIdentity)> {
    let fd = open(
        path,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
        Mode::empty(),
    )
    .map_err(|error| return nix_filesystem(path, error))?;
    let file = File::from(fd);
    let metadata = file.metadata().map_err(|source| {
        return Error::Filesystem {
            path: path.to_path_buf(),
            source,
        };
    })?;

    if !metadata.is_file() {
        return Err(invalid_replay(
            "canonical or derived artifact must be a regular file",
        ));
    }
    return Ok((file, metadata_identity(&metadata)));
}

pub(crate) fn open_directory(path: &Path) -> Result<OwnedFd> {
    return open(
        path,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        Mode::empty(),
    )
    .map_err(|error| return nix_filesystem(path, error));
}

pub(crate) fn validate_relative_path(raw: &str) -> Result<Vec<&str>> {
    if raw.is_empty()
        || raw.contains('\\')
        || raw.contains('\0')
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.contains("//")
    {
        return Err(invalid_replay("artifact path is not normalized"));
    }

    let segments: Vec<&str> = raw.split('/').collect();
    if segments
        .iter()
        .any(|segment| return segment.is_empty() || *segment == "." || *segment == "..")
        || Path::new(raw)
            .components()
            .any(|component| return !matches!(component, Component::Normal(_)))
    {
        return Err(invalid_replay("artifact path is not normalized"));
    }
    return Ok(segments);
}

pub(crate) fn validate_unique_relative_paths<'path>(
    paths: impl IntoIterator<Item = &'path str>,
) -> Result<()> {
    let mut seen = BTreeSet::new();
    for path in paths {
        let _segments = validate_relative_path(path)?;

        if !seen.insert(path) {
            return Err(invalid_replay("artifact manifest contains duplicate paths"));
        }
    }
    return Ok(());
}

pub(crate) fn open_relative_regular_at(
    root_fd: &OwnedFd,
    root_path: &Path,
    relative: &str,
) -> Result<(File, FileIdentity)> {
    let (file, identity) = open_relative_entry_at(root_fd, root_path, relative, false)?;
    return Ok((file, identity));
}

pub(crate) fn relative_entry_identity_at(
    root_fd: &OwnedFd,
    root_path: &Path,
    relative: &str,
    expect_directory: bool,
) -> Result<FileIdentity> {
    let (_, identity) = open_relative_entry_at(root_fd, root_path, relative, expect_directory)?;
    return Ok(identity);
}

fn open_relative_entry_at(
    root_fd: &OwnedFd,
    root_path: &Path,
    relative: &str,
    expect_directory: bool,
) -> Result<(File, FileIdentity)> {
    let segments = validate_relative_path(relative)?;
    let (leaf, parents) = segments
        .split_last()
        .ok_or_else(|| return invalid_replay("artifact path is empty"))?;

    let mut current: Option<OwnedFd> = None;
    let mut traversed = root_path.to_path_buf();

    for segment in parents {
        traversed.push(segment);

        let parent_fd = current.as_ref().unwrap_or(root_fd);
        let next = openat(
            parent_fd,
            *segment,
            OFlag::O_RDONLY
                | OFlag::O_DIRECTORY
                | OFlag::O_CLOEXEC
                | OFlag::O_NOFOLLOW
                | OFlag::O_NONBLOCK,
            Mode::empty(),
        )
        .map_err(|error| return nix_filesystem(&traversed, error))?;
        current = Some(next);
    }

    traversed.push(leaf);

    let parent_fd = current.as_ref().unwrap_or(root_fd);
    let flags = if expect_directory {
        OFlag::O_RDONLY
            | OFlag::O_DIRECTORY
            | OFlag::O_CLOEXEC
            | OFlag::O_NOFOLLOW
            | OFlag::O_NONBLOCK
    } else {
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK
    };

    let fd = openat(parent_fd, *leaf, flags, Mode::empty())
        .map_err(|error| return nix_filesystem(&traversed, error))?;
    let file = File::from(fd);
    let metadata = file.metadata().map_err(|source| {
        return Error::Filesystem {
            path: traversed.clone(),
            source,
        };
    })?;

    if expect_directory {
        if !metadata.is_dir() {
            return Err(invalid_replay("artifact entry must be a directory"));
        }
    } else if !metadata.is_file() {
        return Err(invalid_replay("artifact entry must be a regular file"));
    }

    return Ok((file, metadata_identity(&metadata)));
}

fn nix_filesystem(path: &Path, error: Errno) -> Error {
    return Error::Filesystem {
        path: path.to_path_buf(),
        source: IoError::from_raw_os_error(error as i32),
    };
}

pub(crate) fn metadata_identity(metadata: &Metadata) -> FileIdentity {
    return FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
        bytes: metadata.len(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    };
}

// The MAC covers the payload's exact JSON bytes, so neither side serializes the payload twice.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Authenticated {
    source: SourceIdentity,
    payload: Box<RawValue>,
    mac: String,
}

#[derive(Serialize)]
struct AuthenticatedRef<'record> {
    source: &'record SourceIdentity,
    payload: &'record RawValue,
    mac: &'record str,
}

fn cache_json_error(error: serde_json::Error) -> Error {
    return json_error(PathBuf::from("<verified-cache>"), error);
}

fn authenticated_body(source: &SourceIdentity, payload: &RawValue) -> Result<Vec<u8>> {
    return serde_json::to_vec(&(source, payload)).map_err(cache_json_error);
}

/// Mint a local trust record; only a validated session can vouch for a payload.
pub(crate) fn encode<T: Serialize + ?Sized>(
    validated: &ValidatedSession,
    payload: &T,
) -> Result<Vec<u8>> {
    validated.check()?;

    let source = &validated.source;
    let key = verification_key(&validated.root)?;
    let payload = to_raw_value(payload).map_err(cache_json_error)?;
    let body = authenticated_body(source, &payload)?;
    let mac = blake3::keyed_hash(&key, &body).to_hex().to_string();

    return serde_json::to_vec(&AuthenticatedRef {
        source,
        payload: &payload,
        mac: &mac,
    })
    .map_err(cache_json_error);
}

/// Accept a local trust record only when it was minted for the session's current source identity.
pub(crate) fn decode<T: DeserializeOwned>(session: &Path, bytes: &[u8]) -> Result<T> {
    return authenticate(session, bytes).map(|(_, payload)| return payload);
}

fn authenticate<T: DeserializeOwned>(session: &Path, bytes: &[u8]) -> Result<(SourceIdentity, T)> {
    let authenticated: Authenticated = serde_json::from_slice(bytes).map_err(cache_json_error)?;
    let key = verification_key(session)?;
    let body = authenticated_body(&authenticated.source, &authenticated.payload)?;
    let expected = blake3::keyed_hash(&key, &body);
    let supplied = blake3::Hash::from_hex(&authenticated.mac).map_err(|source| {
        return Error::InvalidReplay {
            reason: "invalid local verification-cache MAC".to_owned(),
            source: Some(Box::new(source)),
        };
    })?;

    if expected != supplied {
        return Err(invalid_replay(
            "local verification-cache authentication failed",
        ));
    }

    authenticated.source.check(session)?;

    let payload = serde_json::from_str(authenticated.payload.get()).map_err(cache_json_error)?;

    return Ok((authenticated.source, payload));
}

fn read_private_file(session: &Path, name: &str) -> Result<Option<Vec<u8>>> {
    let path = SessionLayout::new(session).derived_cache().join(name);
    let session_fd = match open_directory(session) {
        Ok(fd) => fd,
        Err(Error::Filesystem { source, .. }) if source.kind() == ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };

    let relative = format!("{}/{name}", layout::DERIVED_CACHE);
    let (mut file, _) = match open_relative_regular_at(&session_fd, session, &relative) {
        Ok(opened) => opened,
        Err(Error::Filesystem { source, .. }) if source.kind() == ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };

    let metadata = file.metadata().map_err(|source| {
        return Error::Filesystem {
            path: path.clone(),
            source,
        };
    })?;

    if !metadata.is_file() || metadata.mode() & 0o077 != 0 || metadata.uid() != geteuid().as_raw() {
        return Err(invalid_replay(
            "local verification record must be an owner-only regular file",
        ));
    }

    let length = usize::try_from(metadata.len()).map_err(|source| {
        return Error::InvalidReplay {
            reason: "local verification record does not fit in memory".to_owned(),
            source: Some(Box::new(source)),
        };
    })?;

    let mut bytes = vec![0; length];
    file.read_exact(&mut bytes).map_err(|source| {
        return Error::Filesystem { path, source };
    })?;

    return Ok(Some(bytes));
}

pub(crate) fn ensure_private_cache_directory(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_dir() || metadata.mode() & 0o077 != 0 {
                return Err(invalid_replay(
                    "local verification cache must be a real owner-only directory",
                ));
            }
            return Ok(());
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(create_private_directory(path)?);
        }
        Err(source) => {
            return Err(Error::Filesystem {
                path: path.to_path_buf(),
                source,
            });
        }
    }
}

fn verification_key(session: &Path) -> Result<[u8; 32]> {
    let registry = SessionRegistry::open_default()?;
    let root = registry.state_root();
    let canonical_session = session.canonicalize().map_err(|source| {
        return Error::Filesystem {
            path: session.to_path_buf(),
            source,
        };
    })?;

    let canonical_root = root.canonicalize().map_err(|source| {
        return Error::Filesystem {
            path: root.to_path_buf(),
            source,
        };
    })?;

    if canonical_root.starts_with(&canonical_session) {
        return Err(invalid_replay(
            "local verification-cache key must be outside canonical session evidence",
        ));
    }

    let path = root.join(VERIFICATION_CACHE_KEY);

    if !path.try_exists().map_err(|source| {
        return Error::Filesystem {
            path: path.clone(),
            source,
        };
    })? {
        let temporary = root.join(format!(".verification-cache-key-{}", uuid::Uuid::now_v7()));
        let mut random = [0; 32];
        File::open("/dev/urandom")
            .and_then(|mut file| return file.read_exact(&mut random))
            .map_err(|source| {
                return Error::Filesystem {
                    path: PathBuf::from("/dev/urandom"),
                    source,
                };
            })?;

        let mut file = secure_file(&temporary)?;
        let result = (|| {
            file.write_all(&random)
                .and_then(|()| return file.sync_all())
                .map_err(|source| {
                    return Error::Filesystem {
                        path: temporary.clone(),
                        source,
                    };
                })?;

            match fs::hard_link(&temporary, &path) {
                Ok(()) => sync_directory(root)?,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(source) => {
                    return Err(Error::Filesystem {
                        path: path.clone(),
                        source,
                    });
                }
            }

            return Ok(());
        })();

        fs::remove_file(&temporary).map_err(|source| {
            return Error::Filesystem {
                path: temporary,
                source,
            };
        })?;

        result?;
    }

    let fd = open(
        &path,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
        Mode::empty(),
    )
    .map_err(|error| return nix_filesystem(&path, error))?;
    let mut file = File::from(fd);
    let before = file.metadata().map_err(|source| {
        return Error::Filesystem {
            path: path.clone(),
            source,
        };
    })?;

    if !before.is_file()
        || before.mode() & 0o777 != 0o600
        || before.uid() != geteuid().as_raw()
        || before.len() != 32
    {
        return Err(invalid_replay(
            "local verification-cache key must be an owner-owned 0600 regular 32-byte file",
        ));
    }

    let mut key = [0; 32];
    file.read_exact(&mut key).map_err(|source| {
        return Error::Filesystem {
            path: path.clone(),
            source,
        };
    })?;
    let after = file
        .metadata()
        .map_err(|source| return Error::Filesystem { path, source })?;

    if before.ctime() != after.ctime()
        || before.ctime_nsec() != after.ctime_nsec()
        || after.len() != 32
    {
        return Err(invalid_replay(
            "local verification-cache key changed while reading",
        ));
    }
    return Ok(key);
}
