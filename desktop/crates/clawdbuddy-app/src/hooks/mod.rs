//! Claude Code hooks: `clawdbuddy hook <alert|clear|event> [event]` (the hook
//! itself, see [`run`]) and the installer that wires it into each account's
//! `settings.json` ([`install`]).
//!
//! The hook writes the files the daemon follows, under the state dir
//! (`~/.config/clawdbuddy`, `%LOCALAPPDATA%\ClawdBuddy` on Windows):
//!
//! * `alert` writes `attention` (`{"k": kind, "m": message, "s": session
//!   id, "p": project}`, one line; the kind lets the daemon drop alert types
//!   the user turned off, see [`clawdbuddy_core::attention::AlertKind`]; the
//!   project is the name of the session's working directory, present only
//!   when the hook input has one, so the device can say which session waits);
//! * `clear` touches `clear-<session id>`;
//! * `event` appends `<unix_ts> <hook_event_name> <session_id>` to
//!   `events.log`, rolling it to `events.log.1` past 256 KB.
//!
//! * every invocation also appends to `team.log` (see [`team_line`]), which
//!   the agent team view is built from; `team` does only that.
//!
//! `alert event` / `clear event` do both from one read of stdin. Only the
//! event name and session id are recorded, never the prompt or the tool call.
//! Hook stdout can reach the model, so the hook prints nothing and always
//! exits 0. The file formats match the legacy `attention-hook.sh` byte for
//! byte apart from the alert's `k` and `p`, which older readers ignore.

pub mod install;
pub mod remote;

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::SystemTime;

use clawdbuddy_core::attention::AlertKind;
use serde_json::{Map, Value};

/// `events.log` rolls over once it is larger than this.
pub const EVENTS_ROLL_BYTES: u64 = 262_144;

/// What one invocation does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode {
    /// The first argument: `alert`, `clear` or `event` (anything else is a
    /// no-op, like the script's `case`).
    pub action: Action,
    /// The second argument was `event`: also log the event.
    pub log_too: bool,
}

/// The first argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Write the attention file.
    Alert,
    /// Touch `clear-<sid>`.
    Clear,
    /// Append to events.log.
    Event,
    /// Only the team line every invocation writes (`team.log`).
    Team,
    /// `PreToolUse` for every tool: the team line, and for AskUserQuestion
    /// the alert and the event too (a question is waiting).
    Tool,
    /// Write the status line's numbers and print the line (`statusline`).
    StatusLine,
    /// Unknown or missing: do nothing (still exit 0).
    None,
}

impl Mode {
    /// Parse the arguments after `hook`.
    pub fn parse(args: &[String]) -> Self {
        let action = match args.first().map(String::as_str) {
            Some("alert") => Action::Alert,
            Some("clear") => Action::Clear,
            Some("event") => Action::Event,
            Some("team") => Action::Team,
            Some("tool") => Action::Tool,
            Some("statusline") => Action::StatusLine,
            _ => Action::None,
        };
        Mode { action, log_too: args.get(1).map(String::as_str) == Some("event") }
    }
}

/// Run the hook: read `input` (the hook JSON), write under `state_dir`.
/// Errors are swallowed; the caller exits 0 regardless.
pub fn run(mode: Mode, input: &str, state_dir: &Path, now_unix: u64) {
    run_for(mode, input, state_dir, now_unix, None);
}

/// [`run`] for a hook that ran elsewhere: with `account` (a remote server's
/// `ssh://<name>`, [`clawdbuddy_core::remote`]) as the session's account in
/// `events.log`, `team.log` and the rest, rather than the one its
/// transcript path names, and no file of this computer opened for it (the
/// transcript lives on the server). `None` is [`run`].
pub fn run_for(mode: Mode, input: &str, state_dir: &Path, now_unix: u64, account: Option<&str>) {
    if fs::create_dir_all(state_dir).is_err() {
        return;
    }
    // Invalid JSON: the script's jq calls all fail, so nothing is written.
    let Ok(v) = serde_json::from_str::<Value>(input) else { return };
    if mode.log_too {
        let _ = log_event(&v, state_dir, now_unix, account);
    }
    let _ = write_last_tool(&v, state_dir);
    let _ = log_team(&v, state_dir, now_unix, account);
    let _ = match mode.action {
        Action::Alert if informational(&v) => Ok(()),
        Action::Alert => write_alert(&v, state_dir),
        Action::Clear => touch_clear(&v, state_dir),
        Action::Event => log_event(&v, state_dir, now_unix, account),
        Action::Tool if is_question(&v) => log_event(&v, state_dir, now_unix, account).and(write_alert(&v, state_dir)),
        Action::Tool | Action::Team | Action::StatusLine | Action::None => Ok(()),
    };
}

/// jq's `//`: the value unless it is missing, null or false.
fn present(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| !matches!(v, Value::Null | Value::Bool(false)))
}

/// jq's `tostring`: strings verbatim, everything else as compact JSON.
fn jq_tostring(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn sanitize(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')).collect()
}

/// jq field access on the whole input: an object, or `null` (where every
/// field is null); anything else is a jq error.
fn as_jq_object(v: &Value) -> Option<std::borrow::Cow<'_, Map<String, Value>>> {
    match v {
        Value::Object(m) => Some(std::borrow::Cow::Borrowed(m)),
        Value::Null => Some(std::borrow::Cow::Owned(Map::new())),
        _ => None,
    }
}

