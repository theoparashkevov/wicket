mod config;
mod ssh;
mod tui;
mod watcher;

use std::sync::mpsc::channel;
use std::thread;
use std::time::Duration;

fn main() {
    let cfg = config::load();

    // CLI flags override config values simply by being applied after them
    let mut host = cfg.host.clone().unwrap_or_else(|| "dev-teo".to_string());
    let mut poll_secs: u64 = cfg.poll_secs.unwrap_or(5);

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--host" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    host = v.clone();
                }
            }
            "--poll" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|v| v.parse().ok()) {
                    poll_secs = v;
                }
            }
            "-h" | "--help" => {
                eprintln!(
                    "wicket — auto SSH port-forwarding TUI (VS Code Remote-style)\n\nUSAGE:\n    wicket [--host <host>] [--poll <seconds>]\n\nThe host must exist in ~/.ssh/config with ControlMaster/ControlPath configured.\n\nConfig: {} (keys: host, poll, view, log_level; CLI flags override)",
                    config::path().display()
                );
                return;
            }
            other => host = other.to_string(),
        }
        i += 1;
    }

    let host_tui = host.clone();

    let (ev_tx, ev_rx) = channel::<watcher::Event>();
    let (cmd_tx, cmd_rx) = channel::<watcher::Command>();

    thread::spawn(move || {
        watcher::run(
            ssh::Ssh { host },
            Duration::from_secs(poll_secs),
            ev_tx,
            cmd_rx,
        )
    });

    if let Err(e) = tui::run(host_tui, cfg.view, cfg.log_level, ev_rx, cmd_tx) {
        eprintln!("wicket: {e}");
        std::process::exit(1);
    }
}
