//! tmux command construction, execution, and output parsing.

use crate::{
    artifact::{TmuxPaneSnapshot, TmuxServerIdentity, TmuxSocket},
    error::{Error, Result},
    options::{self, HOOK_INDEX, WRAPPER_BINARY_ENV},
};
use percent_encoding::percent_decode;
use std::{
    borrow::Cow,
    env,
    error::Error as StdError,
    ffi::{OsStr, OsString},
    fmt::Write as _,
    os::unix::{
        ffi::{OsStrExt as _, OsStringExt as _},
        fs::{FileTypeExt as _, MetadataExt as _},
    },
    path::{Path, PathBuf},
    process::Command,
    str,
};
use termtrace_model::value::ByteString;

/// Oldest supported tmux release as `(major, minor)`.
pub const MINIMUM_VERSION: (u32, u32) = (3, 6);
const FIELD: u8 = 0x1f;
const ROW_END: &[u8] = b"\x1e\n";
// tmux rejects a client command whose arguments exceed its 16 KiB message limit.
const BATCH_BYTES: usize = 8 * 1024;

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

    fn command(&self) -> Command {
        let mut command = Command::new(&self.executable);
        // Without a UTF-8 locale, tmux replaces control and non-ASCII bytes in output with `_`.
        command.arg("-u").args(self.socket_arguments());
        return command;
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
        let mut command = self.command();
        command.args(arguments);

        return self.checked(command);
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

    fn checked(&self, command: Command) -> Result<Vec<u8>> {
        return self.checked_raw(command).map(trim_one_newline);
    }

    fn checked_raw(&self, mut command: Command) -> Result<Vec<u8>> {
        let output = command.output().map_err(|error| {
            return Error::tmux_with_source(
                format!(
                    "could not run tmux executable {}",
                    self.executable.display()
                ),
                error,
            );
        })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let message = format!(
                "tmux command failed with {}: {}",
                output.status,
                stderr.trim()
            );

            // tmux reports a missing server only through its diagnostic text.
            if stderr.contains("no server running") || stderr.contains("error connecting to") {
                return Err(Error::ServerUnavailable { message });
            }
            return Err(Error::tmux(message));
        }

        return Ok(output.stdout);
    }

    /// Check that the executable is tmux 3.6 or newer, the oldest release that prints format
    /// output without escaping it.
    ///
    /// # Errors
    /// Returns [`Error::Tmux`] when tmux cannot run, reports no version, or is older.
    pub fn require_supported_version(&self) -> Result<()> {
        let output = Command::new(&self.executable)
            .arg("-V")
            .output()
            .map_err(|source| return Error::filesystem(&self.executable, source))?;

        let text = String::from_utf8_lossy(&output.stdout);
        let reported = text.trim();
        let version = reported.strip_prefix("tmux ").unwrap_or(reported);

        // Development builds report `master` or `next-3.7`.
        if version == "master" {
            return Ok(());
        }

        let number = version.strip_prefix("next-").unwrap_or(version);
        let (major, rest) = number.split_once('.').unwrap_or((number, ""));
        let minor = rest
            .split(|character: char| return !character.is_ascii_digit())
            .next()
            .unwrap_or_default();

        let parsed = major
            .parse::<u32>()
            .ok()
            .zip(minor.parse::<u32>().ok())
            .ok_or_else(|| {
                return Error::tmux(format!("cannot read the tmux version from `{reported}`"));
            })?;

        if parsed < MINIMUM_VERSION {
            return Err(Error::tmux(format!(
                "{reported} is too old; Termtrace needs tmux {}.{} or newer",
                MINIMUM_VERSION.0, MINIMUM_VERSION.1
            )));
        }
        return Ok(());
    }

    /// Read a global option.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn option(&self, name: &str) -> Result<Vec<u8>> {
        return self.output(["show-options", "-gqv", name]);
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
    /// Values come from format expansion, so `names` must be global user options that no
    /// session, window, or pane overrides; unset and empty options both read as empty.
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
        let format = encoded_format(
            ["#{pid}".to_owned(), "#{socket_path}".to_owned()]
                .into_iter()
                .chain(names.iter().map(|name| return format!("#{{{name}}}"))),
        );

        // `display-message` passes its format through strftime, which corrupts the percent
        // encoding; `list-commands` expands it once, for its single named command. Unlike a
        // read, `list-commands` starts a missing server; `-N` keeps it from starting one
        // without the configuration a private server's first command passes.
        let mut arguments = vec![
            "-N",
            "list-commands",
            "-F",
            format.as_str(),
            "display-message",
        ];

        if let Some(name) = global {
            arguments.extend([";", "show-options", "-gqv", name]);
        }

        let mut command = self.command();
        command.args(arguments);
        let output = self.checked_raw(command)?;
        return parse_options_output(names, &output);
    }

    /// Whether the current integration version is enabled.
    pub fn is_integration_enabled(&self) -> bool {
        return self.option_text(options::VERSION).ok().as_deref()
            == Some(options::INTEGRATION_VERSION);
    }

    /// Read a pane option.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn pane_option(&self, pane: &str, name: &str) -> Result<Vec<u8>> {
        return self.output(["show-options", "-pqv", "-t", pane, name]);
    }

    /// Expand a format for a pane.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn pane_format(&self, pane: &str, format: &str) -> Result<Vec<u8>> {
        return self.output(["display-message", "-p", "-t", pane, format]);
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
        let mut command = self.command();
        command
            .arg("display-message")
            .arg("-p")
            .arg("-t")
            .arg(target)
            .arg(format);
        let bytes = self.checked(command).map_err(|error| {
            return Error::tmux_with_source(
                format!("tmux target {} is unavailable", target.to_string_lossy()),
                error,
            );
        })?;

        return parse_identifier(Some(&bytes), prefix, kind);
    }

    /// Set a global option.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn set_option(&self, name: &str, value: &OsStr) -> Result<()> {
        return self.run(set_option_arguments(name, value));
    }

    /// Remove a global option.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn unset_option(&self, name: &str) -> Result<()> {
        return self.run(unset_option_arguments(name));
    }

    /// Set a pane option.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn set_pane_option(&self, pane: &str, name: &str, value: &OsStr) -> Result<()> {
        return self.run(set_pane_option_arguments(pane, name, value));
    }

    /// Remove a pane option.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn unset_pane_option(&self, pane: &str, name: &str) -> Result<()> {
        return self.run(unset_pane_option_arguments(pane, name));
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
    /// Returns tmux failures.
    pub fn set_hook(&self, name: &str, value: &OsStr) -> Result<()> {
        return self.run(set_hook_arguments(name, value));
    }

    /// Remove Termtrace's guarded hook command.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn unset_hook(&self, name: &str) -> Result<()> {
        return self.run(unset_hook_arguments(name));
    }

    /// Kill a pane.
    ///
    /// # Errors
    /// Returns tmux failures, including an absent pane.
    pub fn kill_pane(&self, pane: &str) -> Result<()> {
        return self.run(kill_pane_arguments(pane));
    }

    /// Run `batch` in order with as few tmux commands as its size allows.
    ///
    /// tmux abandons the rest of a command list at its first failure, so a failure leaves
    /// later commands unrun, as running them one by one would.
    ///
    /// # Errors
    /// Returns the first tmux failure.
    pub fn run_batch(&self, batch: &CommandBatch) -> Result<()> {
        let mut list: Vec<&OsStr> = Vec::new();
        let mut size = 0_usize;

        for command in &batch.commands {
            let command_size = command
                .iter()
                .map(|argument| return argument.len().saturating_add(1))
                .sum::<usize>();

            if !list.is_empty() && size.saturating_add(command_size) > BATCH_BYTES {
                self.run(&list)?;
                list.clear();
                size = 0;
            }

            if !list.is_empty() {
                list.push(OsStr::new(";"));
                size = size.saturating_add(2);
            }

            list.extend(command.iter().map(OsString::as_os_str));
            size = size.saturating_add(command_size);
        }

        if list.is_empty() {
            return Ok(());
        }
        return self.run(&list);
    }

    /// Run a shell command in the background under the tmux server.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn run_shell_background(&self, value: &OsStr) -> Result<()> {
        let mut command = self.command();
        command.arg("run-shell").arg("-b").arg(value);

        return self.checked(command).map(drop);
    }

    /// Wake the supervisor; a signal sent while it is not waiting is kept until it waits.
    ///
    /// # Errors
    /// Returns tmux failures.
    pub fn signal_observer(&self) -> Result<()> {
        return self.run(["wait-for", "-S", options::OBSERVER_CHANNEL]);
    }

    /// Command that exits once the supervisor channel is signaled or the server exits.
    pub fn observer_wait_command(&self) -> Command {
        let mut command = self.command();
        command.args(["wait-for", options::OBSERVER_CHANNEL]);
        return command;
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
        let mut output = self.output(["list-panes", "-a", "-F", row_format().as_str()])?;
        if !output.is_empty() {
            output.push(b'\n');
        }

        return parse_rows(&output);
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

        let filter = format!("#{{==:#{{pane_id}},{pane_id}}}");
        let mut output = self.output([
            "list-panes",
            "-t",
            pane_id.as_str(),
            "-f",
            filter.as_str(),
            "-F",
            row_format().as_str(),
        ])?;
        output.push(b'\n');

        return parse_rows(&output)?
            .into_iter()
            .next()
            .ok_or_else(|| return Error::tmux(format!("tmux pane {pane} is unavailable")));
    }
}

