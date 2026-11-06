//! Watcher state machine: owns master connection + forward registry.
//!
//! Events flow to the TUI; commands flow back. The loop is interruptible:
//! commands are processed immediately, ticks happen on a poll timeout.

use crate::ssh::Ssh;
use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Forward {
    pub port: u16,
    pub since: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Level {
    Debug,
    Info,
    Warn,
}

pub enum Event {
    Log(Level, String),
    Snapshot(Vec<Forward>),
    Master(bool),
}

pub enum Command {
    RestartMaster,
    Drop(u16),
    TogglePause,
}

pub fn run(ssh: Ssh, poll: Duration, tx: Sender<Event>, rx: Receiver<Command>) {
    let mut registry: BTreeMap<u16, Forward> = BTreeMap::new();
    let mut paused = false;
    let mut last_poll_error: Option<Instant> = None;

    let _ = tx.send(Event::Log(
        Level::Info,
        format!(
            "watching {} (poll {}s) — forwards survive Ctrl-C via ControlPersist",
            ssh.host,
            poll.as_secs()
        ),
    ));

    loop {
        // wait for a command, or time out into a tick
        match rx.recv_timeout(poll) {
            Ok(cmd) => process_command(&ssh, &tx, &mut paused, &mut registry, cmd),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        // drain anything queued while we were busy
        while let Ok(cmd) = rx.try_recv() {
            process_command(&ssh, &tx, &mut paused, &mut registry, cmd);
        }

        if paused {
            continue;
        }

        // --- master ---
        if !ssh.check_master() {
            let _ = tx.send(Event::Master(false));
            registry.clear();
            let _ = tx.send(Event::Snapshot(registry.values().cloned().collect()));
            let _ = tx.send(Event::Log(
                Level::Warn,
                "master down — restarting and re-forwarding everything".into(),
            ));
            match ssh.start_master() {
                Ok(()) => {
                    let _ = tx.send(Event::Master(true));
                }
                Err(e) => {
                    let _ = tx.send(Event::Log(
                        Level::Warn,
                        format!("master failed ({e}), retry in {}s", poll.as_secs()),
                    ));
                    continue;
                }
            }
        } else {
            let _ = tx.send(Event::Master(true));
        }

        // --- poll listeners, diff, act ---
        match ssh.remote_listeners() {
            Some(socks) => {
                last_poll_error = None;
                let ports: Vec<u16> = socks
                    .iter()
                    .filter_map(|s| s.rsplit(':').next()?.parse::<u16>().ok())
                    .filter(|&p| p != 22)
                    .collect();
                let _ = tx.send(Event::Log(
                    Level::Debug,
                    format!("poll ok — {} remote listener(s)", ports.len()),
                ));

                let mut changed = false;

                for &p in &ports {
                    if !registry.contains_key(&p) && ssh.add_forward(p) {
                        registry.insert(
                            p,
                            Forward {
                                port: p,
                                since: Instant::now(),
                            },
                        );
                        let _ = tx.send(Event::Log(
                            Level::Info,
                            format!("forwarded   :{p}   (localhost:{p} -> {}:{p})", ssh.host),
                        ));
                        changed = true;
                    }
                }

                let gone: Vec<u16> = registry
                    .keys()
                    .copied()
                    .filter(|p| !ports.contains(p))
                    .collect();
                for p in gone {
                    if ssh.cancel_forward(p) {
                        registry.remove(&p);
                        let _ = tx.send(Event::Log(
                            Level::Info,
                            format!("dropped     :{p}   (app no longer listening)"),
                        ));
                        changed = true;
                    }
                }

                if changed {
                    let _ = tx.send(Event::Snapshot(registry.values().cloned().collect()));
                }
            }
            None => {
                if last_poll_error.map_or(true, |t| t.elapsed() > Duration::from_secs(30)) {
                    let _ = tx.send(Event::Log(
                        Level::Warn,
                        "poll failed — is the host reachable? (retrying)".into(),
                    ));
                    last_poll_error = Some(Instant::now());
                }
            }
        }
    }
}

fn process_command(
    ssh: &Ssh,
    tx: &Sender<Event>,
    paused: &mut bool,
    registry: &mut BTreeMap<u16, Forward>,
    cmd: Command,
) {
    match cmd {
        Command::TogglePause => {
            *paused = !*paused;
            let _ = tx.send(Event::Log(
                Level::Info,
                if *paused {
                    "paused".into()
                } else {
                    "resumed".into()
                },
            ));
        }
        Command::RestartMaster => {
            let _ = tx.send(Event::Log(Level::Info, "restarting master…".into()));
            ssh.exit_master();
            registry.clear();
            let _ = tx.send(Event::Snapshot(registry.values().cloned().collect()));
            match ssh.start_master() {
                Ok(()) => {
                    let _ = tx.send(Event::Master(true));
                    let _ = tx.send(Event::Log(
                        Level::Info,
                        "master up — re-forwarding everything".into(),
                    ));
                }
                Err(e) => {
                    let _ = tx.send(Event::Master(false));
                    let _ = tx.send(Event::Log(Level::Warn, format!("master failed: {e}")));
                }
            }
        }
        Command::Drop(port) => {
            if registry.contains_key(&port) && ssh.cancel_forward(port) {
                registry.remove(&port);
                let _ = tx.send(Event::Log(
                    Level::Info,
                    format!("dropped     :{port}   (manual)"),
                ));
                let _ = tx.send(Event::Snapshot(registry.values().cloned().collect()));
            }
        }
    }
}