/// The Claude Code config dir (account) a hook input comes from: the
/// directory holding `projects/` in its `transcript_path`
/// (`<config dir>/projects/<project>/<session>.jsonl`).
pub fn account_of(v: &Value) -> Option<String> {
    let path = Path::new(v.get("transcript_path")?.as_str()?);
    let dir = path.ancestors().find(|a| a.file_name().is_some_and(|n| n == "projects"))?.parent()?;
    let s = dir.to_str()?;
    (!s.is_empty() && !s.chars().any(char::is_control)).then(|| s.to_owned())
}

/// `<ts> <event> <session> [<config dir>]`: event and session reduced to
/// `[A-Za-z0-9_.-]`, the config dir ([`account_of`]) as the rest of the line
/// when the input has a transcript path.
pub fn event_line(v: &Value, now_unix: u64) -> Option<String> {
    event_line_for(v, now_unix, None)
}

/// [`event_line`] with the account given ([`run_for`]).
pub fn event_line_for(v: &Value, now_unix: u64, account: Option<&str>) -> Option<String> {
    // `.hook_event_name` on a non-object is a jq error: no line.
    let obj = as_jq_object(v)?;
    let name = present(obj.get("hook_event_name")).map_or_else(|| "unknown".to_owned(), jq_tostring);
    let sid = present(obj.get("session_id")).map_or_else(|| "-".to_owned(), jq_tostring);
    let (name, sid) = (sanitize(&name), sanitize(&sid));
    Some(match account.map(str::to_owned).or_else(|| account_of(v)) {
        Some(acct) => format!("{now_unix} {name} {} {acct}\n", if sid.is_empty() { "-" } else { &sid }),
        None => format!("{now_unix} {name} {sid}\n"),
    })
}

fn log_event(v: &Value, dir: &Path, now_unix: u64, account: Option<&str>) -> io::Result<()> {
    let Some(line) = event_line_for(v, now_unix, account) else { return Ok(()) };
    let f = dir.join("events.log");
    if fs::metadata(&f).is_ok_and(|m| m.is_file() && m.len() > EVENTS_ROLL_BYTES) {
        let _ = fs::rename(&f, dir.join("events.log.1"));
    }
    // One write call: concurrent hooks append whole lines (O_APPEND).
    OpenOptions::new().create(true).append(true).open(&f)?.write_all(line.as_bytes())
}

/// `team.log` rolls over once it is larger than this.
pub const TEAM_ROLL_BYTES: u64 = 131_072;

/// A notification that asks nothing of the user: a sign-in that worked, an
/// answered MCP request, a background session finishing, quota messages.
fn informational(v: &Value) -> bool {
    v.get("hook_event_name").and_then(Value::as_str) == Some("Notification")
        && matches!(
            v.get("notification_type").and_then(Value::as_str),
            Some(
                "auth_success"
                    | "elicitation_complete"
                    | "elicitation_response"
                    | "agent_completed"
                    | "quota_auto_resume_fired"
                    | "quota_auto_resume_stale"
                    | "quota_auto_resume_disabled"
                    | "plugin_notification"
            )
        )
}

/// A `PreToolUse` for AskUserQuestion: Claude is asking the user something.
fn is_question(v: &Value) -> bool {
    v.get("hook_event_name").and_then(Value::as_str) == Some("PreToolUse")
        && v.get("tool_name").and_then(Value::as_str) == Some("AskUserQuestion")
}

/// A session title's longest form in `team.log`.
pub const TITLE_LIMIT: usize = 40;

/// A title as one token: ASCII, spaces as `_`, nothing a line or the
/// extras' separators could be confused by.
fn title_token(title: &str) -> Option<String> {
    let ascii = clawdbuddy_core::attention::to_ascii(title.trim(), TITLE_LIMIT);
    let t: String = ascii
        .chars()
        .map(|c| if c == ' ' { '_' } else { c })
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        .collect();
    let t = t.trim_matches('_').to_owned();
    (!t.is_empty()).then_some(t)
}

/// The title Claude Code gave the session, from the end of its transcript
/// (the `ai-title` records), for a hook input that carries none.
fn transcript_title(path: &Path) -> Option<String> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    const TAIL: u64 = 96 * 1024;
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(TAIL))).ok()?;
    let mut buf = Vec::new();
    f.take(TAIL).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let line = text.lines().rev().find(|l| l.contains("\"aiTitle\""))?;
    serde_json::from_str::<Value>(line).ok()?.get("aiTitle")?.as_str().map(str::to_owned)
}

