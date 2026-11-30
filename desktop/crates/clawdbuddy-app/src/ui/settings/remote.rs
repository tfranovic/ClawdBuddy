//! Remote servers on the Accounts and Hooks pages: the add form (test the
//! connection, trust the host key, add), each server's row, and its hooks
//! (status, the diff preview, install, removal).
//!
//! Everything that talks to a server blocks on `ssh`, so it runs through
//! [`run_blocking`] and lands in [`RemoteState`]. Hook statuses are fetched
//! when the page comes up, after an action, on "Check again", and for a
//! server first seen in a re-read config; never in [`SettingsView::reload`].

use std::collections::HashMap;
use std::sync::Arc;

use clawdbuddy_core::remote::{self, HostKeys, Mark, RemoteServer, Runner, SshContext, TestReport};
use gpui::{App, Subscription, Window};

use super::*;
use crate::hooks::remote::{self as remote_hooks, RemotePlan};
use crate::ui::text_input::{digit_char, name_char, word_char, TextInput, TextInputEvent};
use crate::ui::widgets::mono;

/// The SSH runner the pages use: the system's, or a stand-in (tests, demo).
pub type SharedRunner = Arc<dyn Runner + Send + Sync>;

/// The form's fields, in Tab order.
const NAME: usize = 0;
const HOST: usize = 1;
const PORT: usize = 2;
const USER: usize = 3;
const KEY: usize = 4;
const DIR: usize = 5;
const FIELDS: usize = 6;

/// Where the form's connection test stands (one per open form, so its size
/// doesn't matter).
#[allow(clippy::large_enum_variant)]
enum FormTest {
    /// Not run yet.
    None,
    /// Connecting (and reading the host key if it is unknown).
    Testing,
    /// The host key, to show before trusting it.
    HostKey { keys: HostKeys },
    /// Saving it, then testing again.
    Trusting,
    /// What the test found, for these field values.
    Report { server: RemoteServer, report: TestReport },
    /// The test couldn't run (the scan or the trust failed).
    Failed(String),
}

/// The open "Add remote server" form.
pub(super) struct RemoteForm {
    fields: [Entity<TextInput>; FIELDS],
    test: FormTest,
    /// Bumped per test, so an older answer leaves a newer one alone.
    seq: u32,
    /// Why the fields can't be used, from the last Test or Add.
    error: Option<String>,
    _subs: Vec<Subscription>,
}

/// A listed server's connection test, from its row's Test button.
#[allow(clippy::large_enum_variant)]
pub(super) enum RowTest {
    /// Running (and reading the host key if it is unknown).
    Testing,
    /// The host key, to show before trusting it.
    HostKey(HostKeys),
    /// What the test found.
    Report(TestReport),
    /// The test couldn't run (the scan or the trust failed).
    Failed(String),
}

/// A server's hooks as last checked (`status: None`: being checked).
pub(super) struct HookCheck {
    server: RemoteServer,
    status: Option<HookStatus>,
}

/// The remote parts of the settings view.
#[derive(Default)]
pub(super) struct RemoteState {
    pub(super) form: Option<RemoteForm>,
    /// By server name.
    pub(super) hooks: HashMap<String, HookCheck>,
    /// A server's hook change waiting for review.
    pub(super) preview: Option<(HookAction, RemotePlan)>,
    /// The server a plan, apply or removal is running for.
    busy: Option<String>,
    /// The server whose Remove asks what to do.
    removing: Option<String>,
    /// The last action's outcome.
    msg: Option<(Tone, String)>,
    /// Listed servers' connection tests, by name.
    pub(super) tests: HashMap<String, RowTest>,
}

/// Stands in for `ssh` in tests: every command fails as if `ssh` weren't
/// installed, so nothing reaches a real host.
#[cfg(test)]
pub(super) struct NoSsh;

#[cfg(test)]
impl Runner for NoSsh {
    fn run(
        &self,
        program: &str,
        _: &[std::ffi::OsString],
        _: Option<&[u8]>,
        _: Duration,
    ) -> std::io::Result<remote::Output> {
        Err(std::io::Error::new(std::io::ErrorKind::NotFound, format!("{program} isn't run in tests")))
    }
}

impl SettingsView {
    fn ssh(&self) -> (SshContext, SharedRunner) {
        (SshContext::new(&self.paths), self.runner.clone())
    }

    // ------------------------------------------------------------ hooks

    /// Check `name`'s hooks (all servers: `None`) off the UI thread.
    pub(super) fn check_remote_hooks(&mut self, name: Option<&str>, cx: &mut Context<Self>) {
        let servers: Vec<RemoteServer> =
            self.settings.remotes.iter().filter(|s| name.is_none_or(|n| s.name == n)).cloned().collect();
        for server in servers {
            self.remote.hooks.insert(server.name.clone(), HookCheck { server: server.clone(), status: None });
            let (ctx, runner) = self.ssh();
            let asked = server.clone();
            run_blocking(
                cx,
                move || remote_hooks::status(&asked, &ctx, &*runner),
                move |v, status, _| {
                    // Only if the server is still configured as it was asked.
                    if let Some(c) = v.remote.hooks.get_mut(&server.name).filter(|c| c.server == server) {
                        c.status = Some(status);
                    }
                },
            );
        }
    }

    /// After a config re-read: forget removed servers, check new or changed
    /// ones. Known ones aren't asked again.
    pub(super) fn sync_remote_hooks(&mut self, cx: &mut Context<Self>) {
        let remotes = self.settings.remotes.clone();
        self.remote.hooks.retain(|n, _| remotes.iter().any(|s| s.name == *n));
        for s in &remotes {
            if self.remote.hooks.get(&s.name).is_none_or(|c| c.server != *s) {
                self.check_remote_hooks(Some(&s.name), cx);
            }
        }
    }

    fn remote_hook_status(&self, name: &str) -> Option<&HookStatus> {
        self.remote.hooks.get(name).and_then(|c| c.status.as_ref())
    }

    pub(super) fn remote_busy(&self) -> bool {
        self.remote.busy.is_some() || self.remote.preview.is_some() || self.preview.is_some()
    }

