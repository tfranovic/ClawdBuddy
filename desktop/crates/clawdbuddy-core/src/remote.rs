//! Remote servers over SSH: a Claude Code account on another machine.
//!
//! A server is listed in the config (`remotes = work, gpu` and the
//! `remote_<name>_*` keys, [`crate::config::Settings::remotes`]) and is an
//! account keyed `ssh://<name>` ([`key`]), so the engine, the selector and
//! the backoff keep their `PathBuf` keys. Nothing may treat such a key as a
//! folder on this computer: [`is_remote`] guards every place that would.
//!
//! Everything goes through the system `ssh` (OpenSSH), never a prompt:
//! keys or the agent only, `BatchMode`, strict host keys checked against
//! `~/.ssh/known_hosts` and ClawdBuddy's own `<state>/known_hosts`
//! ([`ssh_args`]). Commands run on the server through `sh -c` with every
//! argument shell-quoted ([`quote`], [`quote_path`]). The process runner is
//! injectable ([`Runner`]) so tests never reach a real host.
//!
//! What runs there:
//!
//! * usage: the credentials file read over SSH and the usage endpoint asked
//!   from this computer, else `claude /usage` (or the probe) on the server
//!   ([`poll`]);
//! * hooks: a shell one-liner per hook that drops the hook's input into
//!   `~/.clawdbuddy/inbox/` ([`hook_command`]); the server needs no
//!   ClawdBuddy binary;
//! * the inbox stream: one long-lived `ssh` per server running
//!   [`inbox_script`], which prints the inbox files and Claude Code's
//!   session list as frames ([`FrameParser`]).

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::probe::{Plan, Polled, ProbeRun};
use crate::sessions::Running;
use crate::usage::{UsageError, UsageReading};

/// The account key's prefix: `ssh://<name>`.
pub const SCHEME: &str = "ssh://";
/// A server name's longest form (it is also the board label).
pub const NAME_MAX: usize = 8;
/// The SSH port when none is set.
pub const DEFAULT_PORT: u16 = 22;
/// The Claude Code folder on the server when none is set.
pub const DEFAULT_DIR: &str = "~/.claude";
/// `$0` of every remote hook command: the marker that makes it ours.
pub const MARKER: &str = "clawdbuddy-remote";
/// The inbox the remote hooks write to, under the server's `$HOME`.
pub const INBOX: &str = ".clawdbuddy/inbox";
/// Seconds `ssh` waits for the connection (`ConnectTimeout`).
pub const CONNECT_TIMEOUT_SECS: u64 = 10;
/// A short command over SSH (a file read or write, the connection test).
pub const SHORT_TIMEOUT: Duration = Duration::from_secs(30);
/// `claude` on the server: the CLI's own timeout plus the connection.
pub const CLAUDE_TIMEOUT: Duration = Duration::from_secs(45);
/// What a non-interactive SSH session lacks on its `PATH`.
pub const PATH_PREFIX: &str =
    "$HOME/.local/bin:$HOME/.claude/local:$HOME/.npm-global/bin:/usr/local/bin:/opt/homebrew/bin";
/// An inbox file older than this (s) is deleted without being sent: it was
/// left over from a disconnect.
pub const INBOX_STALE_MINUTES: u32 = 10;
/// A frame's body longer than this is skipped.
pub const MAX_FRAME_BYTES: usize = 1 << 20;
/// The longest a control socket path may be (Unix sockets allow about 104
/// bytes, and `ssh` adds a temporary suffix while it sets one up).
pub const CONTROL_PATH_MAX: usize = 100;

/// The account key of server `name`.
pub fn key(name: &str) -> PathBuf {
    PathBuf::from(format!("{SCHEME}{name}"))
}

/// The server name of an account key, when it is a remote one.
pub fn name_of(account: &Path) -> Option<&str> {
    account.to_str()?.strip_prefix(SCHEME).filter(|n| valid_name(n))
}

/// The account is a remote server's (`ssh://…`): not a folder here.
pub fn is_remote(account: &Path) -> bool {
    account.to_str().is_some_and(|s| s.starts_with(SCHEME))
}

/// A server name: `[a-z0-9-]`, 1 to [`NAME_MAX`] characters.
pub fn valid_name(name: &str) -> bool {
    (1..=NAME_MAX).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// One remote server, as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteServer {
    /// `[a-z0-9-]`, 1-8 characters, unique; also the board label.
    pub name: String,
    /// IP or host name (`remote_<name>_host`).
    pub host: String,
    /// SSH port (`remote_<name>_port`, default 22).
    pub port: u16,
    /// The user to sign in as (`remote_<name>_user`).
    pub user: String,
    /// The identity file (`remote_<name>_key`); `None`: the agent, ssh's
    /// defaults and `~/.ssh/config`.
    pub key: Option<PathBuf>,
    /// The Claude Code folder on the server (`remote_<name>_dir`, default
    /// `~/.claude`), as the server spells it.
    pub dir: String,
    /// The path of `claude` on the server (`remote_<name>_claude`); `None`:
    /// found on a login shell's `PATH` and the usual install folders.
    pub claude: Option<String>,
    /// It passed a connection test (`remote_<name>_tested`): set when it's
    /// added from the Accounts page or tested there later. A server added
    /// by hand in the config file shows as not tested until then.
    pub tested: bool,
}

impl RemoteServer {
    /// A server with the default port and folder.
    pub fn new(name: &str, host: &str, user: &str) -> Self {
        RemoteServer {
            name: name.to_owned(),
            host: host.to_owned(),
            port: DEFAULT_PORT,
            user: user.to_owned(),
            key: None,
            dir: DEFAULT_DIR.to_owned(),
            claude: None,
            tested: false,
        }
    }

    /// Its account key, `ssh://<name>`.
    pub fn account(&self) -> PathBuf {
        key(&self.name)
    }

    /// `user@host:port`, for the Accounts page.
    pub fn destination(&self) -> String {
        format!("{}@{}:{}", self.user, self.host, self.port)
    }

    /// The folder is Claude Code's default, `~/.claude`: `claude` runs there
    /// with `CLAUDE_CONFIG_DIR` unset, as it does locally.
    pub fn default_dir(&self) -> bool {
        matches!(self.dir.trim_end_matches('/'), "~/.claude" | "$HOME/.claude")
    }

    /// Whether the fields can be saved and used: a valid name, a host and
    /// user with nothing a shell or the config file would read differently,
    /// a port, paths without `#` (a comment in the config file). The error
    /// is a sentence for the form.
    pub fn validate(&self) -> Result<(), String> {
        if !valid_name(&self.name) {
            return Err("The name is 1 to 8 lower-case letters, digits or dashes.".into());
        }
        let plain = |s: &str| {
            !s.is_empty()
                && !s.starts_with('-')
                && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']' | '%'))
        };
        if !plain(&self.host) {
            return Err("Enter the server's host name or IP address.".into());
        }
        if !plain(&self.user) || self.user.contains([':', '[', ']', '%']) {
            return Err("Enter the user name to sign in as.".into());
        }
        if self.port == 0 {
            return Err("The port is a number from 1 to 65535.".into());
        }
        let path_ok = |s: &str| !s.is_empty() && !s.contains(['#', '\n', '\r', '\0']);
        if self.key.as_ref().is_some_and(|k| !path_ok(&k.to_string_lossy())) {
            return Err("The key file's path can't contain #.".into());
        }
        if !path_ok(self.dir.trim()) {
            return Err("Enter the Claude Code folder on the server (usually ~/.claude).".into());
        }
        if self.claude.as_deref().is_some_and(|c| !path_ok(c)) {
            return Err("The path of claude on the server can't contain #.".into());
        }
        Ok(())
    }
}

/// A word for `sh`: as it is when it holds nothing a shell interprets,
/// else single-quoted (a `'` inside becomes `'\''`).
pub fn quote(s: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "/._-+,:@%".contains(c);
    if !s.is_empty() && s.chars().all(safe) {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// A path on the server for `sh`: [`quote`]d, with a leading `~/` (or
/// `$HOME/`) as `"$HOME"/…` so the server's shell expands it.
pub fn quote_path(p: &str) -> String {
    if p == "~" || p == "$HOME" {
        return "\"$HOME\"".into();
    }
    for prefix in ["~/", "$HOME/"] {
        if let Some(rest) = p.strip_prefix(prefix) {
            return if rest.is_empty() { "\"$HOME\"/".into() } else { format!("\"$HOME\"/{}", quote(rest)) };
        }
    }
    quote(p)
}

/// The command line `ssh` hands the server: `sh -c '<script>'` (or `sh -lc`
/// for a login shell's `PATH`). The user's own shell only ever sees one
/// single-quoted word.
pub fn sh_command(script: &str, login: bool) -> String {
    format!("sh -{}c {}", if login { "l" } else { "" }, quote(script))
}

/// Where this computer keeps what SSH needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshContext {
    /// The state dir: `known_hosts` and the control sockets (`ssh/`).
    pub state_dir: PathBuf,
    /// The user's home (`~/.ssh/known_hosts`).
    pub home: PathBuf,
    /// Share one connection per server (`ControlMaster`): Unix only, where
    /// OpenSSH has it.
    pub share: bool,
}

impl SshContext {
    /// For the user's own paths.
    pub fn new(paths: &crate::Paths) -> Self {
        SshContext { state_dir: paths.state_dir.clone(), home: paths.home.clone(), share: cfg!(unix) }
    }

    /// ClawdBuddy's own known hosts, `<state>/known_hosts`: the servers
    /// trusted on the Accounts page.
    pub fn known_hosts(&self) -> PathBuf {
        self.state_dir.join("known_hosts")
    }

    /// The control sockets' folder, `<state>/ssh`.
    pub fn control_dir(&self) -> PathBuf {
        self.state_dir.join("ssh")
    }

    /// Connection sharing is on and its socket path fits (`%C` is 40
    /// characters, plus `ssh`'s temporary suffix of about 17).
    fn sharing(&self) -> bool {
        self.share && self.control_dir().as_os_str().len() + 1 + 40 + 17 < CONTROL_PATH_MAX
    }
}

/// A file for an `ssh -o` value: double-quoted when it holds whitespace
/// (`UserKnownHostsFile` lists files separated by spaces).
fn ssh_file(p: &Path) -> String {
    let s = p.to_string_lossy();
    if s.contains(char::is_whitespace) {
        format!("\"{s}\"")
    } else {
        s.into_owned()
    }
}

/// `ssh`'s arguments for `server`, up to and including the host; the remote
/// command follows.
pub fn ssh_args(server: &RemoteServer, ctx: &SshContext) -> Vec<OsString> {
    let mut a: Vec<OsString> = vec!["-T".into()];
    let mut o = |v: String| {
        a.push("-o".into());
        a.push(v.into());
    };
    o("BatchMode=yes".into());
    o(format!("ConnectTimeout={CONNECT_TIMEOUT_SECS}"));
    o("ServerAliveInterval=15".into());
    o("ServerAliveCountMax=3".into());
    o("StrictHostKeyChecking=yes".into());
    o(format!(
        "UserKnownHostsFile={} {}",
        ssh_file(&ctx.home.join(".ssh").join("known_hosts")),
        ssh_file(&ctx.known_hosts())
    ));
    o("LogLevel=ERROR".into());
    if server.key.is_some() {
        o("IdentitiesOnly=yes".into());
    }
    if ctx.sharing() {
        o("ControlMaster=auto".into());
        o(format!("ControlPath={}", ssh_file(&ctx.control_dir().join("%C"))));
        o("ControlPersist=600".into());
    }
    if let Some(k) = &server.key {
        a.push("-i".into());
        a.push(k.clone().into_os_string());
    }
    a.push("-p".into());
    a.push(server.port.to_string().into());
    a.push("-l".into());
    a.push(server.user.clone().into());
    a.push(server.host.clone().into());
    a
}

/// What a finished process left.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Output {
    /// Its exit code (`None`: killed by a signal, or by the timeout).
    pub code: Option<i32>,
    /// Its standard output.
    pub stdout: Vec<u8>,
    /// Its standard error.
    pub stderr: Vec<u8>,
    /// It ran past the timeout and was killed.
    pub timed_out: bool,
}

