//! The app window with fake data and a fake board, for screenshots and UI
//! work without hardware or a running daemon. Point HOME (and
//! XDG_CACHE_HOME) at a scratch dir: it writes a status file, a config and
//! a release folder there.
//!
//! ```text
//! HOME=/tmp/cm XDG_CACHE_HOME=/tmp/cm/.cache \
//!   cargo run -p clawdbuddy-app --example demo -- [--page PAGE] [--status connected|off]
//!   [--board none|fresh|current|old] [--setup welcome|board|flash|pair|hooks|done] [--hooks-preview]
//!   [--flash-to identify|firmware|flash|done] [--shop] [--accounts retrying] [--refresh wait|checking]
//!   [--app-update download|downloading|ready|failed|none|linux|linux-menu]
//!   [--advanced] [--session idle|week] [--buttons custom] [--edit primary|secondary|pwr] [--record]
//!   [--firmware-skipped] [--codex week|5h|listed] [--resets N] [--fable PCT] [--week PCT]
//!   [--width PX] [--height PX]
//! ```
//!
//! `--codex` adds a Codex account (`~/.codex` with an `auth.json`, found as
//! the app finds it): `week` shows it on the device, weekly-only with reset
//! credits like the $100 Pro plan; `5h` shows one with a 5-hour window;
//! `listed` keeps Claude on the device. `--resets N` sets how many reset
//! credits the `week` account holds (default 3); past ten, the rest have no
//! date, as `rx` carries at most ten.
//!
//! `--fable PCT` gives the account a Fable weekly window at PCT % of its own
//! limit, drawn inside the Overview's weekly meter (half the bar at 100).
//!
//! `--week PCT` sets the weekly meter (62 % by default).
//!
//! `--buttons custom` gives the secondary button a held shortcut and PWR a
//! media key; `--edit` opens a button's editor on the Device page, and
//! `--record` has it listening for a shortcut.
//!
//! `--firmware-skipped` skips the fake firmware release, as the Overview's
//! "Skip this update" does: no nudge on the Overview and no Flash badge,
//! while the Device page still offers it.
//!
//! `--accounts retrying` adds a second account that is being rate-limited;
//! `--refresh` shows the Overview's refresh button waiting out the
//! per-account gap, or mid-check.
//!
//! `--remote` adds two remote servers answered by a fake `ssh` (nothing
//! leaves the machine): `work`, connected, on the device, hooks installed;
//! `gpu`, unreachable, no hooks. `--remote-form filled|hostkey|report`
//! opens the Accounts page's "Add remote server" form for `lab`: filled
//! in, after a test that met an unknown host key, or after a passing test.
//! `--remote-preview` opens the review of `gpu`'s hook install.

use std::ffi::OsString;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clawdbuddy_app::ipc::{self, FirmwareRecord, StatusSnapshot};
use clawdbuddy_app::ui::app::AppView;
use clawdbuddy_app::ui::flasher::{FlashHardware, FlasherView, Step as FlashStep};
use clawdbuddy_app::ui::overview::OverviewView;
use clawdbuddy_app::ui::settings::SettingsView;
use clawdbuddy_app::ui::setup::Step as SetupStep;
use clawdbuddy_app::Page;
use clawdbuddy_core::{unix_now, Paths};
use clawdbuddy_flash::device::{ChipInfo, DeviceError, FirmwareInfo, FlashProgress};
use clawdbuddy_flash::release::sha256_hex;
use clawdbuddy_flash::BoardImage;
use gpui::AppContext as _;

const VERSION: &str = "2.6.0";
/// The firmware the fake board runs, one release behind.
const OLD_VERSION: &str = "2.5.0";
const ENV: &str = "waveshare_lcd_4";

/// A board on a fake port that takes its time.
struct FakeBoard {
    kind: String,
}

