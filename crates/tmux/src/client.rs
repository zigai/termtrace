//! tmux command construction, execution, and output parsing over [`rstmux`].

use crate::{
    artifact::{TmuxPaneSnapshot, TmuxServerIdentity, TmuxSocket},
    error::{Error, Result},
    options::{self, HOOK_INDEX, WRAPPER_BINARY_ENV},
};
use rstmux::{
    Batch, ChannelWait, Command, Config, ObjectKind, OptionReadRequest, OptionReadTarget, Pane,
    ReadRequest, RecordQuery, RunOptions, RunShellOptions, Server, ServerIdentity,
    SetOptionOptions, Socket, UnsetOptionOptions,
};
use std::{
    collections::HashMap,
    env,
    error::Error as StdError,
    ffi::{OsStr, OsString},
    fmt::Write as _,
    os::unix::{
        ffi::{OsStrExt as _, OsStringExt as _},
        fs::{FileTypeExt as _, MetadataExt as _},
    },
    path::{Path, PathBuf},
    str,
};
use termtrace_model::value::ByteString;

/// Oldest supported tmux release as `(major, minor)`.
pub const MINIMUM_VERSION: (u32, u32) = (3, 7);

/// One tmux client invocation target.
#[derive(Clone, Debug)]
pub struct TmuxClient {
    /// tmux executable.
    pub executable: PathBuf,
    /// Server socket selection.
    pub socket: TmuxSocket,
}

/// Process marks cached on a pane by scope decisions and enabling.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PaneMarks {
    /// Process that predates enabling and is never enforced.
    pub grandfathered: Option<u32>,
    /// Process decided in scope.
    pub selected: Option<u32>,
    /// Process decided out of scope.
    pub excluded: Option<u32>,
}

/// Everything one `list-panes` row reports about a pane.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PaneRow {
    /// Whether the pane's process exited while the pane remains.
    pub dead: bool,
    /// Pane root process.
    pub pid: Option<u32>,
    /// Cached scope and enabling marks.
    pub marks: PaneMarks,
    /// Window name bytes.
    pub window_name: ByteString,
    /// Current foreground command name bytes.
    pub current_command: ByteString,
    /// Aggregate snapshot fields.
    pub snapshot: TmuxPaneSnapshot,
}

impl TmuxClient {
    /// A client for the configured socket.
    pub fn new(executable: PathBuf, socket: TmuxSocket) -> Self {
        return Self { executable, socket };
    }

    /// The client that invoked this process through a tmux hook or wrapper.
    pub fn inherited() -> Self {
        return Self {
            executable: env::var_os(WRAPPER_BINARY_ENV)
                .map_or_else(|| return PathBuf::from("tmux"), PathBuf::from),
            socket: TmuxSocket::Default,
        };
    }

    /// Socket selection arguments, e.g. `-L name`.
    pub fn socket_arguments(&self) -> Vec<OsString> {
        return match &self.socket {
            TmuxSocket::Default => Vec::new(),
            TmuxSocket::Name(name) => vec![
                OsString::from("-L"),
                OsStr::from_bytes(name.as_bytes()).to_owned(),
            ],
            TmuxSocket::Path(path) => vec![
                OsString::from("-S"),
                OsStr::from_bytes(path.as_bytes()).to_owned(),
            ],
        };
    }

    fn server(&self) -> Result<Server> {
        let mut config = Config::new().binary(&self.executable);

        match &self.socket {
            TmuxSocket::Default => {}
            TmuxSocket::Name(name) => {
                let name = str::from_utf8(name.as_bytes()).map_err(|error| {
                    return Error::tmux_with_source("tmux socket name is not UTF-8", error);
                })?;
                config = config.socket(Socket::name(name));
            }
            TmuxSocket::Path(path) => {
                config = config.socket(Socket::path(Path::new(OsStr::from_bytes(path.as_bytes()))));
            }
        }

        return Server::new(config)
            .map_err(|error| return tmux_error("invalid tmux client", error));
    }

