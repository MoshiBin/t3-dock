// No console window. Tests keep theirs.
#![cfg_attr(not(test), windows_subsystem = "windows")]

mod app;
mod board;
mod config;
mod device;
mod devin;
mod focus;
mod input;
mod log;
mod login;
mod model;
mod render;
mod settings;
mod status;
mod t3;
mod tray;
mod win;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime};

use jiff::Timestamp;
use tokio::sync::{mpsc, watch};
use tokio::time::{interval, timeout};

use crate::app::App;
use crate::log::log;

const USAGE: &str = "usage:
  t3-dock [run]      show threads on the Stream Dock
  t3-dock settings   rebind the controls and change preferences
  t3-dock auth       create or renew the read-only T3 tokens
  t3-dock stop       stop the running instance";

const RESUME_GAP: Duration = Duration::from_secs(60);

enum Cli {
    Run,
    Settings,
    Auth,
    Stop,
}

fn parse(args: &[&str]) -> Option<Cli> {
    match args {
        [] | ["run"] => Some(Cli::Run),
        ["settings"] => Some(Cli::Settings),
        ["auth"] => Some(Cli::Auth),
        ["stop"] => Some(Cli::Stop),
        _ => None,
    }
}

/// The deep link starts a second T3 process with our environment. Started from a terminal or
/// agent inside T3, that would include variables that change how Electron and T3 start.
fn clean_environment() {
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(is_session_variable) {
            // SAFETY: main calls this before it starts any other thread.
            unsafe { std::env::remove_var(&key) };
        }
    }
}

/// Variables that describe the session we were started from. The user's own settings, such as
/// `T3CODE_HOME` or `CLAUDE_CONFIG_DIR`, are kept.
fn is_session_variable(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    (name.starts_with("T3CODE_") && name != "T3CODE_HOME")
        || name.starts_with("ELECTRON_")
        || name.starts_with("CLAUDE_CODE_SESSION_")
        || name.starts_with("CLAUDE_CODE_MESSAGING_")
        || name.starts_with("CLAUDE_CODE_CHILD_")
        || matches!(
            name.as_str(),
            "CLAUDECODE"
                | "CLAUDE_CODE_ENTRYPOINT"
                | "CLAUDE_CODE_EXECPATH"
                | "CLAUDE_AGENT_SDK_VERSION"
                | "CLAUDE_EFFORT"
                | "CLAUDE_PID"
        )
}

fn main() -> ExitCode {
    clean_environment();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let cli = parse(&args);
    if !matches!(cli, Some(Cli::Run | Cli::Settings)) {
        win::attach_parent_console();
    }
    let Some(cli) = cli else {
        // Not eprintln!, which panics when there is nowhere to print.
        let _ = writeln!(std::io::stderr(), "{USAGE}");
        return ExitCode::from(2);
    };
    match execute(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn execute(cli: Cli) -> Result<(), String> {
    let data = PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is not set")?)
        .join("t3-dock");
    let t3_home = match std::env::var_os("T3CODE_HOME") {
        Some(home) => PathBuf::from(home),
        None => PathBuf::from(std::env::var_os("USERPROFILE").ok_or("USERPROFILE is not set")?)
            .join(".t3"),
    };
    log::init(&data).map_err(|_| "cannot open the log")?;
    // Panic messages can quote the string being processed, so only the location is logged.
    std::panic::set_hook(Box::new(|info| match info.location() {
        Some(at) => log!("panic at {}:{}", at.file(), at.line()),
        None => log!("panic"),
    }));

    match cli {
        Cli::Settings => settings::run(&data),
        Cli::Auth => match t3::auth::setup(&t3_home, &data) {
            outcome if outcome.failed == 0 => Ok(()),
            outcome => Err(outcome.summary()),
        },
        Cli::Stop => stop(),
        Cli::Run => {
            let instance = win::Instance::claim().ok_or("t3-dock is already running")?;
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .map_err(|_| "cannot start the async runtime")?;
            runtime.block_on(run(&instance, t3_home, data))
        }
    }
}

fn saved_brightness(file: &Path, default: u8) -> u8 {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(default)
}

fn stop() -> Result<(), String> {
    if !win::signal_stop() {
        log!("stop: t3-dock is not running");
        return Ok(());
    }
    // Wait for the exit, so the exe can be rebuilt right after.
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(100));
        if !win::signal_stop() {
            log!("stop: stopped");
            return Ok(());
        }
    }
    Err("t3-dock did not stop within 10 seconds".into())
}

