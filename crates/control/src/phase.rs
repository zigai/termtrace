//! The one observation of a session's phase from its evidence and recorder.

use crate::{
    transport::{accepted, connect_socket, exchange_socket, ExchangeTiming},
    Error, Result,
};
use serde::de::DeserializeOwned;
use std::{
    fs::File,
    io::{ErrorKind, Read as _},
    ops::ControlFlow,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use termtrace_model::error::JsonError;
use termtrace_model::{
    execution::{
        layout::SessionLayout,
        session::{SessionCompletion, SessionManifest, SessionPhase},
    },
    protocol::control::{
        ControlCommand, ControlPayload, ControlRequest, DEFAULT_CONTROL_RESPONSE_TIMEOUT,
        MAX_CONTROL_MESSAGE_BYTES,
    },
};
use termtrace_process::{poll_until_backoff, ProcessIdentity};

/// A session's phase with the evidence that decided it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PhaseObservation {
    /// Observed phase.
    pub phase: SessionPhase,
    /// Why the session is not simply live or completed, when known.
    pub diagnostic: Option<String>,
    /// Identity of the recorder that answered, when the session is live.
    pub recorder: Option<ProcessIdentity>,
}

/// A request's outcome against a session that may have completed.
#[derive(Debug)]
pub enum Reached {
    /// The live actor answered.
    Live(Box<ControlPayload>),
    /// The session had completed, before the request or while it was failing.
    Completed(Box<SessionCompletion>),
}

/// Read published completion evidence after checking it names the manifest's session.
///
/// Returns `None` while no completion is published. Does not contact the recorder.
///
/// # Errors
///
/// Returns an error when completion or manifest evidence is unreadable or invalid,
/// or when completion names a different session.
pub fn read_completed(session: &Path) -> Result<Option<SessionCompletion>> {
    let layout = SessionLayout::new(session);
    let completion: SessionCompletion = match read_json_file(&layout.completion()) {
        Ok(completion) => completion,
        Err(Error::Filesystem { source, .. }) if source.kind() == ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };

    if read_manifest(session)?.session_id != completion.session_id {
        return Err(Error::CompletionIdentity {
            session: session.to_path_buf(),
        });
    }
    return Ok(Some(completion));
}

/// Whether valid completion evidence is published; unreadable evidence is not completion.
pub fn is_completed(session: &Path) -> bool {
    return matches!(read_completed(session), Ok(Some(_)));
}

/// Poll [`read_completed`] until completion is published or `grace` elapses.
///
/// # Errors
///
/// Returns the first evidence error reported by [`read_completed`].
fn wait_completed(session: &Path, grace: Duration) -> Result<Option<SessionCompletion>> {
    return poll_until_backoff(Instant::now() + grace, || {
        return read_completed(session);
    });
}

/// Observe a session's phase from its evidence and the recorder answering its control socket.
pub fn observe_phase(session: &Path) -> PhaseObservation {
    let manifest = match decided_by_evidence(session) {
        ControlFlow::Break(observation) => return observation,
        ControlFlow::Continue(manifest) => manifest,
    };

    if let Ok((_, credentials)) = connect_socket(
        session,
        &manifest.control_socket,
        &ExchangeTiming::Timeout(DEFAULT_CONTROL_RESPONSE_TIMEOUT),
    ) {
        return PhaseObservation {
            phase: SessionPhase::Live,
            diagnostic: None,
            recorder: u32::try_from(credentials.pid())
                .ok()
                .and_then(|pid| return ProcessIdentity::of(pid).ok()),
        };
    }
    return observed(
        SessionPhase::Incomplete,
        Some("session has no completion evidence and no reachable recorder".to_owned()),
    );
}

/// Return the identity of the recorder answering a session's control socket.
pub fn recorder_identity(session: &Path) -> Option<ProcessIdentity> {
    return observe_phase(session).recorder;
}