impl FlashHardware for FakeBoard {
    fn ports(&self) -> Vec<String> {
        if self.kind == "none" {
            vec![]
        } else {
            vec!["/dev/ttyACM0".into()]
        }
    }
    fn probe_info(&self, _port: &str) -> Option<FirmwareInfo> {
        std::thread::sleep(Duration::from_millis(600));
        let ver = match self.kind.as_str() {
            "current" => VERSION,
            "old" => OLD_VERSION,
            _ => return None,
        };
        Some(FirmwareInfo { env: ENV.into(), ver: ver.into(), rev: String::new(), link: String::new() })
    }
    fn probe_chip(&self, _port: &str) -> Result<ChipInfo, DeviceError> {
        std::thread::sleep(Duration::from_millis(600));
        Ok(ChipInfo { chip: "esp32s3".into(), flash_mb: Some(16), mac: None, features: vec!["PSRAM".into()] })
    }
    fn flash(
        &self,
        _port: &str,
        image: &[u8],
        _board: &BoardImage,
        progress: &mut dyn FnMut(FlashProgress),
    ) -> Result<(), DeviceError> {
        progress(FlashProgress::Start { total: image.len() });
        for i in 1..=200 {
            std::thread::sleep(Duration::from_millis(100));
            progress(FlashProgress::Write { done: image.len() * i / 200 });
        }
        progress(FlashProgress::Verify);
        progress(FlashProgress::Done);
        Ok(())
    }
}

/// Stands in for `ssh`, `ssh-keyscan` and `ssh-keygen` (`--remote`):
/// `10.0.0.5` (work) has its hooks, `gpu.lan` refuses the connection,
/// `lab.lan` (the form's) passes the test once its host key is trusted.
/// Settings files live in memory, by host.
struct FakeSsh {
    state: std::path::PathBuf,
    files: Mutex<std::collections::HashMap<String, String>>,
}

const LAB_KEY: &str = "lab.lan ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDemoDemoDemoDemoDemoDemoDemoDemoDemo\n";

impl clawdbuddy_core::remote::Runner for FakeSsh {
    fn run(
        &self,
        program: &str,
        args: &[OsString],
        stdin: Option<&[u8]>,
        _: Duration,
    ) -> std::io::Result<clawdbuddy_core::remote::Output> {
        use clawdbuddy_core::remote::Output;
        std::thread::sleep(Duration::from_millis(400));
        let ok = |s: String| Ok(Output { code: Some(0), stdout: s.into_bytes(), ..Default::default() });
        match program {
            "ssh-keyscan" => return ok(LAB_KEY.into()),
            "ssh-keygen" => {
                return ok("256 SHA256:m3Dq1V0Zb6c9nKx2LwP4yTn8fJr5HsGe7uQaXo1iCkE lab.lan (ED25519)\n".into())
            }
            _ => {}
        }
        let host = args.iter().rev().nth(1).map(|h| h.to_string_lossy().into_owned()).unwrap_or_default();
        let cmd = args.last().map(|c| c.to_string_lossy().into_owned()).unwrap_or_default();
        let refuse = |why: &str| Ok(Output { code: Some(255), stderr: why.as_bytes().to_vec(), ..Default::default() });
        if host == "gpu.lan" {
            return refuse("ssh: connect to host gpu.lan port 22: Connection refused");
        }
        let known = std::fs::read_to_string(self.state.join("known_hosts")).unwrap_or_default();
        if host == "lab.lan" && !known.contains(LAB_KEY.trim()) {
            return refuse("Host key verification failed.");
        }
        if cmd.contains("os=%s") {
            // No sign-in file, so the test's usage read is claude /usage on
            // the server: nothing is sent to Anthropic from the demo.
            return ok("os=Linux\nclaude=/home/me/.local/bin/claude\nversion=2.1.12 (Claude Code)\ndir=1\n\
                       claudedir=1\ninbox=1\nsettings=1\n"
                .into());
        }
        if cmd.contains("-p /usage") {
            return ok(include_str!("../../clawdbuddy-core/tests/fixtures/pro.json").into());
        }
        let mut files = self.files.lock().unwrap();
        if cmd.contains("@@absent") {
            return ok(match files.get(&host) {
                Some(f) => format!("@@file\n{f}"),
                None => "@@absent\n".into(),
            });
        }
        files.insert(host, String::from_utf8_lossy(stdin.unwrap_or_default()).into_owned());
        ok(String::new())
    }
}

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

