use super::*;
use directories::BaseDirs;
use termtrace_model::error::format_error_chain;
use termtrace_model::error::JsonError;

impl SessionRegistry {
    fn named_record(&self, alias: &str) -> Result<RegistryRecord> {
        return match inspect_registry_record_nofollow(&self.entry_path(alias))? {
            RegistryRecordState::Current(record) => Ok(record),
            RegistryRecordState::Missing => Err(Error::SessionNotFound {
                name: alias.to_owned(),
            }),
            RegistryRecordState::Stale => Err(stale_name_error(alias)),
        };
    }

    /// Open the default owner-only session registry.
    ///
    /// [`STATE_DIR_ENV`] overrides the platform user state directory.
    ///
    /// # Errors
    ///
    /// Returns an error when no state root can be selected or an existing root
    /// is not an owner-only real directory.
    pub fn open_default() -> Result<Self> {
        let root = Self::default_state_root()?;
        return Self::open(root);
    }

    /// Select the default state root without creating it.
    ///
    /// [`STATE_DIR_ENV`] overrides the platform user state directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the platform user state directory is unavailable.
    pub fn default_state_root() -> Result<PathBuf> {
        if let Some(path) = env::var_os(STATE_DIR_ENV) {
            return Ok(PathBuf::from(path));
        }

        let state_home = BaseDirs::new()
            .and_then(|dirs| {
                return dirs.state_dir().map(Path::to_path_buf);
            })
            .ok_or_else(|| {
                return registry_error(
                    "select registry state root",
                    "platform user state directory is unavailable",
                );
            })?;

        return Ok(state_home.join("termtrace"));
    }

    /// Directories beneath `state_root` that must be owner-only, outermost first.
    #[must_use]
    pub fn owner_directories(state_root: &Path) -> [PathBuf; 4] {
        return [
            state_root.to_path_buf(),
            state_root.join(REGISTRY_DIRECTORY),
            state_root.join(SESSIONS_DIRECTORY),
            state_root.join(SUPERVISOR_DIRECTORY),
        ];
    }

    /// Check that an existing `path` is a real directory owned by the current user with
    /// mode `0700`, without creating or changing anything.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Filesystem`] when `path` cannot be inspected and
    /// [`Error::InsecureArtifactDirectory`] when it is not owner-only.
    pub fn validate_owner_directory(path: &Path) -> Result<()> {
        let metadata = fs::symlink_metadata(path).map_err(|source| {
            return Error::Filesystem {
                path: path.to_path_buf(),
                source,
            };
        })?;

        let mode = metadata.mode() & 0o777;

        if metadata.file_type().is_symlink()
            || !metadata.file_type().is_dir()
            || metadata.uid() != getuid().as_raw()
            || mode != 0o700
        {
            return Err(Error::InsecureArtifactDirectory {
                path: path.to_path_buf(),
                owner_uid: metadata.uid(),
                mode,
            });
        }
        return Ok(());
    }

    /// Open or securely initialize a registry beneath an explicit state root.
    ///
    /// # Errors
    ///
    /// Returns an error when directories cannot be created or do not have
    /// owner-only ownership and permissions.
    pub fn open(state_root: impl AsRef<Path>) -> Result<Self> {
        let state_root = state_root.as_ref();
        ensure_owner_directory(state_root)?;
        let directory = state_root.join(REGISTRY_DIRECTORY);
        ensure_owner_directory(&directory)?;

        return Ok(Self {
            state_root: state_root.to_path_buf(),
            directory,
        });
    }

    /// Return the secured state root used for managed session allocation.
    pub fn state_root(&self) -> &Path {
        return &self.state_root;
    }

