use super::super::invalid_replay;
use super::super::trust::{
    open_directory, publish_private_record, read_private_record, relative_entry_identity_at,
    validate_unique_relative_paths, FileIdentity, ValidatedSession,
};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};
use termtrace_model::{artifact::metadata::ArtifactMember, execution::layout};

const VERIFIED_INDEX_RECORD: &str = "derived-verification.json";
const VERIFIED_INDEX_VERSION: u32 = 1;

// Remembers a full index verification by the file identities it read; authenticated like
// session validation records.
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
pub(super) fn verified_entries(members: &[ArtifactMember]) -> Result<Vec<String>> {
    validate_unique_relative_paths(members.iter().map(|member| return member.path.as_str()))?;
    if members
        .iter()
        .any(|member| return member.path == super::INDEX_MANIFEST)
    {
        return Err(invalid_replay(
            "artifact manifest cannot list itself as a member",
        ));
    }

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
    return Ok(entries);
}

pub(super) fn capture(session: &Path, entries: &[String]) -> Result<Vec<(String, FileIdentity)>> {
    let session_fd = open_directory(session)?;
    return entries
        .iter()
        .map(|entry| {
            let expect_directory = entry == layout::DERIVED;
            let identity =
                relative_entry_identity_at(&session_fd, session, entry, expect_directory)?;

            return Ok((entry.clone(), identity));
        })
        .collect();
}

pub(super) fn member_identities(
    files: &[(String, FileIdentity)],
) -> BTreeMap<String, FileIdentity> {
    let prefix = format!("{}/", layout::DERIVED);
    return files
        .iter()
        .filter_map(|(entry, identity)| {
            let member = entry.strip_prefix(&prefix)?;
            if member == super::INDEX_MANIFEST {
                return None;
            }
            return Some((member.to_owned(), identity.clone()));
        })
        .collect();
}

// Whether an authenticated record says the default index with this manifest identity was
// verified for the same source binding, and every file it covered is unchanged.
pub(super) fn verified_members(
    session: &Path,
    session_manifest_hash: &str,
    final_event_hash: Option<&str>,
    manifest: &FileIdentity,
) -> Option<BTreeMap<String, FileIdentity>> {
    let record = match read_private_record::<VerifiedIndex>(session, VERIFIED_INDEX_RECORD) {
        Ok(Some(record)) => record,
        Ok(None) => return None,
        Err(error) => {
            tracing::debug!(session = %session.display(), %error, "derived index verification record is stale");

            return None;
        }
    };

    let manifest_entry = format!("{}/{}", layout::DERIVED, super::INDEX_MANIFEST);

    if record.version != VERIFIED_INDEX_VERSION
        || record.session_manifest_hash != session_manifest_hash
        || record.final_event_hash.as_deref() != final_event_hash
        || !record
            .files
            .iter()
            .any(|(entry, identity)| return *entry == manifest_entry && identity == manifest)
    {
        return None;
    }

    if validate_unique_relative_paths(record.files.iter().map(|(entry, _)| return entry.as_str()))
        .is_err()
    {
        return None;
    }

    let session_fd = open_directory(session).ok()?;
    let all_unchanged = record.files.iter().all(|(entry, identity)| {
        let expect_directory = entry == layout::DERIVED;
        return relative_entry_identity_at(&session_fd, session, entry, expect_directory)
            .is_ok_and(|current| return current == *identity);
    });

    if !all_unchanged {
        return None;
    }
    return Some(member_identities(&record.files));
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
