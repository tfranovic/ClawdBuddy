//! The remote servers' inbox streams: one long-lived `ssh` per server
//! running [`clawdbuddy_core::remote::inbox_script`], on a thread of its
//! own, reconnecting 5 s → 60 s after it drops.
//!
//! The daemon takes what came in each tick ([`Streams::drain`]): each hook
//! frame runs through the hook code with the server's account
//! ([`crate::hooks::run_for`]), so it lands in `events.log`, `team.log`,
//! `attention`, `statusline/` and the rest like a local hook's; each
//! session snapshot replaces the server's part of the running-sessions map
//! ([`Streams::running`]); the connection's state goes into the status
//! snapshot ([`Streams::status`]).

use std::collections::HashMap;
use std::io::Read as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clawdbuddy_core::remote::{self, Frame, FrameParser, LinkStatus, RemoteServer, SshContext};
use clawdbuddy_core::sessions::Running;

/// The first wait before reconnecting (s).
pub const RETRY_FIRST_SECS: u64 = 5;
/// The longest wait before reconnecting (s).
pub const RETRY_MAX_SECS: u64 = 60;
/// A stream that stayed up this long starts the waits over (s).
pub const STEADY_SECS: u64 = 60;
/// An inbox file stamped further back than this is taken as now (s): the
/// server's clock may be off.
pub const SKEW_SECS: i64 = 600;

/// What a stream thread reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    /// The loop runs on the server.
    Up(String),
    /// A frame from it.
    Frame(String, Frame),
    /// The stream ended (why, a sentence).
    Down(String, String),
}

/// The wait after `wait` (s): doubled, at most [`RETRY_MAX_SECS`].
pub fn next_wait(wait: u64) -> u64 {
    (wait * 2).clamp(RETRY_FIRST_SECS, RETRY_MAX_SECS)
}

struct Stream {
    server: RemoteServer,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl Stream {
    fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(c) = self.child.lock().ok().as_mut().and_then(|c| c.as_mut()) {
            let _ = c.kill();
        }
    }
}

/// Every server's stream.
pub struct Streams {
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    streams: HashMap<String, Stream>,
    links: HashMap<String, LinkStatus>,
    sessions: HashMap<String, HashMap<String, Running>>,
    building: HashMap<String, remote::Sessions>,
    /// Start threads (off in tests, which feed [`Msg`]s by hand).
    spawn: bool,
}

impl Default for Streams {
    fn default() -> Self {
        Self::new()
    }
}

