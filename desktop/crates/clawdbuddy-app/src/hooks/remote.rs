//! A remote server's hooks: the same merge, diff and status as a local
//! folder's ([`super::install`]), with the server's `settings.json` read and
//! written over SSH and the hooks in their remote form
//! ([`super::install::Form::Remote`]: each writes its input into the
//! server's inbox, which the daemon's inbox stream brings here).
//!
//! Everything here blocks on `ssh`: call it off the UI thread.

use clawdbuddy_core::remote::{self, RemoteServer, Runner, SshContext};

use super::install::{self, Form, HookError, HookOp, HookStatus};

/// A pending change to a server's settings.json, for the diff view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePlan {
    /// The server.
    pub server: RemoteServer,
    /// Its text when planned (`None`: no file).
    pub before: Option<String>,
    /// Its text after the change.
    pub after: String,
    /// The change, redone at [`RemotePlan::apply`] if the file moved on.
    pub op: HookOp,
}

impl RemotePlan {
    /// Where the file is, for the diff view: `work:~/.claude/settings.json`.
    pub fn label(&self) -> String {
        format!("{}:{}", self.server.name, settings_path(&self.server))
    }

    /// Applying would change anything (ignoring formatting).
    pub fn changes(&self) -> bool {
        install::differs(self.before.as_deref(), &self.after)
    }