impl Output {
    /// Standard output as text.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// Runs a program to completion: the system's ([`SystemRunner`]) or a
/// test's stand-in.
pub trait Runner {
    /// Run `program` with `args`, feeding it `stdin` (none: no input), and
    /// kill it after `timeout`.
    fn run(&self, program: &str, args: &[OsString], stdin: Option<&[u8]>, timeout: Duration) -> io::Result<Output>;
}

/// Runs real processes.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemRunner;

impl Runner for SystemRunner {
    fn run(&self, program: &str, args: &[OsString], stdin: Option<&[u8]>, timeout: Duration) -> io::Result<Output> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        no_window(&mut cmd);
        let mut child = cmd.spawn()?;
        let feeder = match (stdin, child.stdin.take()) {
            (Some(data), Some(mut pipe)) => {
                let data = data.to_vec();
                Some(std::thread::spawn(move || {
                    let _ = pipe.write_all(&data);
                }))
            }
            _ => None,
        };
        let read = |mut r: Box<dyn io::Read + Send>| {
            std::thread::spawn(move || {
                let mut v = Vec::new();
                let _ = r.read_to_end(&mut v);
                v
            })
        };
        let out = read(Box::new(child.stdout.take().expect("piped")));
        let err = read(Box::new(child.stderr.take().expect("piped")));
        let start = Instant::now();
        let (code, timed_out) = loop {
            match child.try_wait()? {
                Some(st) => break (st.code(), false),
                None if start.elapsed() >= timeout => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break (None, true);
                }
                None => std::thread::sleep(Duration::from_millis(25)),
            }
        };
        if let Some(f) = feeder {
            let _ = f.join();
        }
        Ok(Output { code, stdout: out.join().unwrap_or_default(), stderr: err.join().unwrap_or_default(), timed_out })
    }
}

/// No console window for a child process on Windows.
pub fn no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// Why `ssh` didn't get a command to the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshError {
    /// The server's host key is in no known_hosts file: trust it first.
    HostKeyUnknown,
    /// The server's host key differs from the one trusted.
    HostKeyChanged,
    /// The server refused every key offered.
    AuthRefused,
    /// No answer in time.
    Timeout,
    /// Nothing listens on that port.
    Refused,
    /// The host name doesn't resolve, or there's no route to it.
    NoRoute(String),
    /// `ssh` itself couldn't be run.
    NoSsh(String),
    /// Anything else `ssh` said (its last line).
    Other(String),
}

impl SshError {
    /// What went wrong, as the end of a sentence ("Can't reach work: …").
    pub fn plain(&self) -> String {
        match self {
            SshError::HostKeyUnknown => {
                "its host key isn't trusted yet. Test the connection on the Accounts page to check and trust it.".into()
            }
            SshError::HostKeyChanged => "its host key has changed since it was trusted. If the server was \
                 reinstalled, remove its old key from known_hosts; otherwise someone may be in between."
                .into(),
            SshError::AuthRefused => {
                "the server refused the sign-in. ClawdBuddy signs in with your SSH keys or agent: check the user \
                 and key file."
                    .into()
            }
            SshError::Timeout => "the connection timed out.".into(),
            SshError::Refused => "the connection was refused. Check the host and port, and that SSH runs there.".into(),
            SshError::NoRoute(d) => format!("{d}."),
            SshError::NoSsh(e) => format!("couldn't run ssh ({e}). Install OpenSSH."),
            SshError::Other(e) => e.trim_end_matches('.').to_owned() + ".",
        }
    }

    /// "Can't reach `<name>`: …".
    pub fn message(&self, name: &str) -> String {
        format!("Can't reach {name}: {}", self.plain())
    }

    /// As a poll's miss: transient, so the account backs off.
    pub fn usage_error(&self, name: &str) -> UsageError {
        UsageError::Unreachable(self.message(name))
    }
}

impl std::fmt::Display for SshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.plain())
    }
}

impl std::error::Error for SshError {}

/// Read `ssh`'s complaint (exit 255).
pub fn classify(stderr: &str) -> SshError {
    let l = stderr.to_ascii_lowercase();
    if l.contains("remote host identification has changed") || l.contains("host key for") && l.contains("has changed") {
        SshError::HostKeyChanged
    } else if l.contains("host key verification failed")
        || l.contains("no matching host key")
        || l.contains("host key is known")
    {
        SshError::HostKeyUnknown
    } else if l.contains("permission denied") || l.contains("too many authentication failures") {
        SshError::AuthRefused
    } else if l.contains("timed out") {
        SshError::Timeout
    } else if l.contains("connection refused") {
        SshError::Refused
    } else if l.contains("could not resolve hostname")
        || l.contains("name or service not known")
        || l.contains("nodename nor servname")
    {
        SshError::NoRoute("its host name doesn't resolve".into())
    } else if l.contains("no route to host") || l.contains("network is unreachable") {
        SshError::NoRoute("there's no route to it".into())
    } else {
        let last = stderr.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("ssh failed");
        SshError::Other(crate::usage::snippet(last))
    }
}

/// Make the control sockets' folder (owner only). A failure turns sharing
/// off rather than failing the call.
fn prepare(ctx: &SshContext) -> SshContext {
    if !ctx.sharing() {
        return ctx.clone();
    }
    let dir = ctx.control_dir();
    let made = std::fs::create_dir_all(&dir).and_then(|()| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    });
    SshContext { share: made.is_ok(), ..ctx.clone() }
}

/// Run `command` (a [`sh_command`]) on `server`. `Ok` is whatever the remote
/// command did, its own exit code included; `Err` is SSH failing to get it
/// there.
pub fn exec(
    server: &RemoteServer,
    ctx: &SshContext,
    runner: &dyn Runner,
    command: &str,
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Result<Output, SshError> {
    let ctx = prepare(ctx);
    let mut args = ssh_args(server, &ctx);
    args.push(command.into());
    let out = runner.run("ssh", &args, stdin, timeout).map_err(|e| SshError::NoSsh(e.to_string()))?;
    if out.timed_out {
        return Err(SshError::Timeout);
    }
    if out.code == Some(255) {
        return Err(classify(&String::from_utf8_lossy(&out.stderr)));
    }
    Ok(out)
}

// ---- host keys ----

/// A server's host keys as `ssh-keyscan` read them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostKeys {
    /// The known_hosts lines.
    pub lines: String,
    /// Their fingerprints, as `ssh-keygen -l` prints them
    /// (`256 SHA256:… host (ED25519)`).
    pub fingerprints: Vec<String>,
}

/// Ask the server for its host keys (`ssh-keyscan -p <port> -T 10 <host>`)
/// and fingerprint them (`ssh-keygen -lf -`), to show before trusting them.
pub fn scan_host_key(server: &RemoteServer, runner: &dyn Runner) -> Result<HostKeys, SshError> {
    let args: Vec<OsString> =
        ["-p", &server.port.to_string(), "-T", "10", &server.host].iter().map(OsString::from).collect();
    let out = runner
        .run("ssh-keyscan", &args, None, Duration::from_secs(20))
        .map_err(|e| SshError::NoSsh(format!("ssh-keyscan: {e}")))?;
    if out.timed_out {
        return Err(SshError::Timeout);
    }
    let lines: String = out
        .text()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| format!("{l}\n"))
        .collect();
    if lines.is_empty() {
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        return Err(match classify(&err) {
            SshError::Other(_) => SshError::Other("the server sent no host key".into()),
            e => e,
        });
    }
    let fp = runner
        .run("ssh-keygen", &["-lf".into(), "-".into()], Some(lines.as_bytes()), Duration::from_secs(10))
        .map_err(|e| SshError::NoSsh(format!("ssh-keygen: {e}")))?;
    let fingerprints = fp.text().lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect();
    Ok(HostKeys { lines, fingerprints })
}