    /// Atomically retarget an alias when its current immutable session ID matches.
    ///
    /// # Errors
    ///
    /// Returns an error when `alias` is invalid, the caller no longer owns the alias, or successor
    /// validation or publication fails.
    pub fn retarget(
        &self,
        alias: &str,
        expected_session_id: Uuid,
        successor: &Path,
    ) -> Result<RegistryEntry> {
        validate_alias(alias)?;

        let _lock = self.lock()?;
        let path = self.entry_path(alias);
        let current = read_entry_nofollow(&path)?;

        if current.alias != alias || current.session_id != expected_session_id {
            return Err(registry_error(
                "retarget session alias",
                "alias owner changed before successor publication",
            ));
        }

        let entry = self.entry_for(alias, successor)?;
        let encoded = self.encode_entry(&entry)?;
        let temporary = self
            .directory
            .join(format!(".{alias}.{}.tmp", Uuid::now_v7()));

        write_secure(&temporary, &encoded)?;

        if let Err(source) = fs::rename(&temporary, &path) {
            let _cleanup = fs::remove_file(&temporary);

            return Err(Error::Filesystem { path, source });
        }

        sync_parent_directory(&path)?;

        return Ok(entry);
    }

    /// Validate that an alias is well formed and currently unbound.
    ///
    /// A record whose session is no longer live, stale, or an expired reservation is removed.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid aliases or names held by a live session or a starting one.
    pub fn ensure_available(&self, alias: &str) -> Result<()> {
        validate_alias(alias)?;

        let _lock = self.lock()?;
        return self.reclaim_name(alias, "reserve session alias");
    }

    /// Resolve and validate an alias against its canonical session manifest.
    ///
    /// # Errors
    ///
    /// Returns an error when the entry is missing, insecure, malformed,
    /// incompatible, or no longer names the registered immutable session ID.
    pub fn resolve(&self, alias: &str) -> Result<RegistryEntry> {
        validate_alias(alias)?;
        let entry = match self.named_record(alias)? {
            RegistryRecord::Entry(entry) => entry,
            RegistryRecord::Reservation(_) => {
                return Err(registry_error(
                    "resolve registry entry",
                    "alias startup reservation is still pending",
                ));
            }
        };

        if entry.format != REGISTRY_ENTRY_FORMAT
            || entry.version != REGISTRY_ENTRY_VERSION
            || entry.alias != alias
            || entry.control_protocol_version != CONTROL_PROTOCOL_VERSION
            || entry.recorder_pid.is_some() != entry.recorder_process_start_ticks.is_some()
        {
            return Err(registry_error(
                "resolve registry entry",
                "entry format, alias, protocol, or process identity is incompatible",
            ));
        }

        let session = entry.session_path();
        SessionRegistry::validate_owner_directory(&session)?;
        let canonical = session.canonicalize().map_err(|source| {
            return Error::Filesystem {
                path: session.clone(),
                source,
            };
        })?;

        if canonical.as_os_str().as_bytes() != entry.canonical_session.as_bytes() {
            return Err(registry_error(
                "resolve registry entry",
                "canonical session path changed after registration",
            ));
        }

        let manifest = read_manifest(&canonical)?;

        if manifest.session_id != entry.session_id {
            return Err(registry_error(
                "resolve registry entry",
                "session manifest identity no longer matches the registry binding",
            ));
        }
        return Ok(entry);
    }

    /// Resolve a named session without discarding pending or unhealthy lifecycle state.
    ///
    /// # Errors
    ///
    /// Returns an error when the registry record itself is missing, insecure, or malformed.
    pub fn resolve_lifecycle(&self, alias: &str) -> Result<RegistrySessionResolution> {
        validate_alias(alias)?;
        let record = self.named_record(alias)?;

        return match record {
            RegistryRecord::Entry(entry) => {
                let row = inspect_entry(&entry);

                Ok(RegistrySessionResolution {
                    session: entry.session_path(),
                    lifecycle: row.lifecycle,
                    diagnostic: row.diagnostic,
                })
            }
            RegistryRecord::Reservation(reservation) => {
                if !is_valid(alias, &reservation) {
                    return Ok(RegistrySessionResolution {
                        session: reservation.session_path(),
                        lifecycle: SessionPhase::Incompatible,
                        diagnostic: Some("alias startup reservation is incompatible".to_owned()),
                    });
                }

                let expired = reservation.lease_expires_unix_ns <= system_time_unix_ns()?;

                Ok(RegistrySessionResolution {
                    session: reservation.session_path(),
                    lifecycle: if expired { SessionPhase::Stale } else { SessionPhase::Incomplete },
                    diagnostic: Some(if expired {
                        "alias startup reservation lease expired before promotion".to_owned()
                    } else {
                        "alias startup reservation is pending promotion".to_owned()
                    }),
                })
            }
        };
    }