/// Send a request to the recorder's abstract socket `control_socket`, as published in the
/// session manifest, within `timing` unless the session has completed; a connection failure
/// that coincides with completion published within `grace` also reports completion.
///
/// # Errors
///
/// Returns the request error when the session did not complete, or an evidence error.
pub fn send_or_completed_socket(
    session: &Path,
    control_socket: &str,
    request: &ControlRequest,
    timing: ExchangeTiming,
    grace: Duration,
) -> Result<Reached> {
    if let Some(completion) = read_completed(session)? {
        return Ok(Reached::Completed(Box::new(completion)));
    }
    return match exchange_socket(session, control_socket, request, timing).and_then(accepted) {
        Ok(data) => Ok(Reached::Live(Box::new(data))),
        Err(error) if error.is_connection_failure() => {
            wait_completed(session, grace)?.map_or(Err(error), |completion| {
                return Ok(Reached::Completed(Box::new(completion)));
            })
        }
        Err(error) => Err(error),
    };
}

/// Send one command through [`send_or_completed_socket`].
///
/// # Errors
///
/// Returns the same errors as [`send_or_completed_socket`].
pub fn request_or_completed_socket(
    session: &Path,
    control_socket: &str,
    command: ControlCommand,
    grace: Duration,
) -> Result<Reached> {
    let timing = ExchangeTiming::Timeout(command.client_response_timeout());

    return send_or_completed_socket(
        session,
        control_socket,
        &ControlRequest::new(command),
        timing,
        grace,
    );
}

/// Phase decided by evidence alone; a published session without completion is `Incomplete`.
pub(crate) fn observe_evidence(session: &Path) -> PhaseObservation {
    return match decided_by_evidence(session) {
        ControlFlow::Break(observation) => observation,
        ControlFlow::Continue(_) => observed(SessionPhase::Incomplete, None),
    };
}

/// Phase decided without the recorder, or the published manifest naming the recorder that
/// must decide it.
fn decided_by_evidence(session: &Path) -> ControlFlow<PhaseObservation, SessionManifest> {
    if !session.is_dir() {
        return ControlFlow::Break(observed(
            SessionPhase::MissingEvidence,
            Some("session directory is missing or unreadable".to_owned()),
        ));
    }

    match read_completed(session) {
        Ok(Some(_)) => return ControlFlow::Break(observed(SessionPhase::Completed, None)),
        Ok(None) => {}
        Err(error @ Error::CompletionIdentity { .. }) => {
            return ControlFlow::Break(observed(
                SessionPhase::IdentityMismatch,
                Some(error.to_string()),
            ));
        }
        Err(error) => {
            return ControlFlow::Break(observed(
                SessionPhase::MissingEvidence,
                Some(error.to_string()),
            ));
        }
    }

    return match read_manifest(session) {
        Ok(manifest) => ControlFlow::Continue(manifest),
        Err(Error::Filesystem { source, .. }) if source.kind() == ErrorKind::NotFound => {
            ControlFlow::Break(observed(
                SessionPhase::Incomplete,
                Some("session manifest has not been published".to_owned()),
            ))
        }
        Err(error) => ControlFlow::Break(observed(
            SessionPhase::MissingEvidence,
            Some(error.to_string()),
        )),
    };
}

const fn observed(phase: SessionPhase, diagnostic: Option<String>) -> PhaseObservation {
    return PhaseObservation {
        phase,
        diagnostic,
        recorder: None,
    };
}

fn read_manifest(session: &Path) -> Result<SessionManifest> {
    return read_json_file(&SessionLayout::new(session).manifest());
}