async fn run(instance: &win::Instance, t3_home: PathBuf, data: PathBuf) -> Result<(), String> {
    log!("app: started");
    focus::describe();

    let brightness_file = data.join("brightness");
    let mut settings = config::Watch::new(data.join(config::FILE));
    let config = config::Config::load(settings.path());
    let brightness = saved_brightness(&brightness_file, config.preferences.default_brightness);
    let mut app = App::new(brightness, config);
    let mut saved = app.brightness();
    let (screen_tx, screen_rx) = watch::channel(app.screen());
    let (message_tx, mut messages) = mpsc::channel(64);
    let (view_tx, mut views) = watch::channel(t3::View::default());
    let device = device::start(screen_rx, message_tx)?;
    let tray = tray::Tray::start(t3_home.clone(), data.clone());
    let (devin_tx, mut devin_status) = watch::channel(devin::Status::SignedOut);
    let devin = tokio::spawn(devin::poll(data.clone(), devin_tx));
    let client = tokio::spawn(t3::run_all(t3_home, data, view_tx));
    let (mut health, mut connected) = (t3::Health::default(), None);
    let mut tray_text = String::new();

    // One worker, so presses cannot race each other. The newest press wins.
    let (focus_tx, focus_rx) = std::sync::mpsc::channel::<app::Command>();
    std::thread::spawn(move || {
        while let Ok(mut command) = focus_rx.recv() {
            while let Ok(newer) = focus_rx.try_recv() {
                command = newer;
            }
            match command {
                app::Command::Open(target) => focus::open(&target),
                app::Command::Send(shortcut) => focus::send(shortcut),
            }
        }
    });

    let mut stop_poll = interval(Duration::from_millis(250));
    let mut clock = interval(Duration::from_secs(30));
    let mut summary = app.summary();
    let mut last_tick = SystemTime::now();

    let result = loop {
        tokio::select! {
            _ = stop_poll.tick() => {
                if instance.stop_requested() {
                    break Ok(());
                }
                app.tick(Instant::now());
                if let Some(config) = settings.changed() {
                    log!("config: reloaded");
                    app.set_config(config, Timestamp::now());
                }
                let (day, time) = clock_text(&jiff::ZonedDateTime::now());
                app.set_clock(day, time);
                // Written here, not on every click of the dial.
                if app.brightness() != saved {
                    saved = app.brightness();
                    if std::fs::write(&brightness_file, saved.to_string()).is_err() {
                        log!("app: cannot save the brightness");
                    }
                }
            }
            _ = clock.tick() => {
                // The wall clock jumping means the PC slept, and the device may have lost its images.
                let now = SystemTime::now();
                if now.duration_since(last_tick).is_ok_and(|gap| gap > RESUME_GAP) {
                    log!("app: resumed from sleep, redrawing");
                    app.redraw();
                }
                last_tick = now;
                app.refresh(Timestamp::now());
            }
            changed = devin_status.changed() => {
                if changed.is_ok() {
                    app.set_devin(*devin_status.borrow_and_update());
                }
            }
            changed = views.changed() => {
                if changed.is_err() {
                    break Err("the T3 client stopped".to_owned());
                }
                let view = views.borrow_and_update().clone();
                health = view.health.clone();
                app.update(view, Timestamp::now());
            }
            message = messages.recv() => match message {
                None => break Err("the device task stopped".to_owned()),
                Some(device::Message::Connected(model)) => {
                    connected = Some(model);
                    app.set_layout(model.layout());
                }
                Some(device::Message::Disconnected) => {
                    connected = None;
                    app.release_all();
                }
                Some(device::Message::Input(event)) => {
                    log!("input: {event}");
                    if let Some(command) = app.input(event.action, Instant::now())
                        && focus_tx.send(command).is_err()
                    {
                        log!("focus: worker stopped");
                    }
                }
            }
        }
        let now_showing = app.summary();
        if now_showing != summary {
            summary = now_showing;
            log!("{summary}");
        }
        let text = tray_status(&health, connected, Timestamp::now());
        if text != tray_text {
            tray.set_status(text.clone());
            tray_text = text;
        }
        let screen = app.screen();
        screen_tx.send_if_modified(|shown| {
            let modified = *shown != screen;
            if modified {
                *shown = screen;
            }
            modified
        });
    };

    client.abort();
    devin.abort();
    drop(screen_tx);
    if timeout(Duration::from_secs(5), device).await.is_err() {
        log!("app: the device did not close in time");
    }
    tray.close();
    log!("app: stopped");
    result
}

