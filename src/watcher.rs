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
    /// set when the last add_forward attempt failed; row shows a warning
    pub error: Option<String>,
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

/// how long to wait before retrying a failed forward
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// initial delay between failed master restarts; doubles per failure
const MASTER_RETRY_MIN: Duration = Duration::from_secs(5);
/// cap for the master restart backoff
const MASTER_RETRY_MAX: Duration = Duration::from_secs(300);

/// exponential backoff with jitter for the given consecutive-failure count
fn master_backoff(failures: u32) -> Duration {
    let shift = failures.min(6); // 5s * 2^6 = 320s > cap; clamp before shifting
    let base = MASTER_RETRY_MIN.as_secs() << shift;
    let base = base.min(MASTER_RETRY_MAX.as_secs());
    // small jitter: ±10% so concurrent restarts don't lockstep
    let jitter = (rand_u32() as u64 % (base / 10 + 1)) as i64 - (base as i64 / 20);
    Duration::from_secs((base as i64 + jitter).max(1) as u64)
}

/// tiny xorshift PRNG seeded from the address of a local — plenty for jitter
fn rand_u32() -> u32 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut h = RandomState::new().build_hasher();
    h.write_u32(0x9e3779b9);
    (h.finish() & 0xffff_ffff) as u32
}

pub fn run(ssh: Ssh, poll: Duration, tx: Sender<Event>, rx: Receiver<Command>) {
    let mut registry: BTreeMap<u16, Forward> = BTreeMap::new();
    let mut paused = false;
    let mut last_poll_error: Option<Instant> = None;
    let mut master_failures: u32 = 0;
    let mut next_master_attempt: Option<Instant> = None;

    let _ = tx.send(Event::Log(
        Level::Info,
        format!(
            "watching {} (poll {}s) — forwards survive Ctrl-C via ControlPersist",
            ssh.host,
            poll.as_secs()
        ),
    ));

    // reconcile stale state: OpenSSH offers no way to list a master's
    // forwards, so closing any existing master tears down ALL of them —
    // including orphans from unclean exits. The poll loop below then
    // re-forwards whatever is actually listening, from a clean slate.
    ssh.exit_master();
    let _ = tx.send(Event::Log(
        Level::Debug,
        "reconciled: closed any pre-existing master and its forwards".into(),
    ));

    loop {
        // wait for a command, or time out into a tick
        match rx.recv_timeout(poll) {
            Ok(cmd) => process_command(
                &ssh,
                &tx,
                &mut paused,
                &mut registry,
                &mut master_failures,
                &mut next_master_attempt,
                cmd,
            ),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        // drain anything queued while we were busy
        while let Ok(cmd) = rx.try_recv() {
            process_command(
                &ssh,
                &tx,
                &mut paused,
                &mut registry,
                &mut master_failures,
                &mut next_master_attempt,
                cmd,
            );
        }

        if paused {
            continue;
        }

        // --- master ---
        if next_master_attempt.is_some_and(|t| t > Instant::now()) {
            continue;
        }
        if !ssh.check_master() {
            let _ = tx.send(Event::Master(false));
            registry.clear();
            let _ = tx.send(Event::Snapshot(registry.values().cloned().collect()));
            if master_failures == 0 {
                let _ = tx.send(Event::Log(
                    Level::Warn,
                    "master down — restarting and re-forwarding everything".into(),
                ));
            }
            match ssh.start_master() {
                Ok(()) => {
                    master_failures = 0;
                    next_master_attempt = None;
                    let _ = tx.send(Event::Master(true));
                }
                Err(e) => {
                    master_failures += 1;
                    let delay = master_backoff(master_failures);
                    next_master_attempt = Some(Instant::now() + delay);
                    let _ = tx.send(Event::Log(
                        Level::Debug,
                        format!("master failed ({e}), retry in {}s", delay.as_secs()),
                    ));
                    continue;
                }
            }
        } else {
            master_failures = 0;
            next_master_attempt = None;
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
                    let retry_due = registry.get(&p).map_or(true, |f| {
                        f.error.is_some() && f.since.elapsed() >= RETRY_AFTER
                    });
                    if registry.contains_key(&p) && !retry_due {
                        continue;
                    }
                    if ssh.add_forward(p) {
                        registry.insert(
                            p,
                            Forward {
                                port: p,
                                since: Instant::now(),
                                error: None,
                            },
                        );
                        let _ = tx.send(Event::Log(
                            Level::Info,
                            format!("forwarded   :{p}   (localhost:{p} -> {}:{p})", ssh.host),
                        ));
                        changed = true;
                    } else {
                        let first = !registry.contains_key(&p);
                        registry.insert(
                            p,
                            Forward {
                                port: p,
                                since: Instant::now(),
                                error: Some("add_forward failed".into()),
                            },
                        );
                        if first {
                            let _ = tx.send(Event::Log(
                                Level::Warn,
                                format!(
                                    "⚠ :{p}   forward failed — retrying every {}s",
                                    RETRY_AFTER.as_secs()
                                ),
                            ));
                        } else {
                            let _ = tx.send(Event::Log(
                                Level::Debug,
                                format!("⚠ :{p}   forward retry failed"),
                            ));
                        }
                        changed = true;
                    }
                }

                let gone: Vec<u16> = registry
                    .keys()
                    .copied()
                    .filter(|p| !ports.contains(p))
                    .collect();
                for p in gone {
                    // a port with a recorded error may never have been
                    // forwarded, so remove it even if cancel fails
                    let had_error = registry.get(&p).and_then(|f| f.error.as_ref()).is_some();
                    if ssh.cancel_forward(p) || had_error {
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
    master_failures: &mut u32,
    next_master_attempt: &mut Option<Instant>,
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
            // manual restarts reset the backoff so they take effect now
            *master_failures = 0;
            *next_master_attempt = None;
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
            let had_error = registry.get(&port).and_then(|f| f.error.as_ref()).is_some();
            if registry.contains_key(&port) && (ssh.cancel_forward(port) || had_error) {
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