    /// Run a tmux command and return stdout without its final newline.
    ///
    /// # Errors
    /// Returns [`Error::Tmux`] when tmux cannot run or fails.
    pub fn output<I, S>(&self, arguments: I) -> Result<Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut arguments = arguments.into_iter();
        let name = arguments
            .next()
            .ok_or_else(|| return Error::tmux("tmux command has no name"))?;
        let name = name
            .as_ref()
            .to_str()
            .ok_or_else(|| return Error::tmux("tmux command name is not UTF-8"))?
            .to_owned();
        let mut command = Command::new(name.as_str())
            .map_err(|error| return tmux_error("invalid tmux command", error))?;
        for argument in arguments {
            command
                .arg_os(argument)
                .map_err(|error| return tmux_error("invalid tmux command", error))?;
        }

        let result = self
            .server()?
            .run_with(&command, RunOptions::default())
            .map_err(|error| return tmux_error(&format!("tmux {name} failed"), error))?;

        if result.exit_code != Some(0) {
            let stderr = String::from_utf8_lossy(&result.stderr);
            let message = format!(
                "tmux {name} failed with {}: {}",
                result.exit_code.map_or_else(
                    || return "a signal".to_owned(),
                    |code| return format!("exit code {code}")
                ),
                stderr.trim()
            );

            // tmux reports a missing server only through its diagnostic text.
            if stderr.contains("no server running") || stderr.contains("error connecting to") {
                return Err(Error::ServerUnavailable { message });
            }
            return Err(Error::tmux(message));
        }