/// tmux commands for [`TmuxClient::run_batch`], kept in insertion order.
#[derive(Clone, Debug, Default)]
pub struct CommandBatch {
    commands: Vec<Vec<OsString>>,
}

impl CommandBatch {
    /// An empty batch.
    pub fn new() -> Self {
        return Self::default();
    }

    /// Add [`TmuxClient::set_option`].
    pub fn set_option(&mut self, name: &str, value: &OsStr) {
        self.commands.push(set_option_arguments(name, value));
    }

    /// Add [`TmuxClient::unset_option`].
    pub fn unset_option(&mut self, name: &str) {
        self.commands.push(unset_option_arguments(name));
    }

    /// Add [`TmuxClient::set_pane_option`].
    pub fn set_pane_option(&mut self, pane: &str, name: &str, value: &OsStr) {
        self.commands
            .push(set_pane_option_arguments(pane, name, value));
    }

    /// Add [`TmuxClient::unset_pane_option`].
    pub fn unset_pane_option(&mut self, pane: &str, name: &str) {
        self.commands.push(unset_pane_option_arguments(pane, name));
    }

    /// Add [`TmuxClient::set_hook`].
    pub fn set_hook(&mut self, name: &str, value: &OsStr) {
        self.commands.push(set_hook_arguments(name, value));
    }

