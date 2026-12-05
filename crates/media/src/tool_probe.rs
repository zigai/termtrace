use std::{
    collections::HashMap,
    fs,
    os::unix::fs::MetadataExt as _,
    path::PathBuf,
    sync::{Mutex, OnceLock, PoisonError},
};
use termtrace_process::find_executable;

#[derive(Clone, PartialEq, Eq, Hash)]
struct ToolIdentity {
    path: PathBuf,
    device: u64,
    inode: u64,
    modified_seconds: i64,
    modified_nanoseconds: i64,
    length: u64,
}

type ProbeKey = (Vec<ToolIdentity>, &'static str, String);

static PROBES: OnceLock<Mutex<HashMap<ProbeKey, Vec<u8>>>> = OnceLock::new();

fn identity(program: &str) -> Option<ToolIdentity> {
    let path = find_executable(program)?;
    let metadata = fs::metadata(&path).ok()?;

    return Some(ToolIdentity {
        path,
        device: metadata.dev(),
        inode: metadata.ino(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
        length: metadata.len(),
    });
}

// Successful output is reused only while every named program still resolves through `PATH`
// to the same file identity, so replaced or overridden tools are probed again.
pub(crate) fn cached_probe<E>(
    programs: &[&str],
    probe: &'static str,
    detail: &str,
    run: impl FnOnce() -> Result<Vec<u8>, E>,
) -> Result<Vec<u8>, E> {
    let Some(identities) = programs
        .iter()
        .map(|program| return identity(program))
        .collect::<Option<Vec<_>>>()
    else {
        return run();
    };
    let key = (identities, probe, detail.to_owned());
    let probes = PROBES.get_or_init(|| return Mutex::new(HashMap::new()));

    if let Some(output) = probes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
    {
        return Ok(output.clone());
    }

    let output = run()?;

    probes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key, output.clone());
    return Ok(output);
}