    /// Open the review of installing `name`'s hooks (what its row's button
    /// does).
    pub fn review_remote_hooks(&mut self, name: &str, cx: &mut Context<Self>) {
        self.plan_remote(HookAction::Install, name, cx);
    }

    /// Plan installing or removing `name`'s hooks, for the diff view.
    fn plan_remote(&mut self, action: HookAction, name: &str, cx: &mut Context<Self>) {
        let Some(server) = self.settings.remotes.iter().find(|s| s.name == name).cloned() else { return };
        self.remote.msg = None;
        self.remote.busy = Some(server.name.clone());
        let (ctx, runner) = self.ssh();
        run_blocking(
            cx,
            move || match action {
                HookAction::Install => remote_hooks::plan_install(&server, &ctx, &*runner),
                HookAction::Remove => remote_hooks::plan_uninstall(&server, &ctx, &*runner),
            },
            move |v, plan, cx| {
                v.remote.busy = None;
                match plan {
                    Ok(p) if p.changes() => v.remote.preview = Some((action, p)),
                    Ok(p) => {
                        v.remote.msg = Some((Tone::Ok, format!("No changes needed on {}.", p.server.name)));
                        v.check_remote_hooks(Some(&p.server.name), cx);
                    }
                    Err(e) => v.remote.msg = Some((Tone::Bad, e.to_string())),
                }
            },
        );
    }

    /// Write the reviewed change to the server.
    fn apply_remote(&mut self, cx: &mut Context<Self>) {
        let Some((action, plan)) = self.remote.preview.take() else { return };
        let name = plan.server.name.clone();
        self.remote.busy = Some(name.clone());
        let (ctx, runner) = self.ssh();
        run_blocking(
            cx,
            move || plan.apply(&ctx, &*runner),
            move |v, r, cx| {
                v.remote.busy = None;
                v.remote.msg = Some(match (r, action) {
                    (Ok(()), HookAction::Install) => (
                        Tone::Ok,
                        format!(
                            "Hooks installed on {name}. Its original settings are kept in settings.json.bak there."
                        ),
                    ),
                    (Ok(()), HookAction::Remove) => (
                        Tone::Ok,
                        format!(
                            "Hooks removed from {name}. Its original settings are kept in settings.json.bak there."
                        ),
                    ),
                    (Err(e), _) => (Tone::Bad, e.to_string()),
                });
                v.check_remote_hooks(Some(&name), cx);
            },
        );
    }

    /// Stop monitoring `name`; with `uninstall`, take its hooks off the
    /// server first (it stays listed if that fails).
    fn remove_remote(&mut self, name: &str, uninstall: bool, cx: &mut Context<Self>) {
        self.remote.removing = None;
        self.remote.msg = None;
        let forget = |v: &mut Self, name: &str| {
            let name = name.to_owned();
            v.save(|s, _| s.remotes.retain(|r| r.name != name));
            v.remote.hooks.remove(&name);
            v.remote.tests.remove(&name);
        };
        if !uninstall {
            forget(self, name);
            return;
        }
        let Some(server) = self.settings.remotes.iter().find(|s| s.name == name).cloned() else { return };
        self.remote.busy = Some(server.name.clone());
        let (ctx, runner) = self.ssh();
        run_blocking(
            cx,
            move || {
                let plan = remote_hooks::plan_uninstall(&server, &ctx, &*runner)?;
                if plan.changes() {
                    plan.apply(&ctx, &*runner)?;
                }
                Ok::<_, crate::hooks::install::HookError>(server.name)
            },
            move |v, r, _| {
                v.remote.busy = None;
                match r {
                    Ok(name) => {
                        forget(v, &name);
                        v.remote.msg =
                            Some((Tone::Ok, format!("{name} removed, and its hooks removed from the server.")));
                    }
                    Err(e) => {
                        v.remote.msg = Some((
                            Tone::Bad,
                            format!(
                                "Couldn't remove the hooks from the server. {e} It is still listed; Remove it alone to \
                                 stop monitoring it."
                            ),
                        ))
                    }
                }
            },
        );
    }

    // ------------------------------------------------------------- form

    /// Open the "Add remote server" form, its fields filled from `prefill`
    /// (the demo), focus on the first empty one.
    pub fn open_remote_form(&mut self, prefill: Option<&RemoteServer>, window: &mut Window, cx: &mut Context<Self>) {
        let home = self.paths.home.clone();
        let fields = [
            cx.new(|cx| TextInput::new("remote-name", "work", cx).max_len(remote::NAME_MAX).filter(name_char)),
            cx.new(|cx| TextInput::new("remote-host", "server.example.com", cx).filter(word_char)),
            cx.new(|cx| TextInput::new("remote-port", "22", cx).max_len(5).filter(digit_char)),
            cx.new(|cx| TextInput::new("remote-user", "you", cx).filter(word_char)),
            cx.new(|cx| TextInput::new("remote-key", "Your SSH agent and ~/.ssh/config", cx).mono()),
            cx.new(|cx| TextInput::new("remote-dir", "~/.claude", cx)),
        ];
        if let Some(s) = prefill {
            let key = s.key.as_ref().map(|k| tilde(&k.display().to_string(), &home)).unwrap_or_default();
            let port = if s.port == remote::DEFAULT_PORT { String::new() } else { s.port.to_string() };
            let dir = if s.dir == remote::DEFAULT_DIR { "" } else { s.dir.as_str() };
            for (f, v) in fields.iter().zip([s.name.as_str(), &s.host, &port, &s.user, &key, dir]) {
                f.update(cx, |f, cx| f.set_value(v, cx));
            }
        }
        let subs = fields
            .iter()
            .enumerate()
            .map(|(i, f)| cx.subscribe_in(f, window, move |v, _, e: &TextInputEvent, w, cx| v.form_event(i, *e, w, cx)))
            .collect();
        let first = fields.iter().position(|f| f.read(cx).value().is_empty()).unwrap_or(NAME);
        fields[first].read(cx).focus(window);
        self.remote.form = Some(RemoteForm { fields, test: FormTest::None, seq: 0, error: None, _subs: subs });
        cx.notify();
    }

