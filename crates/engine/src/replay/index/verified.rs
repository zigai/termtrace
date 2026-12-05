use super::super::trust::{
    entry_identity, publish_private_record, read_private_record, FileIdentity, ValidatedSession,
};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;
use termtrace_model::{artifact::metadata::ArtifactMember, execution::layout};

const VERIFIED_INDEX_RECORD: &str = "derived-verification.json";
const VERIFIED_INDEX_VERSION: u32 = 1;

// A full catalog and member verification of the default index, remembered by the kernel identity
// of every file it read. The record is authenticated like session validation records, so a hit
// means the verified bytes are still the ones on disk.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifiedIndex {
    version: u32,
    session_manifest_hash: String,
    final_event_hash: Option<String>,
    files: Vec<(String, FileIdentity)>,
}

#[derive(Serialize)]
struct VerifiedIndexRef<'record> {
    version: u32,
    session_manifest_hash: &'record str,
    final_event_hash: Option<&'record str>,
    files: &'record [(String, FileIdentity)],
}

// The session-relative entries whose identities pin a verified default index: the catalog, the
// index directory (so added members are noticed), its manifest, and every manifest member.
pub(super) fn verified_entries(members: &[ArtifactMember]) -> Vec<String> {
    let mut entries = vec![
        layout::ARTIFACT_ROOT_LOG.to_owned(),
        layout::DERIVED.to_owned(),
        format!("{}/{}", layout::DERIVED, super::INDEX_MANIFEST),
    ];
    entries.extend(
        members
            .iter()
            .map(|member| return format!("{}/{}", layout::DERIVED, member.path)),
    );
    return entries;
}

pub(super) fn capture(session: &Path, entries: Vec<String>) -> Result<Vec<(String, FileIdentity)>> {
    return entries
        .into_iter()
        .map(|entry| {
            let identity = entry_identity(&session.join(&entry))?;

            return Ok((entry, identity.file));
        })
        .collect();
}

// Whether an authenticated record says the default index with this manifest identity was
// verified for the same source binding, and every file it covered is unchanged.
pub(super) fn is_verified(
    session: &Path,
    session_manifest_hash: &str,
    final_event_hash: Option<&str>,
    manifest: &FileIdentity,
) -> bool {
    let record = match read_private_record::<VerifiedIndex>(session, VERIFIED_INDEX_RECORD) {
        Ok(Some(record)) => record,
        Ok(None) => return false,
        Err(error) => {
            tracing::debug!(session = %session.display(), %error, "derived index verification record is stale");

            return false;
        }
    };

    let manifest_entry = format!("{}/{}", layout::DERIVED, super::INDEX_MANIFEST);

    return record.version == VERIFIED_INDEX_VERSION
        && record.session_manifest_hash == session_manifest_hash
        && record.final_event_hash.as_deref() == final_event_hash
        && record
            .files
            .iter()
            .any(|(entry, identity)| return *entry == manifest_entry && identity == manifest)
        && record.files.iter().all(|(entry, identity)| {
            return entry_identity(&session.join(entry))
                .is_ok_and(|current| return current.file == *identity);
        });
}

pub(super) fn publish(
    validated: &ValidatedSession,
    session_manifest_hash: &str,
    final_event_hash: Option<&str>,
    files: &[(String, FileIdentity)],
) {
    let record = VerifiedIndexRef {
        version: VERIFIED_INDEX_VERSION,
        session_manifest_hash,
        final_event_hash,
        files,
    };

    if let Err(error) = publish_private_record(validated, VERIFIED_INDEX_RECORD, &record) {
        tracing::warn!(session = %validated.root().display(), %error, "could not record derived index verification");
    }
}