/// Trust scanned host keys: append them to `<state>/known_hosts`.
pub fn trust_host_key(ctx: &SshContext, keys: &HostKeys) -> io::Result<()> {
    let path = ctx.known_hosts();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let before = std::fs::read(&path).unwrap_or_default();
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
    if !before.is_empty() && !before.ends_with(b"\n") {
        f.write_all(b"\n")?;
    }
    f.write_all(keys.lines.as_bytes())
}

// ---- claude on the server ----

/// The script that runs `claude <args>` on `server` for its folder, and
/// whether it needs a login shell (no `remote_<name>_claude`: `claude` is
/// looked up on a login shell's `PATH`, [`PATH_PREFIX`] first). With
/// `in_home`, from `~/.clawdbuddy` (the probe: Claude Code keeps per-folder
/// state for where it runs).
pub fn claude_script(server: &RemoteServer, args: &[&str], in_home: bool) -> (String, bool) {
    let mut s = format!("export PATH=\"{PATH_PREFIX}:$PATH\"; ");
    if server.default_dir() {
        s.push_str("unset CLAUDE_CONFIG_DIR; ");
    } else {
        s.push_str(&format!("CLAUDE_CONFIG_DIR={}; export CLAUDE_CONFIG_DIR; ", quote_path(server.dir.trim())));
    }
    if in_home {
        s.push_str("mkdir -p \"$HOME/.clawdbuddy\" && cd \"$HOME/.clawdbuddy\" && ");
    }
    let exe = server.claude.as_deref().map_or_else(|| "claude".to_owned(), quote_path);
    s.push_str("exec ");
    s.push_str(&exe);
    for a in args {
        s.push(' ');
        s.push_str(&quote(a));
    }
    s.push_str(" </dev/null");
    (s, server.claude.is_none())
}

/// Run `claude <args>` on the server and return its stdout, as
/// [`crate::usage`] reads a local run: a failed exit with no JSON is an
/// auth problem when the CLI says so, else odd output.
fn run_claude(
    server: &RemoteServer,
    ctx: &SshContext,
    runner: &dyn Runner,
    args: &[&str],
    in_home: bool,
) -> Result<String, UsageError> {
    let (script, login) = claude_script(server, args, in_home);
    let out = exec(server, ctx, runner, &sh_command(&script, login), None, CLAUDE_TIMEOUT)
        .map_err(|e| e.usage_error(&server.name))?;
    let stdout = out.text();
    if out.code == Some(127) {
        return Err(UsageError::Spawn(format!("claude wasn't found on {}", server.name)));
    }
    if out.code != Some(0) && !stdout.contains('{') {
        let err = String::from_utf8_lossy(&out.stderr);
        if let Some(e) = crate::usage::classify_auth(&err).or_else(|| crate::usage::classify_auth(&stdout)) {
            return Err(e);
        }
        return Err(UsageError::BadOutput(format!(
            "{} exit {:?}: {}",
            server.name,
            out.code,
            crate::usage::snippet(&err)
        )));
    }
    Ok(stdout)
}

/// Read the server's `<dir>/.credentials.json` (`Ok(None)`: there is none).
pub fn read_token(
    server: &RemoteServer,
    ctx: &SshContext,
    runner: &dyn Runner,
) -> Result<Option<crate::oauth::Token>, SshError> {
    let f = format!("{}/.credentials.json", quote_path(server.dir.trim().trim_end_matches('/')));
    let script = format!("if [ -f {f} ]; then cat {f}; fi");
    let out = exec(server, ctx, runner, &sh_command(&script, false), None, SHORT_TIMEOUT)?;
    Ok(crate::oauth::parse_credentials(&out.text()))
}

/// The usage endpoint for the server's account, asked from this computer
/// with the server's token. `Ok(None)`: no token there.
fn endpoint(
    server: &RemoteServer,
    ctx: &SshContext,
    runner: &dyn Runner,
    now: DateTime<Utc>,
) -> Result<Option<Result<UsageReading, UsageError>>, UsageError> {
    let token = read_token(server, ctx, runner).map_err(|e| e.usage_error(&server.name))?;
    Ok(crate::oauth::poll_with_token(token, now))
}

/// The idle source for a server: the endpoint with its token, else (none,
/// expired or refused) `claude /usage` on the server. Never refreshed here,
/// and never this computer's `claude`.
fn poll_idle(
    server: &RemoteServer,
    ctx: &SshContext,
    runner: &dyn Runner,
    now: DateTime<Utc>,
) -> Result<UsageReading, UsageError> {
    match endpoint(server, ctx, runner, now)? {
        Some(Err(e @ (UsageError::TokenExpired | UsageError::TokenRejected))) => {
            log::info!("{}: {e}; asking claude /usage on the server", server.name);
            usage_cli(server, ctx, runner, now)
        }
        Some(r) => r,
        None => usage_cli(server, ctx, runner, now),
    }
}

fn usage_cli(
    server: &RemoteServer,
    ctx: &SshContext,
    runner: &dyn Runner,
    now: DateTime<Utc>,
) -> Result<UsageReading, UsageError> {
    let out = run_claude(server, ctx, runner, &["--output-format", "json", "-p", "/usage"], false)?;
    crate::usage::parse_cli_output(&out, now)
}

/// Read a server's account by `plan`, as [`crate::probe::poll`] reads a
/// local one: the probe on the server, the endpoint with the server's
/// token, or `claude /usage` there. An SSH failure is a transient miss
/// ([`UsageError::Unreachable`]).
pub fn poll(server: &RemoteServer, ctx: &SshContext, runner: &dyn Runner, plan: &Plan, now: DateTime<Utc>) -> Polled {
    let probe = |result, probe| Polled { result, idle: false, probe, idle_miss: None };
    match plan {
        Plan::Known(r) => probe(Ok(r.clone()), ProbeRun::NotRun),
        Plan::Usage => poll_idle(server, ctx, runner, now).into(),
        Plan::Probe { usage_fallback } => {
            match run_claude(server, ctx, runner, &crate::probe::PROBE_ARGS, true)
                .and_then(|out| crate::probe::parse_stream(&out))
            {
                // No five_hour: only the endpoint can tell why (see
                // `probe::poll`).
                Ok(r) if r.session.is_none() && *usage_fallback => {
                    let ep = match endpoint(server, ctx, runner, now) {
                        Ok(ep) => ep,
                        Err(e) => Some(Err(e)),
                    };
                    crate::probe::after_week_only_probe(r, ep)
                }
                Ok(r) => probe(Ok(r), ProbeRun::Answered),
                Err(e) if e.is_auth() || !usage_fallback => probe(Err(e), ProbeRun::Missed),
                Err(e) => {
                    log::info!("{}: probe missed ({e}); asking the usage endpoint", server.name);
                    Polled { probe: ProbeRun::Missed, ..poll_idle(server, ctx, runner, now).into() }
                }
            }
        }
    }
}

// ---- the connection test ----

/// How a [`ReportLine`] is marked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// Good news.
    Ok,
    /// Works, with a catch: doesn't stop the server being added.
    Warn,
    /// A problem: the server can't be added until it's fixed.
    Bad,
}

/// One line of a [`TestReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportLine {
    /// Good, a catch, or a problem.
    pub mark: Mark,
    /// What to show.
    pub text: String,
}

/// Where the connection test read the account's usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageSource {
    /// Anthropic's usage endpoint, with the server's sign-in file.
    Endpoint,
    /// `claude /usage`, run on the server.
    ServerCli,
}

/// What [`test_connection`] found.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TestReport {
    /// SSH couldn't get there. [`SshError::HostKeyUnknown`]: scan and trust
    /// the host key ([`scan_host_key`], [`trust_host_key`]), then test again.
    pub error: Option<SshError>,
    /// `uname -s` (`Linux`, `Darwin`, …).
    pub os: Option<String>,
    /// Where `claude` was found on the server.
    pub claude: Option<String>,
    /// `claude --version`'s first line.
    pub claude_version: Option<String>,
    /// The Claude Code folder exists.
    pub dir_exists: bool,
    /// The folder has something only Claude Code leaves there (`projects/`,
    /// `sessions/`, `settings.json` or the sign-in file).
    pub dir_is_claude: bool,
    /// `<dir>/.credentials.json` exists.
    pub credentials_file: bool,
    /// ... and this user can read it.
    pub credentials_readable: bool,
    /// A macOS server keeps the sign-in in its Keychain: usage comes from
    /// `claude /usage` on the server.
    pub keychain: bool,
    /// The hooks' inbox (`~/.clawdbuddy/inbox`, or where it would be made)
    /// can be written.
    pub inbox_writable: bool,
    /// `<dir>/settings.json` can be written (or made): hooks can be
    /// installed.
    pub settings_writable: bool,
    /// The usage read the test made, the way polls will make it; `None` when
    /// it didn't get that far (no connection, no folder).
    pub usage: Option<Result<UsageReading, UsageError>>,
    /// Where that reading came from.
    pub usage_source: Option<UsageSource>,
    /// Why the endpoint wasn't used, when `claude /usage` answered instead
    /// (an expired token, say).
    pub endpoint_miss: Option<UsageError>,
    /// The folder as configured, for the lines.
    pub dir: String,
    /// The server's name, for the lines.
    pub name: String,
}

impl TestReport {
    /// The server can be added: connected, the folder is there, and its
    /// usage was read. The hooks' checks only warn: the meters work without
    /// them.
    pub fn passed(&self) -> bool {
        self.error.is_none() && self.dir_exists && matches!(self.usage, Some(Ok(_)))
    }

    /// The host key has to be trusted first.
    pub fn host_key_unknown(&self) -> bool {
        self.error == Some(SshError::HostKeyUnknown)
    }