    fn form_event(&mut self, i: usize, e: TextInputEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &self.remote.form else { return };
        match e {
            TextInputEvent::Changed => {}
            TextInputEvent::Next => form.fields[(i + 1) % FIELDS].read(cx).focus(window),
            TextInputEvent::Prev => form.fields[(i + FIELDS - 1) % FIELDS].read(cx).focus(window),
            TextInputEvent::Submit if self.add_ready(cx).is_some() => self.add_remote(cx),
            TextInputEvent::Submit => self.test_remote(cx),
            TextInputEvent::Cancel => self.remote.form = None,
        }
        cx.notify();
    }

    /// The server the fields describe, or why they can't be used.
    fn form_server(&self, cx: &App) -> Result<RemoteServer, String> {
        let Some(form) = &self.remote.form else { return Err(String::new()) };
        let v = |i: usize| form.fields[i].read(cx).value().trim().to_owned();
        let mut s = RemoteServer::new(&v(NAME), &v(HOST), &v(USER));
        let port = v(PORT);
        // Too big a number reads as 0, which validate refuses.
        s.port = if port.is_empty() { remote::DEFAULT_PORT } else { port.parse().unwrap_or(0) };
        let key = v(KEY);
        s.key = (!key.is_empty()).then(|| self.paths.expand_tilde(&key));
        let dir = v(DIR);
        if !dir.is_empty() {
            s.dir = dir;
        }
        s.validate()?;
        if self.settings.remotes.iter().any(|r| r.name == s.name) {
            return Err(format!("A server named {} is already listed. Pick another name.", s.name));
        }
        Ok(s)
    }

    /// The server to add: the fields passed a test as they are now.
    pub(super) fn add_ready(&self, cx: &App) -> Option<RemoteServer> {
        let form = self.remote.form.as_ref()?;
        let FormTest::Report { server, report } = &form.test else { return None };
        let now = self.form_server(cx).ok()?;
        (report.passed() && now == *server).then_some(now)
    }

    /// Test the connection the fields describe (the form's Test button).
    pub fn test_remote(&mut self, cx: &mut Context<Self>) {
        let server = self.form_server(cx);
        let Some(form) = &mut self.remote.form else { return };
        let server = match server {
            Ok(s) => s,
            Err(e) => {
                form.error = Some(e);
                return;
            }
        };
        form.error = None;
        form.seq += 1;
        form.test = FormTest::Testing;
        let seq = form.seq;
        let (ctx, runner) = self.ssh();
        run_blocking(
            cx,
            move || {
                let report = remote::test_connection(&server, &ctx, &*runner);
                // An unknown host key: read it now, to show before trusting.
                let keys = report.host_key_unknown().then(|| remote::scan_host_key(&server, &*runner));
                (server, report, keys)
            },
            move |v, (server, report, keys), _| {
                let Some(form) = v.remote.form.as_mut().filter(|f| f.seq == seq) else { return };
                form.test = match keys {
                    Some(Ok(keys)) => FormTest::HostKey { keys },
                    Some(Err(e)) => FormTest::Failed(e.message(&server.name)),
                    None => FormTest::Report { server, report },
                };
            },
        );
    }

    /// Trust the host key shown, then test again.
    fn trust_remote(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &mut self.remote.form else { return };
        let FormTest::HostKey { keys } = std::mem::replace(&mut form.test, FormTest::Trusting) else { return };
        form.seq += 1;
        let seq = form.seq;
        let ctx = SshContext::new(&self.paths);
        run_blocking(
            cx,
            move || remote::trust_host_key(&ctx, &keys),
            move |v, r, cx| {
                if v.remote.form.as_ref().is_none_or(|f| f.seq != seq) {
                    return;
                }
                match r {
                    Ok(()) => v.test_remote(cx),
                    Err(e) => {
                        if let Some(form) = &mut v.remote.form {
                            form.test =
                                FormTest::Failed(format!("Couldn't save the host key. {}", errors::io_message(&e)));
                        }
                    }
                }
            },
        );
    }

    /// Save the tested server and close the form.
    fn add_remote(&mut self, cx: &mut Context<Self>) {
        let Some(mut server) = self.add_ready(cx) else { return };
        server.tested = true;
        let name = server.name.clone();
        self.save(|s, _| s.remotes.push(server));
        if self.settings.remotes.iter().any(|s| s.name == name) {
            self.remote.form = None;
            self.remote.msg =
                Some((Tone::Ok, format!("{name} added. Install its hooks so Clawd sees its sessions and alerts.")));
            self.check_remote_hooks(Some(&name), cx);
        }
    }

    /// Test a listed server (its row's Test button), off the UI thread. A
    /// pass marks it tested in the config.
    pub(super) fn test_listed(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(server) = self.settings.remotes.iter().find(|s| s.name == name).cloned() else { return };
        self.remote.tests.insert(server.name.clone(), RowTest::Testing);
        let (ctx, runner) = self.ssh();
        run_blocking(
            cx,
            move || {
                let report = remote::test_connection(&server, &ctx, &*runner);
                let keys = report.host_key_unknown().then(|| remote::scan_host_key(&server, &*runner));
                (server, report, keys)
            },
            move |v, (server, report, keys), _| {
                let test = match keys {
                    Some(Ok(keys)) => RowTest::HostKey(keys),
                    Some(Err(e)) => RowTest::Failed(e.message(&server.name)),
                    None => {
                        if report.passed() && !server.tested {
                            let name = server.name.clone();
                            v.save(|s, _| {
                                if let Some(r) = s.remotes.iter_mut().find(|r| r.name == name) {
                                    r.tested = true;
                                }
                            });
                        }
                        RowTest::Report(report)
                    }
                };
                v.remote.tests.insert(server.name, test);
            },
        );
    }