        return Ok(trim_one_newline(result.stdout));
    }

    /// Run a tmux command for its effect.
    ///
    /// # Errors
    /// Returns [`Error::Tmux`] when tmux cannot run or fails.
    pub fn run<I, S>(&self, arguments: I) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let _ = self.output(arguments)?;

        return Ok(());
    }

    /// Check that the executable is tmux 3.7 or newer, the oldest release Termtrace's tmux
    /// library supports.
    ///
    /// # Errors
    /// Returns [`Error::Tmux`] when tmux cannot run, reports no version, or is older.
    pub fn require_supported_version(&self) -> Result<()> {
        let version = self
            .server()?
            .version()
            .map_err(|error| return tmux_error("could not read the tmux version", error))?;

        if !version.recognized {
            return Err(Error::tmux(format!(
                "cannot read the tmux version from `{}`",
                version.raw.trim()
            )));
        }

        if (version.major, version.minor) < MINIMUM_VERSION {
            return Err(Error::tmux(format!(
                "{} is too old; Termtrace needs tmux {}.{} or newer",
                version.raw.trim(),
                MINIMUM_VERSION.0,
                MINIMUM_VERSION.1
            )));
        }
        return Ok(());
    }

    /// Read a global option; unset reads as empty.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn option(&self, name: &str) -> Result<Vec<u8>> {
        let value = self
            .server()?
            .global_session_options()
            .get(name)
            .map_err(|error| {
                return tmux_error(&format!("could not read tmux option {name}"), error);
            })?;
        return Ok(value.effective.unwrap_or_default().into_vec());
    }

    /// Read a global option as UTF-8.
    ///
    /// # Errors
    /// Returns tmux failures or non-UTF-8 values.
    pub fn option_text(&self, name: &str) -> Result<String> {
        return option_text(name, self.option(name)?);
    }

    /// Read a global option as a path, or none when empty.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn option_path(&self, name: &str) -> Result<Option<PathBuf>> {
        return Ok(option_path(self.option(name)?));
    }

    /// Parse a global option.
    ///
    /// # Errors
    /// Returns tmux failures or unparsable values.
    pub fn parse_option<T>(&self, name: &str) -> Result<T>
    where
        T: str::FromStr,
        T::Err: StdError + Send + Sync + 'static,
    {
        return parse_option(name, self.option(name)?);
    }

    /// Read global user options and the server identity with one tmux command.
    ///
    /// Unset and empty options both read as empty.
    ///
    /// # Errors
    /// Returns tmux failures or malformed output.
    pub fn options(&self, names: &[&'static str]) -> Result<OptionValues> {
        return self
            .read_options(names, None)
            .map(|(values, _)| return values);
    }

    /// Like [`Self::options`], also returning global option `name` read as by [`Self::option`].
    ///
    /// # Errors
    /// Returns tmux failures or malformed output.
    pub fn options_with_global(
        &self,
        names: &[&'static str],
        name: &str,
    ) -> Result<(OptionValues, Vec<u8>)> {
        return self.read_options(names, Some(name));
    }

    fn read_options(
        &self,
        names: &[&'static str],
        global: Option<&str>,
    ) -> Result<(OptionValues, Vec<u8>)> {
        let server = self.server()?;
        if names.is_empty() && global.is_none() {
            let info = server
                .probe()
                .map_err(|error| return tmux_error("could not reach the tmux server", error))?;
            return Ok((
                OptionValues {
                    identity: info.identity,
                    values: Vec::new(),
                },
                Vec::new(),
            ));
        }

        let mut result = server
            .read(ReadRequest {
                global_session_options: names
                    .iter()
                    .map(|name| return (*name).to_owned())
                    .collect(),
                options: global
                    .map(|name| {
                        return OptionReadRequest {
                            target: OptionReadTarget::GlobalSession,
                            name: name.to_owned(),
                        };
                    })
                    .into_iter()
                    .collect(),
                ..ReadRequest::default()
            })
            .map_err(|error| return tmux_error("could not read tmux options", error))?;
        let values = names
            .iter()
            .map(|name| {
                let value = result.global_session_options.remove(*name).flatten();
                return (*name, value.unwrap_or_default().into_vec());
            })
            .collect();

        let global = result
            .options
            .pop()
            .and_then(|value| return value.effective)
            .unwrap_or_default()
            .into_vec();

        return Ok((
            OptionValues {
                identity: result.server.identity,
                values,
            },
            global,
        ));
    }

    /// Whether the current integration version is enabled.
    pub fn is_integration_enabled(&self) -> bool {
        return self.option_text(options::VERSION).ok().as_deref()
            == Some(options::INTEGRATION_VERSION);
    }

    /// Read a pane option; unset reads as empty.
    ///
    /// # Errors
    /// Returns tmux failures, including an absent pane.
    pub fn pane_option(&self, pane: &str, name: &str) -> Result<Vec<u8>> {
        let server = self.server()?;
        let value = find_pane(&server, pane)?
            .options()
            .get(name)
            .map_err(|error| {
                return tmux_error(&format!("could not read tmux option {name}"), error);
            })?;
        return Ok(value.local.unwrap_or_default().into_vec());
    }

    /// Expand a format for a pane.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn pane_format(&self, pane: &str, format: &str) -> Result<Vec<u8>> {
        return self.server()?.format(Some(pane), format).map_err(|error| {
            return tmux_error(&format!("could not expand tmux format {format}"), error);
        });
    }

    /// Expand a UTF-8 format for a pane.
    ///
    /// # Errors
    /// Returns tmux failures or non-UTF-8 output.
    pub fn pane_text(&self, pane: &str, format: &str) -> Result<String> {
        return String::from_utf8(self.pane_format(pane, format)?).map_err(|error| {
            return Error::tmux_with_source(format!("tmux format {format} is not UTF-8"), error);
        });
    }

    /// Expand and parse a format for a pane.
    ///
    /// # Errors
    /// Returns tmux failures or unparsable output.
    pub fn pane_number<T>(&self, pane: &str, format: &str) -> Result<T>
    where
        T: str::FromStr,
        T::Err: StdError + Send + Sync + 'static,
    {
        return self.pane_text(pane, format)?.parse().map_err(|error| {
            return Error::tmux_with_source(format!("invalid tmux format {format}"), error);
        });
    }

    /// Resolve a user target to a stable object ID through `format`.
    ///
    /// # Errors
    /// Returns unavailable targets or invalid identifiers.
    pub fn resolve_target(
        &self,
        target: &OsStr,
        format: &str,
        prefix: u8,
        kind: &str,
    ) -> Result<String> {
        let unavailable = format!("tmux target {} is unavailable", target.to_string_lossy());
        let text = target
            .to_str()
            .ok_or_else(|| return Error::tmux(format!("{unavailable}: it is not UTF-8")))?;
        let bytes = self
            .server()?
            .format(Some(text), format)
            .map_err(|error| return tmux_error(&unavailable, error))?;

        return parse_identifier(Some(&bytes), prefix, kind);
    }

    /// Set a global option.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn set_option(&self, name: &str, value: &OsStr) -> Result<()> {
        let mut batch = CommandBatch::new();
        batch.set_option(name, value);
        return self.run_batch(&batch);
    }

    /// Remove a global option.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn unset_option(&self, name: &str) -> Result<()> {
        let mut batch = CommandBatch::new();
        batch.unset_option(name);
        return self.run_batch(&batch);
    }

    /// Set a pane option.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn set_pane_option(&self, pane: &str, name: &str, value: &OsStr) -> Result<()> {
        let mut batch = CommandBatch::new();
        batch.set_pane_option(pane, name, value);
        return self.run_batch(&batch);
    }

    /// Remove a pane option.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn unset_pane_option(&self, pane: &str, name: &str) -> Result<()> {
        let mut batch = CommandBatch::new();
        batch.unset_pane_option(pane, name);
        return self.run_batch(&batch);
    }

    /// Read Termtrace's guarded hook command.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn hook(&self, name: &str) -> Result<Vec<u8>> {
        let hook = hook_name(name);
        let output = self.output(["show-hooks", "-g", hook.as_str()])?;
        let mut prefix = hook.into_bytes();
        prefix.push(b' ');

        return Ok(output
            .strip_prefix(prefix.as_slice())
            .map_or_else(Vec::new, <[u8]>::to_vec));
    }

    /// Install Termtrace's guarded hook command.
    ///
    /// # Errors
    /// Returns tmux failures or command text tmux cannot parse.
    pub fn set_hook(&self, name: &str, value: &OsStr) -> Result<()> {
        let mut batch = CommandBatch::new();
        batch.set_hook(name, value);
        return self.run_batch(&batch);
    }

    /// Remove Termtrace's guarded hook command.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn unset_hook(&self, name: &str) -> Result<()> {
        let mut batch = CommandBatch::new();
        batch.unset_hook(name);
        return self.run_batch(&batch);
    }

    /// Kill a pane.
    ///
    /// # Errors
    /// Returns tmux failures, including an absent pane.
    pub fn kill_pane(&self, pane: &str) -> Result<()> {
        let mut batch = CommandBatch::new();
        batch.kill_pane(pane);
        return self.run_batch(&batch);
    }

    /// Run `batch` in order with as few tmux commands as tmux's client limits allow.
    ///
    /// tmux abandons the rest of a command list at its first failure, so a failure leaves
    /// later commands unrun, as running them one by one would.
    ///
    /// # Errors
    /// Returns the first tmux failure, or an absent pane named by the batch.
    pub fn run_batch(&self, batch: &CommandBatch) -> Result<()> {
        if batch.commands.is_empty() {
            return Ok(());
        }

        let server = self.server()?;
        let panes = if batch.commands.iter().any(BatchCommand::is_pane) {
            server
                .panes()
                .map_err(|error| return tmux_error("could not list tmux panes", error))?
                .into_iter()
                .map(|info| return (info.id.as_str().to_owned(), info))
                .collect()
        } else {
            HashMap::new()
        };

        let pane = |id: &str| -> Result<Pane> {
            let info = panes
                .get(id)
                .ok_or_else(|| return Error::tmux(format!("tmux pane {id} is unavailable")))?;
            return info.handle(server.clone()).map_err(|error| {
                return tmux_error(&format!("tmux pane {id} is unavailable"), error);
            });
        };

        let invalid = |error: rstmux::Error| return tmux_error("invalid tmux command", error);

        let mut queued = server.batch();
        for command in &batch.commands {
            queued = match command {
                BatchCommand::SetOption { name, value } => {
                    set_option(queued, OptionReadTarget::GlobalSession, name, value)
                }
                BatchCommand::UnsetOption { name } => queued.unset_option(
                    OptionReadTarget::GlobalSession,
                    name,
                    UnsetOptionOptions::default(),
                ),
                BatchCommand::SetPaneOption {
                    pane: id,
                    name,
                    value,
                } => set_option(queued, OptionReadTarget::Pane(pane(id)?), name, value),
                BatchCommand::UnsetPaneOption { pane: id, name } => queued.unset_option(
                    OptionReadTarget::Pane(pane(id)?),
                    name,
                    UnsetOptionOptions::default(),
                ),
                BatchCommand::SetHook { name, value } => {
                    let text = value.to_str().ok_or_else(|| {
                        return Error::tmux(format!("tmux hook {name} command is not UTF-8"));
                    })?;
                    let commands = rstmux::parse_sequence(text).map_err(invalid)?;
                    queued.set_hook(&server.global_hooks(), &hook_name(name), &commands)
                }
                BatchCommand::UnsetHook { name } => {
                    queued.unset_hook(&server.global_hooks(), &hook_name(name))
                }
                BatchCommand::KillPane { pane: id } => queued.kill_pane(&pane(id)?),
            }
            .map_err(invalid)?;
        }

        return queued
            .run()
            .map_err(|error| return tmux_error("tmux command list failed", error));
    }

    /// Run a shell command in the background under the tmux server, without format expansion.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn run_shell_background(&self, value: &OsStr) -> Result<()> {
        return self
            .server()?
            .run_shell(
                value,
                RunShellOptions {
                    background: true,
                    ..RunShellOptions::default()
                },
            )
            .map(drop)
            .map_err(|error| return tmux_error("tmux run-shell failed", error));
    }

    /// Wake the supervisor; a signal sent while it is not waiting is kept until it waits.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn signal_observer(&self) -> Result<()> {
        return self
            .server()?
            .signal(options::OBSERVER_CHANNEL)
            .map_err(|error| return tmux_error("could not signal tmux observer", error));
    }

    /// Start a wait that finishes once the supervisor channel is signaled or the server exits.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn observer_wait(&self) -> Result<ChannelWait> {
        return self
            .server()?
            .spawn_wait_for(options::OBSERVER_CHANNEL)
            .map_err(|error| return tmux_error("could not wait for tmux changes", error));
    }

    /// Observe the answering server's PID and socket inode.
    ///
    /// # Errors
    /// Returns tmux failures or a socket path that is not a Unix socket.
    pub fn server_identity(&self) -> Result<TmuxServerIdentity> {
        return self.options(&[])?.server_identity();
    }

    /// One snapshot of every pane on the server.
    ///
    /// # Errors
    /// Returns tmux failures or malformed rows.
    pub fn list_panes(&self) -> Result<Vec<PaneRow>> {
        return self.pane_rows(None);
    }

    /// One snapshot of a single pane.
    ///
    /// # Errors
    /// Returns tmux failures, including an absent pane, or a malformed row.
    pub fn pane_row(&self, pane: &str) -> Result<PaneRow> {
        let pane_id = if valid_identifier(pane, b'%') {
            pane.to_owned()
        } else {
            self.resolve_target(OsStr::new(pane), "#{pane_id}", b'%', "pane")?
        };

        return self
            .pane_rows(Some(format!("#{{==:#{{pane_id}},{pane_id}}}")))?
            .into_iter()
            .next()
            .ok_or_else(|| return Error::tmux(format!("tmux pane {pane} is unavailable")));
    }

    fn pane_rows(&self, filter: Option<String>) -> Result<Vec<PaneRow>> {
        let records = self
            .server()?
            .query_records(RecordQuery {
                kind: ObjectKind::Pane,
                fields: PANE_FIELDS
                    .iter()
                    .map(|field| return (*field).to_owned())
                    .collect(),
                filter,
            })
            .map_err(|error| return tmux_error("could not list tmux panes", error))?;
        return records.rows.iter().map(parse_row).collect();
    }
}