    /// The report as lines for the Accounts page.
    pub fn lines(&self) -> Vec<ReportLine> {
        let line = |mark, text: String| ReportLine { mark, text };
        if let Some(e) = &self.error {
            return vec![line(Mark::Bad, e.message(&self.name))];
        }
        let mut out =
            vec![line(Mark::Ok, format!("Connected to {} ({}).", self.name, self.os.as_deref().unwrap_or("?")))];
        match (&self.claude, &self.claude_version) {
            (Some(p), Some(v)) => out.push(line(Mark::Ok, format!("Found Claude Code {v} at {p}."))),
            (Some(p), None) => out.push(line(Mark::Ok, format!("Found claude at {p}."))),
            (None, _) => out.push(line(
                Mark::Warn,
                "Claude Code wasn't found on the server's PATH (set remote_<name>_claude to its path): \
                 usage can only be read while the server's sign-in is fresh."
                    .into(),
            )),
        }
        if !self.dir_exists {
            out.push(line(Mark::Bad, format!("The folder {} doesn't exist on the server.", self.dir)));
            return out;
        }
        if self.dir_is_claude {
            out.push(line(Mark::Ok, format!("Found the folder {}.", self.dir)));
        } else {
            out.push(line(
                Mark::Warn,
                format!(
                    "The folder {} has no projects, sessions, settings or sign-in: is it Claude Code's folder?",
                    self.dir
                ),
            ));
        }
        if self.credentials_file && !self.credentials_readable {
            out.push(line(Mark::Bad, format!("{}/.credentials.json can't be read by the SSH user.", self.dir)));
        }
        match &self.usage {
            Some(Ok(r)) => {
                let from = match self.usage_source {
                    Some(UsageSource::ServerCli) => "claude /usage on the server",
                    _ => "Anthropic's usage endpoint",
                };
                let mut text = format!("Read its usage from {from}: {}.", usage_summary(r));
                if let Some(e) = &self.endpoint_miss {
                    text.push_str(&format!(" (The sign-in file wasn't usable: {}.)", e.user_message(None)));
                }
                out.push(line(Mark::Ok, text));
            }
            Some(Err(e)) => {
                let mut text = format!("Couldn't read its usage: {}", e.user_message(None));
                if self.keychain {
                    text.push_str(
                        " That Mac keeps the sign-in in its Keychain, which is usually locked over SSH: \
                         unlock it there (security unlock-keychain), or sign in to Claude Code with a \
                         credentials file.",
                    );
                } else if !self.credentials_file && self.claude.is_none() {
                    text.push_str(" There's no sign-in file and no claude to ask.");
                }
                out.push(line(Mark::Bad, text));
            }
            None => {}
        }
        out.push(if self.inbox_writable {
            line(Mark::Ok, format!("The hooks can write to ~/{INBOX}."))
        } else {
            line(
                Mark::Warn,
                format!("~/{INBOX} can't be made in the home folder: the hooks won't be able to send events."),
            )
        });
        out.push(if self.settings_writable {
            line(Mark::Ok, format!("{}/settings.json can be written: hooks can be installed.", self.dir))
        } else {
            line(Mark::Warn, format!("{}/settings.json can't be written: hooks can't be installed.", self.dir))
        });
        out
    }
}

/// A reading in a few words: `5-hour 45 %, week 28 %`.
pub fn usage_summary(r: &UsageReading) -> String {
    let mut parts = Vec::new();
    if let Some(sp) = &r.spend {
        parts.push(format!("spend {} %", sp.pct));
    }
    if let Some(s) = &r.session {
        parts.push(format!("5-hour {} %", s.pct));
    } else if !r.no_session_limit() && r.spend.is_none() {
        parts.push("5-hour window not started".into());
    }
    if let Some(w) = &r.week {
        parts.push(format!("week {} %", w.pct));
    }
    if parts.is_empty() {
        "no limits reported".into()
    } else {
        parts.join(", ")
    }
}

/// The connection test's script: `key=value` lines. Reads only; the write
/// checks make a file and remove it at once, in the first of the inbox, its
/// parent or the home folder that exists (nothing is left behind).
pub fn test_script(server: &RemoteServer) -> String {
    let d = quote_path(server.dir.trim().trim_end_matches('/'));
    let c = match &server.claude {
        Some(p) => quote_path(p),
        None => "$(command -v claude 2>/dev/null)".into(),
    };
    let keychain = if server.default_dir() {
        "s='Claude Code-credentials'".to_owned()
    } else {
        "h=$( (printf %s \"$d\" | shasum -a 256 2>/dev/null || printf %s \"$d\" | sha256sum) | cut -c1-8); \
         s=\"Claude Code-credentials-$h\""
            .to_owned()
    };
    let inbox_dir = INBOX.rsplit_once('/').map_or(INBOX, |(parent, _)| parent);
    format!(
        "export PATH=\"{PATH_PREFIX}:$PATH\"; d={d}; o=$(uname -s 2>/dev/null); printf 'os=%s\\n' \"$o\"; \
         c={c}; if [ -n \"$c\" ] && [ -x \"$c\" ]; then printf 'claude=%s\\n' \"$c\"; \
         printf 'version=%s\\n' \"$(\"$c\" --version </dev/null 2>/dev/null | head -n 1)\"; fi; \
         if [ -d \"$d\" ]; then echo dir=1; \
         {{ [ -d \"$d/projects\" ] || [ -d \"$d/sessions\" ] || [ -f \"$d/settings.json\" ] || \
         [ -f \"$d/.credentials.json\" ]; }} && echo claudedir=1; \
         if [ -e \"$d/settings.json\" ]; then [ -w \"$d/settings.json\" ] && echo settings=1; \
         else [ -w \"$d\" ] && echo settings=1; fi; fi; \
         [ -f \"$d/.credentials.json\" ] && echo creds=1; [ -r \"$d/.credentials.json\" ] && echo credsread=1; \
         for p in \"$HOME/{INBOX}\" \"$HOME/{inbox_dir}\" \"$HOME\"; do if [ -d \"$p\" ]; then \
         t=\"$p/.clawdbuddy-test-$$\"; ( : > \"$t\" ) 2>/dev/null && rm -f \"$t\" && echo inbox=1; break; fi; done; \
         if [ \"$o\" = Darwin ]; then {keychain}; \
         security find-generic-password -s \"$s\" >/dev/null 2>&1 && echo keychain=1; fi; exit 0"
    )
}

/// Read the test script's output.
pub fn parse_report(server: &RemoteServer, stdout: &str) -> TestReport {
    let mut r = TestReport { dir: server.dir.clone(), name: server.name.clone(), ..Default::default() };
    for (k, v) in stdout.lines().filter_map(|l| l.trim_end().split_once('=')) {
        let v = v.trim();
        match k {
            "os" if !v.is_empty() => r.os = Some(v.to_owned()),
            "claude" if !v.is_empty() => r.claude = Some(v.to_owned()),
            "version" if !v.is_empty() => r.claude_version = Some(v.split_whitespace().next().unwrap_or(v).to_owned()),
            "dir" => r.dir_exists = v == "1",
            "claudedir" => r.dir_is_claude = v == "1",
            "creds" => r.credentials_file = v == "1",
            "credsread" => r.credentials_readable = v == "1",
            "keychain" => r.keychain = v == "1",
            "inbox" => r.inbox_writable = v == "1",
            "settings" => r.settings_writable = v == "1",
            _ => {}
        }
    }
    r
}

/// The endpoint call the test makes with a token (`None`: no token).
pub type FetchUsage<'a> =
    &'a dyn Fn(Option<crate::oauth::Token>, DateTime<Utc>) -> Option<Result<UsageReading, UsageError>>;

/// Test a server before adding it: connect, look around (the test script),
/// then read its usage the way polls will (the endpoint with the server's
/// sign-in file, else `claude /usage` on the server). Read-only: the
/// endpoint sends no message and `/usage` starts no window, and no token is
/// ever refreshed here.
pub fn test_connection(server: &RemoteServer, ctx: &SshContext, runner: &dyn Runner) -> TestReport {
    test_connection_with(server, ctx, runner, Utc::now(), &crate::oauth::poll_with_token)
}

/// [`test_connection`] with the clock and the endpoint call given (tests).
pub fn test_connection_with(
    server: &RemoteServer,
    ctx: &SshContext,
    runner: &dyn Runner,
    now: DateTime<Utc>,
    fetch: FetchUsage<'_>,
) -> TestReport {
    let mut r = match exec(server, ctx, runner, &sh_command(&test_script(server), true), None, SHORT_TIMEOUT) {
        Ok(out) => parse_report(server, &out.text()),
        Err(e) => {
            return TestReport {
                error: Some(e),
                dir: server.dir.clone(),
                name: server.name.clone(),
                ..Default::default()
            };
        }
    };
    if !r.dir_exists {
        return r;
    }
    // The sign-in file first, as the idle source does.
    let from_endpoint = if r.credentials_readable {
        match read_token(server, ctx, runner) {
            Ok(token) => fetch(token, now),
            Err(e) => Some(Err(e.usage_error(&server.name))),
        }
    } else {
        None
    };
    let (usage, source, miss) = match from_endpoint {
        Some(Ok(reading)) => (Ok(reading), Some(UsageSource::Endpoint), None),
        // SSH itself failed: asking claude over it would fail the same way.
        Some(Err(e @ UsageError::Unreachable(_))) => (Err(e), None, None),
        Some(Err(e)) if r.claude.is_some() => {
            let cli = usage_cli(server, ctx, runner, now);
            let source = cli.is_ok().then_some(UsageSource::ServerCli);
            (cli, source, Some(e))
        }
        Some(Err(e)) => (Err(e), None, None),
        None if r.claude.is_some() => {
            let cli = usage_cli(server, ctx, runner, now);
            let source = cli.is_ok().then_some(UsageSource::ServerCli);
            (cli, source, None)
        }
        None => (Err(UsageError::Spawn(format!("no sign-in file and no claude on {}", server.name))), None, None),
    };
    r.usage = Some(usage);
    r.usage_source = source;
    r.endpoint_miss = miss.filter(|_| source == Some(UsageSource::ServerCli));
    r
}

// ---- hooks and the inbox ----