    /// List live aliases, or every alias when `include_all` is true, newest first.
    ///
    /// # Errors
    ///
    /// Returns an error when the registry directory or an entry cannot be read
    /// securely. Broken session evidence is represented as a lifecycle row, and stale records
    /// from another registry format are skipped.
    pub fn list(&self, include_all: bool) -> Result<Vec<RegistryListEntry>> {
        let mut rows = Vec::new();
        for item in fs::read_dir(&self.directory).map_err(|source| {
            return Error::Filesystem {
                path: self.directory.clone(),
                source,
            };
        })? {
            let item = item.map_err(|source| {
                return Error::Filesystem {
                    path: self.directory.clone(),
                    source,
                };
            })?;

            let path = item.path();
            if path.extension() != Some(OsStr::new("json")) {
                continue;
            }

            let entry = match inspect_registry_record_nofollow(&path) {
                Ok(RegistryRecordState::Current(RegistryRecord::Entry(entry))) => entry,
                Ok(
                    RegistryRecordState::Missing
                    | RegistryRecordState::Stale
                    | RegistryRecordState::Current(RegistryRecord::Reservation(_)),
                )
                | Err(_) => continue,
            };

            let row = inspect_entry(&entry);

            if include_all || row.lifecycle == SessionPhase::Live {
                rows.push(row);
            }
        }

        rows.sort_by(|left, right| {
            return right
                .registered_unix_ns
                .cmp(&left.registered_unix_ns)
                .then_with(|| return left.alias.cmp(&right.alias));
        });
        return Ok(rows);
    }

    /// Remove only a valid registry binding and preserve its session directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the alias or entry is invalid or removal cannot be
    /// durably published.
    pub fn remove(&self, alias: &str) -> Result<RegistryEntry> {
        validate_alias(alias)?;

        let _lock = self.lock()?;
        let path = self.entry_path(alias);
        let entry = read_entry_nofollow(&path)?;

        if entry.alias != alias {
            return Err(registry_error(
                "remove registry entry",
                "entry alias does not match its filename",
            ));
        }

        fs::remove_file(&path).map_err(|source| {
            return Error::Filesystem {
                path: path.clone(),
                source,
            };
        })?;

        sync_parent_directory(&path)?;

        return Ok(entry);
    }

    pub(super) fn entry_path(&self, alias: &str) -> PathBuf {
        return self.directory.join(format!("{alias}.json"));
    }

    pub(super) fn entry_for(&self, alias: &str, session: &Path) -> Result<RegistryEntry> {
        SessionRegistry::validate_owner_directory(session)?;
        let canonical = session.canonicalize().map_err(|source| {
            return Error::Filesystem {
                path: session.to_path_buf(),
                source,
            };
        })?;

        SessionRegistry::validate_owner_directory(&canonical)?;

        let manifest = read_manifest(&canonical)?;
        if manifest.format != SESSION_MANIFEST_FORMAT
            || manifest.version != manifest.expected_version()
        {
            return Err(registry_error(
                "publish session alias",
                "session manifest format is unsupported by this registry build",
            ));
        }

        let registered_unix_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|source| return Error::ClockBeforeEpoch { source })?
            .as_nanos();

        let recorder = recorder_identity(&canonical);

        return Ok(RegistryEntry {
            format: REGISTRY_ENTRY_FORMAT.to_owned(),
            version: REGISTRY_ENTRY_VERSION,
            alias: alias.to_owned(),
            canonical_session: ByteString::from(canonical.as_os_str().as_bytes()),
            session_id: manifest.session_id,
            recorder_pid: recorder.map(|identity| return identity.pid),
            recorder_process_start_ticks: recorder.map(|identity| return identity.start_ticks),
            control_protocol_version: CONTROL_PROTOCOL_VERSION,
            registered_unix_ns,
        });
    }

    fn encode_record(&self, alias: &str, value: &impl serde::Serialize) -> Result<Vec<u8>> {
        return serde_json::to_vec_pretty(value).map_err(|source| {
            return Error::InvalidJson {
                path: self.entry_path(alias),
                json_path: "$".to_owned(),
                source: JsonError::new(source),
            };
        });
    }

    pub(super) fn encode_entry(&self, entry: &RegistryEntry) -> Result<Vec<u8>> {
        return self.encode_record(&entry.alias, entry);
    }

    pub(super) fn encode_reservation(&self, reservation: &AliasReservation) -> Result<Vec<u8>> {
        return self.encode_record(&reservation.alias, reservation);
    }

    pub(super) fn lock(&self) -> Result<ExclusiveLock> {
        let path = self.directory.join(".registry.lock");

        return ExclusiveLock::acquire(&path).map_err(|source| {
            return Error::Filesystem { path, source };
        });
    }
}

