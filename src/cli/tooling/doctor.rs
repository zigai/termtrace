use crate::cli::tooling::args::DoctorArgs;
use encore_cli::{
    cli::EXIT_ERROR,
    doctor::{check_path_copies, CheckSpec, DirPath, Doctor, Fix, Outcome, Paths, Repair},
    run::Failure,
    version::VersionInfo,
};
use miette::{IntoDiagnostic as _, Result};
use nix::unistd::getuid;
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    flag,
};
use std::result::Result as StdResult;
use std::{
    collections::BTreeSet,
    env,
    ffi::OsString,
    fs::{self, Permissions},
    io::{self, ErrorKind},
    os::unix::{
        ffi::OsStringExt as _,
        fs::{MetadataExt as _, PermissionsExt as _},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    thread,
};
use tempfile::Builder as TempBuilder;
use termtrace_engine::{
    recording::{record_with_output, RecordOptions},
    registry::{SessionRegistry, STATE_DIR_ENV},
};
use termtrace_evidence::{event_log::DurabilityPolicy, session::verify_session};
use termtrace_model::error::format_error_chain;
use termtrace_model::execution::{
    environment::EnvironmentSpec,
    event::TerminalColors,
    provenance::ProvenancePolicy,
    session::{GeometryProvenance, RecordingFailurePolicy, ResourceLimits, VerificationLevel},
};
use termtrace_model::protocol::capability::{
    capability_tools, Capability, CapabilityStatus, CAPABILITY_IDS, CORE_CAPABILITY,
    NATIVE_SCREENSHOT_CAPABILITY, NATIVE_VIDEO_CAPABILITY, PRESENTATION_CAPABILITY,
    SEMANTIC_CAPABILITY, SEMANTIC_VIDEO_CAPABILITY,
};
use termtrace_process::{find_executable, is_executable};
use termtrace_service::system::SystemService;
use termtrace_tmux::{
    artifact::TmuxSocket,
    client::TmuxClient,
    options::{self as tmux_options, INTEGRATION_VERSION, WRAPPER_BINARY_ENV},
};

const INSTALL: &str = "Install";
const DEPENDENCIES: &str = "Dependencies";
const STATE: &str = "State";
const CAPABILITIES: &str = "Capabilities";
const SMOKE: &str = "Smoke";
const STATE_ROOT_ID: &str = "state.root";
const ALIASES_ID: &str = "state.aliases";
const DOCTOR_FIX: &str = "termtrace doctor --fix";

const DEFAULT_PATH_CAPABILITIES: &[&str] = &[
    NATIVE_SCREENSHOT_CAPABILITY,
    NATIVE_VIDEO_CAPABILITY,
    PRESENTATION_CAPABILITY,
];

const ENVIRONMENT: &[&str] = &[
    STATE_DIR_ENV,
    "TERMTRACE_LOG",
    "TERMTRACE_SESSION",
    "TERMTRACE_DPI",
    "TERMTRACE_SCALE",
    "TERMTRACE_DISPLAY_SCALE",
    "TERMTRACE_INDEX_FPS",
    "TERMTRACE_INDEX_SAMPLING_STRIDE_NS",
    WRAPPER_BINARY_ENV,
];

pub(in crate::cli) fn run_doctor(arguments: &DoctorArgs) -> StdResult<(), Failure> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicUsize::new(0));

    for signal in [SIGINT, SIGTERM] {
        flag::register(signal, Arc::clone(&cancelled))?;
        flag::register_usize(signal, Arc::clone(&received), usize::try_from(signal)?)?;
    }

    let required: BTreeSet<&str> = arguments.require.iter().map(String::as_str).collect();
    let (capabilities, smoke) = thread::scope(|scope| {
        let smoke = scope.spawn(record_smoke);
        let capabilities = SystemService::probe_capabilities(&cancelled);

        return (
            capabilities,
            smoke.join().unwrap_or_else(|_| {
                return Err(miette::miette!("the smoke recording panicked"));
            }),
        );
    });

    let signal = received.load(Ordering::SeqCst);
    if signal != 0 {
        return Err(Failure::silent(
            i32::try_from(128 + signal).unwrap_or(EXIT_ERROR),
        ));
    }

    let tools = dependency_tools();
    let mut doctor = doctor().check(fixed_check(
        "install.path",
        INSTALL,
        check_path_copies("termtrace").into(),
    ));

    for tool in &tools {
        let (id, outcome) = dependency_check(tool, &required);
        doctor = doctor.check(fixed_check(id, DEPENDENCIES, outcome));
    }

    doctor = doctor.check(state_check()).check(aliases_check());

    if let Some(outcome) = tmux_integration_check(&tools) {
        doctor = doctor.check(fixed_check("state.tmux-integration", STATE, outcome));
    }

    for capability in &capabilities.capabilities {
        let outcome = capability_check(
            capability,
            &tools,
            &required,
            capabilities.is_ready(SEMANTIC_CAPABILITY),
        );

        let id = format!("capabilities.{}", capability.id);
        doctor = doctor.check(fixed_check(id, CAPABILITIES, outcome));
    }

    let smoke = smoke_check(smoke);
    let doctor = doctor.check(
        fixed_check("smoke.record", SMOKE, smoke)
            .needs(format!("capabilities.{CORE_CAPABILITY}"))
            .needs(format!("capabilities.{SEMANTIC_CAPABILITY}")),
    );

    return doctor.run(&arguments.report);
}