fn set_option(
    batch: Batch,
    target: OptionReadTarget,
    name: &str,
    value: &OsStr,
) -> rstmux::Result<Batch> {
    return batch.set_option(
        target,
        name,
        SetOptionOptions {
            value: Some(value.to_owned()),
            ..SetOptionOptions::default()
        },
    );
}

fn find_pane(server: &Server, pane: &str) -> Result<Pane> {
    let unavailable = format!("tmux pane {pane} is unavailable");

    let info = server
        .panes_with(&rstmux::QueryOptions {
            filter: Some(format!("#{{==:#{{pane_id}},{pane}}}")),
            ..rstmux::QueryOptions::default()
        })
        .map_err(|error| return tmux_error(&unavailable, error))?
        .into_iter()
        .next()
        .ok_or_else(|| return Error::tmux(unavailable.clone()))?;
    return info
        .handle(server.clone())
        .map_err(|error| return tmux_error(&unavailable, error));
}

/// tmux commands for [`TmuxClient::run_batch`], kept in insertion order.
#[derive(Clone, Debug, Default)]
pub struct CommandBatch {
    commands: Vec<BatchCommand>,
}

#[derive(Clone, Debug)]
enum BatchCommand {
    SetOption {
        name: String,
        value: OsString,
    },
    UnsetOption {
        name: String,
    },
    SetPaneOption {
        pane: String,
        name: String,
        value: OsString,
    },
    UnsetPaneOption {
        pane: String,
        name: String,
    },
    SetHook {
        name: String,
        value: OsString,
    },
    UnsetHook {
        name: String,
    },
    KillPane {
        pane: String,
    },
}