    /// Add [`TmuxClient::unset_hook`].
    pub fn unset_hook(&mut self, name: &str) {
        self.commands.push(unset_hook_arguments(name));
    }

    /// Add [`TmuxClient::kill_pane`].
    pub fn kill_pane(&mut self, pane: &str) {
        self.commands.push(kill_pane_arguments(pane));
    }
}

fn set_option_arguments(name: &str, value: &OsStr) -> Vec<OsString> {
    return vec![
        OsString::from("set-option"),
        OsString::from("-gq"),
        OsString::from(name),
        option_argument(value).into_owned(),
    ];
}

fn unset_option_arguments(name: &str) -> Vec<OsString> {
    return ["set-option", "-gqu", name].map(OsString::from).to_vec();
}

fn set_pane_option_arguments(pane: &str, name: &str, value: &OsStr) -> Vec<OsString> {
    return vec![
        OsString::from("set-option"),
        OsString::from("-pq"),
        OsString::from("-t"),
        OsString::from(pane),
        OsString::from(name),
        option_argument(value).into_owned(),
    ];
}

fn unset_pane_option_arguments(pane: &str, name: &str) -> Vec<OsString> {
    return ["set-option", "-pqu", "-t", pane, name]
        .map(OsString::from)
        .to_vec();
}

fn set_hook_arguments(name: &str, value: &OsStr) -> Vec<OsString> {
    return vec![
        OsString::from("set-hook"),
        OsString::from("-g"),
        OsString::from(hook_name(name)),
        value.to_owned(),
    ];
}

fn unset_hook_arguments(name: &str) -> Vec<OsString> {
    return vec![
        OsString::from("set-hook"),
        OsString::from("-gu"),
        OsString::from(hook_name(name)),
    ];
}

fn kill_pane_arguments(pane: &str) -> Vec<OsString> {
    return ["kill-pane", "-t", pane].map(OsString::from).to_vec();
}

fn option_argument(value: &OsStr) -> Cow<'_, OsStr> {
    let Some(prefix) = value.as_bytes().strip_suffix(b";") else {
        return Cow::Borrowed(value);
    };
    let mut escaped = prefix.to_vec();
    escaped.extend_from_slice(b"\\;");
    return Cow::Owned(OsString::from_vec(escaped));
}