fn doctor() -> Doctor {
    let version = VersionInfo::new(env!("CARGO_PKG_VERSION"))
        .commit(env!("TERMTRACE_BUILD_REVISION"))
        .dirty(!env!("TERMTRACE_BUILD_DIRTY_SUFFIX").is_empty());

    let doctor = Doctor::new("termtrace", version).paths_with(|| {
        return Paths {
            state: SessionRegistry::default_state_root().ok().map(|path| {
                let directory = DirPath::from(path.as_path());

                return match env::var_os(STATE_DIR_ENV) {
                    Some(_) => directory.source(STATE_DIR_ENV),
                    None => directory,
                };
            }),
            ..Paths::default()
        };
    });
    return ENVIRONMENT
        .iter()
        .fold(doctor, |doctor, name| return doctor.env(*name));
}

fn fixed_check(id: impl Into<String>, group: &str, outcome: Outcome) -> CheckSpec {
    return CheckSpec::new(id, group, move || return Ok(outcome.clone()));
}

struct Tool {
    program: &'static str,
    found: Option<PathBuf>,
}

fn dependency_tools() -> Vec<Tool> {
    let mut programs: Vec<&'static str> = Vec::new();
    for id in CAPABILITY_IDS {
        for program in capability_tools(id) {
            if !programs.contains(program) {
                programs.push(program);
            }
        }
    }

    programs.push("tmux");

    return programs
        .into_iter()
        .map(|program| {
            return Tool {
                program,
                found: find_executable(program),
            };
        })
        .collect();
}

fn dependency_check(tool: &Tool, required: &BTreeSet<&str>) -> (String, Outcome) {
    let id = dependency_id(tool.program);

    if let Some(path) = &tool.found {
        return (id, Outcome::ok(path.display().to_string()));
    }

    let users: Vec<&str> = CAPABILITY_IDS
        .iter()
        .copied()
        .filter(|id| return capability_tools(id).contains(&tool.program))
        .collect();
    let needed_for = if users.is_empty() { "termtrace tmux".to_owned() } else { users.join(", ") };
    let message = format!("Not found; needed for {needed_for}");

    let outcome = if users.iter().any(|id| return required.contains(id)) {
        Outcome::fail(message)
    } else if users
        .iter()
        .any(|id| return DEFAULT_PATH_CAPABILITIES.contains(id))
    {
        Outcome::warn(message)
    } else {
        Outcome::info(message)
    };

    return (id, outcome.fix(Fix::manual(install_hint(tool.program))));
}

fn install_hint(program: &str) -> String {
    return match program {
        "ffmpeg" | "ffprobe" => {
            "Install FFmpeg with libx264, libx264rgb, and libass support".to_owned()
        }
        "ghostty" => "Install Ghostty".to_owned(),
        "Xvfb" => "Install the Xvfb virtual X server".to_owned(),
        "dbus-run-session" => "Install D-Bus".to_owned(),
        "import" => "Install ImageMagick".to_owned(),
        "ssh-keygen" => "Install an OpenSSH client".to_owned(),
        _ => format!("Install {program}"),
    };
}