    /// Trust the host key a row's test showed, then test again.
    fn trust_listed(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(RowTest::HostKey(keys)) = self.remote.tests.remove(name) else { return };
        self.remote.tests.insert(name.to_owned(), RowTest::Testing);
        let ctx = SshContext::new(&self.paths);
        let name = name.to_owned();
        run_blocking(
            cx,
            move || remote::trust_host_key(&ctx, &keys),
            move |v, r, cx| match r {
                Ok(()) => v.test_listed(&name, cx),
                Err(e) => {
                    v.remote.tests.insert(
                        name,
                        RowTest::Failed(format!("Couldn't save the host key. {}", errors::io_message(&e))),
                    );
                }
            },
        );
    }

    fn choose_key(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose the SSH key file".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = this.update(cx, |v, cx| {
                    let (Some(p), Some(form)) = (paths.into_iter().next(), &v.remote.form) else { return };
                    let text = tilde(&p.display().to_string(), &v.paths.home);
                    form.fields[KEY].update(cx, |f, cx| f.set_value(&text, cx));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // ----------------------------------------------------------- render

    /// The form card.
    pub(super) fn remote_form_card(&self, t: &Theme, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let form = self.remote.form.as_ref()?;
        let label = |text: &'static str| div().text_size(px(12.5)).text_color(t.dim).child(text);
        let cell = |text: &'static str, f: &Entity<TextInput>| {
            div().flex().flex_col().flex_1().min_w_0().gap(px(4.)).child(label(text)).child(f.clone())
        };
        let me = cx.entity().downgrade();
        let key_row = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(div().flex_1().min_w_0().child(form.fields[KEY].clone()))
            .child(button(t, "remote-key-choose", "Choose…", ButtonKind::Small, true, move |_, _, cx| {
                let _ = me.update(cx, |v, cx| v.choose_key(cx));
            }));
        let mut card = card(t)
            .gap(px(12.))
            .border_1()
            .border_color(t.line)
            .child(subheading(t, "Add a remote server"))
            .child(caption(
                t,
                "ClawdBuddy signs in with this computer's ssh, using your SSH keys or agent (no passwords), and \
                 reads the Claude Code account on the server.",
            ))
            .child(
                div().flex().gap(px(12.)).child(cell("Name on the board", &form.fields[NAME])).child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .gap(px(4.))
                        .child(label("Host or IP"))
                        .child(form.fields[HOST].clone()),
                ),
            )
            .child(
                div()
                    .flex()
                    .gap(px(12.))
                    .child(cell("Port", &form.fields[PORT]))
                    .child(cell("User", &form.fields[USER])),
            )
            .child(div().flex().flex_col().gap(px(4.)).child(label("Key file (optional)")).child(key_row))
            .child(cell("Claude Code folder on the server", &form.fields[DIR]));