impl BatchCommand {
    const fn is_pane(&self) -> bool {
        return matches!(
            self,
            Self::SetPaneOption { .. } | Self::UnsetPaneOption { .. } | Self::KillPane { .. }
        );
    }
}

impl CommandBatch {
    /// An empty batch.
    pub fn new() -> Self {
        return Self::default();
    }

    /// Add [`TmuxClient::set_option`].
    pub fn set_option(&mut self, name: &str, value: &OsStr) {
        self.commands.push(BatchCommand::SetOption {
            name: name.to_owned(),
            value: value.to_owned(),
        });
    }

    /// Add [`TmuxClient::unset_option`].
    pub fn unset_option(&mut self, name: &str) {
        self.commands.push(BatchCommand::UnsetOption {
            name: name.to_owned(),
        });
    }

    /// Add [`TmuxClient::set_pane_option`].
    pub fn set_pane_option(&mut self, pane: &str, name: &str, value: &OsStr) {
        self.commands.push(BatchCommand::SetPaneOption {
            pane: pane.to_owned(),
            name: name.to_owned(),
            value: value.to_owned(),
        });
    }

    /// Add [`TmuxClient::unset_pane_option`].
    pub fn unset_pane_option(&mut self, pane: &str, name: &str) {
        self.commands.push(BatchCommand::UnsetPaneOption {
            pane: pane.to_owned(),
            name: name.to_owned(),
        });
    }