struct StateDiagnosis {
    outcome: Outcome,
    repairs: Vec<PathBuf>,
}

fn state_check() -> CheckSpec {
    let spec = CheckSpec::new(STATE_ROOT_ID, STATE, || return Ok(diagnose_state().outcome));

    let repairs = diagnose_state().repairs;
    if repairs.is_empty() {
        return spec;
    }
    return spec.repair(Repair::new(chmod_command(&repairs), || {
        for path in diagnose_state().repairs {
            fs::set_permissions(path, Permissions::from_mode(0o700))?;
        }

        return Ok(());
    }));
}

fn diagnose_state() -> StateDiagnosis {
    let root = match SessionRegistry::default_state_root() {
        Ok(root) => root,
        Err(error) => {
            return StateDiagnosis {
                outcome: Outcome::fail(format!("No state directory can be selected: {error}"))
                    .fix(Fix::manual(format!(
                        "Set {STATE_DIR_ENV} to a directory you own"
                    )))
                    .no_repair(),
                repairs: Vec::new(),
            };
        }
    };

    let mut problems = Vec::new();
    let mut repairs = Vec::new();
    let mut repairable = true;

    for directory in SessionRegistry::owner_directories(&root) {
        let metadata = match fs::symlink_metadata(&directory) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                problems.push(format!("{}: {error}", directory.display()));
                repairable = false;
                continue;
            }
        };

        if SessionRegistry::validate_owner_directory(&directory).is_ok() {
            continue;
        }

        let shown = directory.display();
        let mode = metadata.mode() & 0o777;

        if metadata.file_type().is_symlink() {
            problems.push(format!("{shown} is a symbolic link"));
            repairable = false;
        } else if !metadata.is_dir() {
            problems.push(format!("{shown} is not a directory"));
            repairable = false;
        } else if metadata.uid() != getuid().as_raw() {
            problems.push(format!("{shown} is owned by uid {}", metadata.uid()));
            repairable = false;
        } else {
            problems.push(format!("{shown} has mode {mode:04o}; expected 0700"));
            repairs.push(directory);
        }
    }

    if !repairable {
        repairs.clear();
    }

    let shown_root = root.display();
    let outcome = match problems.as_slice() {
        [] if !root.exists() => Outcome::info(format!(
            "{shown_root} does not exist yet; it is created on first use"
        )),
        [] => Outcome::ok(format!("{shown_root} is owner-only")),
        [problem] => Outcome::fail(problem.clone()),
        _ => problems.iter().fold(
            Outcome::fail(format!(
                "{} state directories are not owner-only",
                problems.len()
            )),
            |outcome, problem| return outcome.detail(problem),
        ),
    };

    let outcome = if problems.is_empty() {
        outcome
    } else if repairable {
        outcome.fix(Fix::command(chmod_command(&repairs)))
    } else {
        outcome
            .fix(Fix::manual(
                "Move the listed paths aside; Termtrace recreates them owner-only",
            ))
            .no_repair()
    };

    return StateDiagnosis { outcome, repairs };
}

fn chmod_command(paths: &[PathBuf]) -> String {
    let paths: Vec<String> = paths.iter().map(|path| return shell_path(path)).collect();

    return format!("chmod -- 700 {}", paths.join(" "));
}

// Removing stale aliases is repaired only when the registry could be read.
fn aliases_check() -> CheckSpec {
    let spec =
        CheckSpec::new(ALIASES_ID, STATE, || return Ok(diagnose_aliases().0)).needs(STATE_ROOT_ID);

    let stale = diagnose_aliases().1;
    if stale.is_empty() {
        return spec;
    }

    let action = format!("remove stale alias records: {}", stale.join(", "));

    return spec.repair(Repair::new(action, || {
        SessionRegistry::default_state_root()
            .and_then(SessionRegistry::open)
            .and_then(|registry| return registry.reap_stale_aliases(true))?;

        return Ok(());
    }));
}