        // What the test found.
        let stale =
            matches!(&form.test, FormTest::Report { server, .. } if self.form_server(cx).ok().as_ref() != Some(server));
        match &form.test {
            FormTest::None => {}
            FormTest::Testing => card = card.child(caption(t, "Connecting…")),
            FormTest::Trusting => card = card.child(caption(t, "Trusting the server, then testing again…")),
            FormTest::Failed(m) => card = card.child(notice(t, Tone::Bad, m.clone())),
            FormTest::HostKey { keys } => {
                let me = cx.entity().downgrade();
                let mut prints = div().flex().flex_col().gap(px(2.));
                for f in &keys.fingerprints {
                    prints = prints.child(mono(t, f.clone()));
                }
                card = card.child(
                    notice(
                        t,
                        Tone::Warn,
                        "This computer doesn't know the server's host key yet. Check that its fingerprint matches \
                         the server's own (ssh-keygen -lf on its /etc/ssh/ssh_host_*_key.pub) before you trust it.",
                    )
                    .child(prints)
                    .child(div().flex().child(button(
                        t,
                        "remote-trust",
                        "Trust this server",
                        ButtonKind::Normal,
                        true,
                        move |_, _, cx| {
                            let _ = me.update(cx, |v, cx| v.trust_remote(cx));
                        },
                    ))),
                );
            }
            FormTest::Report { report, .. } => {
                card = card.child(report_lines(t, report));
                if stale {
                    card = card.child(caption(t, "The fields changed since this test. Test again to add the server."));
                } else if !report.passed() {
                    card = card.child(caption(t, "Fix what's marked, then test again."));
                }
            }
        }
        if let Some(e) = &form.error {
            card = card.child(div().text_size(px(13.)).text_color(t.bad).child(e.clone()));
        }
        let ready = self.add_ready(cx).is_some();
        let working = matches!(form.test, FormTest::Testing | FormTest::Trusting);
        let (me1, me2, me3) = (cx.entity().downgrade(), cx.entity().downgrade(), cx.entity().downgrade());
        card = card.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .pt(px(4.))
                .child(button(t, "remote-test", "Test connection", ButtonKind::Normal, !working, move |_, _, cx| {
                    let _ = me1.update(cx, |v, cx| {
                        v.test_remote(cx);
                        cx.notify();
                    });
                }))
                .child(button(t, "remote-add", "Add", ButtonKind::Primary, ready, move |_, _, cx| {
                    let _ = me2.update(cx, |v, cx| {
                        v.add_remote(cx);
                        cx.notify();
                    });
                }))
                .child(button(t, "remote-cancel", "Cancel", ButtonKind::Normal, true, move |_, _, cx| {
                    let _ = me3.update(cx, |v, cx| {
                        v.remote.form = None;
                        cx.notify();
                    });
                })),
        );
        Some(card)
    }

    /// The Accounts page's rows for the servers, after the folders (`start`:
    /// how many rows come before).
    pub(super) fn remote_account_rows(
        &self,
        t: &Theme,
        mut list: gpui::Div,
        start: usize,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let active = self.snap.as_ref().and_then(|s| s.account.clone());
        let busy = self.remote_busy();
        for (i, s) in self.settings.remotes.iter().enumerate() {
            let key = s.account().display().to_string();
            let link = self.snap.as_ref().and_then(|snap| snap.remotes.iter().find(|l| l.name == s.name));
            let err = self.snap.as_ref().and_then(|snap| snap.errors.iter().find(|e| e.dir == key));
            let mut notes: Vec<String> = Vec::new();
            let mut chips: Vec<(&str, Tone)> = Vec::new();
            match (self.snap.is_some(), link) {
                (false, _) => notes.push("Start ClawdBuddy to check usage.".into()),
                (true, Some(l)) if l.connected => chips.push(("Connected", Tone::Ok)),
                (true, Some(l)) if l.last_error.is_some() => {
                    chips.push(("Can't reach", Tone::Bad));
                    notes.extend(l.last_error.clone());
                }
                (true, _) => chips.push(("Connecting", Tone::Plain)),
            }
            if let Some(e) = err {
                if !notes.contains(&e.message) {
                    notes.push(e.message.clone());
                }
                if chips.first().is_some_and(|c| c.1 == Tone::Ok) {
                    chips[0] = if e.retrying { ("Retrying", Tone::Warn) } else { ("Needs attention", Tone::Bad) };
                }
            }
            if active.as_deref() == Some(key.as_str()) {
                chips.push(("On device", Tone::Ok));
            }
            if !s.tested {
                chips.push(("Not tested", Tone::Warn));
            }
            let hooks = self.remote_hook_status(&s.name);
            let hook_note = match hooks {
                None => "Checking hooks…".to_owned(),
                Some(HookStatus::Installed) => "Hooks installed".into(),
                Some(HookStatus::Missing) => "Hooks not installed".into(),
                Some(HookStatus::Unreadable(_)) => "Hooks: couldn't check".into(),
                Some(_) => "Hooks out of date".into(),
            };
            let hook_action = hooks.filter(|h| h.needs_install()).map(|h| match h {
                HookStatus::Missing => "Install hooks",
                _ => "Update hooks",
            });
            let row_i = start + i;
            let name = s.name.clone();
            let me = cx.entity().downgrade();
            let mut row = div().flex().items_center().gap(px(12.)).child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(px(3.))
                    // The name with its chips, so the row's right side
                    // holds only the buttons (the window can be narrow).
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .child(tag(t, "Server"))
                            .child(div().font_family(FONT_MONO).text_size(px(13.)).child(s.name.clone()))
                            .children(chips.into_iter().map(|(c, tone)| pill(t, c, tone))),
                    )
                    .child(
                        div().truncate().font_family(FONT_MONO).text_size(px(12.5)).text_color(t.dim).child(format!(
                            "{}  {}",
                            s.destination(),
                            s.dir.trim()
                        )),
                    )
                    .child(div().text_size(px(12.5)).text_color(t.mute).child(hook_note))
                    .children(notes.into_iter().map(|n| div().text_size(px(12.5)).text_color(t.mute).child(n))),
            );
            if let Some(label) = hook_action {
                let name = name.clone();
                row = row.child(button(
                    t,
                    SharedString::from(format!("remote-hooks-{row_i}")),
                    label,
                    ButtonKind::Small,
                    !busy,
                    move |_, _, cx| {
                        let _ = me.update(cx, |v, cx| {
                            v.plan_remote(HookAction::Install, &name, cx);
                            cx.notify();
                        });
                    },
                ));
            }
            let testing = matches!(self.remote.tests.get(&name), Some(RowTest::Testing));
            let me = cx.entity().downgrade();
            let tn = name.clone();
            row = row.child(button(
                t,
                SharedString::from(format!("remote-test-{row_i}")),
                if testing { "Testing…" } else { "Test" },
                ButtonKind::Small,
                !busy && !testing,
                move |_, _, cx| {
                    let _ = me.update(cx, |v, cx| {
                        v.test_listed(&tn, cx);
                        cx.notify();
                    });
                },
            ));
            let me = cx.entity().downgrade();
            let rm = name.clone();
            row = row.child(button(
                t,
                SharedString::from(format!("rm-{row_i}")),
                "Remove",
                ButtonKind::Small,
                !busy,
                move |_, _, cx| {
                    let rm = rm.clone();
                    let _ = me.update(cx, |v, cx| {
                        v.remote.removing = Some(rm);
                        cx.notify();
                    });
                },
            ));
            let mut cell = div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .px(px(14.))
                .py(px(12.))
                .when(row_i > 0, |r| r.border_t_1().border_color(t.line))
                .child(row);
            if let Some(test) = self.remote.tests.get(&name) {
                cell = cell.child(self.row_test_view(t, &name, test, cx));
            }
            if self.remote.removing.as_deref() == Some(name.as_str()) {
                // Hooks left on a server write files nobody reads: offer to
                // take them off, unless there are none.
                let offer = !matches!(hooks, Some(HookStatus::Missing));
                let (me1, me2, me3) = (cx.entity().downgrade(), cx.entity().downgrade(), cx.entity().downgrade());
                let (n1, n2) = (name.clone(), name.clone());
                cell = cell.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(12.))
                        .py(px(10.))
                        .rounded(px(R_S))
                        .bg(t.bg)
                        .child(div().flex_1().min_w_0().text_size(px(13.)).child(format!("Stop monitoring {name}?")))
                        .when(offer, |d| {
                            d.child(button(
                                t,
                                "remote-rm-hooks",
                                "Remove and uninstall hooks",
                                ButtonKind::Small,
                                true,
                                move |_, _, cx| {
                                    let n = n1.clone();
                                    let _ = me1.update(cx, |v, cx| {
                                        v.remove_remote(&n, true, cx);
                                        cx.notify();
                                    });
                                },
                            ))
                        })
                        .child(button(t, "remote-rm", "Remove", ButtonKind::Small, true, move |_, _, cx| {
                            let n = n2.clone();
                            let _ = me2.update(cx, |v, cx| {
                                v.remove_remote(&n, false, cx);
                                cx.notify();
                            });
                        }))
                        .child(button(t, "remote-rm-cancel", "Cancel", ButtonKind::Small, true, move |_, _, cx| {
                            let _ = me3.update(cx, |v, cx| {
                                v.remote.removing = None;
                                cx.notify();
                            });
                        })),
                );
            }
            list = list.child(cell);
        }
        list
    }

    /// The Hooks page's rows for the servers (`start`: rows before them).
    pub(super) fn remote_hook_rows(
        &self,
        t: &Theme,
        mut list: gpui::Div,
        start: usize,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let busy = self.remote_busy();
        for (i, s) in self.settings.remotes.iter().enumerate() {
            let status = self.remote_hook_status(&s.name);
            let (meta, chip, action) = match status {
                None => ("Checking over SSH…".to_owned(), ("Checking", Tone::Plain), None),
                Some(st) => hook_row_text(st, true, &self.paths.home),
            };
            let row_i = start + i;
            let mut r = div()
                .flex()
                .items_center()
                .gap(px(12.))
                .px(px(14.))
                .py(px(12.))
                .when(row_i > 0, |r| r.border_t_1().border_color(t.line))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .gap(px(3.))
                        .child(div().flex().items_center().gap(px(8.)).child(tag(t, "Server")).child(
                            div().min_w_0().font_family(FONT_MONO).text_size(px(13.)).truncate().child(format!(
                                "{}:{}",
                                s.name,
                                remote_hooks::settings_path(s)
                            )),
                        ))
                        .child(div().text_size(px(12.5)).text_color(t.mute).child(meta)),
                )
                .child(pill(t, chip.0, chip.1));
            if let Some((label, action)) = action {
                let me = cx.entity().downgrade();
                let name = s.name.clone();
                r = r.child(button(
                    t,
                    SharedString::from(format!("hook-{row_i}")),
                    label,
                    ButtonKind::Small,
                    !busy,
                    move |_, _, cx| {
                        let _ = me.update(cx, |v, cx| {
                            v.plan_remote(action, &name, cx);
                            cx.notify();
                        });
                    },
                ));
            }
            list = list.child(r);
        }
        list
    }

    /// Below the list: a running action, its outcome, the diff to review,
    /// and "Check again".
    pub(super) fn remote_hooks_footer(&self, t: &Theme, cx: &mut Context<Self>) -> Option<gpui::Div> {
        if self.settings.remotes.is_empty() && self.remote.preview.is_none() && self.remote.msg.is_none() {
            return None;
        }
        let mut d = div().flex().flex_col().gap(px(10.));
        if let Some(name) = &self.remote.busy {
            d = d.child(caption(t, format!("Working on {name} over SSH…")));
        }
        if let Some((tone, m)) = &self.remote.msg {
            d = d.child(notice(t, *tone, m.clone()));
        }
        if let Some((action, plan)) = &self.remote.preview {
            let (me1, me2) = (cx.entity().downgrade(), cx.entity().downgrade());
            let (title, apply) = match action {
                HookAction::Install => (format!("Review hooks for {}", plan.server.name), "Install hooks"),
                HookAction::Remove => (format!("Review hook removal from {}", plan.server.name), "Remove hooks"),
            };
            d = d
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .pt(px(6.))
                        .child(div().flex_1().child(subheading(t, title)))
                        .child(button(t, "apply-remote-hooks", apply, ButtonKind::Primary, true, move |_, _, cx| {
                            let _ = me1.update(cx, |v, cx| {
                                v.apply_remote(cx);
                                cx.notify();
                            });
                        }))
                        .child(button(
                            t,
                            "cancel-remote-hooks",
                            "Cancel",
                            ButtonKind::Normal,
                            true,
                            move |_, _, cx| {
                                let _ = me2.update(cx, |v, cx| {
                                    v.remote.preview = None;
                                    cx.notify();
                                });
                            },
                        )),
                )
                .child(caption(
                    t,
                    "Review before applying. The server's original settings are kept in settings.json.bak there. \
                     Its hooks write to ~/.clawdbuddy/inbox on the server, which ClawdBuddy reads over SSH.",
                ))
                .child(diff_view(t, plan.before.as_deref(), &plan.after, plan.label()));
        } else if !self.settings.remotes.is_empty() {
            let me = cx.entity().downgrade();
            let checking = self.remote.hooks.values().any(|c| c.status.is_none());
            d = d.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div().flex_1().child(caption(t, "Servers' hooks are checked over SSH when this page opens.")),
                    )
                    .child(button(
                        t,
                        "remote-recheck",
                        "Check again",
                        ButtonKind::Small,
                        !checking && !self.remote_busy(),
                        move |_, _, cx| {
                            let _ = me.update(cx, |v, cx| {
                                v.check_remote_hooks(None, cx);
                                cx.notify();
                            });
                        },
                    )),
            );
        }
        Some(d)
    }
}