pub(super) fn inspect_entry(entry: &RegistryEntry) -> RegistryListEntry {
    let mut row = RegistryListEntry {
        alias: entry.alias.clone(),
        canonical_session: entry.canonical_session.clone(),
        session_id: entry.session_id,
        command: None,
        working_directory: None,
        geometry: None,
        started_unix_ns: None,
        registered_unix_ns: entry.registered_unix_ns,
        lifecycle: SessionPhase::MissingEvidence,
        diagnostic: None,
    };

    if entry.format != REGISTRY_ENTRY_FORMAT
        || entry.version != REGISTRY_ENTRY_VERSION
        || entry.control_protocol_version != CONTROL_PROTOCOL_VERSION
        || entry.recorder_pid.is_some() != entry.recorder_process_start_ticks.is_some()
    {
        row.lifecycle = SessionPhase::Incompatible;
        row.diagnostic =
            Some("registry format, protocol, or process identity is incompatible".to_owned());
        return row;
    }

    let session = entry.session_path();
    if let Err(error) = SessionRegistry::validate_owner_directory(&session) {
        row.diagnostic = Some(format_error_chain(&error));
        return row;
    }

    let canonical = match session.canonicalize() {
        Ok(path) if path.as_os_str().as_bytes() == entry.canonical_session.as_bytes() => path,
        Ok(_) => {
            row.diagnostic = Some("canonical session path changed after registration".to_owned());
            return row;
        }
        Err(error) => {
            row.diagnostic = Some(format_error_chain(&error));
            return row;
        }
    };

    let manifest = match read_manifest(&canonical) {
        Ok(manifest) => manifest,
        Err(error) => {
            row.diagnostic = Some(format_error_chain(&error));
            return row;
        }
    };
    row.command = Some(manifest.command.clone());

    row.working_directory
        .clone_from(&manifest.working_directory);

    row.geometry = Some(manifest.geometry.clone());
    row.started_unix_ns = Some(manifest.started_unix_ns);

    if manifest.session_id != entry.session_id {
        row.lifecycle = SessionPhase::IdentityMismatch;
        row.diagnostic = Some("manifest session ID differs from registry binding".to_owned());
        return row;
    }

    let observation = observe_phase(&canonical);
    row.lifecycle = observation.phase;
    row.diagnostic = observation.diagnostic;

    if let Some(recorded) = entry.recorder_pid.zip(entry.recorder_process_start_ticks)
        && matches!(row.lifecycle, SessionPhase::Live | SessionPhase::Incomplete)
        && observation
            .recorder
            .map(|identity| return (identity.pid, identity.start_ticks))
            != Some(recorded)
    {
        row.lifecycle = SessionPhase::Stale;
        row.diagnostic = Some("recorder PID/start identity or control socket is stale".to_owned());
    }

    return row;
}

pub(super) fn ensure_owner_directory(path: &Path) -> Result<()> {
    if path.exists() {
        return SessionRegistry::validate_owner_directory(path);
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| {
            return Error::Filesystem {
                path: parent.to_path_buf(),
                source,
            };
        })?;
    }

    // A concurrent start validates this directory as soon as it exists, so it is created
    // with its final mode instead of being narrowed afterwards.
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(source) if source.kind() == ErrorKind::AlreadyExists => {
            return SessionRegistry::validate_owner_directory(path);
        }
        Err(source) => {
            return Err(Error::Filesystem {
                path: path.to_path_buf(),
                source,
            });
        }
    }

    // The process umask can only have cleared bits of the requested mode.
    fs::set_permissions(path, Permissions::from_mode(0o700)).map_err(|source| {
        return Error::Filesystem {
            path: path.to_path_buf(),
            source,
        };
    })?;

    sync_parent_directory(path)?;
    return SessionRegistry::validate_owner_directory(path);
}