fn diagnose_aliases() -> (Outcome, Vec<String>) {
    let none = |outcome| return (outcome, Vec::new());

    let root = match SessionRegistry::default_state_root() {
        Ok(root) => root,
        Err(error) => return none(Outcome::skip(error.to_string())),
    };
    let [_, registry, ..] = SessionRegistry::owner_directories(&root);
    if !registry.exists() {
        return none(Outcome::ok("No aliases are registered"));
    }
    return match SessionRegistry::open(&root)
        .and_then(|registry| return registry.reap_stale_aliases(false))
    {
        Ok(stale) if stale.is_empty() => none(Outcome::ok("No stale aliases")),
        Ok(stale) => {
            let message = format!(
                "{} stale {} still {} {}",
                stale.len(),
                plural(stale.len(), "alias", "aliases"),
                plural(stale.len(), "holds its", "hold their"),
                plural(stale.len(), "name", "names"),
            );

            let outcome = stale
                .iter()
                .fold(Outcome::warn(message), |outcome, alias| {
                    return outcome.detail(alias);
                })
                .fix(Fix::command(DOCTOR_FIX));

            (outcome, stale)
        }
        Err(error) => none(
            Outcome::warn(format!("Could not read the session registry: {error}"))
                .fix(Fix::manual(
                    "Run `termtrace status` to see the registry error",
                ))
                .no_repair(),
        ),
    };
}

fn tmux_integration_check(tools: &[Tool]) -> Option<Outcome> {
    let Some(tmux) = tools
        .iter()
        .find(|tool| return tool.program == "tmux")
        .and_then(|tool| return tool.found.clone())
    else {
        return Some(needs(&[dependency_id("tmux")]));
    };
    let client = TmuxClient::new(tmux, TmuxSocket::Default);
    let version = match client.option_text(tmux_options::VERSION) {
        Ok(version) => version,
        Err(error) if error.is_server_unavailable() => {
            return Some(Outcome::skip("No tmux server is running"));
        }
        Err(error) => {
            return Some(
                Outcome::warn(format!("Could not read the tmux server options: {error}"))
                    .fix(Fix::manual("Check that `tmux show-options -g` succeeds")),
            );
        }
    };

    if version.is_empty() {
        return None;
    }

    if let Err(error) = client.require_supported_version() {
        return Some(
            Outcome::fail(error.to_string()).fix(Fix::manual("Install tmux 3.7 or newer")),
        );
    }

    let reenable =
        || return Fix::manual("Run `termtrace tmux disable`, then `termtrace tmux enable`");
    if version != INTEGRATION_VERSION {
        return Some(
            Outcome::warn(format!(
                "Integration version {version} is enabled; this termtrace uses version {INTEGRATION_VERSION}"
            ))
            .fix(reenable()),
        );
    }

    let mut hooks = Vec::new();
    for option in [tmux_options::TERMTRACE, tmux_options::TMUX] {
        match client.option(option) {
            Ok(value) => hooks.push(PathBuf::from(OsString::from_vec(value))),
            Err(error) => {
                return Some(
                    Outcome::warn(format!("Could not read the integration options: {error}"))
                        .fix(reenable()),
                );
            }
        }
    }

    let broken: Vec<String> = hooks
        .iter()
        .filter(|path| return !is_executable(path))
        .map(|path| return path.display().to_string())
        .collect();

    return Some(match broken.as_slice() {
        [] => Outcome::ok(format!(
            "Enabled; hooks run {}",
            hooks
                .first()
                .map_or_else(String::new, |path| return path.display().to_string())
        )),
        [path] => {
            Outcome::fail(format!("Hooks run {path}, which is not an executable")).fix(reenable())
        }
        _ => broken
            .iter()
            .fold(
                Outcome::fail("Hooks run executables that no longer exist"),
                |outcome, path| return outcome.detail(path),
            )
            .fix(reenable()),
    });
}