    /// Add [`TmuxClient::set_hook`].
    pub fn set_hook(&mut self, name: &str, value: &OsStr) {
        self.commands.push(BatchCommand::SetHook {
            name: name.to_owned(),
            value: value.to_owned(),
        });
    }

    /// Add [`TmuxClient::unset_hook`].
    pub fn unset_hook(&mut self, name: &str) {
        self.commands.push(BatchCommand::UnsetHook {
            name: name.to_owned(),
        });
    }

    /// Add [`TmuxClient::kill_pane`].
    pub fn kill_pane(&mut self, pane: &str) {
        self.commands.push(BatchCommand::KillPane {
            pane: pane.to_owned(),
        });
    }
}

/// Global option values and server facts read by [`TmuxClient::options`].
#[derive(Clone, Debug)]
pub struct OptionValues {
    identity: ServerIdentity,
    values: Vec<(&'static str, Vec<u8>)>,
}

impl OptionValues {
    /// A read option's value.
    ///
    /// # Errors
    /// Returns an option that was not read.
    pub fn option(&self, name: &str) -> Result<&[u8]> {
        return self
            .values
            .iter()
            .find(|(read, _)| return *read == name)
            .map(|(_, value)| return value.as_slice())
            .ok_or_else(|| return Error::tmux(format!("tmux option {name} was not read")));
    }