/// Background work still running when a turn ends that keeps a session
/// busy: sub-agents, workflows and teammates in `background_tasks` (not
/// shells or monitors, which can run for a whole session). `None` when the
/// input has no such list (an older Claude Code).
fn background_agents(obj: &Map<String, Value>) -> Option<usize> {
    let tasks = obj.get("background_tasks")?.as_array()?;
    Some(
        tasks
            .iter()
            .filter(|t| {
                let kind = t.get("type").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
                let done = matches!(
                    t.get("status").and_then(Value::as_str).unwrap_or(""),
                    "completed" | "done" | "failed" | "stopped" | "killed" | "cancelled"
                );
                !done && (kind.contains("agent") || kind.contains("workflow") || kind.contains("teammate"))
            })
            .count(),
    )
}

/// What else the team view reads from an event, as `+k=v,k=v`: the
/// permission mode (`pm`), the model (`md`), the session's title (`tt`),
/// the agents still running in the background at a Stop (`bg`), a tool call
/// the user interrupted (`int`), a StopFailure's error (`er`), the
/// session's account (`acct`, [`clawdbuddy_core::team::encode_account`]).
/// Names and counts only, never a prompt or a tool's input or output; the
/// title is the one Claude Code shows for the session. With the account
/// `forced` (a remote server's), the transcript is never opened: it isn't
/// on this computer.
fn team_extras(
    obj: &Map<String, Value>,
    event: &str,
    main_agent: bool,
    account: Option<&str>,
    forced: bool,
) -> Option<String> {
    let text = |k: &str| obj.get(k).and_then(Value::as_str).map(sanitize).filter(|s| !s.is_empty());
    let mut out: Vec<String> = Vec::new();
    if let Some(m) = text("permission_mode") {
        out.push(format!("pm={m}"));
    }
    let model = match event {
        "SessionStart" => text("model"),
        "PostModelSwitch" => text("to_model"),
        _ => None,
    };
    if let Some(m) = model {
        out.push(format!("md={m}"));
    }
    if main_agent && matches!(event, "SessionStart" | "UserPromptSubmit" | "Stop") {
        let given =
            obj.get("session_title").and_then(Value::as_str).filter(|t| !t.trim().is_empty()).map(str::to_owned);
        let title = given.or_else(|| {
            if forced {
                return None;
            }
            transcript_title(Path::new(obj.get("transcript_path").and_then(Value::as_str)?))
        });
        if let Some(t) = title.as_deref().and_then(title_token) {
            out.push(format!("tt={t}"));
        }
    }
    if main_agent && event == "Stop" {
        if let Some(n) = background_agents(obj) {
            out.push(format!("bg={n}"));
        }
    }
    if obj.get("is_interrupt").and_then(Value::as_bool) == Some(true) {
        out.push("int=1".into());
    }
    if event == "StopFailure" {
        if let Some(e) = text("error") {
            out.push(format!("er={e}"));
        }
    }
    if let Some(a) = account {
        out.push(format!("acct={}", clawdbuddy_core::team::encode_account(a)));
    }
    (!out.is_empty()).then(|| format!("+{}", out.join(",")))
}

/// The team view's line (`clawdbuddy_core::team`):
/// `<ts> <event> <session> <agent|-> <detail|-> [+extras] <project>`. The
/// agent is the sub-agent's id when the hook fired inside one. The detail is
/// the tool's name, the notification's type or the sub-agent's type, never an
/// input or an output; the extras are [`team_extras`]. `None` without a
/// session id.
pub fn team_line(v: &Value, now_unix: u64) -> Option<String> {
    team_line_for(v, now_unix, None)
}

/// [`team_line`] with the account given ([`run_for`]); `None`: the one the
/// transcript path names ([`account_of`]).
pub fn team_line_for(v: &Value, now_unix: u64, account: Option<&str>) -> Option<String> {
    let obj = v.as_object()?;
    let text = |k: &str| obj.get(k).and_then(Value::as_str).map(sanitize).filter(|s| !s.is_empty());
    let event = text("hook_event_name")?;
    let sid = text("session_id")?;
    let agent = text("agent_id");
    let detail = text("tool_name").or_else(|| text("notification_type")).or_else(|| text("agent_type"));
    // A project whose name starts with `+` would read as extras.
    let project = project_of(obj.get("cwd")).unwrap_or_default();
    let project = project.trim_start_matches('+');
    let acct = account.map(str::to_owned).or_else(|| account_of(v));
    let extras = team_extras(obj, &event, agent.is_none(), acct.as_deref(), account.is_some())
        .map(|e| e + " ")
        .unwrap_or_default();
    let dash = |o: Option<String>| o.unwrap_or_else(|| "-".to_owned());
    Some(format!("{now_unix} {event} {sid} {} {} {extras}{project}\n", dash(agent), dash(detail)))
}

fn log_team(v: &Value, dir: &Path, now_unix: u64, account: Option<&str>) -> io::Result<()> {
    let Some(line) = team_line_for(v, now_unix, account) else { return Ok(()) };
    let f = dir.join("team.log");
    if fs::metadata(&f).is_ok_and(|m| m.is_file() && m.len() > TEAM_ROLL_BYTES) {
        let _ = fs::rename(&f, dir.join("team.log.1"));
    }
    OpenOptions::new().create(true).append(true).open(&f)?.write_all(line.as_bytes())
}