impl Streams {
    /// No streams yet; [`Streams::sync`] starts them.
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Streams {
            tx,
            rx,
            streams: HashMap::new(),
            links: HashMap::new(),
            sessions: HashMap::new(),
            building: HashMap::new(),
            spawn: true,
        }
    }

    /// Run one stream per server in `servers`: new ones start, removed or
    /// changed ones stop (a changed one starts again).
    pub fn sync(&mut self, servers: &[RemoteServer], ctx: &SshContext) {
        let gone: Vec<String> = self
            .streams
            .iter()
            .filter(|(name, s)| !servers.iter().any(|x| &x.name == *name && *x == s.server))
            .map(|(n, _)| n.clone())
            .collect();
        for name in gone {
            if let Some(s) = self.streams.remove(&name) {
                s.stop();
            }
            if !servers.iter().any(|x| x.name == name) {
                self.links.remove(&name);
                self.sessions.remove(&name);
                self.building.remove(&name);
            }
        }
        for server in servers {
            if self.streams.contains_key(&server.name) {
                continue;
            }
            let stream = Stream {
                server: server.clone(),
                stop: Arc::new(AtomicBool::new(false)),
                child: Arc::new(Mutex::new(None)),
            };
            self.links
                .entry(server.name.clone())
                .or_insert_with(|| LinkStatus { name: server.name.clone(), ..Default::default() });
            if self.spawn {
                let (s, ctx, stop, child, tx) =
                    (server.clone(), ctx.clone(), stream.stop.clone(), stream.child.clone(), self.tx.clone());
                let spawned = std::thread::Builder::new()
                    .name(format!("clawdbuddy-remote-{}", server.name))
                    .spawn(move || stream_loop(&s, &ctx, &stop, &child, &tx));
                if let Err(e) = spawned {
                    log::warn!("{}: couldn't start its inbox stream: {e}", server.name);
                }
            }
            self.streams.insert(server.name.clone(), stream);
        }
    }

    /// Take what the streams sent: run the hooks, keep the sessions and the
    /// connection state. `now` stamps the hook events (an inbox file's own
    /// time when it is within [`SKEW_SECS`]).
    pub fn drain(&mut self, state_dir: &Path, now: i64) {
        while let Ok(msg) = self.rx.try_recv() {
            self.take(msg, state_dir, now);
        }
    }

    fn take(&mut self, msg: Msg, state_dir: &Path, now: i64) {
        match msg {
            Msg::Up(name) => {
                log::info!("{name}: inbox stream connected");
                let l = self.link(&name);
                l.connected = true;
                l.connected_since = Some(now);
                l.last_ok_at = Some(now);
                l.last_error = None;
            }
            Msg::Down(name, why) => {
                log::info!("{name}: inbox stream down: {why}");
                let l = self.link(&name);
                l.connected = false;
                l.connected_since = None;
                l.last_error = Some(why);
                // Nothing is known about its sessions now; the hooks rule.
                self.sessions.remove(&name);
                self.building.remove(&name);
            }
            Msg::Frame(name, frame) => match &frame {
                Frame::Alive(_) => self.link(&name).last_ok_at = Some(now),
                Frame::Hook { name: file, body } => run_hook(&name, file, body, state_dir, now),
                Frame::Session { .. } | Frame::SnapshotEnd => {
                    if let Some(snap) = self.building.entry(name.clone()).or_default().take(&frame) {
                        self.sessions.insert(name, snap);
                    }
                }
            },
        }
    }

    fn link(&mut self, name: &str) -> &mut LinkStatus {
        self.links.entry(name.to_owned()).or_insert_with(|| LinkStatus { name: name.to_owned(), ..Default::default() })
    }

    /// Every server's running sessions, by session id, as its last
    /// snapshot had them.
    pub fn running(&self) -> impl Iterator<Item = (String, Running)> + '_ {
        self.sessions.values().flat_map(|m| m.iter().map(|(k, v)| (k.clone(), *v)))
    }

    /// Each server's connection, in `servers`' order.
    pub fn status(&self, servers: &[RemoteServer]) -> Vec<LinkStatus> {
        servers
            .iter()
            .map(|s| {
                self.links
                    .get(&s.name)
                    .cloned()
                    .unwrap_or_else(|| LinkStatus { name: s.name.clone(), ..Default::default() })
            })
            .collect()
    }
}

impl Drop for Streams {
    fn drop(&mut self) {
        for s in self.streams.values() {
            s.stop();
        }
    }
}

/// Run one inbox file through the hook code as the server's.
fn run_hook(server: &str, file: &str, body: &[u8], state_dir: &Path, now: i64) {
    let Some((at, args)) = remote::hook_frame_args(file) else {
        log::debug!("{server}: skipping inbox file {file}");
        return;
    };
    let ts = if (now - SKEW_SECS..=now).contains(&at) { at } else { now };
    let ts = u64::try_from(ts).unwrap_or(0);
    let key = remote::key(server);
    let key = key.to_string_lossy();
    let input = String::from_utf8_lossy(body);
    let words: Vec<String> = args.split_whitespace().map(str::to_owned).collect();
    let mode = crate::hooks::Mode::parse(&words);
    if mode.action == crate::hooks::Action::StatusLine {
        let _ = crate::hooks::status_line_for(&input, state_dir, ts, Some(&key));
    } else {
        crate::hooks::run_for(mode, &input, state_dir, ts, Some(&key));
    }
}