impl SettingsView {
    /// A listed server's test, under its row.
    fn row_test_view(&self, t: &Theme, name: &str, test: &RowTest, cx: &mut Context<Self>) -> gpui::Div {
        let boxed = div().flex().flex_col().gap(px(8.)).px(px(12.)).py(px(10.)).rounded(px(R_S)).bg(t.bg);
        match test {
            RowTest::Testing => boxed.child(caption(t, "Testing the connection and reading usage…")),
            RowTest::Failed(e) => boxed.child(div().text_size(px(13.)).text_color(t.bad).child(e.clone())),
            RowTest::HostKey(keys) => {
                let me = cx.entity().downgrade();
                let n = name.to_owned();
                boxed
                    .child(caption(
                        t,
                        "ClawdBuddy hasn't seen this server's host key. Compare these fingerprints with the \
                         server's own (ssh-keygen -lf on its /etc/ssh/ssh_host_*_key.pub) before you trust it.",
                    ))
                    .children(keys.fingerprints.iter().map(|f| mono(t, f.clone())))
                    .child(div().flex().child(button(
                        t,
                        SharedString::from(format!("remote-row-trust-{name}")),
                        "Trust this server",
                        ButtonKind::Small,
                        true,
                        move |_, _, cx| {
                            let _ = me.update(cx, |v, cx| {
                                v.trust_listed(&n, cx);
                                cx.notify();
                            });
                        },
                    )))
            }
            RowTest::Report(report) => {
                let boxed = boxed.child(report_lines(t, report));
                if report.passed() {
                    boxed
                } else {
                    boxed.child(caption(t, "Fix what's marked, then test again."))
                }
            }
        }
    }
}