/// The project a hook input comes from: the last component of the session's
/// working directory (`cwd`), which is what tells two waiting sessions apart
/// on the device. `None` without a usable `cwd` (the alert then has no `p`,
/// exactly as before).
fn project_of(cwd: Option<&Value>) -> Option<String> {
    let name = Path::new(cwd?.as_str()?).file_name()?.to_str()?;
    (!name.is_empty() && !name.chars().any(char::is_control)).then(|| name.to_owned())
}

/// The attention file's text: jq -c '{m: (.message // .tool_input.questions[0].question // ""), s: .session_id}',
/// plus `k`, the alert kind.
pub fn alert_json(v: &Value) -> Option<String> {
    let obj = as_jq_object(v)?;
    let text = |k: &str| obj.get(k).and_then(Value::as_str);
    let failure = text("hook_event_name") == Some("StopFailure");
    let m = match present(obj.get("message")) {
        Some(m) => m.clone(),
        // A turn that ended on an API error: the error type alone
        // (`rate_limit`), never the conversation's text.
        None if failure => Value::String(text("error").unwrap_or("unknown").to_owned()),
        // jq raises (and the script writes nothing) when a step along
        // `.tool_input.questions[0].question` has the wrong type.
        None => {
            present(question(obj.get("tool_input"))?.as_ref()).cloned().unwrap_or_else(|| Value::String(String::new()))
        }
    };
    let s = obj.get("session_id").cloned().unwrap_or(Value::Null);
    let kind = if failure {
        AlertKind::from_stop_failure(text("error"))
    } else {
        AlertKind::from_hook(text("hook_event_name"), text("notification_type"))
    };
    let mut out = Map::new();
    out.insert("k".into(), Value::String(kind.as_str().into()));
    out.insert("m".into(), m);
    out.insert("s".into(), s);
    if let Some(p) = project_of(obj.get("cwd")) {
        out.insert("p".into(), Value::String(p));
    }
    // jq escapes DEL; serde_json writes it raw. DEL only occurs inside strings.
    Some(Value::Object(out).to_string().replace('\u{7f}', "\\u007f") + "\n")
}

/// `.tool_input.questions[0].question` with jq's typing: indexing null gives
/// null, indexing the wrong type is an error (`None`).
fn question(tool_input: Option<&Value>) -> Option<Option<Value>> {
    fn key(v: Option<&Value>, k: &str) -> Option<Option<Value>> {
        match v {
            None | Some(Value::Null) => Some(None),
            Some(Value::Object(m)) => Some(m.get(k).cloned()),
            Some(_) => None,
        }
    }
    let questions = key(tool_input, "questions")?;
    let first = match &questions {
        None | Some(Value::Null) => None,
        Some(Value::Array(a)) => a.first().cloned(),
        Some(_) => return None,
    };
    key(first.as_ref(), "question")
}

/// The `last-tool` file's text for a `PostToolUse` input: the tool's name and
/// the session's project (`{"p": project, "t": tool}`), never its input or
/// output. A sub-agent may work in a folder of its own, so its tool names the
/// session instead (`{"s": session id, "t": tool}`) and the app looks the
/// project up. `None` for any other event.
pub fn last_tool_json(v: &Value) -> Option<String> {
    let obj = v.as_object()?;
    if obj.get("hook_event_name")?.as_str()? != "PostToolUse" {
        return None;
    }
    let tool = obj.get("tool_name")?.as_str()?;
    let mut out = Map::new();
    let sub_agent = obj.get("agent_id").and_then(Value::as_str).is_some_and(|a| !a.is_empty());
    match obj.get("session_id").and_then(Value::as_str) {
        Some(s) if sub_agent => {
            out.insert("s".into(), Value::String(s.to_owned()));
        }
        _ => {
            if let Some(p) = project_of(obj.get("cwd")) {
                out.insert("p".into(), Value::String(p));
            }
        }
    }
    out.insert("t".into(), Value::String(tool.to_owned()));
    Some(Value::Object(out).to_string() + "\n")
}

