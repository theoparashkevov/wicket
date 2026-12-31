mod askpass;
mod clipboard;
mod config;
mod explorer;
mod process;
mod ssh;
mod sshconfig;
mod tui;
mod update;
mod watcher;

use std::sync::mpsc::{channel, Sender};
use std::thread;
use std::time::Duration;

const USAGE: &str = "wicket — auto SSH port-forwarding TUI (VS Code Remote-style)

USAGE:
    wicket [HOST]... [OPTIONS]

HOSTS:
    positional ssh-config aliases to watch (same as repeatable --host)

OPTIONS:
    --host <alias>      ssh config alias to watch (repeatable)
    --poll <seconds>    seconds between listener scans [default: 5]
    --headless          no TUI: log to stdout, run until killed
                        (for systemd/tmux; forwards survive via ControlPersist)
    -h, --help          print this help
    --version           print version

Hosts must exist in ~/.ssh/config with ControlMaster/ControlPath configured.
Multiple hosts can be watched at once; all forwards appear in one list.
With no host given, wicket opens the ~/.ssh/config host browser to pick one.

ENVIRONMENT:
    XDG_CONFIG_HOME     config root (fallback ~/.config)
    XDG_STATE_HOME      state/log root (fallback ~/.local/state)";

fn fail(msg: &str) -> ! {
    eprintln!("wicket: {msg}\n\n{USAGE}");
    std::process::exit(2);
}

/// Aliases in ~/.ssh/config whose Host pattern matches the import glob.
fn sshconfig_import_matches(pattern: &str) -> Vec<String> {
    sshconfig::parse()
        .into_iter()
        .filter(|h| sshconfig::glob_match(pattern, &h.alias))
        .map(|h| h.alias)
        .collect()
}

fn print_usage() {
    println!("{USAGE}");
    println!();
    println!("CONFIG FILE: {}", config::path().display());
    println!("  keys: host, hosts, import, poll, per-host poll/bind/map/remote/dynamic,",);
    println!("        include, exclude, forward_always, notify, icons, auto_update,",);
    println!("        view_titles, log_level, askpass_max");
    println!();
    println!("LOG FILES: {}", config::log_dir().display());
    println!("  session: wicket-YYYYMMDDHHMMSS.log (resumed per local calendar day)");
    println!("  every log line is mirrored here in both TUI and headless mode");
    println!();
    println!("STATE DIR: {}", config::log_dir().display());
    println!("  actions        usage-ranked suggestion counts");
    println!("  update         skipped update version");
    println!();
    println!("EXAMPLES:");
    println!("  wicket dev-box");
    println!("  wicket --host dev-box --host prod --poll 3");
    println!("  wicket --headless");
}

/// parse CLI args (without argv[0]); Err carries the message for `fail`
fn parse_args_from(args: &[String]) -> Result<(Vec<String>, Option<u64>, bool), String> {
    let mut hosts: Vec<String> = Vec::new();
    let mut poll_secs: Option<u64> = None;
    let mut headless = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--headless" => headless = true,
            "--host" => {
                i += 1;
                let v = args
                    .get(i)
                    .map(String::as_str)
                    .filter(|v| !v.starts_with('-'))
                    .ok_or("--host requires a value")?;
                hosts.push(v.to_string());
            }
            "--poll" => {
                i += 1;
                let v = args.get(i).ok_or("--poll requires a value")?;
                poll_secs = Some(
                    v.parse()
                        .map_err(|_| "--poll must be a positive integer".to_string())?,
                );
            }
            other if other.starts_with('-') => return Err(format!("unknown flag `{other}`")),
            other => hosts.push(other.to_string()),
        }
        i += 1;
    }

    hosts.dedup();
    Ok((hosts, poll_secs, headless))
}

fn parse_args() -> (Vec<String>, Option<u64>, bool) {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // help/version exit before validation, same as before
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_usage();
        std::process::exit(0);
    }
    if args.iter().any(|a| a == "--version") {
        println!("wicket {}", env!("CARGO_PKG_VERSION"));
        std::process::exit(0);
    }
    match parse_args_from(&args) {
        Ok(parsed) => parsed,
        Err(msg) => fail(&msg),
    }
}