pub(crate) fn read_json_file<T>(path: &Path) -> Result<T>
where
    T: DeserializeOwned,
{
    let filesystem = |source| {
        return Error::Filesystem {
            path: path.to_path_buf(),
            source,
        };
    };

    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| {
            return file
                .take(MAX_CONTROL_MESSAGE_BYTES + 1)
                .read_to_end(&mut bytes);
        })
        .map_err(filesystem)?;

    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_CONTROL_MESSAGE_BYTES {
        return Err(Error::InvalidProtocol {
            reason: format!("`{}` exceeds the client transport limit", path.display()),
            source: None,
        });
    }
    return serde_json::from_slice(&bytes).map_err(|source| {
        return Error::InvalidJson {
            path: PathBuf::from(path),
            json_path: "$".to_owned(),
            source: JsonError::new(source),
        };
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, fs};
    use tempfile::TempDir;
    use termtrace_model::{
        execution::{
            environment::ChildEnvironmentPolicy,
            event_log::{DurabilityPolicy, DurabilityRecord},
            layout,
            provenance::{
                ContentIdentityStatus, ExecutionProvenance, FileProvenance, KernelProvenance,
                ProvenancePolicy, RecorderProvenance, RuntimeProvenance,
            },
            session::{
                GeometryProvenance, ResourceLimits, SessionGeometry, COMPLETION_VALIDATION_VERSION,
                SESSION_COMPLETION_FORMAT, SESSION_COMPLETION_VERSION, SESSION_MANIFEST_FORMAT,
                SESSION_MANIFEST_VERSION,
            },
        },
        value::ByteString,
    };
    use uuid::Uuid;

    const SESSION_ID: Uuid = Uuid::from_u128(0x0001);
    const OTHER_SESSION_ID: Uuid = Uuid::from_u128(0x0002);

    fn file(requested: &[u8]) -> FileProvenance {
        return FileProvenance {
            requested: ByteString::from(requested),
            resolved: None,
            content_hash: None,
            content_identity: ContentIdentityStatus::NotRequested,
        };
    }

    fn write_manifest(session: &Path, session_id: Uuid) {
        let manifest = SessionManifest {
            failure_policy: Default::default(),
            format: SESSION_MANIFEST_FORMAT.to_owned(),
            version: SESSION_MANIFEST_VERSION,
            session_id,
            creation_alias: None,
            lineage: None,
            import_provenance: None,
            tmux_pane: None,
            started_unix_ns: 1_000_000,
            command: vec![ByteString::from(&b"true"[..])],
            working_directory: None,
            geometry: SessionGeometry {
                cols: 80,
                rows: 24,
                pixel_width: 720,
                pixel_height: 432,
            },
            geometry_provenance: GeometryProvenance::default(),
            ghostty_visual: None,
            visual_profile: None,
            child_environment: ChildEnvironmentPolicy::default(),
            execution_provenance: ExecutionProvenance {
                policy: ProvenancePolicy::default(),
                environment: BTreeMap::new(),
                executable: file(b"true"),
                invoked_file: None,
                runtime: RuntimeProvenance {
                    uid: 1000,
                    effective_uid: 1000,
                    gid: 1000,
                    effective_gid: 1000,
                    privileged: false,
                    umask: None,
                    kernel: KernelProvenance {
                        system: "Linux".to_owned(),
                        release: "test".to_owned(),
                        version: "test".to_owned(),
                        machine: "test".to_owned(),
                    },
                    recorder: RecorderProvenance {
                        version: "test".to_owned(),
                        source_revision: "test".to_owned(),
                        semantic_engine_revision: "test".to_owned(),
                        binary: file(b"termtrace"),
                    },
                },
            },
            termtrace_version: "test".to_owned(),
            operating_system: "linux".to_owned(),
            architecture: "test".to_owned(),
            event_log: layout::EVENT_LOG.to_owned(),
            control_socket: format!("termtrace-control-{session_id}"),
            request_journal: layout::MUTATION_JOURNAL.to_owned(),
            contains_sensitive_terminal_data: true,
            durability_policy: DurabilityPolicy::default(),
            resource_limits: ResourceLimits::default(),
        };

        fs::write(
            SessionLayout::new(session).manifest(),
            serde_json::to_vec(&manifest).expect("encode manifest"),
        )
        .expect("write manifest");
    }

    fn write_completion(session: &Path, session_id: Uuid) {
        let completion = SessionCompletion {
            format: SESSION_COMPLETION_FORMAT.to_owned(),
            version: SESSION_COMPLETION_VERSION,
            validation_version: COMPLETION_VALIDATION_VERSION,
            session_id,
            session_manifest_hash: "0".repeat(64),
            event_header_hash: "0".repeat(64),
            exit_code: Some(0),
            signal_name: None,
            output_bytes: 0,
            final_event_hash: "0".repeat(64),
            event_count: 2,
            terminal_event_seq: 1,
            durability: DurabilityRecord {
                policy: DurabilityPolicy::default(),
                maximum_observed_uncommitted_bytes: 0,
                maximum_observed_uncommitted_ns: 0,
                sync_count: 0,
                final_sync_completed: true,
            },
            resource_limit: None,
            failure: None,
        };

        fs::write(
            SessionLayout::new(session).completion(),
            serde_json::to_vec(&completion).expect("encode completion"),
        )
        .expect("write completion");
    }

    fn evidence_phase(session: &Path) -> Option<SessionPhase> {
        return match decided_by_evidence(session) {
            ControlFlow::Break(observation) => Some(observation.phase),
            ControlFlow::Continue(_) => None,
        };
    }

    #[test]
    fn completion_naming_the_manifest_session_is_completed() {
        let temporary = TempDir::new().expect("temporary directory");
        write_manifest(temporary.path(), SESSION_ID);
        write_completion(temporary.path(), SESSION_ID);
        assert_eq!(
            evidence_phase(temporary.path()),
            Some(SessionPhase::Completed)
        );
    }

    #[test]
    fn completion_naming_another_session_is_an_identity_mismatch() {
        let temporary = TempDir::new().expect("temporary directory");
        write_manifest(temporary.path(), SESSION_ID);
        write_completion(temporary.path(), OTHER_SESSION_ID);
        assert_eq!(
            evidence_phase(temporary.path()),
            Some(SessionPhase::IdentityMismatch)
        );
    }

    #[test]
    fn corrupt_manifest_is_missing_evidence() {
        let temporary = TempDir::new().expect("temporary directory");
        fs::write(SessionLayout::new(temporary.path()).manifest(), b"{").expect("write");
        assert_eq!(
            evidence_phase(temporary.path()),
            Some(SessionPhase::MissingEvidence)
        );
    }

    #[test]
    fn published_manifest_without_completion_is_left_to_the_recorder() {
        let temporary = TempDir::new().expect("temporary directory");
        write_manifest(temporary.path(), SESSION_ID);
        assert_eq!(evidence_phase(temporary.path()), None);
        assert_eq!(
            observe_evidence(temporary.path()),
            observed(SessionPhase::Incomplete, None)
        );
    }

    #[test]
    fn missing_directory_is_missing_evidence() {
        let temporary = TempDir::new().expect("temporary directory");
        let observation = observe_phase(&temporary.path().join("absent"));
        assert_eq!(observation.phase, SessionPhase::MissingEvidence);
    }

    #[test]
    fn unpublished_manifest_is_incomplete_without_contacting_a_recorder() {
        let temporary = TempDir::new().expect("temporary directory");
        let observation = observe_phase(temporary.path());
        assert_eq!(observation.phase, SessionPhase::Incomplete);
        assert_eq!(observation.recorder, None);
        assert!(read_completed(temporary.path())
            .expect("no evidence")
            .is_none());
    }

    #[test]
    fn unreadable_completion_is_missing_evidence() {
        let temporary = TempDir::new().expect("temporary directory");
        fs::write(SessionLayout::new(temporary.path()).completion(), b"{").expect("write");
        assert_eq!(
            observe_phase(temporary.path()).phase,
            SessionPhase::MissingEvidence
        );
    }
}