/// A local release with every board, so the picker and flasher have
/// something to show. Only the 2.16's image exists.
fn release(paths: &Paths) -> std::path::PathBuf {
    let dir = paths.cache_dir.join("demo-release");
    std::fs::create_dir_all(&dir).unwrap();
    let image = vec![0xA5u8; 3 * 1024 * 1024 + 300 * 1024];
    let file = format!("{ENV}-v{VERSION}.bin");
    std::fs::write(dir.join(&file), &image).unwrap();
    let sha = sha256_hex(&image);
    let boards: Vec<String> = clawdbuddy_app::boards::BOARDS
        .iter()
        .map(|b| {
            let chip = if b.chip.contains("C6") { "esp32c6" } else { "esp32s3" };
            let flash = "16MB";
            let (f, s) = if b.env == ENV { (file.clone(), sha.clone()) } else { (format!("{}.bin", b.env), "00".into()) };
            format!(
                r#"{{"env":"{}","chip":"{chip}","flash_size":"{flash}","display_name":"{}","file":"{f}","sha256":"{s}"}}"#,
                b.env, b.product
            )
        })
        .collect();
    let manifest = format!(r#"{{"version":"{VERSION}","boards":[{}]}}"#, boards.join(","));
    std::fs::write(dir.join("manifest.json"), manifest).unwrap();
    dir.join("manifest.json")
}

/// The made-up usage the status shows (`--session`, `--codex`, `--resets`,
/// `--fable`, `--week`).
struct FakeUsage {
    session: Option<String>,
    codex: Option<String>,
    resets: u32,
    fable: Option<u32>,
    week_pct: Option<u32>,
    /// `--remote`: the servers' links, `work` on the device.
    remote: bool,
}

/// `--remote`'s two servers in the config.
const REMOTE_CONFIG: &str = "remotes = work, gpu\nremote_work_host = 10.0.0.5\nremote_work_user = me\n\
remote_work_key = ~/.ssh/id_work\nremote_gpu_host = gpu.lan\nremote_gpu_user = me\nremote_gpu_dir = ~/.claude-gpu\n";

fn fake_status(paths: &Paths, retrying: bool, refresh: Option<String>, usage: FakeUsage) {
    let FakeUsage { session, codex, resets, fable, week_pct, remote } = usage;
    // `idle`: session not started; `week`: no 5-hour limit (verified Ultra).
    let idle = session.as_deref() == Some("idle");
    let week = session.as_deref() == Some("week");
    let paths = paths.clone();
    let work = paths.home.join(".claude-work");
    if retrying {
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(&paths.config_file, "config_dirs = ~/.claude, ~/.claude-work\n").unwrap();
    }
    // A Codex account on the device: weekly-only with its reset credits, or
    // with a 5-hour window.
    let codex_shown = matches!(codex.as_deref(), Some("week" | "5h"));
    let codex_week = codex.as_deref() == Some("week");
    let started = unix_now();
    std::thread::spawn(move || loop {
        let now = unix_now();
        let errors = if retrying {
            vec![ipc::AccountError {
                dir: work.display().to_string(),
                message: "Usage requests are temporarily limited. Trying again in about 10 minutes.".into(),
                retrying: true,
            }]
        } else {
            vec![]
        };
        let mut snap = StatusSnapshot {
            updated_at: now,
            link: "connected".into(),
            device_key: Some("AA:BB:CC:DD:EE:FF".into()),
            device_name: Some("ClawdBuddy".into()),
            account: Some(paths.home.join(".claude").display().to_string()),
            claude: Some(paths.home.join(".local/bin/claude").display().to_string()),
            session_pct: (!week).then_some(if idle { 0 } else { 34 }),
            week_pct: Some(week_pct.unwrap_or(62)),
            window_started: !idle && !week,
            no_session_limit: week,
            session_resets_at: (!idle && !week).then_some(started + 177 * 60),
            week_resets_at: Some(started + (5 * 24 + 11) * 3600 + 30),
            fable_pct: fable,
            read_at: Some(now - 15),
            hooks: true,
            last_write_at: Some(now - 5),
            latest_firmware: Some(VERSION.into()),
            device_firmware: Some(OLD_VERSION.into()),
            tray: "Connected".into(),
            errors,
            refresh_at: (refresh.as_deref() == Some("wait")).then_some(started + 100),
            polling: refresh.as_deref() == Some("checking"),
            ..Default::default()
        };
        if remote {
            use clawdbuddy_core::remote::LinkStatus;
            let gpu_down =
                "Can't reach gpu: the connection was refused. Check the host and port, and that SSH runs there.";
            snap.account = Some("ssh://work".into());
            snap.remotes = vec![
                LinkStatus {
                    name: "work".into(),
                    connected: true,
                    connected_since: Some(started - 3600),
                    last_ok_at: Some(now - 4),
                    last_error: None,
                },
                LinkStatus { name: "gpu".into(), last_error: Some(gpu_down.into()), ..Default::default() },
            ];
            snap.errors.push(ipc::AccountError { dir: "ssh://gpu".into(), message: gpu_down.into(), retrying: true });
        }
        if codex_shown {
            snap = StatusSnapshot {
                account: Some(paths.home.join(".codex").display().to_string()),
                codex: true,
                session_pct: (!codex_week).then_some(21),
                week_pct: Some(34),
                window_started: !codex_week,
                no_session_limit: codex_week,
                session_resets_at: (!codex_week).then_some(started + 133 * 60),
                week_resets_at: Some(started + (4 * 24 + 21) * 3600 + 30),
                resets_held: codex_week.then_some(resets),
                resets_expiries: if codex_week {
                    // Spread over the next weeks, two on one day.
                    [3, 4, 4, 8, 11, 16, 17, 23, 28, 29]
                        .iter()
                        .take(resets as usize)
                        .map(|d| started + d * 86_400)
                        .collect()
                } else {
                    vec![]
                },
                ..snap
            };
        }
        let _ = ipc::write_status(&paths, &snap);
        std::thread::sleep(Duration::from_secs(2));
    });
}

fn demo_notes() -> Vec<clawdbuddy_flash::release::ReleaseNotes> {
    let note = |tag: &str, published: &str, body: &str| clawdbuddy_flash::release::ReleaseNotes {
        tag: tag.into(),
        published: published.into(),
        body: body.into(),
    };
    vec![
        note(
            "v2.6.0",
            "2026-11-10",
            "## New\n- App updates: release notes, download and skip, from the sidebar\n- Remap the board's buttons from the Device page\n## Fixed\n- The weekly meter no longer jumps after a reset",
        ),
        note("v2.5.1", "2026-10-28", "## Fixed\n- Pairing on macOS after a firmware update\n- Start at login under an AppImage"),
    ]
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let paths = Paths::for_user();
    std::fs::create_dir_all(paths.home.join(".claude")).unwrap();
    std::fs::create_dir_all(&paths.state_dir).unwrap();
    if arg(&args, "--codex").is_some() {
        std::fs::create_dir_all(paths.home.join(".codex")).unwrap();
        std::fs::write(paths.home.join(".codex/auth.json"), "{}").unwrap();
    }
    if arg(&args, "--status").as_deref() != Some("off") {
        fake_status(
            &paths,
            arg(&args, "--accounts").as_deref() == Some("retrying"),
            arg(&args, "--refresh"),
            FakeUsage {
                session: arg(&args, "--session"),
                codex: arg(&args, "--codex"),
                resets: arg(&args, "--resets").and_then(|n| n.parse().ok()).unwrap_or(3),
                fable: arg(&args, "--fable").and_then(|p| p.parse().ok()),
                week_pct: arg(&args, "--week").and_then(|p| p.parse().ok()),
                remote: args.iter().any(|a| a == "--remote"),
            },
        );
        let _ = ipc::save_firmware_record(&paths, &FirmwareRecord { env: ENV.into(), ver: OLD_VERSION.into() });
    } else {
        let _ = std::fs::remove_file(ipc::status_file(&paths));
    }
    let manifest = release(&paths);
    let page = arg(&args, "--page").and_then(|p| Page::parse(&p)).unwrap_or(Page::Overview);
    let setup_step = arg(&args, "--setup");
    let page = if setup_step.is_some() { Page::Setup } else { page };
    let board = arg(&args, "--board").unwrap_or_else(|| "fresh".into());
    let flash_to = arg(&args, "--flash-to");
    let hooks_preview = args.iter().any(|a| a == "--hooks-preview");
    let shop = args.iter().any(|a| a == "--shop");
    let advanced = args.iter().any(|a| a == "--advanced");
    let record = args.iter().any(|a| a == "--record");
    let edit = arg(&args, "--edit").map(|b| match b.as_str() {
        "secondary" => clawdbuddy_core::config::Button::Secondary,
        "pwr" => clawdbuddy_core::config::Button::Pwr,
        _ => clawdbuddy_core::config::Button::Primary,
    });
    if arg(&args, "--buttons").as_deref() == Some("custom") {
        use std::io::Write as _;
        std::fs::create_dir_all(paths.config_file.parent().unwrap()).unwrap();
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&paths.config_file).unwrap();
        writeln!(f, "button_secondary = ctrl+shift+m hold\nbutton_pwr = volume-up").unwrap();
    }
    if args.iter().any(|a| a == "--firmware-skipped") {
        use std::io::Write as _;
        std::fs::create_dir_all(paths.config_file.parent().unwrap()).unwrap();
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&paths.config_file).unwrap();
        writeln!(f, "skipped_firmware = {VERSION}").unwrap();
    }
    let remote_form = arg(&args, "--remote-form");
    let remote_preview = args.iter().any(|a| a == "--remote-preview");
    let mut ssh_files = std::collections::HashMap::new();
    if args.iter().any(|a| a == "--remote") {
        // The servers replace any from an earlier run.
        let cfg = std::fs::read_to_string(&paths.config_file).unwrap_or_default();
        let kept: String = cfg.lines().filter(|l| !l.starts_with("remote")).map(|l| format!("{l}\n")).collect();
        std::fs::create_dir_all(paths.config_file.parent().unwrap()).unwrap();
        std::fs::write(&paths.config_file, kept + REMOTE_CONFIG).unwrap();
        if !remote_preview {
            use clawdbuddy_app::hooks::install::{merge_form, Form};
            ssh_files.insert("10.0.0.5".to_owned(), merge_form(None, &Form::Remote).unwrap());
        }
    }
    // The form's server is trusted once it has passed its test.
    let known_hosts = paths.state_dir.join("known_hosts");
    match remote_form.as_deref() {
        Some("report") => std::fs::write(&known_hosts, LAB_KEY).unwrap(),
        Some(_) => {
            let _ = std::fs::remove_file(&known_hosts);
        }
        None => {}
    }
    let ssh: Arc<dyn clawdbuddy_core::remote::Runner + Send + Sync> =
        Arc::new(FakeSsh { state: paths.state_dir.clone(), files: Mutex::new(ssh_files) });
    // A taller window, so a long page fits one screenshot.
    let app_update = arg(&args, "--app-update");
    let height = arg(&args, "--height").and_then(|h| h.parse::<f32>().ok());
    let width = arg(&args, "--width").and_then(|w| w.parse::<f32>().ok());

    clawdbuddy_app::ui::open_with_size(width, height, move |window, cx| {
        let p = paths.clone();
        let hw: Arc<dyn FlashHardware> = Arc::new(FakeBoard { kind: board });
        let overview = cx.new(|cx| OverviewView::new(p.clone(), cx));
        let settings = cx.new(|cx| SettingsView::with_runner(p.clone(), Page::Device, false, ssh, cx));
        let flasher = cx.new(|cx| FlasherView::with_hardware(p.clone(), Some(manifest), hw, cx));
        let app = AppView::build(p, page, overview, settings.clone(), flasher.clone(), window, cx);
        // `--app-update` offers the fake release as an app update too, with
        // made-up notes and the download in the given state (`none`: an
        // install with no package to download).
        if let Some(state) = app_update {
            let tag = format!("v{VERSION}");
            app.update_view().update(cx, |u, _| {
                u.offer(true);
                u.show_notes(&tag, demo_notes());
                match state.as_str() {
                    "none" => u.set_package(None),
                    // Linux's package menu, closed or open, on a `.deb` install.
                    "linux" | "linux-menu" => {
                        use clawdbuddy_flash::release::AppPackage;
                        u.set_choices(AppPackage::for_linux("x86_64"), Some(AppPackage::Deb), state == "linux-menu");
                    }
                    state => {
                        // Whatever this build would update from.
                        u.set_package(Some(clawdbuddy_flash::release::AppPackage::Dmg));
                        u.show_download_state(&tag, state);
                    }
                }
            });
        }
        if shop {
            flasher.update(cx, |f, cx| f.show_shop(true, cx));
        }
        if advanced {
            settings.update(cx, |s, cx| s.show_advanced(true, cx));
        }
        if let Some(state) = remote_form {
            let mut lab = clawdbuddy_core::remote::RemoteServer::new("lab", "lab.lan", "me");
            lab.key = Some(paths.home.join(".ssh/id_lab"));
            settings.update(cx, |s, cx| {
                s.open_remote_form(Some(&lab), window, cx);
                if state != "filled" {
                    s.test_remote(cx);
                }
            });
        }
        if remote_preview {
            settings.update(cx, |s, cx| s.review_remote_hooks("work", cx));
        }
        if hooks_preview {
            settings.update(cx, |s, cx| s.review_hook_install(cx));
        }
        if let Some(b) = edit {
            settings.update(cx, |s, cx| s.edit_button(b, record, window, cx));
        }
        let wizard = app.wizard().clone();
        if let Some(step) = setup_step {
            let step = match step.as_str() {
                "board" | "flash" => SetupStep::Device,
                "pair" => SetupStep::Pair,
                "hooks" => SetupStep::Hooks,
                "done" => SetupStep::Done,
                _ => SetupStep::Welcome,
            };
            wizard.update(cx, |w, cx| w.goto(step, cx));
        }
        // Walk the flasher forward to the requested step.
        if let Some(target) = flash_to {
            cx.spawn(async move |_, cx| loop {
                cx.background_executor().timer(Duration::from_millis(300)).await;
                let done = flasher.update(cx, |f, cx| {
                    let at = f.step();
                    match (target.as_str(), at) {
                        ("identify", FlashStep::Identify) => true,
                        (_, FlashStep::Identify) if !f.candidates().is_empty() => {
                            f.choose(ENV, cx);
                            false
                        }
                        ("firmware", FlashStep::Firmware) => f.image_ready(),
                        (_, FlashStep::Firmware) if f.image_ready() => {
                            f.flash(cx);
                            false
                        }
                        ("flash", FlashStep::Flash) => true,
                        ("done", FlashStep::Done) => true,
                        _ => false,
                    }
                });
                if done.unwrap_or(true) {
                    break;
                }
            })
            .detach();
        }
        app
    });
}