/// The installed hook command for `args` (a `HookSpec`'s, or `statusline`):
/// the hook's input goes into the inbox as one file, named
/// `<epoch>-<pid>-<args, spaces as _>.json`, written whole (`.tmp`, then
/// renamed). Prints nothing. `$0` is [`MARKER`].
pub fn hook_command(args: &str) -> String {
    let tag = args.split_whitespace().collect::<Vec<_>>().join("_");
    format!(
        "sh -c 'd=\"$HOME/{INBOX}\"; mkdir -p \"$d\" && f=\"$d/$(date +%s)-$$-{tag}\" && cat > \"$f.tmp\" && \
         mv \"$f.tmp\" \"$f.json\"' {MARKER}"
    )
}

/// The arguments a command from [`hook_command`] was made for (`None`: not
/// one of ours).
pub fn hook_args(cmd: &str) -> Option<String> {
    let cmd = cmd.trim();
    let body = cmd.strip_prefix("sh -c '")?.strip_suffix(&format!("' {MARKER}"))?;
    if !body.contains(INBOX) {
        return None;
    }
    let tag = body.split("-$$-").nth(1)?.split('"').next()?;
    let ok = !tag.is_empty() && tag.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    ok.then(|| tag.replace('_', " "))
}

/// An inbox file's name: when it was written (the server's clock) and the
/// hook's arguments. `None` for anything else.
pub fn hook_frame_args(name: &str) -> Option<(i64, String)> {
    let stem = name.strip_suffix(".json")?;
    let mut it = stem.splitn(3, '-');
    let epoch = it.next()?.parse().ok()?;
    it.next()?.parse::<u64>().ok()?;
    let tag = it.next()?;
    let ok = !tag.is_empty() && tag.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    ok.then(|| (epoch, tag.replace('_', " ")))
}

/// The inbox stream's loop, run on the server (`sh -c`). Every 0.5 s each
/// inbox file, oldest first: `@@cb <name> <bytes>`, the file, a newline,
/// then it is deleted. Every 2 s each session file of the server's Claude
/// Code (`<dir>/sessions/*.json`): `@@cs <0|1: its pid is alive> <bytes>`,
/// the file, a newline; then `@@ce`. At the start and every 10 s
/// `@@ok <epoch>`. Inbox files older than [`INBOX_STALE_MINUTES`] are
/// deleted unsent.
pub fn inbox_script(server: &RemoteServer) -> String {
    let d = quote_path(server.dir.trim().trim_end_matches('/'));
    format!(
        "i=\"$HOME/{INBOX}\"; s={d}/sessions; t=\"$HOME/.clawdbuddy/stream.$$\"; mkdir -p \"$i\" || exit 1; \
         trap 'rm -f \"$t\"' EXIT; n=0; printf '@@ok %s\\n' \"$(date +%s)\"; \
         while :; do \
         if [ $((n % 20)) -eq 0 ]; then find \"$i\" -type f -mmin +{INBOX_STALE_MINUTES} -exec rm -f {{}} + 2>/dev/null; fi; \
         for f in $(ls -1tr \"$i\" 2>/dev/null); do case $f in *.json) ;; *) continue ;; esac; \
         cp \"$i/$f\" \"$t\" 2>/dev/null || continue; \
         printf '@@cb %s %s\\n' \"$f\" \"$(wc -c < \"$t\" | tr -d ' ')\"; cat \"$t\"; printf '\\n'; rm -f \"$i/$f\"; done; \
         if [ $((n % 4)) -eq 0 ]; then for f in \"$s\"/*.json; do [ -f \"$f\" ] || continue; \
         cp \"$f\" \"$t\" 2>/dev/null || continue; \
         p=$(sed -n 's/.*\"pid\"[[:space:]]*:[[:space:]]*\\([0-9][0-9]*\\).*/\\1/p' \"$t\" | head -n 1); \
         a=0; if [ -n \"$p\" ] && kill -0 \"$p\" 2>/dev/null; then a=1; fi; \
         printf '@@cs %s %s\\n' \"$a\" \"$(wc -c < \"$t\" | tr -d ' ')\"; cat \"$t\"; printf '\\n'; done; \
         printf '@@ce\\n'; fi; \
         if [ $((n % 20)) -eq 19 ]; then printf '@@ok %s\\n' \"$(date +%s)\"; fi; \
         n=$((n + 1)); sleep 0.5 2>/dev/null || sleep 1; done"
    )
}

/// The inbox stream's command line for `ssh`.
pub fn inbox_command(server: &RemoteServer) -> String {
    sh_command(&inbox_script(server), false)
}

/// `ssh`'s full argument list for the inbox stream (the control sockets'
/// folder made first). The caller runs it for as long as it lasts.
pub fn stream_args(server: &RemoteServer, ctx: &SshContext) -> Vec<OsString> {
    let mut args = ssh_args(server, &prepare(ctx));
    args.push(inbox_command(server).into());
    args
}

/// One frame of the inbox stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// An inbox file: a hook's input ([`hook_frame_args`] reads the name).
    Hook {
        /// The file's name.
        name: String,
        /// Its content, the hook input JSON.
        body: Vec<u8>,
    },
    /// One of Claude Code's session files.
    Session {
        /// Its process is alive on the server.
        alive: bool,
        /// The file.
        body: Vec<u8>,
    },
    /// The end of a session snapshot: the sessions since the last one are
    /// all the server has.
    SnapshotEnd,
    /// The loop is alive; the server's clock.
    Alive(i64),
}

#[derive(Debug, Clone)]
enum Pending {
    Hook(String, usize),
    Session(bool, usize),
    Skip(usize),
}

/// Splits the inbox stream's bytes into [`Frame`]s, however the reads cut
/// them. Lines it doesn't know (a login banner) are skipped.
#[derive(Debug, Default, Clone)]
pub struct FrameParser {
    buf: Vec<u8>,
    pending: Option<Pending>,
}

impl FrameParser {
    /// A parser at the start of a stream.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes read from the stream; returns the frames they complete.
    pub fn push(&mut self, data: &[u8]) -> Vec<Frame> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        loop {
            // A skipped body needn't be held.
            if let Some(Pending::Skip(n)) = &mut self.pending {
                if self.buf.len() <= *n {
                    *n -= self.buf.len();
                    self.buf.clear();
                    break;
                }
            }
            if let Some(p) = &self.pending {
                let n = match p {
                    Pending::Hook(_, n) | Pending::Session(_, n) | Pending::Skip(n) => *n,
                };
                // The body, then the newline after it.
                if self.buf.len() < n + 1 {
                    break;
                }
                let body: Vec<u8> = self.buf.drain(..n).collect();
                if self.buf.first() == Some(&b'\n') {
                    self.buf.remove(0);
                }
                match self.pending.take().expect("checked") {
                    Pending::Hook(name, _) => out.push(Frame::Hook { name, body }),
                    Pending::Session(alive, _) => out.push(Frame::Session { alive, body }),
                    Pending::Skip(_) => {}
                }
                continue;
            }
            let Some(i) = self.buf.iter().position(|b| *b == b'\n') else {
                // No header is this long: noise.
                if self.buf.len() > 4096 {
                    self.buf.clear();
                }
                break;
            };
            let line: Vec<u8> = self.buf.drain(..=i).collect();
            let line = String::from_utf8_lossy(&line[..i]).trim_end_matches('\r').to_owned();
            let mut w = line.split(' ');
            let size = |s: Option<&str>| s.and_then(|s| s.parse::<usize>().ok());
            match w.next() {
                Some("@@cb") => {
                    let name = w.next().unwrap_or("").to_owned();
                    let Some(n) = size(w.next()) else { continue };
                    let ok = n <= MAX_FRAME_BYTES
                        && !name.is_empty()
                        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
                    self.pending = Some(if ok { Pending::Hook(name, n) } else { Pending::Skip(n) });
                }
                Some("@@cs") => {
                    let alive = w.next() == Some("1");
                    let Some(n) = size(w.next()) else { continue };
                    self.pending =
                        Some(if n <= MAX_FRAME_BYTES { Pending::Session(alive, n) } else { Pending::Skip(n) });
                }
                Some("@@ce") => out.push(Frame::SnapshotEnd),
                Some("@@ok") => out.push(Frame::Alive(w.next().and_then(|s| s.parse().ok()).unwrap_or(0))),
                _ => {}
            }
        }
        out
    }
}

/// Collects a server's session frames into its sessions, a snapshot at a
/// time.
#[derive(Debug, Default, Clone)]
pub struct Sessions {
    building: HashMap<String, Running>,
}

impl Sessions {
    /// Take one frame. Returns the server's sessions, by session id, when
    /// it ends a snapshot.
    pub fn take(&mut self, frame: &Frame) -> Option<HashMap<String, Running>> {
        match frame {
            Frame::Session { alive, body } => {
                if let Some((sid, _pid, mut r)) = crate::sessions::parse(&String::from_utf8_lossy(body)) {
                    r.alive = *alive;
                    self.building.insert(sid, r);
                }
                None
            }
            Frame::SnapshotEnd => Some(std::mem::take(&mut self.building)),
            _ => None,
        }
    }
}