/// Global option values and server facts read by [`TmuxClient::options`].
#[derive(Clone, Debug)]
pub struct OptionValues {
    pid: Vec<u8>,
    socket_path: Vec<u8>,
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
    /// Returns an invalid PID or a socket path that is not a Unix socket.
    pub fn server_identity(&self) -> Result<TmuxServerIdentity> {
        let pid = str::from_utf8(&self.pid)
            .ok()
            .and_then(|pid| return pid.parse::<u32>().ok())
            .ok_or_else(|| return Error::tmux("tmux returned an invalid server PID"))?;

        if self.socket_path.is_empty() {
            return Err(Error::tmux("tmux returned an empty server socket path"));
        }

        let path = Path::new(OsStr::from_bytes(&self.socket_path));
        let metadata = fs_err::symlink_metadata(path)
            .map_err(|error| return Error::filesystem(path, error))?;

        if !metadata.file_type().is_socket() {
            return Err(Error::tmux(format!(
                "tmux server path is not a Unix socket: {}",
                path.display()
            )));
        }
        return Ok(TmuxServerIdentity {
            pid,
            socket_path: ByteString::from(self.socket_path.as_slice()),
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

fn encoded_format(fields: impl IntoIterator<Item = String>) -> String {
    let fields = fields
        .into_iter()
        .map(|field| {
            return format!("#{{s|\u{1e}|%1E|:#{{s|\u{1f}|%1F|:#{{s|%|%25|:{field}}}}}}}");
        })
        .collect::<Vec<_>>();

    return format!("{}\u{1e}", fields.join("\u{1f}"));
}

fn decode_fields(row: &[u8]) -> Vec<Vec<u8>> {
    return row
        .split(|byte| return *byte == FIELD)
        .map(|field| return percent_decode(field).collect::<Vec<_>>())
        .collect();
}

fn row_format() -> String {
    let fields = [
        "#{pane_dead}".to_owned(),
        "#{pane_id}".to_owned(),
        "#{pane_pid}".to_owned(),
        format!("#{{{}}}", options::GRANDFATHERED_PID),
        format!("#{{{}}}", options::SELECTED_PID),
        format!("#{{{}}}", options::EXCLUDED_PID),
        "#{session_id}".to_owned(),
        "#{session_name}".to_owned(),
        "#{window_id}".to_owned(),
        "#{window_index}".to_owned(),
        "#{window_name}".to_owned(),
        "#{window_layout}".to_owned(),
        "#{window_active}".to_owned(),
        "#{window_zoomed_flag}".to_owned(),
        "#{pane_active}".to_owned(),
        "#{pane_in_mode}".to_owned(),
        "#{pane_mode}".to_owned(),
        "#{pane_current_command}".to_owned(),
        format!("#{{{}}}", options::PANE_SESSION),
    ];
    return encoded_format(fields);
}

/// Parse `list-panes` output framed by [`row_format`]; option values may contain newlines.
fn parse_rows(output: &[u8]) -> Result<Vec<PaneRow>> {
    let mut rows = Vec::new();
    let mut rest = output;
    while !rest.is_empty() {
        let end = rest
            .windows(ROW_END.len())
            .position(|window| return window == ROW_END)
            .ok_or_else(|| {
                return Error::tmux("tmux returned an unterminated pane row");
            })?;
        let (row, tail) = rest.split_at(end);
        rest = tail.get(ROW_END.len()..).unwrap_or_default();
        rows.push(parse_row(row)?);
    }

    return Ok(rows);
}

fn parse_row(row: &[u8]) -> Result<PaneRow> {
    let fields = decode_fields(row);
    let [dead, pane_id, pid, grandfathered, selected, excluded, session_id, session_name, window_id, window_index, window_name, layout, window_active, zoomed, pane_active, in_mode, pane_mode, current_command, recording_session] =
        fields.as_slice()
    else {
        return Err(Error::tmux("tmux returned an invalid pane row"));
    };

    let text = |field: &[u8]| -> Result<String> {
        return String::from_utf8(field.to_vec()).map_err(|source| {
            return Error::invalid_with_source("tmux returned a non-UTF-8 pane field", source);
        });
    };

    let number = |field: &[u8]| -> Option<u32> {
        return str::from_utf8(field).ok()?.parse().ok();
    };

    return Ok(PaneRow {
        dead: dead.as_slice() == b"1",
        pid: number(pid),
        marks: PaneMarks {
            grandfathered: number(grandfathered),
            selected: number(selected),
            excluded: number(excluded),
        },
        window_name: ByteString::from(window_name.as_slice()),
        current_command: ByteString::from(current_command.as_slice()),
        snapshot: TmuxPaneSnapshot {
            session_id: parse_identifier(Some(session_id), b'$', "session")?,
            session_name: text(session_name)?,
            window_id: parse_identifier(Some(window_id), b'@', "window")?,
            window_index: number(window_index).ok_or_else(|| {
                return Error::tmux("tmux returned an invalid window index");
            })?,
            layout: text(layout)?,
            window_active: window_active.as_slice() == b"1",
            zoomed: zoomed.as_slice() == b"1",
            pane_id: parse_identifier(Some(pane_id), b'%', "pane")?,
            pane_active: pane_active.as_slice() == b"1",
            copy_mode: in_mode.as_slice() != b"0",
            pane_mode: text(pane_mode)?,
            recording_session: (!recording_session.is_empty())
                .then(|| return ByteString::from(recording_session.as_slice())),
        },
    });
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

fn parse_options_output(names: &[&'static str], output: &[u8]) -> Result<(OptionValues, Vec<u8>)> {
    let end = output
        .windows(ROW_END.len())
        .position(|window| return window == ROW_END)
        .ok_or_else(|| {
            return Error::tmux("tmux returned an unterminated option row");
        })?;
    let (row, tail) = output.split_at(end);
    let tail = trim_one_newline(tail.get(ROW_END.len()..).unwrap_or_default().to_vec());
    let mut fields = decode_fields(row).into_iter();
    let (Some(pid), Some(socket_path)) = (fields.next(), fields.next()) else {
        return Err(Error::tmux("tmux returned an invalid option row"));
    };
    let values = names
        .iter()
        .copied()
        .zip(fields.by_ref())
        .collect::<Vec<_>>();

    if values.len() != names.len() || fields.next().is_some() {
        return Err(Error::tmux("tmux returned an invalid option row"));
    }
    return Ok((
        OptionValues {
            pid,
            socket_path,
            values,
        },
        tail,
    ));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_keep_newlines_inside_option_values() {
        let row = |pane: &str, session: &[u8]| {
            let mut bytes = format!(
                "0\x1f{pane}\x1f42\x1f\x1f42\x1f\x1f$1\x1fmain\x1f@2\x1f0\x1fshell\x1flayout\x1f1\x1f0\x1f1\x1f0\x1f\x1fsh\x1f"
            )
            .into_bytes();
            bytes.extend_from_slice(session);
            bytes.extend_from_slice(ROW_END);
            return bytes;
        };
        let mut output = row("%1", b"/state/a\nb");
        output.extend(row("%2", b""));
        let rows = parse_rows(&output).expect("framed rows");
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows.first()
                .and_then(|row| return row.snapshot.recording_session.clone()),
            Some(ByteString::from(b"/state/a\nb".as_slice()))
        );
        assert_eq!(
            rows.first().map(|row| return row.marks.selected),
            Some(Some(42))
        );
        assert!(rows
            .get(1)
            .is_some_and(|row| return row.snapshot.recording_session.is_none()));
        assert!(parse_rows(b"0\x1f%1\x1e\n").is_err());
    }

    #[test]
    fn batched_options_parse_absent_empty_and_multiline_global_values() {
        let row = b"42\x1f/tmp/tmux.sock\x1fenabled\x1e\n";
        let (parsed, global) =
            parse_options_output(&["@termtrace"], row).expect("unset optional global value");

        assert_eq!(parsed.pid, b"42");
        assert_eq!(parsed.socket_path, b"/tmp/tmux.sock");
        assert_eq!(parsed.option("@termtrace").expect("option"), b"enabled");
        assert_eq!(global, b"");

        let mut empty_global = row.to_vec();
        empty_global.push(b'\n');
        let (_, global) =
            parse_options_output(&["@termtrace"], &empty_global).expect("empty global value");

        assert_eq!(global, b"");

        let mut multiline_global = row.to_vec();
        multiline_global.extend_from_slice(b"first\nsecond\n");
        let (_, global) = parse_options_output(&["@termtrace"], &multiline_global)
            .expect("multiline global value");

        assert_eq!(global, b"first\nsecond");

        let mut trailing_newline_global = row.to_vec();
        trailing_newline_global.extend_from_slice(b"first\n\n");
        let (_, global) = parse_options_output(&["@termtrace"], &trailing_newline_global)
            .expect("global value ending in newline");

        assert_eq!(global, b"first\n");
        assert!(
            parse_options_output(&["@termtrace"], b"42\x1f/tmp/tmux.sock\x1fenabled\x1e").is_err()
        );
    }
}