fn main() {
    // hidden re-entry point: the askpass wrapper script (installed next to
    // the socket by install_helper) re-execs us as
    // `wicket --askpass <prompt>` when ssh needs a password / key passphrase
    // — ssh itself never passes a flag, only the prompt. Must run before
    // any terminal setup.
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.first().map(String::as_str) == Some("--askpass") {
        std::process::exit(askpass::run_helper(&argv[1..].join(" ")));
    }

    let cfg = config::load();

    // precedence: CLI flags > config file; with no host anywhere the TUI
    // opens the ~/.ssh/config host browser instead of failing
    let (cli_hosts, cli_poll, headless) = parse_args();
    let (mut hosts, start_in_browser) = if !cli_hosts.is_empty() {
        (cli_hosts, false)
    } else if !cfg.hosts.is_empty() {
        (cfg.hosts.clone(), false)
    } else if let Some(h) = &cfg.host {
        (vec![h.clone()], false)
    } else if headless {
        fail("no host given — pass it as an argument, --host, or set `host`/`hosts` in the config")
    } else {
        (Vec::new(), true)
    };
    let poll_secs = cli_poll.or(cfg.poll_secs).unwrap_or(5);
    let global_poll = Duration::from_secs(poll_secs);
    let default_view = cfg.view.clone();
    let default_level = cfg.log_level.clone();

    // `import = "pattern"` pulls matching ~/.ssh/config aliases into the
    // watched host set, on top of any explicitly given hosts
    if let Some(pat) = &cfg.import {
        for entry in sshconfig_import_matches(pat) {
            if !hosts.contains(&entry) {
                hosts.push(entry);
            }
        }
    }

    let (ev_tx, ev_rx) = channel::<watcher::Event>();
    let mut cmd_txs: Vec<(String, Sender<watcher::Command>)> = Vec::new();

    // update checker/installer: thread spawning stays in main
    let update_tx = ev_tx.clone();
    let exe_path = std::env::current_exe().unwrap_or_default();
    let spawn_update = move |release: Option<update::Release>| {
        let tx = update_tx.clone();
        let exe = exe_path.clone();
        std::thread::spawn(move || match release {
            Some(r) => update::install_once(r, update::default_fetch(), exe, &tx),
            None => update::check_once(update::default_fetch(), &tx),
        });
    };
    if cfg.auto_update {
        spawn_update(None);
    }

    // local port explorer scanner (thread spawning stays in main)
    let local_ports_tx = ev_tx.clone();
    std::thread::spawn(move || crate::explorer::run_local_scanner(local_ports_tx));

    if !headless {
        // bring up the askpass socket BEFORE any watcher spawns ssh, so the
        // SSH_ASKPASS env (set here, read by ssh.rs) is inherited; password /
        // key-passphrase prompts then reach the TUI popup
        let sock_path = askpass::socket_path();
        if let Some(parent) = sock_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::remove_file(&sock_path); // stale socket from a previous run
        if let Ok(listener) = std::os::unix::net::UnixListener::bind(&sock_path) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
            std::env::set_var(askpass::SOCK_ENV, &sock_path);
            if let Some(helper) = askpass::install_helper() {
                std::env::set_var(askpass::HELPER_ENV, helper);
            }
            let accept_tx = ev_tx.clone();
            std::thread::spawn(move || askpass::serve(listener, accept_tx));
        }
    }

    // spawner shared by startup wiring and the TUI's host browser (Enter);
    // thread spawning stays here in main per the architecture rules
    let spawn_ev_tx = ev_tx.clone();
    let spawn_host = move |host: String| -> Option<Sender<watcher::Command>> {
        // precedence: CLI --poll > per-host config > global config > 5s
        let poll = match cli_poll {
            Some(s) => Duration::from_secs(s),
            None => cfg
                .host_poll
                .get(&host)
                .copied()
                .map(Duration::from_secs)
                .unwrap_or(global_poll),
        };
        let opts = watcher::FwdOptions {
            bind: cfg
                .host_bind
                .get(&host)
                .cloned()
                .unwrap_or_else(|| "127.0.0.1".into()),
            map: cfg.host_map.get(&host).cloned().unwrap_or_default(),
        };
        let (cmd_tx, cmd_rx) = channel::<watcher::Command>();
        let ev_tx = spawn_ev_tx.clone();
        let include = cfg.include.clone();
        let exclude = cfg.exclude.clone();
        let forward_always = cfg.forward_always.clone();
        let remote = cfg.host_remote.get(&host).cloned().unwrap_or_default();
        let dynamic = cfg.host_dynamic.get(&host).cloned().unwrap_or_default();
        let notify = cfg.notify;
        thread::spawn(move || {
            watcher::run(
                ssh::Ssh { host },
                watcher::Settings {
                    poll,
                    opts,
                    include,
                    exclude,
                    forward_always,
                    remote,
                    dynamic,
                    notify,
                    cli_poll,
                },
                ev_tx,
                cmd_rx,
            )
        });
        Some(cmd_tx)
    };
    let spawn_host = spawn_host;

    for host in hosts {
        if let Some(tx) = spawn_host(host.clone()) {
            cmd_txs.push((host, tx));
        }
    }

    // drop the extra sender so the TUI's channel closes when all watchers end
    drop(ev_tx);

    if headless {
        // no TUI: hold the command senders (dropping them would disconnect
        // the watchers) and print log events to stdout until killed; lines
        // are also mirrored to the state-dir log file
        let _keep = cmd_txs;
        let mut log_file = config::open_log_file();
        loop {
            match ev_rx.recv() {
                Ok(watcher::Event::Update(status)) => {
                    println!("[{}] [update] {:?}", tui::fmt_time(), status);
                }
                Ok(watcher::Event::Log(host, level, msg)) => {
                    let line = format!("[{}] [{host}] {}: {msg}", tui::fmt_time(), level.label());
                    println!("{line}");
                    if let Some((_, f)) = log_file.as_mut() {
                        use std::io::Write;
                        let _ = writeln!(f, "{line}");
                    }
                }
                Ok(_) => {}
                Err(_) => return, // all watchers gone
            }
        }
    }

    if let Err(e) = tui::run(
        default_view,
        default_level,
        start_in_browser,
        ev_rx,
        cmd_txs,
        spawn_host,
        spawn_update,
    ) {
        eprintln!("wicket: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::parse_args_from;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn positional_hosts_and_defaults() {
        let (hosts, poll, headless) = parse_args_from(&args(&["dev-a", "dev-b"])).unwrap();
        assert_eq!(hosts, vec!["dev-a", "dev-b"]);
        assert_eq!(poll, None);
        assert!(!headless);
    }

    #[test]
    fn host_flag_is_repeatable_and_mixes_with_positionals() {
        let (hosts, _, _) =
            parse_args_from(&args(&["dev-a", "--host", "dev-b", "--host", "dev-c"])).unwrap();
        assert_eq!(hosts, vec!["dev-a", "dev-b", "dev-c"]);
    }

    #[test]
    fn duplicate_hosts_are_deduped() {
        let (hosts, _, _) = parse_args_from(&args(&["dev-a", "--host", "dev-a", "dev-a"])).unwrap();
        assert_eq!(hosts, vec!["dev-a"]);
    }

    #[test]
    fn poll_parses_and_rejects_garbage() {
        let (_, poll, _) = parse_args_from(&args(&["h", "--poll", "10"])).unwrap();
        assert_eq!(poll, Some(10));
        assert!(parse_args_from(&args(&["h", "--poll", "abc"])).is_err());
        assert!(parse_args_from(&args(&["h", "--poll", "-5"])).is_err());
        assert!(parse_args_from(&args(&["h", "--poll"])).is_err());
    }

    #[test]
    fn host_flag_requires_a_value_and_rejects_flags_as_values() {
        assert!(parse_args_from(&args(&["--host"])).is_err());
        assert!(parse_args_from(&args(&["--host", "--poll"])).is_err());
    }

    #[test]
    fn unknown_flags_are_rejected() {
        let err = parse_args_from(&args(&["--bogus"])).unwrap_err();
        assert!(err.contains("unknown flag `--bogus`"));
    }

    #[test]
    fn headless_flag_parses_anywhere() {
        let (_, _, headless) = parse_args_from(&args(&["--headless", "h"])).unwrap();
        assert!(headless);
        let (hosts, _, headless) = parse_args_from(&args(&["h", "--headless"])).unwrap();
        assert!(headless);
        assert_eq!(hosts, vec!["h"]);
    }

    #[test]
    fn empty_args_mean_no_hosts() {
        let (hosts, poll, headless) = parse_args_from(&[]).unwrap();
        assert!(hosts.is_empty());
        assert_eq!(poll, None);
        assert!(!headless);
    }
}