/// Such as `WED 26` and `10:47`, in local time.
fn clock_text(now: &jiff::ZonedDateTime) -> (String, String) {
    let day = now.strftime("%a %d").to_string().to_ascii_uppercase();
    (day, now.strftime("%H:%M").to_string())
}

fn phase_text(phase: t3::Phase) -> &'static str {
    match phase {
        t3::Phase::Connecting => "connecting",
        t3::Phase::Live => "connected",
        t3::Phase::Offline => "not reachable",
        t3::Phase::NeedsToken => "needs a token",
        t3::Phase::Unsupported => "unsupported version",
    }
}

fn tray_status(health: &t3::Health, connected: Option<model::Model>, now: Timestamp) -> String {
    let device = match connected {
        Some(model) => format!("{} connected", model.name()),
        None => "Stream Dock not connected".to_owned(),
    };
    let mut text = format!("T3 {}", phase_text(health.local));
    if !health.remotes.is_empty() {
        let live = health
            .remotes
            .iter()
            .filter(|phase| **phase == t3::Phase::Live)
            .count();
        let tokens = health
            .remotes
            .iter()
            .filter(|phase| **phase == t3::Phase::NeedsToken)
            .count();
        text.push_str(&format!(
            ", remotes {live}/{} connected",
            health.remotes.len()
        ));
        if tokens > 0 {
            text.push_str(&format!(" ({tokens} need a token)"));
        }
    }
    if let Some(left) = health.expires.map(|at| at.duration_since(now))
        && left < t3::auth::RENEW_WITHIN
    {
        let days = left.as_hours().max(0) / 24;
        text.push_str(&match days {
            0 => ", a token expires today".to_owned(),
            1 => ", a token expires in 1 day".to_owned(),
            days => format!(", a token expires in {days} days"),
        });
    }
    format!("{text}, {device}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tray_warns_before_a_token_expires() {
        let now: Timestamp = "2026-12-20T10:00:00Z".parse().unwrap();
        let health = |expires: &str| t3::Health {
            local: t3::Phase::Live,
            remotes: vec![t3::Phase::Live, t3::Phase::NeedsToken],
            expires: Some(expires.parse().unwrap()),
        };
        assert_eq!(
            tray_status(&health("2026-12-23T08:20:00Z"), None, now),
            "T3 connected, remotes 1/2 connected (1 need a token), a token expires in 2 days, \
             Stream Dock not connected"
        );
        assert!(tray_status(&health("2026-12-20T18:00:00Z"), None, now).contains("expires today"));
        assert!(!tray_status(&health("2027-01-19T10:00:00Z"), None, now).contains("expires"));
    }

    #[test]
    fn session_variables_do_not_reach_the_deep_link() {
        for name in [
            "ELECTRON_RUN_AS_NODE",
            "T3CODE_THREAD_ID",
            "T3CODE_DESKTOP_HOST_SCOPE",
            "CLAUDE_CODE_MESSAGING_TOKEN",
            "CLAUDECODE",
        ] {
            assert!(is_session_variable(name), "{name}");
        }
        for name in ["T3CODE_HOME", "CLAUDE_CONFIG_DIR", "CODEX_HOME", "PATH"] {
            assert!(!is_session_variable(name), "{name}");
        }
    }
}