pub(super) fn read_registry_bytes_nofollow(path: &Path) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(path)
        .map_err(|source| {
            return Error::Filesystem {
                path: path.to_path_buf(),
                source,
            };
        })?;

    validate_entry_file(path, &file)?;

    let mut bytes = Vec::new();
    BufReader::new(file)
        .read_to_end(&mut bytes)
        .map_err(|source| {
            return Error::Filesystem {
                path: path.to_path_buf(),
                source,
            };
        })?;
    return Ok(bytes);
}

pub(super) fn read_registry_record_nofollow(path: &Path) -> Result<RegistryRecord> {
    let bytes = read_registry_bytes_nofollow(path)?;

    return serde_json::from_slice(&bytes).map_err(|source| {
        return Error::InvalidJson {
            path: path.to_path_buf(),
            json_path: "$".to_owned(),
            source: JsonError::new(source),
        };
    });
}

/// Read one alias record, separating absent and stale records from unreadable ones.
pub(super) fn inspect_registry_record_nofollow(path: &Path) -> Result<RegistryRecordState> {
    let bytes = match read_registry_bytes_nofollow(path) {
        Ok(bytes) => bytes,
        Err(Error::Filesystem { source, .. }) if source.kind() == ErrorKind::NotFound => {
            return Ok(RegistryRecordState::Missing);
        }
        Err(error) => return Err(error),
    };

    return match serde_json::from_slice(&bytes) {
        Ok(record) => Ok(RegistryRecordState::Current(record)),
        Err(source) => match record_identity(&bytes) {
            Some(identity) => match RegistryRecordKind::of(&identity.format, identity.version) {
                Some(_) => Err(Error::InvalidJson {
                    path: path.to_path_buf(),
                    json_path: "$".to_owned(),
                    source: JsonError::new(source),
                }),
                None => Ok(RegistryRecordState::Stale),
            },
            None => Err(Error::InvalidJson {
                path: path.to_path_buf(),
                json_path: "$".to_owned(),
                source: JsonError::new(source),
            }),
        },
    };
}

#[derive(serde::Deserialize)]
struct RecordIdentity {
    format: String,
    version: u32,
}

fn record_identity(bytes: &[u8]) -> Option<RecordIdentity> {
    return serde_json::from_slice(bytes).ok();
}

pub(super) fn stale_name_error(alias: &str) -> Error {
    return registry_error(
        "resolve session alias",
        format!(
            "session name `{alias}` belongs to a recording from an older termtrace version; start a new session"
        ),
    );
}

pub(super) fn read_entry_nofollow(path: &Path) -> Result<RegistryEntry> {
    return match read_registry_record_nofollow(path)? {
        RegistryRecord::Entry(entry) => Ok(entry),
        RegistryRecord::Reservation(_) => Err(registry_error(
            "read registry entry",
            "alias startup reservation is still pending",
        )),
    };
}

pub(super) fn validate_entry_file(path: &Path, file: &File) -> Result<()> {
    let metadata = file.metadata().map_err(|source| {
        return Error::Filesystem {
            path: path.to_path_buf(),
            source,
        };
    })?;

    if !metadata.is_file()
        || metadata.uid() != getuid().as_raw()
        || metadata.mode() & 0o777 != 0o600
    {
        return Err(registry_error(
            "validate registry entry",
            "entry must be an owner-owned regular file with mode 0600",
        ));
    }
    return Ok(());
}

pub(super) fn sync_directory(path: &Path) -> Result<()> {
    let directory = File::open(path).map_err(|source| {
        return Error::Filesystem {
            path: path.to_path_buf(),
            source,
        };
    })?;

    return directory.sync_all().map_err(|source| {
        return Error::Filesystem {
            path: path.to_path_buf(),
            source,
        };
    });
}

pub(super) fn sync_parent_directory(path: &Path) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        return registry_error("sync registry parent", "path has no parent directory");
    })?;
    return sync_directory(parent);
}

pub(super) fn registry_error(operation: &'static str, reason: impl Into<String>) -> Error {
    return Error::terminal(operation, reason);
}