fn write_last_tool(v: &Value, dir: &Path) -> io::Result<()> {
    let Some(body) = last_tool_json(v) else { return Ok(()) };
    let tmp = dir.join(format!("last-tool.{}", std::process::id()));
    fs::write(&tmp, body)?;
    fs::rename(&tmp, dir.join("last-tool")).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

fn write_alert(v: &Value, dir: &Path) -> io::Result<()> {
    let Some(body) = alert_json(v) else { return Ok(()) };
    let tmp = dir.join(format!("attention.{}", std::process::id()));
    fs::write(&tmp, body)?;
    fs::rename(&tmp, dir.join("attention")).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// The `clear-<sid>` file name, or `None` when there is no usable session id.
/// Ids that would leave the state dir (`/`, `\`, `..`) are refused.
pub fn clear_name(v: &Value) -> Option<String> {
    let sid = match present(v.as_object()?.get("session_id"))? {
        Value::String(s) => s.clone(),
        n @ Value::Number(_) => n.to_string(),
        Value::Bool(true) => "true".into(),
        _ => return None,
    };
    let unsafe_id = sid.is_empty() || sid == "." || sid == ".." || sid.contains(['/', '\\', '\0', '\n']);
    (!unsafe_id).then(|| format!("clear-{sid}"))
}

fn touch_clear(v: &Value, dir: &Path) -> io::Result<()> {
    let Some(name) = clear_name(v) else { return Ok(()) };
    let f: File = OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(name))?;
    // `touch` on an existing file: the daemon compares this mtime with the alert's.
    f.set_modified(SystemTime::now())
}

/// `clawdbuddy hook statusline`, Claude Code's `statusLine` command: keep
/// the session's numbers for the app (`clawdbuddy_core::statusline`) and
/// return the line to show. Unlike a hook, what this prints is what the
/// user sees under the prompt.
pub fn status_line(input: &str, state_dir: &Path, now_unix: u64) -> String {
    status_line_for(input, state_dir, now_unix, None)
}

/// [`status_line`] for a status line that ran elsewhere, with `account` as
/// the session's ([`run_for`]). What it returns is only shown when it ran
/// here.
pub fn status_line_for(input: &str, state_dir: &Path, now_unix: u64, account: Option<&str>) -> String {
    use clawdbuddy_core::statusline;
    let Ok(v) = serde_json::from_str::<Value>(input) else { return String::new() };
    // The session's file as it stands: its token count is carried on.
    let before = v
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')))
        .and_then(|sid| fs::read_to_string(statusline::dir(state_dir).join(format!("{sid}.json"))).ok());
    if let Some((sid, body)) =
        statusline::digest_for(&v, i64::try_from(now_unix).unwrap_or(0), before.as_deref(), account)
    {
        let dir = statusline::dir(state_dir);
        if fs::create_dir_all(&dir).is_ok() {
            let tmp = dir.join(format!("{sid}.{}", std::process::id()));
            if fs::write(&tmp, body).and_then(|()| fs::rename(&tmp, dir.join(format!("{sid}.json")))).is_err() {
                let _ = fs::remove_file(&tmp);
            }
        }
    }
    statusline::line(&v)
}

/// Entry point for `clawdbuddy hook …`: read stdin, run, never fail.
pub fn main(args: &[String]) -> i32 {
    use std::io::{IsTerminal as _, Read as _};
    let mode = Mode::parse(args);
    let mut input = String::new();
    // Read stdin even for a no-op mode, so Claude Code never sees a broken
    // pipe; but never wait on a terminal (someone trying it by hand).
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        let _ = stdin.lock().read_to_string(&mut input);
    }
    if mode.action != Action::None || mode.log_too {
        let paths = clawdbuddy_core::Paths::for_user();
        paths.adopt_legacy();
        let state = paths.state_dir;
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        if mode.action == Action::StatusLine {
            println!("{}", status_line(&input, &state, now));
            return 0;
        }
        run(mode, &input, &state, now);
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("cm-hook-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn mode_grammar() {
        assert_eq!(Mode::parse(&args("alert")), Mode { action: Action::Alert, log_too: false });
        assert_eq!(Mode::parse(&args("clear event")), Mode { action: Action::Clear, log_too: true });
        assert_eq!(Mode::parse(&args("event")), Mode { action: Action::Event, log_too: false });
        assert_eq!(Mode::parse(&args("bogus event")), Mode { action: Action::None, log_too: true });
        assert_eq!(Mode::parse(&[]), Mode { action: Action::None, log_too: false });
    }

    // A hook that ran on a remote server: every file names the server's
    // account, and no local file is opened for it. A local hook names the
    // account its transcript path does, in team.log too.
    #[test]
    fn a_remote_hook_is_the_servers() {
        let d = dir("remote");
        // A local file at the transcript path, with a title in it.
        let tdir = d.join("acct/projects/p");
        fs::create_dir_all(&tdir).unwrap();
        fs::write(tdir.join("s1.jsonl"), "{\"type\":\"ai-title\",\"aiTitle\":\"Local title\"}\n").unwrap();
        let input = json!({"hook_event_name": "UserPromptSubmit", "session_id": "s1", "cwd": "/srv/api",
            "transcript_path": tdir.join("s1.jsonl").to_string_lossy()});
        let local = d.join("acct").to_string_lossy().into_owned();
        assert_eq!(
            team_line(&input, 9).unwrap(),
            format!(
                "9 UserPromptSubmit s1 - - +tt=Local_title,acct={} api\n",
                clawdbuddy_core::team::encode_account(&local)
            )
        );
        assert_eq!(
            team_line_for(&input, 9, Some("ssh://work")).unwrap(),
            "9 UserPromptSubmit s1 - - +acct=ssh://work api\n",
            "the server's transcript isn't here: no title read"
        );
        assert_eq!(event_line_for(&input, 9, Some("ssh://work")).unwrap(), "9 UserPromptSubmit s1 ssh://work\n");

        let state = d.join("state");
        run_for(Mode::parse(&args("clear event")), &input.to_string(), &state, 100, Some("ssh://work"));
        assert_eq!(fs::read_to_string(state.join("events.log")).unwrap(), "100 UserPromptSubmit s1 ssh://work\n");
        let team = fs::read_to_string(state.join("team.log")).unwrap();
        assert_eq!(team, "100 UserPromptSubmit s1 - - +acct=ssh://work api\n");
        assert!(state.join("clear-s1").exists());
        let read = clawdbuddy_core::team::parse_line(team.trim_end()).unwrap();
        assert_eq!(read.extras, vec![("acct".to_owned(), "ssh://work".to_owned())]);
        let logged = clawdbuddy_core::events::parse_line("100 UserPromptSubmit s1 ssh://work").unwrap();
        assert_eq!(logged.account.as_deref(), Some(Path::new("ssh://work")));

        let sl = json!({"session_id": "s1", "transcript_path": "/home/u/.claude/projects/p/s1.jsonl"}).to_string();
        let _ = status_line_for(&sl, &state, 100, Some("ssh://work"));
        let n = clawdbuddy_core::statusline::read_all(&state, 100);
        assert_eq!(n["s1"].config_dir.as_deref(), Some(Path::new("ssh://work")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn team_lines() {
        let v = json!({"hook_event_name": "PostToolUse", "session_id": "s1", "cwd": "/home/me/my api",
            "tool_name": "Bash", "tool_input": {"command": "secret"}, "agent_id": "agent-7", "agent_type": "Explore"});
        assert_eq!(team_line(&v, 9).unwrap(), "9 PostToolUse s1 agent-7 Bash my api\n");
        let v = json!({"hook_event_name": "SubagentStart", "session_id": "s1", "cwd": "/w/api",
            "agent_id": "a1", "agent_type": "abra:reviewer"});
        assert_eq!(team_line(&v, 9).unwrap(), "9 SubagentStart s1 a1 abrareviewer api\n");
        let v =
            json!({"hook_event_name": "Notification", "session_id": "s1", "notification_type": "permission_prompt"});
        assert_eq!(team_line(&v, 9).unwrap(), "9 Notification s1 - permission_prompt \n");
        assert!(team_line(&json!({"hook_event_name": "Stop"}), 9).is_none());
        // The core crate reads what this writes.
        let ev = clawdbuddy_core::team::parse_line("9 PostToolUse s1 agent-7 Bash my api").unwrap();
        assert_eq!((ev.agent.as_deref(), ev.project.as_str()), (Some("agent-7"), "my api"));

        let d = dir("team");
        run(
            Mode::parse(&args("team")),
            &json!({"hook_event_name": "SessionEnd", "session_id": "s1"}).to_string(),
            &d,
            5,
        );
        assert_eq!(fs::read_to_string(d.join("team.log")).unwrap(), "5 SessionEnd s1 - - \n");
        assert!(!d.join("events.log").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn event_lines() {
        let v = json!({"hook_event_name": "Stop", "session_id": "ab-12.x_y", "prompt": "secret"});
        assert_eq!(event_line(&v, 7).unwrap(), "7 Stop ab-12.x_y\n");
        assert_eq!(event_line(&json!({}), 7).unwrap(), "7 unknown -\n");
        assert_eq!(event_line(&json!({"session_id": ""}), 7).unwrap(), "7 unknown \n");
        assert_eq!(
            event_line(&json!({"hook_event_name": "Pré Tool$Use", "session_id": 42}), 7).unwrap(),
            "7 PrToolUse 42\n"
        );
        assert_eq!(event_line(&json!({"session_id": false, "hook_event_name": null}), 7).unwrap(), "7 unknown -\n");
        assert_eq!(event_line(&json!({"session_id": {"a": [1, "b"]}}), 7).unwrap(), "7 unknown a1b\n");
        assert!(event_line(&json!([1]), 7).is_none());
        assert_eq!(event_line(&Value::Null, 7).unwrap(), "7 unknown -\n");
        // The account comes from the transcript path.
        let v = json!({"hook_event_name": "UserPromptSubmit", "session_id": "s",
            "transcript_path": "/home/me/My Claude/projects/-home-me-code/s.jsonl"});
        assert_eq!(event_line(&v, 7).unwrap(), "7 UserPromptSubmit s /home/me/My Claude\n");
        let parsed = clawdbuddy_core::events::parse_line(event_line(&v, 7).unwrap().trim_end()).unwrap();
        assert_eq!(parsed.account.as_deref(), Some(Path::new("/home/me/My Claude")));
        let v = json!({"session_id": "", "transcript_path": "/h/.claude/projects/p/x.jsonl"});
        assert_eq!(event_line(&v, 7).unwrap(), "7 unknown - /h/.claude\n");
        assert_eq!(account_of(&json!({"transcript_path": "/tmp/x.jsonl"})), None);
        assert_eq!(account_of(&json!({"transcript_path": "/h/pro\njects/projects/p/x.jsonl"})), None);
    }

    #[test]
    fn alert_bodies() {
        let n = json!({"message": "Claude needs your permission", "session_id": "s1"});
        assert_eq!(
            alert_json(&n).unwrap(),
            "{\"k\":\"permission\",\"m\":\"Claude needs your permission\",\"s\":\"s1\"}\n"
        );
        let q = json!({"hook_event_name": "PreToolUse", "tool_input": {"questions": [{"question": "Pick one"}]}, "session_id": "s2"});
        assert_eq!(alert_json(&q).unwrap(), "{\"k\":\"question\",\"m\":\"Pick one\",\"s\":\"s2\"}\n");
        let limit = json!({"hook_event_name": "StopFailure", "error": "rate_limit", "session_id": "s", "cwd": "/w/api",
            "last_assistant_message": "API Error: Rate limit reached"});
        assert_eq!(alert_json(&limit).unwrap(), "{\"k\":\"limit\",\"m\":\"rate_limit\",\"s\":\"s\",\"p\":\"api\"}\n");
        let failed = json!({"hook_event_name": "StopFailure", "error": "server_error", "session_id": "s"});
        assert_eq!(alert_json(&failed).unwrap(), "{\"k\":\"failed\",\"m\":\"server_error\",\"s\":\"s\"}\n");
        let tool = json!({"hook_event_name": "PostToolUse", "tool_name": "Bash", "cwd": "/w/api",
            "tool_input": {"command": "secret"}});
        assert_eq!(last_tool_json(&tool).unwrap(), "{\"p\":\"api\",\"t\":\"Bash\"}\n");
        let sub = json!({"hook_event_name": "PostToolUse", "tool_name": "Edit", "cwd": "/w/T-1",
            "session_id": "s1", "agent_id": "a1"});
        assert_eq!(last_tool_json(&sub).unwrap(), "{\"s\":\"s1\",\"t\":\"Edit\"}\n");
        assert_eq!(last_tool_json(&json!({"hook_event_name": "Stop", "tool_name": "Bash"})), None);
        let idle = json!({"hook_event_name": "Notification", "notification_type": "idle_prompt", "message": "Waiting"});
        assert_eq!(alert_json(&idle).unwrap(), "{\"k\":\"idle\",\"m\":\"Waiting\",\"s\":null}\n");
        assert_eq!(alert_json(&json!({"tool_input": {}})).unwrap(), "{\"k\":\"permission\",\"m\":\"\",\"s\":null}\n");
        assert_eq!(
            alert_json(&json!({"tool_input": {"questions": []}})).unwrap(),
            "{\"k\":\"permission\",\"m\":\"\",\"s\":null}\n"
        );
        // The session's working directory adds its last component as `p`.
        let in_project = json!({"message": "Approve?", "session_id": "s3", "cwd": "/home/me/code/my-project"});
        assert_eq!(
            alert_json(&in_project).unwrap(),
            "{\"k\":\"permission\",\"m\":\"Approve?\",\"s\":\"s3\",\"p\":\"my-project\"}\n"
        );
        // No usable directory name: no `p`, the body as it always was.
        for cwd in [json!("/"), json!(""), json!(7), json!(null), json!("/home/me/bad\nname")] {
            let v = json!({"message": "Approve?", "session_id": "s3", "cwd": cwd});
            assert_eq!(alert_json(&v).unwrap(), "{\"k\":\"permission\",\"m\":\"Approve?\",\"s\":\"s3\"}\n");
        }
        // jq errors on these, so the script writes nothing.
        assert_eq!(alert_json(&json!({"tool_input": "x"})), None);
        assert_eq!(alert_json(&json!({"tool_input": {"questions": {"a": 1}}})), None);
        assert_eq!(
            alert_json(&json!({"message": "wins", "tool_input": "x"})).unwrap(),
            "{\"k\":\"permission\",\"m\":\"wins\",\"s\":null}\n"
        );
        assert_eq!(
            alert_json(&json!({"message": "a\u{7f}\"b"})).unwrap(),
            "{\"k\":\"permission\",\"m\":\"a\\u007f\\\"b\",\"s\":null}\n"
        );
    }

    #[test]
    fn clear_names() {
        assert_eq!(clear_name(&json!({"session_id": "abc"})).as_deref(), Some("clear-abc"));
        assert_eq!(clear_name(&json!({"session_id": 5})).as_deref(), Some("clear-5"));
        for bad in [json!({}), json!({"session_id": ""}), json!({"session_id": "../x"}), json!({"session_id": ".."})] {
            assert_eq!(clear_name(&bad), None, "{bad}");
        }
    }

    #[test]
    fn writes_files_and_rolls_the_log() {
        let d = dir("files");
        let input = r#"{"hook_event_name":"Notification","session_id":"s1","message":"Waiting"}"#;
        run(Mode::parse(&args("alert event")), input, &d, 100);
        assert_eq!(
            fs::read_to_string(d.join("attention")).unwrap(),
            "{\"k\":\"permission\",\"m\":\"Waiting\",\"s\":\"s1\"}\n"
        );
        assert_eq!(fs::read_to_string(d.join("events.log")).unwrap(), "100 Notification s1\n");
        run(Mode::parse(&args("clear event")), r#"{"hook_event_name":"PostToolUse","session_id":"s1"}"#, &d, 101);
        assert!(d.join("clear-s1").is_file());
        assert_eq!(fs::read_to_string(d.join("events.log")).unwrap().lines().count(), 2);
        // Garbage in, nothing out.
        run(Mode::parse(&args("alert event")), "not json", &d, 102);
        assert_eq!(fs::read_to_string(d.join("events.log")).unwrap().lines().count(), 2);
        // Rollover past 256 KB.
        fs::write(d.join("events.log"), vec![b'x'; EVENTS_ROLL_BYTES as usize + 1]).unwrap();
        run(Mode::parse(&args("event")), r#"{"hook_event_name":"Stop","session_id":"s1"}"#, &d, 103);
        assert_eq!(fs::read_to_string(d.join("events.log")).unwrap(), "103 Stop s1\n");
        assert_eq!(fs::metadata(d.join("events.log.1")).unwrap().len(), EVENTS_ROLL_BYTES + 1);
        assert!(fs::read_dir(&d)
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().starts_with("attention.")));
        let _ = fs::remove_dir_all(&d);
    }

    /// Runs the legacy `attention-hook.sh` (kept verbatim in `testdata/` as
    /// the reference; skipped when `jq` is not installed) and this module on
    /// the same inputs, and compares every file both write. Timestamps are normalized.
    #[test]
    #[cfg(unix)]
    fn matches_the_legacy_script() {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/hooks/testdata/attention-hook.sh");
        let has_jq = std::process::Command::new("jq").arg("--version").output().is_ok();
        if !script.is_file() || !has_jq {
            eprintln!("skipped: needs jq");
            return;
        }
        let cases: &[(&str, &str)] = &[
            ("alert", r#"{"message":"Claude needs your permission to use Bash","session_id":"abc-123"}"#),
            (
                "alert event",
                r#"{"hook_event_name":"Notification","message":"Ünïcode “quotes” \u0001 \u007f","session_id":"s"}"#,
            ),
            (
                "alert event",
                r#"{"hook_event_name":"PreToolUse","tool_name":"AskUserQuestion","tool_input":{"questions":[{"question":"Which one?"}]},"session_id":"q1"}"#,
            ),
            ("alert", r#"{"message":null,"tool_input":"str","session_id":7}"#),
            ("alert", r#"{"message":false}"#),
            ("alert", r#"{"tool_input":{"questions":[]},"session_id":"e"}"#),
            ("alert", r#"{"tool_input":{"questions":[{"question":7}]},"session_id":"n"}"#),
            ("alert", r#"{"message":"m wins","tool_input":"str"}"#),
            ("alert", r#"[1,2]"#),
            ("alert event", "null"),
            ("clear", "null"),
            ("clear", r#"{"session_id":1.5}"#),
            ("clear", r#"{"session_id":"abc-123"}"#),
            ("clear event", r#"{"hook_event_name":"PostToolUse","session_id":"s.2_x"}"#),
            ("clear", r#"{"session_id":""}"#),
            ("clear", r#"{"session_id":99}"#),
            ("event", r#"{"hook_event_name":"Stop","session_id":"we!rd $id/../x"}"#),
            ("event", r#"{"session_id":""}"#),
            ("event", r#"{"hook_event_name":{"a":[1,"b c"]},"session_id":true}"#),
            ("event", r#"{}"#),
            ("event", "not json at all"),
            ("event", ""),
            ("bogus event", r#"{"hook_event_name":"Stop","session_id":"z"}"#),
            ("event event", r#"{"hook_event_name":"Stop","session_id":"twice"}"#),
            ("alert", r#"{"message":"multi\nline\ttab","session_id":"m"}"#),
        ];
        for (mode, input) in cases {
            let a = dir("sh");
            let b = dir("rs");
            let home_a = a.join("home");
            fs::create_dir_all(&home_a).unwrap();
            let mut child = std::process::Command::new("sh")
                .arg(&script)
                .args(mode.split_whitespace())
                .env("HOME", &home_a)
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
            child.wait().unwrap();
            // The script writes under its own hardcoded dir.
            let state_a = home_a.join(".config/claude-usage-monitor");
            let state_b = b.join("state");
            run(Mode::parse(&args(mode)), input, &state_b, 1_700_000_000);
            // The script predates the alert kind.
            let unkinded = |body: String| match body.strip_prefix("{\"k\":\"") {
                Some(rest) => format!("{{{}", rest.split_once("\",").map_or(rest, |(_, r)| r)),
                None => body,
            };
            let snapshot = |d: &Path| -> Vec<(String, String)> {
                let mut out: Vec<(String, String)> = fs::read_dir(d)
                    .map(|rd| {
                        rd.flatten()
                            .map(|e| e.file_name().to_string_lossy().into_owned())
                            // The script leaves attention.<pid> behind when jq fails.
                            .filter(|n| !n.starts_with("attention."))
                            // Not the script's: the team view's log.
                            .filter(|n| n != "team.log")
                            .map(|n| {
                                let body = unkinded(fs::read_to_string(d.join(&n)).unwrap_or_default());
                                let body = body
                                    .lines()
                                    .map(|l| match l.split_once(' ') {
                                        Some((ts, rest))
                                            if n.starts_with("events.log") && ts.parse::<u64>().is_ok() =>
                                        {
                                            format!("TS {rest}\n")
                                        }
                                        _ => format!("{l}\n"),
                                    })
                                    .collect::<String>();
                                (n, body)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                out.sort();
                out
            };
            assert_eq!(snapshot(&state_a), snapshot(&state_b), "mode {mode:?} input {input}");
            let _ = fs::remove_dir_all(&a);
            let _ = fs::remove_dir_all(&b);
        }
    }
}