    /// A read option as UTF-8.
    ///
    /// # Errors
    /// Returns an unread option or a non-UTF-8 value.
    pub fn option_text(&self, name: &str) -> Result<String> {
        return option_text(name, self.option(name)?.to_vec());
    }

    /// A read option as a path, or none when empty.
    ///
    /// # Errors
    /// Returns an option that was not read.
    pub fn option_path(&self, name: &str) -> Result<Option<PathBuf>> {
        return Ok(option_path(self.option(name)?.to_vec()));
    }

    /// Parse a read option.
    ///
    /// # Errors
    /// Returns an unread option or an unparsable value.
    pub fn parse_option<T>(&self, name: &str) -> Result<T>
    where
        T: str::FromStr,
        T::Err: StdError + Send + Sync + 'static,
    {
        return parse_option(name, self.option(name)?.to_vec());
    }

    /// The answering server's PID and socket inode.
    ///
    /// # Errors
    /// Returns a socket path that is not a Unix socket.
    pub fn server_identity(&self) -> Result<TmuxServerIdentity> {
        let path = self.identity.socket_path.as_path();
        if path.as_os_str().is_empty() {
            return Err(Error::tmux("tmux returned an empty server socket path"));
        }

        let metadata = fs_err::symlink_metadata(path)
            .map_err(|error| return Error::filesystem(path, error))?;

        if !metadata.file_type().is_socket() {
            return Err(Error::tmux(format!(
                "tmux server path is not a Unix socket: {}",
                path.display()
            )));
        }
        return Ok(TmuxServerIdentity {
            pid: self.identity.pid,
            socket_path: ByteString::from(path.as_os_str().as_bytes()),
            socket_device: metadata.dev(),
            socket_inode: metadata.ino(),
        });
    }
}

fn option_text(name: &str, bytes: Vec<u8>) -> Result<String> {
    return String::from_utf8(bytes).map_err(|error| {
        return Error::tmux_with_source(format!("tmux option {name} is not UTF-8"), error);
    });
}

fn option_path(bytes: Vec<u8>) -> Option<PathBuf> {
    return (!bytes.is_empty()).then(|| return PathBuf::from(OsString::from_vec(bytes)));
}

fn parse_option<T>(name: &str, bytes: Vec<u8>) -> Result<T>
where
    T: str::FromStr,
    T::Err: StdError + Send + Sync + 'static,
{
    return option_text(name, bytes)?.parse().map_err(|error| {
        return Error::tmux_with_source(format!("invalid tmux option {name}"), error);
    });
}

const PANE_FIELDS: [&str; 19] = [
    "pane_dead",
    "pane_id",
    "pane_pid",
    options::GRANDFATHERED_PID,
    options::SELECTED_PID,
    options::EXCLUDED_PID,
    "session_id",
    "session_name",
    "window_id",
    "window_index",
    "window_name",
    "window_layout",
    "window_active",
    "window_zoomed_flag",
    "pane_active",
    "pane_in_mode",
    "pane_mode",
    "pane_current_command",
    options::PANE_SESSION,
];

fn parse_row(row: &HashMap<String, Vec<u8>>) -> Result<PaneRow> {
    let field = |name: &str| -> Result<&[u8]> {
        return row
            .get(name)
            .map(Vec::as_slice)
            .ok_or_else(|| return Error::tmux(format!("tmux pane row has no {name}")));
    };

    let text = |name: &str| -> Result<String> {
        return String::from_utf8(field(name)?.to_vec()).map_err(|source| {
            return Error::invalid_with_source("tmux returned a non-UTF-8 pane field", source);
        });
    };

    let number = |name: &str| -> Result<Option<u32>> {
        return Ok(str::from_utf8(field(name)?)
            .ok()
            .and_then(|value| return value.parse().ok()));
    };

    let recording_session = field(options::PANE_SESSION)?;

    return Ok(PaneRow {
        dead: field("pane_dead")? == b"1",
        pid: number("pane_pid")?,
        marks: PaneMarks {
            grandfathered: number(options::GRANDFATHERED_PID)?,
            selected: number(options::SELECTED_PID)?,
            excluded: number(options::EXCLUDED_PID)?,
        },
        window_name: ByteString::from(field("window_name")?),
        current_command: ByteString::from(field("pane_current_command")?),
        snapshot: TmuxPaneSnapshot {
            session_id: parse_identifier(Some(field("session_id")?), b'$', "session")?,
            session_name: text("session_name")?,
            window_id: parse_identifier(Some(field("window_id")?), b'@', "window")?,
            window_index: number("window_index")?.ok_or_else(|| {
                return Error::tmux("tmux returned an invalid window index");
            })?,
            layout: text("window_layout")?,
            window_active: field("window_active")? == b"1",
            zoomed: field("window_zoomed_flag")? == b"1",
            pane_id: parse_identifier(Some(field("pane_id")?), b'%', "pane")?,
            pane_active: field("pane_active")? == b"1",
            copy_mode: field("pane_in_mode")? != b"0",
            pane_mode: text("pane_mode")?,
            recording_session: (!recording_session.is_empty())
                .then(|| return ByteString::from(recording_session)),
        },
    });
}

fn tmux_error(context: &str, error: rstmux::Error) -> Error {
    if matches!(error.root_cause(), rstmux::Error::NoServer) {
        return Error::ServerUnavailable {
            message: format!("{context}: no tmux server is running"),
        };
    }
    return Error::tmux_with_source(context, error);
}

/// Whether both paths name the same executable after canonicalization.
pub fn same_executable(left: &Path, right: &Path) -> bool {
    let left = fs_err::canonicalize(left).unwrap_or_else(|_| return left.to_path_buf());
    let right = fs_err::canonicalize(right).unwrap_or_else(|_| return right.to_path_buf());

    return left == right;
}

/// Whether `value` is a stable tmux ID such as `%3` with the given prefix.
pub fn valid_identifier(value: &str, prefix: u8) -> bool {
    let bytes = value.as_bytes();

    return bytes.first() == Some(&prefix)
        && bytes.len() > 1
        && bytes
            .get(1..)
            .is_some_and(|suffix| return suffix.iter().all(u8::is_ascii_digit));
}

/// Parse a stable tmux ID field.
///
/// # Errors
/// Returns an invalid identifier.
pub fn parse_identifier(value: Option<&[u8]>, prefix: u8, kind: &str) -> Result<String> {
    return value
        .and_then(|value| return str::from_utf8(value).ok())
        .filter(|value| return valid_identifier(value, prefix))
        .map(str::to_owned)
        .ok_or_else(|| return Error::tmux(format!("tmux returned an invalid {kind} ID")));
}

/// Guarded hook name at Termtrace's reserved index.
pub fn hook_name(name: &str) -> String {
    return format!("{name}[{HOOK_INDEX}]");
}

fn trim_one_newline(mut bytes: Vec<u8>) -> Vec<u8> {
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }

    return bytes;
}

/// Quote bytes for a POSIX shell.
pub fn shell_quote(bytes: &[u8]) -> Vec<u8> {
    let mut quoted = Vec::with_capacity(bytes.len().saturating_add(2));
    quoted.push(b'\'');

    for byte in bytes {
        if *byte == b'\'' {
            quoted.extend_from_slice(b"'\\''");
        } else {
            quoted.push(*byte);
        }
    }

    quoted.push(b'\'');
    return quoted;
}

/// Quote bytes as a tmux configuration string with octal escapes.
pub fn config_quote(bytes: &[u8]) -> String {
    let mut quoted = String::from("\"");
    for byte in bytes {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "`fmt::Write` for `String` never fails, as documented on `format!`, and `drop_non_drop` rejects dropping the unit result"
        )]
        let _ = write!(quoted, "\\{byte:03o}");
    }

    quoted.push('"');
    return quoted;
}