/// One server's inbox stream, for the Accounts page
/// (`StatusSnapshot.remotes`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkStatus {
    /// The server's name.
    pub name: String,
    /// The stream is up.
    pub connected: bool,
    /// Unix seconds it came up (while connected).
    #[serde(default)]
    pub connected_since: Option<i64>,
    /// Unix seconds the stream last said it was alive.
    #[serde(default)]
    pub last_ok_at: Option<i64>,
    /// Why it last went down, a sentence ("Can't reach work: …").
    #[serde(default)]
    pub last_error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn server() -> RemoteServer {
        RemoteServer::new("work", "10.0.0.5", "me")
    }

    fn ctx() -> SshContext {
        SshContext { state_dir: PathBuf::from("/h/.config/clawdbuddy"), home: PathBuf::from("/h"), share: true }
    }

    /// One call: the program, its arguments, its input.
    type Call = (String, Vec<String>, Option<Vec<u8>>);

    /// Answers each call with the next scripted output and records what ran.
    struct Fake {
        answers: RefCell<Vec<io::Result<Output>>>,
        calls: RefCell<Vec<Call>>,
    }

    impl Fake {
        fn new(answers: Vec<io::Result<Output>>) -> Self {
            Fake { answers: RefCell::new(answers), calls: RefCell::new(Vec::new()) }
        }
        fn last_command(&self) -> String {
            self.calls.borrow().last().and_then(|(_, a, _)| a.last().cloned()).unwrap_or_default()
        }
    }

    impl Runner for Fake {
        fn run(&self, program: &str, args: &[OsString], stdin: Option<&[u8]>, _: Duration) -> io::Result<Output> {
            let args = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            self.calls.borrow_mut().push((program.to_owned(), args, stdin.map(<[u8]>::to_vec)));
            let mut a = self.answers.borrow_mut();
            if a.is_empty() {
                Ok(Output { code: Some(0), ..Default::default() })
            } else {
                a.remove(0)
            }
        }
    }

    fn ok(stdout: &str) -> io::Result<Output> {
        Ok(Output { code: Some(0), stdout: stdout.as_bytes().to_vec(), ..Default::default() })
    }

    fn ssh_failed(stderr: &str) -> io::Result<Output> {
        Ok(Output { code: Some(255), stderr: stderr.as_bytes().to_vec(), ..Default::default() })
    }

    #[test]
    fn keys_and_names() {
        let k = key("work");
        assert_eq!(k.to_str(), Some("ssh://work"));
        assert_eq!(name_of(&k), Some("work"));
        assert!(is_remote(&k));
        assert!(!is_remote(Path::new("/home/u/.claude")));
        assert_eq!(name_of(Path::new("/home/u/.claude")), None);
        assert_eq!(name_of(Path::new("ssh://Bad_Name")), None);
        assert!(valid_name("gpu-2") && valid_name("a") && valid_name("abcdefgh"));
        assert!(!valid_name("") && !valid_name("abcdefghi") && !valid_name("Work") && !valid_name("a b"));
    }

    #[test]
    fn quoting() {
        assert_eq!(quote("plain/path-1.json"), "plain/path-1.json");
        assert_eq!(quote(""), "''");
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote("$HOME"), "'$HOME'");
        assert_eq!(quote(r#"{"a":true}"#), r#"'{"a":true}'"#);
        assert_eq!(quote_path("~/.claude"), "\"$HOME\"/.claude");
        assert_eq!(quote_path("~/My Claude"), "\"$HOME\"/'My Claude'");
        assert_eq!(quote_path("$HOME/x"), "\"$HOME\"/x");
        assert_eq!(quote_path("~"), "\"$HOME\"");
        assert_eq!(quote_path("/srv/claude"), "/srv/claude");
        assert_eq!(quote_path("~user/x"), "'~user/x'");
        assert_eq!(sh_command("echo 'hi'", false), r"sh -c 'echo '\''hi'\'''");
        assert_eq!(sh_command("true", true), "sh -lc true");
    }

    // The quoting survives a real shell, which is what reads it on the server.
    #[cfg(unix)]
    #[test]
    fn quoting_survives_sh() {
        for s in ["a b", "it's", "$HOME `x` \"q\"", "\\n;|&", r#"{"disableAllHooks":true}"#, ""] {
            let out = Command::new("sh").arg("-c").arg(format!("printf %s {}", quote(s))).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), s);
        }
        let script = sh_command("printf '%s|' \"$1\"; printf %s \"$0\"", false) + " 'x y'";
        let out = Command::new("sh").arg("-c").arg(script).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "|x y", "one word for the server's shell");
    }

    #[test]
    fn ssh_command_line() {
        let a: Vec<String> = ssh_args(&server(), &ctx()).iter().map(|s| s.to_string_lossy().into_owned()).collect();
        let joined = a.join(" ");
        for want in [
            "-o BatchMode=yes",
            "-o ConnectTimeout=10",
            "-o ServerAliveInterval=15",
            "-o ServerAliveCountMax=3",
            "-o StrictHostKeyChecking=yes",
            "-o UserKnownHostsFile=/h/.ssh/known_hosts /h/.config/clawdbuddy/known_hosts",
            "-o ControlMaster=auto",
            "-o ControlPath=/h/.config/clawdbuddy/ssh/%C",
            "-o ControlPersist=600",
            "-p 22 -l me 10.0.0.5",
        ] {
            assert!(joined.contains(want), "{want} in {joined}");
        }
        assert!(!joined.contains("-i ") && !joined.contains("IdentitiesOnly"));
        assert_eq!(a.last().map(String::as_str), Some("10.0.0.5"));

        let mut s = server();
        s.key = Some(PathBuf::from("/h/.ssh/id_work"));
        s.port = 2222;
        let c = SshContext { share: false, ..ctx() };
        let joined = ssh_args(&s, &c).iter().map(|s| s.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ");
        assert!(joined.contains("-o IdentitiesOnly=yes") && joined.contains("-i /h/.ssh/id_work -p 2222"));
        assert!(!joined.contains("ControlMaster"), "no sharing (Windows)");

        // A socket path that wouldn't fit turns sharing off.
        let long = SshContext { state_dir: PathBuf::from(format!("/h/{}", "x".repeat(60))), ..ctx() };
        assert!(!ssh_args(&server(), &long).iter().any(|a| a.to_string_lossy().starts_with("ControlMaster")));
        // Files with spaces are quoted inside the option.
        let spaced = SshContext { home: PathBuf::from("/Users/A B"), share: false, ..ctx() };
        let joined = ssh_args(&server(), &spaced).iter().map(|s| s.to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert!(joined.contains(
            &"UserKnownHostsFile=\"/Users/A B/.ssh/known_hosts\" /h/.config/clawdbuddy/known_hosts".to_owned()
        ));
    }

    #[test]
    fn validation() {
        assert_eq!(server().validate(), Ok(()));
        let bad = |f: &dyn Fn(&mut RemoteServer)| {
            let mut s = server();
            f(&mut s);
            s.validate().is_err()
        };
        assert!(bad(&|s| s.name = "Work".into()));
        assert!(bad(&|s| s.host = "-oProxyCommand=x".into()));
        assert!(bad(&|s| s.host = "a b".into()));
        assert!(bad(&|s| s.user = String::new()));
        assert!(bad(&|s| s.port = 0));
        assert!(bad(&|s| s.dir = "~/a#b".into()));
        assert!(bad(&|s| s.key = Some(PathBuf::from("/k#1"))));
        assert!(!bad(&|s| s.host = "fe80::1".into()));
        assert!(!bad(&|s| s.host = "gpu.example.com".into()));
    }

    #[test]
    fn ssh_errors_read_plainly() {
        let cases = [
            ("No ED25519 host key is known for 10.0.0.5 and you have requested strict checking.\r\nHost key verification failed.", SshError::HostKeyUnknown),
            ("@@@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @@@\nHost key verification failed.", SshError::HostKeyChanged),
            ("me@10.0.0.5: Permission denied (publickey,password).", SshError::AuthRefused),
            ("ssh: connect to host 10.0.0.5 port 22: Operation timed out", SshError::Timeout),
            ("ssh: connect to host 10.0.0.5 port 22: Connection refused", SshError::Refused),
            ("ssh: Could not resolve hostname nope: nodename nor servname provided, or not known", SshError::NoRoute("its host name doesn't resolve".into())),
            ("kex_exchange_identification: read: Connection reset by peer", SshError::Other("kex_exchange_identification: read: Connection reset by peer".into())),
        ];
        for (stderr, want) in cases {
            assert_eq!(classify(stderr), want, "{stderr}");
        }
        assert!(SshError::Timeout.message("work").starts_with("Can't reach work: "));
        let e = SshError::Refused.usage_error("gpu");
        assert!(e.is_transient(), "backs off on the ladder");
        assert!(e.user_message(None).starts_with("Can't reach gpu: the connection was refused."));
    }

    #[test]
    fn exec_classifies_ssh_failures_only() {
        let f = Fake::new(vec![ssh_failed("me@h: Permission denied (publickey)."), ok("x")]);
        let c = SshContext { share: false, ..ctx() };
        assert_eq!(exec(&server(), &c, &f, "true", None, SHORT_TIMEOUT), Err(SshError::AuthRefused));
        assert_eq!(exec(&server(), &c, &f, "true", None, SHORT_TIMEOUT).unwrap().text(), "x");
        let (prog, args, _) = f.calls.borrow()[0].clone();
        assert_eq!((prog.as_str(), args.last().map(String::as_str)), ("ssh", Some("true")));
        // A remote command's own failure is not SSH's.
        let f = Fake::new(vec![Ok(Output { code: Some(1), ..Default::default() })]);
        assert_eq!(exec(&server(), &c, &f, "false", None, SHORT_TIMEOUT).unwrap().code, Some(1));
        let f = Fake::new(vec![Ok(Output { timed_out: true, ..Default::default() })]);
        assert_eq!(exec(&server(), &c, &f, "sleep 99", None, SHORT_TIMEOUT), Err(SshError::Timeout));
        let f = Fake::new(vec![Err(io::Error::new(io::ErrorKind::NotFound, "no ssh"))]);
        assert!(matches!(exec(&server(), &c, &f, "true", None, SHORT_TIMEOUT), Err(SshError::NoSsh(_))));
    }

    #[test]
    fn claude_runs_with_the_servers_folder() {
        let (s, login) = claude_script(&server(), &["--output-format", "json", "-p", "/usage"], false);
        assert!(login, "found on a login shell's PATH");
        assert!(s.starts_with(&format!("export PATH=\"{PATH_PREFIX}:$PATH\"; unset CLAUDE_CONFIG_DIR; ")));
        assert!(s.ends_with("exec claude --output-format json -p /usage </dev/null"));
        let mut other = server();
        other.dir = "~/.claude-work".into();
        other.claude = Some("~/bin/my claude".into());
        let (s, login) = claude_script(&other, &crate::probe::PROBE_ARGS, true);
        assert!(!login);
        assert!(s.contains("CLAUDE_CONFIG_DIR=\"$HOME\"/.claude-work; export CLAUDE_CONFIG_DIR; "));
        assert!(s.contains("cd \"$HOME/.clawdbuddy\" && exec \"$HOME\"/'bin/my claude' -p --model haiku"));
        assert!(s.contains(&format!(" --tools '' --settings '{}' 'Reply with just: ok'", crate::probe::PROBE_SETTINGS)));
    }

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    // No token on the server (and none readable): `claude /usage` runs
    // there; its answer is parsed as a local one. An SSH failure is a
    // transient miss with its own message.
    #[test]
    fn idle_poll_over_ssh() {
        let fixture = include_str!("../tests/fixtures/pro.json");
        let f = Fake::new(vec![ok(""), ok(fixture)]);
        let c = SshContext { share: false, ..ctx() };
        let now = at("2026-10-14T01:20:00Z");
        let p = poll(&server(), &c, &f, &Plan::Usage, now);
        assert!(p.result.is_ok(), "{:?}", p.result);
        assert!(p.idle);
        let calls = f.calls.borrow();
        assert!(calls[0].1.last().unwrap().contains(".credentials.json"));
        assert!(calls[1].1.last().unwrap().starts_with("sh -lc "));
        assert!(calls[1].1.last().unwrap().contains("-p /usage"));
        drop(calls);

        // An expired token isn't sent: the server's claude renews it.
        let f = Fake::new(vec![ok(r#"{"claudeAiOauth":{"accessToken":"t","expiresAt":1000}}"#), ok(fixture)]);
        assert!(poll(&server(), &c, &f, &Plan::Usage, now).result.is_ok());
        assert_eq!(f.calls.borrow().len(), 2);

        let f = Fake::new(vec![ssh_failed("ssh: connect to host 10.0.0.5 port 22: Connection refused")]);
        let p = poll(&server(), &c, &f, &Plan::Usage, now);
        assert!(matches!(&p.result, Err(UsageError::Unreachable(m)) if m.starts_with("Can't reach work:")));
        assert!(p.idle, "the idle source's miss: it backs off");

        // claude missing on the server.
        let f = Fake::new(vec![ok(""), Ok(Output { code: Some(127), ..Default::default() })]);
        assert!(matches!(poll(&server(), &c, &f, &Plan::Usage, now).result, Err(UsageError::Spawn(_))));
    }

    #[test]
    fn probe_over_ssh() {
        let c = SshContext { share: false, ..ctx() };
        let now = at("2026-10-14T01:20:00Z");
        let stream = "{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"unifiedWindows\":{\"five_hour\":{\"utilization\":0.32,\"resetsAt\":1791945600},\"seven_day\":{\"utilization\":0.2,\"resetsAt\":1792360800}}}}\n";
        let f = Fake::new(vec![ok(stream)]);
        let p = poll(&server(), &c, &f, &Plan::Probe { usage_fallback: true }, now);
        assert_eq!(p.probe, ProbeRun::Answered);
        assert_eq!(p.result.unwrap().session.unwrap().pct, 32);
        assert!(f.last_command().contains("--model haiku"));
        // A miss falls back to the idle source when allowed.
        let fixture = include_str!("../tests/fixtures/pro.json");
        let f = Fake::new(vec![ok("garbage"), ok(""), ok(fixture)]);
        let p = poll(&server(), &c, &f, &Plan::Probe { usage_fallback: true }, now);
        assert_eq!((p.probe, p.idle, p.result.is_ok()), (ProbeRun::Missed, true, true));
        // Known: no call at all.
        let f = Fake::new(vec![]);
        let r = UsageReading::default();
        assert_eq!(poll(&server(), &c, &f, &Plan::Known(r.clone()), now).result, Ok(r));
        assert!(f.calls.borrow().is_empty());
    }

    #[test]
    fn host_keys() {
        let scanned = "# 10.0.0.5:22 SSH-2.0-OpenSSH_9.6\n10.0.0.5 ssh-ed25519 AAAAC3Nza\n";
        let f = Fake::new(vec![ok(scanned), ok("256 SHA256:abc 10.0.0.5 (ED25519)\n")]);
        let keys = scan_host_key(&server(), &f).unwrap();
        assert_eq!(keys.lines, "10.0.0.5 ssh-ed25519 AAAAC3Nza\n");
        assert_eq!(keys.fingerprints, ["256 SHA256:abc 10.0.0.5 (ED25519)"]);
        let calls = f.calls.borrow();
        assert_eq!(calls[0].0, "ssh-keyscan");
        assert_eq!(calls[0].1, ["-p", "22", "-T", "10", "10.0.0.5"]);
        assert_eq!((calls[1].0.as_str(), calls[1].2.as_deref()), ("ssh-keygen", Some(keys.lines.as_bytes())));
        drop(calls);
        let f = Fake::new(vec![Ok(Output {
            code: Some(1),
            stderr: b"connect: Connection refused".to_vec(),
            ..Default::default()
        })]);
        assert_eq!(scan_host_key(&server(), &f), Err(SshError::Refused));

        let root = std::env::temp_dir().join(format!("cb-remote-trust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let c = SshContext { state_dir: root.clone(), home: root.clone(), share: false };
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(c.known_hosts(), "old ssh-rsa AAAA").unwrap();
        trust_host_key(&c, &keys).unwrap();
        assert_eq!(
            std::fs::read_to_string(c.known_hosts()).unwrap(),
            "old ssh-rsa AAAA\n10.0.0.5 ssh-ed25519 AAAAC3Nza\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn reading(pct: u32) -> UsageReading {
        crate::usage::parse_cli_output(include_str!("../tests/fixtures/pro.json"), at("2026-10-14T01:20:00Z"))
            .map(|mut r| {
                if let Some(s) = &mut r.session {
                    s.pct = pct;
                }
                r
            })
            .unwrap()
    }

    #[test]
    fn connection_report() {
        let s = server();
        let r = parse_report(
            &s,
            "noise from .profile\nos=Linux\nclaude=/home/me/.local/bin/claude\nversion=2.1.3 (Claude Code)\n\
             dir=1\nclaudedir=1\ncreds=1\ncredsread=1\ninbox=1\nsettings=1\n",
        );
        assert_eq!(r.os.as_deref(), Some("Linux"));
        assert_eq!(r.claude_version.as_deref(), Some("2.1.3"));
        assert!(r.dir_exists && r.dir_is_claude && r.credentials_readable && r.inbox_writable && r.settings_writable);
        assert!(!r.passed(), "no usage read yet");
        let read = TestReport { usage: Some(Ok(reading(45))), usage_source: Some(UsageSource::Endpoint), ..r.clone() };
        assert!(read.passed());
        assert!(read.lines().iter().all(|l| l.mark == Mark::Ok), "{:?}", read.lines());
        assert!(read.lines().iter().any(|l| l.text.contains("5-hour 45 %")));

        // The hooks' checks and an unfamiliar folder only warn.
        let catches =
            TestReport { inbox_writable: false, settings_writable: false, dir_is_claude: false, ..read.clone() };
        assert!(catches.passed());
        assert_eq!(catches.lines().iter().filter(|l| l.mark == Mark::Warn).count(), 3);

        // No usage: it can't be added, and the line says why.
        let failed = TestReport { usage: Some(Err(UsageError::TokenRejected)), usage_source: None, ..r.clone() };
        assert!(!failed.passed());
        assert!(failed.lines().iter().any(|l| l.mark == Mark::Bad && l.text.starts_with("Couldn't read its usage")));
        let mac = TestReport { keychain: true, credentials_file: false, ..failed };
        assert!(mac.lines().iter().any(|l| l.text.contains("security unlock-keychain")));

        let missing = parse_report(&s, "os=Linux\nclaude=/usr/local/bin/claude\n");
        assert!(!missing.passed());
        assert!(missing.lines().iter().any(|l| l.mark == Mark::Bad && l.text.contains("doesn't exist")));

        let f = Fake::new(vec![ssh_failed("Host key verification failed.")]);
        let r = test_connection(&s, &SshContext { share: false, ..ctx() }, &f);
        assert!(r.host_key_unknown() && !r.passed());
        assert_eq!(r.lines().len(), 1);
        assert!(f.last_command().starts_with("sh -lc "));
    }

    // The test reads usage the way polls do: the endpoint with the
    // server's token, else claude /usage on the server; never a local one.
    #[test]
    fn connection_test_reads_usage() {
        let c = SshContext { share: false, ..ctx() };
        let now = at("2026-10-14T01:20:00Z");
        let look = "os=Linux\nclaude=/usr/bin/claude\ndir=1\nclaudedir=1\ncreds=1\ncredsread=1\ninbox=1\nsettings=1\n";
        let token = r#"{"claudeAiOauth":{"accessToken":"t","expiresAt":99999999999999}}"#;
        let fixture = include_str!("../tests/fixtures/pro.json");

        // A fresh token: the endpoint answers, nothing runs claude.
        let f = Fake::new(vec![ok(look), ok(token)]);
        let asked = std::cell::Cell::new(0);
        let fetch = |t: Option<crate::oauth::Token>, _| {
            asked.set(asked.get() + 1);
            assert_eq!(t.unwrap().access, "t");
            Some(Ok(reading(12)))
        };
        let r = test_connection_with(&server(), &c, &f, now, &fetch);
        assert!(r.passed(), "{:?}", r.lines());
        assert_eq!((r.usage_source, asked.get(), f.calls.borrow().len()), (Some(UsageSource::Endpoint), 1, 2));

        // Refused: claude /usage on the server answers instead, and says why.
        let f = Fake::new(vec![ok(look), ok(token), ok(fixture)]);
        let r = test_connection_with(&server(), &c, &f, now, &|_, _| Some(Err(UsageError::TokenRejected)));
        assert!(r.passed());
        assert_eq!(r.usage_source, Some(UsageSource::ServerCli));
        assert_eq!(r.endpoint_miss, Some(UsageError::TokenRejected));
        assert!(f.last_command().contains("-p /usage"));

        // Neither answers: not passed.
        let f = Fake::new(vec![ok(look), ok(token), Ok(Output { code: Some(1), ..Default::default() })]);
        let r = test_connection_with(&server(), &c, &f, now, &|_, _| Some(Err(UsageError::TokenExpired)));
        assert!(!r.passed());
        assert!(matches!(r.usage, Some(Err(_))));

        // No sign-in file and no claude: nothing to ask, nothing run.
        let f = Fake::new(vec![ok("os=Linux\ndir=1\n")]);
        let r = test_connection_with(&server(), &c, &f, now, &|_, _| panic!("no token to send"));
        assert!(!r.passed());
        assert_eq!(f.calls.borrow().len(), 1);

        // No folder: no usage read at all.
        let f = Fake::new(vec![ok("os=Linux\nclaude=/usr/bin/claude\n")]);
        let r = test_connection_with(&server(), &c, &f, now, &|_, _| panic!("no folder"));
        assert_eq!((r.usage.is_none(), f.calls.borrow().len()), (true, 1));
    }

    // The test script itself, run by a local sh against a fake home.
    #[cfg(unix)]
    #[test]
    fn test_script_runs() {
        let root = std::env::temp_dir().join(format!("cb-remote-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".claude")).unwrap();
        std::fs::write(root.join(".claude/.credentials.json"), "{}").unwrap();
        let out = Command::new("sh")
            .arg("-c")
            .arg(test_script(&server()))
            .env("HOME", &root)
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        let r = parse_report(&server(), &String::from_utf8_lossy(&out.stdout));
        assert!(r.os.is_some() && r.dir_exists && r.credentials_file, "{r:?}");
        assert!(r.dir_is_claude && r.credentials_readable && r.inbox_writable && r.settings_writable, "{r:?}");
        // The write checks leave nothing behind and make no inbox.
        assert!(!root.join(".clawdbuddy").exists());
        let mut left: Vec<_> = std::fs::read_dir(&root).unwrap().flatten().map(|e| e.file_name()).collect();
        left.sort();
        assert_eq!(left, [std::ffi::OsString::from(".claude")]);

        // A read-only home and folder: both write checks fail; an empty
        // folder isn't recognised as Claude Code's.
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::remove_file(root.join(".claude/.credentials.json")).unwrap();
            let ro = |p: &std::path::Path, m| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
            ro(&root.join(".claude"), 0o555);
            ro(&root, 0o555);
            let out = Command::new("sh")
                .arg("-c")
                .arg(test_script(&server()))
                .env("HOME", &root)
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            ro(&root, 0o755);
            ro(&root.join(".claude"), 0o755);
            let r = parse_report(&server(), &String::from_utf8_lossy(&out.stdout));
            assert!(r.dir_exists && !r.dir_is_claude && !r.credentials_file, "{r:?}");
            assert!(!r.inbox_writable && !r.settings_writable, "{r:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hook_commands_are_recognised() {
        let c = hook_command("clear event");
        assert_eq!(
            c,
            "sh -c 'd=\"$HOME/.clawdbuddy/inbox\"; mkdir -p \"$d\" && f=\"$d/$(date +%s)-$$-clear_event\" && cat > \"$f.tmp\" && mv \"$f.tmp\" \"$f.json\"' clawdbuddy-remote"
        );
        assert_eq!(hook_args(&c).as_deref(), Some("clear event"));
        assert_eq!(hook_args(&hook_command("statusline")).as_deref(), Some("statusline"));
        assert_eq!(hook_args("sh -c 'echo hi' clawdbuddy-remote"), None);
        assert_eq!(hook_args("/usr/bin/clawdbuddy hook event"), None);
        assert_eq!(hook_frame_args("1760000000-4242-alert_event.json"), Some((1_760_000_000, "alert event".into())));
        assert_eq!(hook_frame_args("1760000000-4242-team.json"), Some((1_760_000_000, "team".into())));
        assert_eq!(hook_frame_args("x-1-team.json"), None);
        assert_eq!(hook_frame_args("1-1-te am.json"), None);
        assert_eq!(hook_frame_args("1-1-team.tmp"), None);
    }

    // The installed command, run by a local sh: one file in the inbox.
    #[cfg(unix)]
    #[test]
    fn hook_command_writes_the_inbox() {
        let root = std::env::temp_dir().join(format!("cb-remote-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(hook_command("alert event"))
            .env("HOME", &root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(br#"{"hook_event_name":"Stop"}"#).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success() && out.stdout.is_empty(), "prints nothing");
        let files: Vec<_> = std::fs::read_dir(root.join(INBOX)).unwrap().flatten().collect();
        assert_eq!(files.len(), 1);
        let name = files[0].file_name().into_string().unwrap();
        assert_eq!(hook_frame_args(&name).map(|(_, a)| a).as_deref(), Some("alert event"));
        assert_eq!(std::fs::read_to_string(files[0].path()).unwrap(), r#"{"hook_event_name":"Stop"}"#);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn frames_however_the_reads_cut_them() {
        let stream = b"banner line\n@@ok 1760000000\n@@cb 1760000000-12-event.json 5\n{\"a\"}\n@@cs 1 9\n{\"pid\":1}\n@@cs 0 2\n{}\n@@ce\n";
        let want = vec![
            Frame::Alive(1_760_000_000),
            Frame::Hook { name: "1760000000-12-event.json".into(), body: b"{\"a\"}".to_vec() },
            Frame::Session { alive: true, body: b"{\"pid\":1}".to_vec() },
            Frame::Session { alive: false, body: b"{}".to_vec() },
            Frame::SnapshotEnd,
        ];
        let mut p = FrameParser::new();
        assert_eq!(p.push(stream), want);
        for cut in 1..stream.len() {
            let mut p = FrameParser::new();
            let mut got = p.push(&stream[..cut]);
            got.extend(p.push(&stream[cut..]));
            assert_eq!(got, want, "cut at {cut}");
        }
        // Byte by byte.
        let mut p = FrameParser::new();
        let got: Vec<Frame> = stream.iter().flat_map(|b| p.push(&[*b])).collect();
        assert_eq!(got, want);
        // A body holding newlines and something that looks like a header.
        let mut p = FrameParser::new();
        assert_eq!(
            p.push(b"@@cb 1-1-team.json 10\n@@ce\n@@ok\n\n@@ce\n"),
            vec![Frame::Hook { name: "1-1-team.json".into(), body: b"@@ce\n@@ok\n".to_vec() }, Frame::SnapshotEnd]
        );
        // A bad name or an oversized body is skipped, the stream goes on.
        let mut p = FrameParser::new();
        assert_eq!(p.push(b"@@cb ../x 2\nab\n@@ok 5\n"), vec![Frame::Alive(5)]);
        let big = MAX_FRAME_BYTES + 1;
        let mut p = FrameParser::new();
        assert!(p.push(format!("@@cs 1 {big}\n").as_bytes()).is_empty());
        assert!(p.push(&vec![b'x'; big]).is_empty());
        assert_eq!(p.push(b"\n@@ce\n"), vec![Frame::SnapshotEnd]);
    }

    #[test]
    fn session_snapshots() {
        let mut s = Sessions::default();
        let f = |alive, body: &str| Frame::Session { alive, body: body.as_bytes().to_vec() };
        assert!(s.take(&f(true, r#"{"pid":42,"sessionId":"s1","status":"busy"}"#)).is_none());
        assert!(s.take(&f(false, r#"{"pid":43,"sessionId":"s2","status":"idle"}"#)).is_none());
        assert!(s.take(&f(true, "junk")).is_none());
        let snap = s.take(&Frame::SnapshotEnd).unwrap();
        assert_eq!(snap.len(), 2);
        assert!(snap["s1"].alive && !snap["s2"].alive);
        assert_eq!(snap["s1"].status, crate::sessions::RunStatus::Busy);
        assert!(s.take(&Frame::SnapshotEnd).unwrap().is_empty(), "each snapshot starts empty");
    }

    // The inbox loop, run by a local sh against a fake home: hook files
    // come out as frames, oldest first, and are deleted; the sessions come
    // as a snapshot.
    #[cfg(unix)]
    #[test]
    fn inbox_loop_frames() {
        let root = std::env::temp_dir().join(format!("cb-remote-loop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let inbox = root.join(INBOX);
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::create_dir_all(root.join(".claude/sessions")).unwrap();
        std::fs::write(inbox.join("1760000000-1-event.json"), "{\"n\":1}").unwrap();
        std::fs::write(inbox.join("1760000001-2-team.json"), "{\"n\":2}\nline").unwrap();
        let pid = std::process::id();
        std::fs::write(
            root.join(".claude/sessions/1.json"),
            format!("{{\"pid\":{pid},\"sessionId\":\"s1\",\"status\":\"busy\"}}"),
        )
        .unwrap();
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(inbox_script(&server()))
            .env("HOME", &root)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = child.stdout.take().unwrap();
        let mut p = FrameParser::new();
        let mut frames = Vec::new();
        let mut buf = [0u8; 4096];
        let start = Instant::now();
        while !frames.contains(&Frame::SnapshotEnd) && start.elapsed() < Duration::from_secs(10) {
            let n = out.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            frames.extend(p.push(&buf[..n]));
        }
        let _ = child.kill();
        let _ = child.wait();
        assert!(matches!(frames[0], Frame::Alive(t) if t > 0), "{frames:?}");
        let hooks: Vec<(String, String)> = frames
            .iter()
            .filter_map(|f| match f {
                Frame::Hook { name, body } => Some((name.clone(), String::from_utf8_lossy(body).into_owned())),
                _ => None,
            })
            .collect();
        assert_eq!(hooks.len(), 2, "{frames:?}");
        let mut sessions = Sessions::default();
        let snap = frames.iter().find_map(|f| sessions.take(f)).unwrap();
        assert!(snap["s1"].alive, "this test's pid is alive");
        assert!(std::fs::read_dir(&inbox)
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().ends_with(".json")));
        let _ = std::fs::remove_dir_all(&root);
    }
}