/// A test's lines: a check for good news, a dash for a catch that doesn't
/// stop the server being added, a cross for a problem.
fn report_lines(t: &Theme, report: &TestReport) -> gpui::Div {
    let mut lines = div().flex().flex_col().gap(px(4.));
    for l in report.lines() {
        let mark = match l.mark {
            Mark::Ok => icon("check", 14., t.ok),
            Mark::Warn => icon("minus", 14., t.warn),
            Mark::Bad => icon("x", 14., t.bad),
        };
        lines = lines.child(
            div()
                .flex()
                .items_start()
                .gap(px(8.))
                .child(div().mt(px(2.)).child(mark))
                .child(div().flex_1().min_w_0().text_size(px(13.)).text_color(t.text).child(l.text)),
        );
    }
    lines
}

/// A small outlined tag beside a row's name ("Codex", "Server").
pub(super) fn tag(t: &Theme, text: &'static str) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .px(px(7.))
        .rounded(px(R_S))
        .border_1()
        .border_color(t.line)
        .text_size(px(11.5))
        .text_color(t.mute)
        .child(text)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::io;

    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use remote::Output;

    use super::*;

    /// A server that answers like a Linux box with Claude Code signed in.
    /// Its host key is unknown until `<state>/known_hosts` holds it.
    struct FakeServer {
        state: PathBuf,
    }

    const HOST_KEY: &str = "lab.lan ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFake\n";

    impl Runner for FakeServer {
        fn run(&self, program: &str, args: &[OsString], _: Option<&[u8]>, _: Duration) -> io::Result<Output> {
            let ok = |s: &str| Ok(Output { code: Some(0), stdout: s.as_bytes().to_vec(), ..Default::default() });
            match program {
                "ssh-keyscan" => ok(HOST_KEY),
                "ssh-keygen" => ok("256 SHA256:abcdefFAKE lab.lan (ED25519)\n"),
                "ssh" => {
                    let cmd = args.last().unwrap().to_string_lossy();
                    let known = std::fs::read_to_string(self.state.join("known_hosts")).unwrap_or_default();
                    if !known.contains(HOST_KEY.trim()) {
                        return Ok(Output {
                            code: Some(255),
                            stderr: b"Host key verification failed.\n".to_vec(),
                            ..Default::default()
                        });
                    }
                    if cmd.contains("os=%s") {
                        ok("os=Linux\nclaude=/home/me/.local/bin/claude\nversion=2.1.0 (Claude Code)\ndir=1\n\
                            claudedir=1\ninbox=1\nsettings=1\n")
                    } else if cmd.contains("-p /usage") {
                        // No sign-in file: the test reads usage with claude /usage there.
                        ok(include_str!("../../../../clawdbuddy-core/tests/fixtures/pro.json"))
                    } else {
                        ok("@@absent\n")
                    }
                }
                p => panic!("{p} run"),
            }
        }
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        cx.run_until_parked();
        let b = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} isn't on screen"));
        cx.simulate_click(b.center(), Modifiers::none());
        cx.run_until_parked();
    }

    // Fill the form, meet the unknown host key, trust it, pass the test,
    // add: Add is only on for the tested values.
    // A server written into the config by hand shows as not tested; its
    // row's Test runs the same test as the form, and a pass is remembered.
    #[gpui::test]
    fn a_hand_added_server_is_tested_from_its_row(cx: &mut TestAppContext) {
        let paths = super::super::tests::home("remote-row-test");
        let mut cfg = std::fs::read_to_string(&paths.config_file).unwrap();
        cfg.push_str("remotes = lab\nremote_lab_host = lab.lan\nremote_lab_user = me\n");
        std::fs::write(&paths.config_file, cfg).unwrap();
        std::fs::write(paths.state_dir.join("known_hosts"), HOST_KEY).unwrap();
        let p = paths.clone();
        let fake: SharedRunner = Arc::new(FakeServer { state: paths.state_dir.clone() });
        let (view, cx) = cx.add_window_view(move |_, cx| SettingsView::with_runner(p, Page::Accounts, false, fake, cx));
        cx.simulate_resize(gpui::size(px(900.), px(1600.)));
        view.read_with(cx, |v, _| assert!(!v.settings.remotes[0].tested));
        click(cx, "remote-test-1");
        view.read_with(cx, |v, _| {
            let Some(RowTest::Report(r)) = v.remote.tests.get("lab") else { panic!("no report") };
            assert!(r.passed(), "{:?}", r.lines());
            assert_eq!(r.usage_source, Some(remote::UsageSource::ServerCli));
            assert!(v.settings.remotes[0].tested);
        });
        let cfg = std::fs::read_to_string(&paths.config_file).unwrap();
        assert!(cfg.contains("remote_lab_tested = 1"), "{cfg}");
        let _ = std::fs::remove_dir_all(&paths.home);
    }

    #[gpui::test]
    fn add_is_enabled_by_a_passing_test_of_these_values(cx: &mut TestAppContext) {
        let paths = super::super::tests::home("remote-form");
        let p = paths.clone();
        let fake: SharedRunner = Arc::new(FakeServer { state: paths.state_dir.clone() });
        let (view, cx) = cx.add_window_view(move |_, cx| SettingsView::with_runner(p, Page::Accounts, false, fake, cx));
        cx.simulate_resize(gpui::size(px(900.), px(1600.)));
        click(cx, "add-remote");
        cx.simulate_input("Lab");
        cx.simulate_keystrokes("tab");
        cx.simulate_input("lab.lan");
        cx.simulate_keystrokes("tab tab");
        cx.simulate_input("me");
        view.read_with(cx, |v, cx| {
            assert_eq!(v.form_server(cx).unwrap(), RemoteServer::new("lab", "lab.lan", "me"));
            assert!(v.add_ready(cx).is_none(), "not before a test");
        });
        // Enter tests (Add isn't ready yet): the host key is unknown.
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert!(matches!(v.remote.form.as_ref().unwrap().test, FormTest::HostKey { .. }));
        });
        click(cx, "remote-trust");
        view.read_with(cx, |v, cx| {
            assert!(std::fs::read_to_string(paths.state_dir.join("known_hosts")).unwrap().contains("ssh-ed25519"));
            assert_eq!(v.add_ready(cx), Some(RemoteServer::new("lab", "lab.lan", "me")));
        });
        // A changed field turns Add off until the next test.
        cx.simulate_input("x");
        view.read_with(cx, |v, cx| assert!(v.add_ready(cx).is_none()));
        cx.simulate_keystrokes("backspace");
        view.read_with(cx, |v, cx| assert!(v.add_ready(cx).is_some(), "the tested values again"));
        click(cx, "remote-add");
        let cfg = std::fs::read_to_string(&paths.config_file).unwrap();
        assert!(cfg.contains("remotes = lab"), "{cfg}");
        assert!(cfg.contains("remote_lab_host = lab.lan"), "{cfg}");
        assert!(cfg.contains("remote_lab_tested = 1"), "added after a passing test: {cfg}");
        view.read_with(cx, |v, _| {
            assert!(v.remote.form.is_none());
            assert_eq!(v.settings.remotes.len(), 1);
            // Its hooks were checked off the UI thread: none there yet.
            assert_eq!(v.remote_hook_status("lab"), Some(&HookStatus::Missing));
        });
        // The row is there; a second server can't take the name.
        assert!(cx.debug_bounds("remote-hooks-1").is_some(), "Install hooks on the new row");
        click(cx, "add-remote");
        cx.simulate_input("lab");
        cx.simulate_keystrokes("tab");
        cx.simulate_input("other");
        cx.simulate_keystrokes("tab tab");
        cx.simulate_input("me");
        click(cx, "remote-test");
        view.read_with(cx, |v, _| {
            let f = v.remote.form.as_ref().unwrap();
            assert!(f.error.as_deref().unwrap().contains("already listed"), "{:?}", f.error);
        });
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |v, _| assert!(v.remote.form.is_none()));
        let _ = std::fs::remove_dir_all(&paths.home);
    }

    // A bad field is reported in the form; nothing runs.
    #[gpui::test]
    fn invalid_fields_are_explained(cx: &mut TestAppContext) {
        let paths = super::super::tests::home("remote-invalid");
        let p = paths.clone();
        let (view, cx) = cx.add_window_view(move |_, cx| SettingsView::with_usb(p, Page::Accounts, false, cx));
        cx.simulate_resize(gpui::size(px(900.), px(1600.)));
        click(cx, "add-remote");
        cx.simulate_input("lab");
        click(cx, "remote-test");
        view.read_with(cx, |v, _| {
            let f = v.remote.form.as_ref().unwrap();
            assert_eq!(f.error.as_deref(), Some("Enter the server's host name or IP address."));
            assert!(matches!(f.test, FormTest::None));
        });
        let _ = std::fs::remove_dir_all(&paths.home);
    }

    /// A server whose settings.json lives in memory: the read script gets
    /// it, the write script replaces it.
    #[derive(Default)]
    struct MemoryServer {
        file: std::sync::Mutex<Option<String>>,
    }

    impl Runner for MemoryServer {
        fn run(&self, program: &str, args: &[OsString], stdin: Option<&[u8]>, _: Duration) -> io::Result<Output> {
            assert_eq!(program, "ssh");
            let cmd = args.last().unwrap().to_string_lossy();
            let mut file = self.file.lock().unwrap();
            let stdout = if cmd.contains("@@absent") {
                match &*file {
                    Some(f) => format!("@@file\n{f}"),
                    None => "@@absent\n".into(),
                }
            } else {
                *file = Some(String::from_utf8_lossy(stdin.unwrap_or_default()).into_owned());
                String::new()
            };
            Ok(Output { code: Some(0), stdout: stdout.into_bytes(), ..Default::default() })
        }
    }

    // The Hooks page lists the server; its install goes through the diff
    // review and lands on the server. The Accounts page then removes it,
    // hooks and all.
    #[gpui::test]
    fn a_servers_hooks_install_and_removal(cx: &mut TestAppContext) {
        let paths = super::super::tests::home("remote-hooks");
        let cfg = std::fs::read_to_string(&paths.config_file).unwrap();
        std::fs::write(&paths.config_file, cfg + "remotes = lab\nremote_lab_host = lab.lan\nremote_lab_user = me\n")
            .unwrap();
        let server = Arc::new(MemoryServer::default());
        let (p, runner) = (paths.clone(), server.clone() as SharedRunner);
        let (view, cx) = cx.add_window_view(move |_, cx| SettingsView::with_runner(p, Page::Hooks, false, runner, cx));
        cx.simulate_resize(gpui::size(px(900.), px(2400.)));
        cx.run_until_parked();
        view.read_with(cx, |v, _| assert_eq!(v.remote_hook_status("lab"), Some(&HookStatus::Missing)));
        // Row 0 is the local folder, row 1 the server.
        click(cx, "hook-1");
        view.read_with(cx, |v, _| assert!(v.remote.preview.is_some()));
        assert!(server.file.lock().unwrap().is_none(), "nothing written before the review");
        click(cx, "apply-remote-hooks");
        let written = server.file.lock().unwrap().clone().unwrap();
        assert!(written.contains("clawdbuddy-remote"), "{written}");
        view.read_with(cx, |v, _| {
            assert_eq!(v.remote_hook_status("lab"), Some(&HookStatus::Installed));
            assert!(v.remote.msg.as_ref().unwrap().1.starts_with("Hooks installed on lab"));
        });

        view.update(cx, |v, cx| v.show(Page::Accounts, false, cx));
        click(cx, "rm-1");
        click(cx, "remote-rm-hooks");
        let left = server.file.lock().unwrap().clone().unwrap();
        assert!(!left.contains("clawdbuddy-remote"), "{left}");
        view.read_with(cx, |v, _| assert!(v.settings.remotes.is_empty()));
        let cfg = std::fs::read_to_string(&paths.config_file).unwrap();
        assert!(!cfg.contains("remotes =") && !cfg.contains("remote_lab"), "{cfg}");
        let _ = std::fs::remove_dir_all(&paths.home);
    }
}