/// One server's stream, for as long as `stop` isn't set: `ssh` running the
/// inbox loop, its frames sent on, reconnecting after a wait.
fn stream_loop(
    server: &RemoteServer,
    ctx: &SshContext,
    stop: &AtomicBool,
    slot: &Mutex<Option<Child>>,
    tx: &mpsc::Sender<Msg>,
) {
    let name = server.name.clone();
    let mut wait = RETRY_FIRST_SECS;
    while !stop.load(Ordering::SeqCst) {
        let started = Instant::now();
        let mut cmd = Command::new("ssh");
        cmd.args(remote::stream_args(server, ctx)).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        remote::no_window(&mut cmd);
        let mut up = false;
        let why = match cmd.spawn() {
            Err(e) => remote::SshError::NoSsh(e.to_string()).message(&name),
            Ok(mut child) => {
                let mut out = child.stdout.take().expect("piped");
                let mut err = child.stderr.take().expect("piped");
                let errors = std::thread::spawn(move || {
                    let mut s = String::new();
                    let _ = err.read_to_string(&mut s);
                    s
                });
                if let Ok(mut s) = slot.lock() {
                    *s = Some(child);
                }
                let mut parser = FrameParser::new();
                let mut buf = [0u8; 8192];
                loop {
                    let n = match out.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    for f in parser.push(&buf[..n]) {
                        if !up && matches!(f, Frame::Alive(_)) {
                            up = true;
                            let _ = tx.send(Msg::Up(name.clone()));
                        }
                        if tx.send(Msg::Frame(name.clone(), f)).is_err() {
                            return;
                        }
                    }
                }
                let code =
                    slot.lock().ok().and_then(|mut s| s.take()).and_then(|mut c| c.wait().ok()).and_then(|s| s.code());
                let stderr = errors.join().unwrap_or_default();
                match code {
                    Some(255) => remote::classify(&stderr).message(&name),
                    _ if stop.load(Ordering::SeqCst) => break,
                    Some(c) => format!("Lost {name}: its inbox stream ended (exit {c})."),
                    None => format!("Lost {name}: its inbox stream ended."),
                }
            }
        };
        if tx.send(Msg::Down(name.clone(), why)).is_err() {
            return;
        }
        if up && started.elapsed() >= Duration::from_secs(STEADY_SECS) {
            wait = RETRY_FIRST_SECS;
        }
        let until = Instant::now() + Duration::from_secs(wait);
        while Instant::now() < until && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(250));
        }
        wait = next_wait(wait);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn streams() -> Streams {
        let mut s = Streams::new();
        s.spawn = false;
        s
    }

    fn server(name: &str) -> RemoteServer {
        RemoteServer::new(name, "10.0.0.5", "me")
    }

    #[test]
    fn waits_double_to_a_minute() {
        let mut w = RETRY_FIRST_SECS;
        let mut seen = vec![w];
        for _ in 0..6 {
            w = next_wait(w);
            seen.push(w);
        }
        assert_eq!(seen, [5, 10, 20, 40, 60, 60, 60]);
    }

    // Frames from a server: its hooks land in the state dir as its own, its
    // sessions replace its part of the map, and the link's state follows.
    #[test]
    fn frames_become_the_servers_hooks_and_sessions() {
        let state = std::env::temp_dir().join(format!("cb-streams-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        let ctx = SshContext { state_dir: state.clone(), home: state.clone(), share: false };
        let mut s = streams();
        s.sync(&[server("work")], &ctx);
        assert!(!s.status(&[server("work")])[0].connected);
        let tx = s.tx.clone();
        let w = || "work".to_owned();
        let now = 1_760_000_100;
        tx.send(Msg::Up(w())).unwrap();
        let prompt = r#"{"hook_event_name":"UserPromptSubmit","session_id":"s1","cwd":"/srv/api"}"#;
        tx.send(Msg::Frame(w(), Frame::Hook { name: "1760000090-7-clear_event.json".into(), body: prompt.into() }))
            .unwrap();
        // A far-off clock: stamped now.
        tx.send(Msg::Frame(w(), Frame::Hook { name: "5-7-event.json".into(), body: prompt.into() })).unwrap();
        tx.send(Msg::Frame(w(), Frame::Hook { name: "junk".into(), body: prompt.into() })).unwrap();
        let sess = r#"{"pid":42,"sessionId":"s1","status":"busy"}"#;
        tx.send(Msg::Frame(w(), Frame::Session { alive: true, body: sess.into() })).unwrap();
        tx.send(Msg::Frame(w(), Frame::SnapshotEnd)).unwrap();
        s.drain(&state, now);
        assert_eq!(
            std::fs::read_to_string(state.join("events.log")).unwrap(),
            "1760000090 UserPromptSubmit s1 ssh://work\n1760000100 UserPromptSubmit s1 ssh://work\n"
        );
        assert!(std::fs::read_to_string(state.join("team.log")).unwrap().contains("+acct=ssh://work api"));
        let running: HashMap<String, Running> = s.running().collect();
        assert!(running["s1"].alive);
        let st = &s.status(&[server("work")])[0];
        assert!(st.connected && st.connected_since == Some(now));

        tx.send(Msg::Down(w(), "Can't reach work: the connection timed out.".into())).unwrap();
        s.drain(&state, now + 5);
        let st = &s.status(&[server("work")])[0];
        assert!(!st.connected && st.last_error.as_deref() == Some("Can't reach work: the connection timed out."));
        assert_eq!(s.running().count(), 0, "unknown while down");

        // Removing the server forgets it.
        s.sync(&[], &ctx);
        assert!(s.status(&[server("work")])[0].last_error.is_none());
        let _ = std::fs::remove_dir_all(&state);
    }
}