    /// Write it, as [`install::HookPlan::apply`] does a local one: the file
    /// is read again first and the change redone on what is there now; the
    /// first file ever replaced is kept as `settings.json.bak`; a symlink
    /// stays one.
    pub fn apply(&self, ctx: &SshContext, runner: &dyn Runner) -> Result<(), HookError> {
        let now = read_settings(&self.server, ctx, runner)?;
        let after = if now == self.before { self.after.clone() } else { self.op.run(now.as_deref())? };
        if !install::differs(now.as_deref(), &after) {
            return Ok(());
        }
        let out = remote::exec(
            &self.server,
            ctx,
            runner,
            &remote::sh_command(&write_script(&self.server), false),
            Some(after.as_bytes()),
            remote::SHORT_TIMEOUT,
        )
        .map_err(|e| HookError::Remote(e.message(&self.server.name)))?;
        if out.code != Some(0) {
            return Err(HookError::Remote(format!(
                "Couldn't write {}: {}",
                self.label(),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(())
    }
}

/// `<dir>/settings.json` as the server spells it.
pub fn settings_path(server: &RemoteServer) -> String {
    format!("{}/settings.json", server.dir.trim().trim_end_matches('/'))
}

/// Reads the server's settings.json: a marker line, then the file.
pub fn read_script(server: &RemoteServer) -> String {
    let f = remote::quote_path(&settings_path(server));
    format!("f={f}; if [ -e \"$f\" ]; then printf '@@file\\n'; cat \"$f\"; else printf '@@absent\\n'; fi")
}

/// Writes stdin to the server's settings.json: the folder made if need be,
/// the file there before kept as `settings.json.bak` unless one exists,
/// written whole (`.tmp`, then renamed) unless it is a symlink, which is
/// written through.
pub fn write_script(server: &RemoteServer) -> String {
    let d = remote::quote_path(server.dir.trim().trim_end_matches('/'));
    format!(
        "d={d}; f=\"$d/settings.json\"; mkdir -p \"$d\" && \
         {{ [ ! -f \"$f\" ] || [ -e \"$f.bak\" ] || cp -p \"$f\" \"$f.bak\"; }} && \
         if [ -L \"$f\" ]; then cat > \"$f\"; else cat > \"$f.tmp\" && mv \"$f.tmp\" \"$f\"; fi"
    )
}

/// Read what [`read_script`] printed.
pub fn parse_read(stdout: &str) -> Option<Option<String>> {
    let (head, rest) = stdout.split_once('\n').unwrap_or((stdout, ""));
    match head.trim_end() {
        "@@file" => Some(Some(rest.to_owned())),
        "@@absent" => Some(None),
        _ => {
            // A line printed before ours (a login banner): skip to the marker.
            let i = stdout.find("\n@@")?;
            parse_read(&stdout[i + 1..])
        }
    }
}

/// The server's settings.json (`None`: there is none).
pub fn read_settings(
    server: &RemoteServer,
    ctx: &SshContext,
    runner: &dyn Runner,
) -> Result<Option<String>, HookError> {
    let out = remote::exec(
        server,
        ctx,
        runner,
        &remote::sh_command(&read_script(server), false),
        None,
        remote::SHORT_TIMEOUT,
    )
    .map_err(|e| HookError::Remote(e.message(&server.name)))?;
    let text = out.text();
    match parse_read(&text) {
        Some(t) if out.code == Some(0) => Ok(t),
        _ => Err(HookError::Remote(format!(
            "Couldn't read {}:{}: {}",
            server.name,
            settings_path(server),
            String::from_utf8_lossy(&out.stderr).trim()
        ))),
    }
}

fn plan(server: &RemoteServer, ctx: &SshContext, runner: &dyn Runner, op: HookOp) -> Result<RemotePlan, HookError> {
    let before = read_settings(server, ctx, runner)?;
    let after = op.run(before.as_deref())?;
    Ok(RemotePlan { server: server.clone(), before, after, op })
}

/// Plan installing (or updating) the hooks on `server`.
pub fn plan_install(server: &RemoteServer, ctx: &SshContext, runner: &dyn Runner) -> Result<RemotePlan, HookError> {
    plan(server, ctx, runner, HookOp::InstallRemote)
}

/// Plan removing the hooks from `server`.
pub fn plan_uninstall(server: &RemoteServer, ctx: &SshContext, runner: &dyn Runner) -> Result<RemotePlan, HookError> {
    plan(server, ctx, runner, HookOp::Remove)
}

/// How `server`'s hooks stand. Unreachable reads as
/// [`HookStatus::Unreadable`] with the reason.
pub fn status(server: &RemoteServer, ctx: &SshContext, runner: &dyn Runner) -> HookStatus {
    match read_settings(server, ctx, runner) {
        Ok(t) => install::status_form(t.as_deref(), &Form::Remote),
        Err(e) => HookStatus::Unreadable(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clawdbuddy_core::remote::Output;
    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::io;
    use std::path::PathBuf;
    use std::time::Duration;

    /// Stands in for `ssh`: runs each remote command with a local `sh`
    /// against `home`, so the scripts themselves are what's tested.
    struct LocalSh {
        home: PathBuf,
        commands: RefCell<Vec<String>>,
    }

    impl Runner for LocalSh {
        fn run(&self, program: &str, args: &[OsString], stdin: Option<&[u8]>, _: Duration) -> io::Result<Output> {
            assert_eq!(program, "ssh");
            let cmd = args.last().unwrap().to_string_lossy().into_owned();
            self.commands.borrow_mut().push(cmd.clone());
            use std::io::Write as _;
            let mut child = std::process::Command::new("sh")
                .arg("-c")
                .arg(&cmd)
                .env("HOME", &self.home)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()?;
            let mut pipe = child.stdin.take().unwrap();
            if let Some(data) = stdin {
                pipe.write_all(data)?;
            }
            drop(pipe);
            let out = child.wait_with_output()?;
            Ok(Output { code: out.status.code(), stdout: out.stdout, stderr: out.stderr, timed_out: false })
        }
    }

    fn server() -> RemoteServer {
        RemoteServer::new("work", "10.0.0.5", "me")
    }

    #[test]
    fn read_output() {
        assert_eq!(parse_read("@@absent\n"), Some(None));
        assert_eq!(parse_read("@@file\n{\"a\":1}\n"), Some(Some("{\"a\":1}\n".into())));
        assert_eq!(parse_read("Welcome!\n@@file\n{}"), Some(Some("{}".into())));
        assert_eq!(parse_read("nothing"), None);
    }

    // Install, check, change on the server, uninstall: each step through
    // the scripts a server runs, against a scratch home.
    #[cfg(unix)]
    #[test]
    fn install_status_uninstall_over_ssh() {
        let home = std::env::temp_dir().join(format!("cb-remote-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        let settings = home.join(".claude/settings.json");
        std::fs::write(
            &settings,
            "{\"model\": \"opus\", \"statusLine\": {\"type\": \"command\", \"command\": \"mine\"}}\n",
        )
        .unwrap();
        let sh = LocalSh { home: home.clone(), commands: RefCell::new(Vec::new()) };
        let ctx = SshContext { state_dir: home.join("state"), home: home.clone(), share: false };
        let s = server();

        assert_eq!(status(&s, &ctx, &sh), HookStatus::Missing);
        let plan = plan_install(&s, &ctx, &sh).unwrap();
        assert!(plan.changes());
        assert_eq!(plan.label(), "work:~/.claude/settings.json");
        // Edited on the server after the preview: the edit survives.
        std::fs::write(
            &settings,
            "{\"model\": \"sonnet\", \"statusLine\": {\"type\": \"command\", \"command\": \"mine\"}}\n",
        )
        .unwrap();
        plan.apply(&ctx, &sh).unwrap();
        let text = std::fs::read_to_string(&settings).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["model"], "sonnet");
        assert_eq!(v["statusLine"]["command"], "mine", "a foreign status line is left alone");
        let cmd = v["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(cmd, remote::hook_command("clear event"));
        assert!(home.join(".claude/settings.json.bak").exists(), "the first file is kept");
        assert_eq!(status(&s, &ctx, &sh), HookStatus::Installed);
        assert!(!plan_install(&s, &ctx, &sh).unwrap().changes(), "nothing left to do");

        let off = plan_uninstall(&s, &ctx, &sh).unwrap();
        off.apply(&ctx, &sh).unwrap();
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert!(v.get("hooks").is_none());
        assert_eq!(v["statusLine"]["command"], "mine");
        assert_eq!(status(&s, &ctx, &sh), HookStatus::Missing);
        // Every command went through `sh -c`, the folder quoted for the server.
        assert!(sh.commands.borrow().iter().all(|c| c.starts_with("sh -c ") && c.contains("$HOME")));
        let _ = std::fs::remove_dir_all(&home);
    }

    // No settings.json and no folder: the install makes both; the status
    // line is taken, as it is free.
    #[cfg(unix)]
    #[test]
    fn a_fresh_server() {
        let home = std::env::temp_dir().join(format!("cb-remote-hooks-fresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let sh = LocalSh { home: home.clone(), commands: RefCell::new(Vec::new()) };
        let ctx = SshContext { state_dir: home.join("state"), home: home.clone(), share: false };
        let mut s = server();
        s.dir = "~/My Claude".into();
        let plan = plan_install(&s, &ctx, &sh).unwrap();
        assert_eq!(plan.before, None);
        plan.apply(&ctx, &sh).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(home.join("My Claude/settings.json")).unwrap()).unwrap();
        assert_eq!(v["statusLine"]["command"], remote::hook_command("statusline"));
        assert!(!home.join("My Claude/settings.json.bak").exists(), "nothing to keep");
        assert_eq!(status(&s, &ctx, &sh), HookStatus::Installed);
        let _ = std::fs::remove_dir_all(&home);
    }

    // A local binary's hooks on the server read as stale, and the install
    // replaces them; the remote form in a local file is stale there too.
    #[test]
    fn the_other_form_is_stale() {
        let local = install::merge(None, std::path::Path::new("/opt/clawdbuddy")).unwrap();
        assert_eq!(install::status_form(Some(&local), &Form::Remote), HookStatus::Stale("/opt/clawdbuddy".into()));
        let fixed = install::merge_form(Some(&local), &Form::Remote).unwrap();
        assert_eq!(install::status_form(Some(&fixed), &Form::Remote), HookStatus::Installed);
        assert!(!fixed.contains("/opt/clawdbuddy"));
        assert_eq!(
            install::status(Some(&fixed), std::path::Path::new("/opt/clawdbuddy")),
            HookStatus::Stale(install::MARKER.into())
        );
        assert_eq!(install::owner(&remote::hook_command("tool")), install::Owner::Remote { args: "tool".into() });
        let removed = install::remove(Some(&fixed)).unwrap();
        assert_eq!(removed.trim(), "{}");
    }

    #[test]
    fn unreachable_reads_plainly() {
        struct Down;
        impl Runner for Down {
            fn run(&self, _: &str, _: &[OsString], _: Option<&[u8]>, _: Duration) -> io::Result<Output> {
                Ok(Output { code: Some(255), stderr: b"Connection refused".to_vec(), ..Default::default() })
            }
        }
        let ctx = SshContext { state_dir: "/s".into(), home: "/h".into(), share: false };
        match status(&server(), &ctx, &Down) {
            HookStatus::Unreadable(m) => assert!(m.starts_with("Can't reach work: the connection was refused"), "{m}"),
            s => panic!("{s:?}"),
        }
        // A remote key never reaches the local installer.
        assert!(install::plan_install(&server().account(), std::path::Path::new("/x")).is_err());
        assert!(matches!(
            install::dir_status(&server().account(), std::path::Path::new("/x")),
            HookStatus::Unreadable(_)
        ));
    }
}
