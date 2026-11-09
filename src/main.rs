mod config;
mod ssh;
mod tui;
mod watcher;

use std::sync::mpsc::channel;
use std::thread;
use std::time::Duration;

const USAGE: &str = "wicket — auto SSH port-forwarding TUI (VS Code Remote-style)

USAGE:
    wicket <host> [--host <host>] [--poll <seconds>]

ARGS:
    host                ssh config alias (same as --host)

OPTIONS:
    --host <host>       ssh config alias to watch
    --poll <seconds>    seconds between listener scans [default: 5]
    -h, --help          print this help

The host must be given on the command line, via --host, or as `host` in the
config file. It must exist in ~/.ssh/config with ControlMaster/ControlPath
configured.";

fn fail(msg: &str) -> ! {
    eprintln!("wicket: {msg}\n\n{USAGE}");
    std::process::exit(2);
}

fn print_usage() {
    println!(
        "{USAGE}\n\nConfig: {} (keys: host, poll, view, log_level; CLI flags override)",
        config::path().display()
    );
}

fn parse_args() -> (Option<String>, Option<u64>) {
    let mut host: Option<String> = None;
    let mut poll_secs: Option<u64> = None;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--host" => {
                i += 1;
                host = Some(
                    args.get(i)
                        .map(String::as_str)
                        .filter(|v| !v.starts_with('-'))
                        .unwrap_or_else(|| fail("--host requires a value"))
                        .to_string(),
                );
            }
            "--poll" => {
                i += 1;
                poll_secs = Some(
                    args.get(i)
                        .map(String::as_str)
                        .unwrap_or_else(|| fail("--poll requires a value"))
                        .parse()
                        .unwrap_or_else(|_| fail("--poll must be a positive integer")),
                );
            }
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            other if other.starts_with('-') => fail(&format!("unknown flag `{other}`")),
            other => {
                if host.is_some() {
                    fail(&format!("unexpected extra argument `{other}`"));
                }
                host = Some(other.to_string());
            }
        }
        i += 1;
    }

    (host, poll_secs)
}

fn main() {
    let cfg = config::load();

    // precedence: CLI flags > config file; the host has no built-in default
    let (cli_host, cli_poll) = parse_args();
    let host = cli_host.or(cfg.host).unwrap_or_else(|| {
        fail("no host given — pass it as an argument, --host, or set `host` in the config")
    });
    let poll_secs = cli_poll.or(cfg.poll_secs).unwrap_or(5);

    let host_tui = host.clone();

    let (ev_tx, ev_rx) = channel::<watcher::Event>();
    let (cmd_tx, cmd_rx) = channel::<watcher::Command>();

    thread::spawn(move || {
        watcher::run(
            ssh::Ssh { host },
            Duration::from_secs(poll_secs),
            cfg.include,
            cfg.exclude,
            ev_tx,
            cmd_rx,
        )
    });

    if let Err(e) = tui::run(host_tui, cfg.view, cfg.log_level, ev_rx, cmd_tx) {
        eprintln!("wicket: {e}");
        std::process::exit(1);
    }
}