fn record_smoke() -> Result<()> {
    let directory = TempBuilder::new()
        .prefix("termtrace-doctor-")
        .tempdir()
        .into_diagnostic()?;

    let session = directory.path().join("smoke.termtrace");
    let options = RecordOptions {
        failure_policy: RecordingFailurePolicy::Stop,
        output_directory: session.clone(),
        creation_alias: None,
        lineage: None,
        import_provenance: None,
        tmux_pane: None,
        command: ["/bin/sh", "-c", "printf termtrace"]
            .into_iter()
            .map(OsString::from)
            .collect(),
        working_directory: Some(directory.path().to_path_buf()),
        cols: 80,
        rows: 24,
        cell_width_px: 9,
        cell_height_px: 18,
        geometry_provenance: GeometryProvenance::default(),
        ghostty_profile: None,
        visual_profile: None,
        term: "xterm-ghostty".to_owned(),
        environment: EnvironmentSpec::default(),
        colors: TerminalColors::default(),
        forward_stdin: false,
        output_is_terminal: false,
        continue_after_output_mirror_closes: false,
        durability_policy: DurabilityPolicy::default(),
        provenance_policy: ProvenancePolicy::default(),
        resource_limits: ResourceLimits::default(),
    };
    let outcome = record_with_output(&options, &mut io::sink()).into_diagnostic()?;
    if outcome.exit_code != Some(0) {
        return Err(miette::miette!(
            "the recorded shell ended with {}",
            outcome
                .signal_name
                .unwrap_or_else(|| return format!("exit code {:?}", outcome.exit_code))
        ));
    }

    let report = verify_session(&session, VerificationLevel::Content);
    if !report.valid {
        return Err(report.findings.first().map_or_else(
            || return miette::miette!("the recorded session failed verification"),
            |finding| {
                return miette::miette!(
                    "the recorded session failed verification: {}",
                    finding.message
                );
            },
        ));
    }
    return Ok(());
}

fn smoke_check(result: Result<()>) -> Outcome {
    return match result {
        Ok(()) => Outcome::ok("Recorded a shell in a pseudo-terminal and verified the session"),
        Err(error) => Outcome::fail(sentence(&format_error_chain(error.as_ref()))).fix(
            Fix::manual("Run `termtrace record -- /bin/sh -c 'printf termtrace'` to reproduce"),
        ),
    };
}

fn capability_check(
    capability: &Capability,
    tools: &[Tool],
    required: &BTreeSet<&str>,
    semantic_ready: bool,
) -> Outcome {
    let id = capability.id.as_str();

    if capability.status == CapabilityStatus::Ready {
        return Outcome::ok(sentence(&capability.detail));
    }

    let code = format!("code: {}", capability.code);
    let missing: Vec<String> = tools
        .iter()
        .filter(|tool| {
            return tool.found.is_none() && capability_tools(id).contains(&tool.program);
        })
        .map(|tool| return dependency_id(tool.program))
        .collect();

    if !missing.is_empty() {
        return needs(&missing).detail(code);
    }

    if id == SEMANTIC_VIDEO_CAPABILITY && !semantic_ready {
        return needs(&[format!("capabilities.{SEMANTIC_CAPABILITY}")]).detail(code);
    }

    let detail = sentence(&capability.detail);
    let outcome =
        if [CORE_CAPABILITY, SEMANTIC_CAPABILITY].contains(&id) || required.contains(id) {
            Outcome::fail(detail)
        } else {
            Outcome::warn(detail)
        }
        .detail(code);

    return match &capability.remediation {
        Some(remediation) => outcome.fix(Fix::manual(sentence(remediation))),
        None => outcome,
    };
}

fn needs(ids: &[String]) -> Outcome {
    return Outcome::skip(format!("needs {}", ids.join(", ")));
}

fn dependency_id(program: &str) -> String {
    return format!("{}.{}", DEPENDENCIES.to_lowercase(), program.to_lowercase());
}

fn sentence(text: &str) -> String {
    let mut characters = text.chars();

    return characters.next().map_or_else(String::new, |first| {
        return first.to_uppercase().chain(characters).collect();
    });
}

fn plural<'word>(count: usize, one: &'word str, many: &'word str) -> &'word str {
    return if count == 1 { one } else { many };
}

// Quoted only when a shell would read the path as something else.
fn shell_path(path: &Path) -> String {
    let shown = path.display().to_string();
    let safe = shown.chars().all(|character| {
        return character.is_ascii_alphanumeric() || "/._-+:@%,".contains(character);
    });

    if safe {
        return shown;
    }
    return format!("'{}'", shown.replace('\'', r"'\''"));
}
