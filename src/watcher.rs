//! Watcher state machine: owns master connection + forward registry.
//!
//! Events flow to the TUI; commands flow back. The loop is interruptible:
//! commands are processed immediately, ticks happen on a poll timeout.

use crate::ssh::Ssh;
use crate::sshconfig;
use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Forward {
    /// local port the forward binds
    pub port: u16,
    /// remote port on the host (defaults to `port` when unmapped)
    pub remote: u16,
    /// local bind address
    pub bind: String,
    /// lifetime of the forward: set on first successful add, preserved
    /// across retries and master restarts
    pub since: Instant,
    /// set when the last add_forward attempt failed; row shows a warning
    pub error: Option<String>,
    /// the failure was a local port conflict ("Address already in use");
    /// not auto-retried — the user resolves it ('a' = alternate local port)
    pub conflict: bool,
    /// classified bind failure kind (None while healthy)
    pub bind_failure: Option<BindFailure>,
    /// alternate local port chosen after a conflict (None = same as `port`)
    pub alt_local: Option<u16>,
    /// total add attempts (1 = first try; >1 = retries after failures)
    pub attempts: u32,
    /// when the current error state began (None when healthy)
    pub error_since: Option<Instant>,
    /// how long the most recent cleared error lasted
    pub last_error: Option<Duration>,
    /// `-R` forward (wicket-owned or external, see `owned`)
    pub reverse: bool,
    /// `-D` SOCKS forward (addressed by its local port only)
    pub dynamic: bool,
    /// manually added `-L` forward (not culled by listener discovery)
    pub manual: bool,
    /// process listening on the target port, when the remote SSH user can
    /// see it (local forwards only)
    pub remote_proc: Option<crate::process::ProcInfo>,
    /// local processes with established connections through this forward
    pub client_procs: Vec<crate::process::ProcInfo>,
    /// details for the remote listener / local clients, index-aligned
    pub remote_details: Option<crate::process::ProcDetails>,
    pub client_details: Vec<crate::process::ProcDetails>,
    /// wicket manages this forward's lifecycle; false only for external
    /// `-R` forwards seen on the master, which are display-only
    pub owned: bool,
    /// established connections to this forward's local port (local
    /// forwards only; polled via `ss`, None when unavailable)
    pub conns: Option<usize>,
    /// cumulative bytes sent through this forward (local→remote)
    pub bytes_sent: u64,
    /// cumulative bytes received through this forward (remote→local)
    pub bytes_received: u64,
    /// current send rate in bytes/sec (None when unknown)
    pub rate_sent: Option<u64>,
    /// current receive rate in bytes/sec (None when unknown)
    pub rate_received: Option<u64>,
    /// raw spec as reported by `ssh -O forward` (reverse entries only)
    pub raw_spec: Option<String>,
}

impl Forward {
    /// the local port actually bound (alternate after a conflict)
    pub fn local_port(&self) -> u16 {
        self.alt_local.unwrap_or(self.port)
    }

    /// the `-L`/`-R`/`-D` spec for ssh: `[bind:]local:remote-host:remote`,
    /// or `[bind:]local` for dynamic forwards
    pub fn spec(&self) -> String {
        match &self.raw_spec {
            Some(s) => s.clone(),
            None if self.dynamic => format!("{}:{}", self.bind, self.local_port()),
            None => format!(
                "{}:{}:127.0.0.1:{}",
                self.bind,
                self.local_port(),
                self.remote
            ),
        }
    }

    /// whether the watcher should auto-retry this failed forward
    pub fn auto_retry(&self) -> bool {
        self.error.is_some()
            && !self.conflict
            && self.bind_failure != Some(BindFailure::PermissionDenied)
    }

    /// the ssh command a user would run to recreate this forward
    pub fn ssh_command(&self, host: &str) -> String {
        let flag = if self.reverse {
            "-R"
        } else if self.dynamic {
            "-D"
        } else {
            "-L"
        };
        format!("ssh {flag} {} {host}", self.spec())
    }
}

/// Per-host forward options derived from config.
#[derive(Clone, Debug)]
pub struct FwdOptions {
    /// local bind address for new forwards
    pub bind: String,
    /// local:remote port overrides (local 0 = identity default)
    pub map: Vec<(u16, u16)>,
}

impl Default for FwdOptions {
    fn default() -> Self {
        FwdOptions {
            bind: "127.0.0.1".into(),
            map: Vec::new(),
        }
    }
}

impl FwdOptions {
    pub fn remote_for(&self, port: u16) -> u16 {
        self.map
            .iter()
            .find(|(l, _)| *l == port)
            .map(|(_, r)| *r)
            .unwrap_or(port)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Level {
    Debug,
    Info,
    Warn,
}

impl Level {
    pub fn next(self) -> Self {
        match self {
            Level::Debug => Level::Info,
            Level::Info => Level::Warn,
            Level::Warn => Level::Debug,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Level::Debug => Level::Warn,
            Level::Info => Level::Debug,
            Level::Warn => Level::Info,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Warn => "warn",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Health {
    /// master up and listener polling works
    Up,
    /// master up but the listener poll is failing
    Degraded,
    /// master connection down (restarting with backoff)
    Down,
}

pub enum Event {
    Log(String, Level, String),
    Snapshot(String, Vec<Forward>),
    Master(String, Health),
    /// startup SSH context detection: host, inbound session description
    /// (Some when wicket runs inside SSH), master role string
    Context(String, Option<String>, String),
    /// watcher startup metadata: host, poll interval in seconds
    Meta(String, u64),
    /// hot config reload: runtime-safe keys that changed (TUI-facing)
    Config(ConfigUpdate),
    /// full listener/process table for the port explorers
    Ports(String, Vec<crate::explorer::PortEntry>),
    /// self-update status from the update checker thread
    Update(crate::update::UpdateStatus),
    /// ssh needs a secret (password / key passphrase): host, prompt, reply
    /// channel — send Some(secret) to submit, None to cancel. Emitted by the
    /// askpass bridge thread, not by watchers.
    AskPass(String, String, std::sync::mpsc::Sender<Option<String>>),
}

/// runtime-safe config changes pushed to the TUI on a hot reload;
/// a field is None when that key didn't change
#[derive(Clone, Debug, Default)]
pub struct ConfigUpdate {
    pub view: Option<String>,
    pub log_level: Option<String>,
    pub notify: Option<bool>,
    pub icons: Option<bool>,
    pub auto_update: Option<bool>,
    pub view_titles: Option<bool>,
    pub askpass_max: Option<u32>,
}

#[derive(Debug)]
pub enum Command {
    /// all commands are routed by host; watchers ignore other hosts
    RestartMaster(String),
    Drop(String, u16),
    TogglePause(String),
    /// retry a port-conflicted forward on a free alternate local port
    RetryAlt(String, u16),
    /// add a reverse forward: expose remote_port on the host, forwarding
    /// to local_port here (-R); kept up like a config `remote` entry
    AddReverse(String, u16, u16),
    /// drop a wicket-owned reverse forward by its remote port; a
    /// config-owned pair is suppressed for the rest of the session
    DropReverse(String, u16),
    /// add a dynamic (-D) SOCKS forward on `[bind:]local-port`
    AddDynamic(String, String),
    /// add a manual (-L) forward: `[bind:]local:remote-host:remote-port`
    AddLocal(String, String),
    /// drop a dynamic forward by its local port
    DropDynamic(String, u16),
    /// stop watching the host: the watcher logs, optionally cancels its
    /// -L forwards (bool), and exits; the master is left to ControlPersist
    Stop(String, bool),
    /// set desktop notifications on/off; no target — the TUI broadcasts to
    /// every host's channel and each watcher applies its own copy
    SetNotify(bool),
}

/// how long to wait before retrying a failed forward
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// does this ssh stderr mean the local port is already bound?
/// Parse a dynamic-forward spec: `[bind:]port` (bare port binds 127.0.0.1).
pub fn parse_dynamic_spec(spec: &str) -> Option<(String, u16)> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    let (bind, port) = match spec.rsplit_once(':') {
        Some((b, p)) => {
            let b = b.trim().trim_start_matches('[').trim_end_matches(']');
            (if b.is_empty() { "127.0.0.1" } else { b }, p.trim())
        }
        None => ("127.0.0.1", spec),
    };
    let port = port.parse::<u16>().ok()?;
    if port == 0 {
        return None;
    }
    Some((bind.to_string(), port))
}

/// Parse a manual -L spec: `[bind:]local:remote-host:remote-port`.
pub fn parse_local_spec(spec: &str) -> Option<(String, u16, String, u16)> {
    let spec = spec.trim();
    let parts: Vec<&str> = spec.split(':').collect();
    if parts.len() < 3 {
        return None;
    }
    let (bind, rest) = if parts.len() == 3 {
        ("127.0.0.1", &parts[..])
    } else {
        (parts[0].trim(), &parts[1..])
    };
    let local = rest.first()?.parse::<u16>().ok().filter(|p| *p > 0)?;
    let rport = rest.last()?.parse::<u16>().ok().filter(|p| *p > 0)?;
    let rhost = rest[1..rest.len() - 1].join(":");
    if rhost.is_empty() {
        return None;
    }
    Some((
        if bind.is_empty() {
            "127.0.0.1".into()
        } else {
            bind.to_string()
        },
        local,
        rhost,
        rport,
    ))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BindFailure {
    PortInUse,
    PermissionDenied,
    Remote,
    Other,
}

impl BindFailure {
    pub fn permanent(self) -> bool {
        matches!(self, BindFailure::PortInUse | BindFailure::PermissionDenied)
    }
}

#[cfg(test)]
fn is_port_conflict(stderr: &str) -> bool {
    stderr.to_lowercase().contains("already in use")
}

/// first non-empty line of ssh stderr, trimmed for display/logs
fn clean_ssh_error(stderr: &str) -> String {
    stderr
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect()
}

/// classify an `ssh -O forward` failure, preserving the raw detail separately
/// classify and, for generic "Port forwarding failed" responses, check the
/// local listener table so an in-use local port is not mistaken for remote
/// refusal (OpenSSH's multiplexed error is deliberately generic).
fn classify_with_owner(
    stderr: &str,
    local_port: u16,
) -> (BindFailure, Option<crate::process::ProcInfo>) {
    let mut kind = classify_add_error(stderr, local_port);
    let mut owner = None;
    if kind == BindFailure::Other {
        if let Some(p) = crate::process::local_port_owner(local_port) {
            kind = BindFailure::PortInUse;
            owner = Some(p);
        }
    }
    if kind == BindFailure::PortInUse {
        owner = owner.or_else(|| crate::process::local_port_owner(local_port));
    }
    (kind, owner)
}

fn classify_add_error(stderr: &str, local_port: u16) -> BindFailure {
    let lower = stderr.to_lowercase();
    if lower.contains("already in use") {
        BindFailure::PortInUse
    } else if lower.contains("permission denied")
        || lower.contains("cannot bind")
        || lower.contains("not permitted")
    {
        BindFailure::PermissionDenied
    } else if lower.contains("administratively prohibited")
        || lower.contains("forwarding is disabled")
        || lower.contains("allowtcpforwarding")
    {
        BindFailure::Remote
    } else if local_port < 1024
        && (stderr.trim().is_empty() || lower.contains("forwarding") || lower.contains("bind ["))
    {
        BindFailure::PermissionDenied
    } else {
        BindFailure::Other
    }
}

/// first locally bindable unprivileged port near `remote_port` (best-effort
/// probe; ssh does the real bind). Privileged remote ports start at 1024.
fn pick_free_port(bind: &str, remote_port: u16) -> Option<u16> {
    let start: u32 = if remote_port < 1024 {
        1024
    } else {
        remote_port as u32 + 1
    };
    (start..=65535)
        .take(200)
        .filter_map(|p| u16::try_from(p).ok())
        .find(|p| std::net::TcpListener::bind((bind, *p)).is_ok())
}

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

/// Parse `addr:port` listener lines into a sorted, deduped port list,
/// honoring include/exclude filters. Unparseable lines are ignored.
/// Rules: a non-empty include list forwards exactly those ports; otherwise
/// everything is forwarded except the excludes AND port 22 (sshd) — 22 is
/// only ever forwarded if explicitly included.
pub fn parse_ports(socks: &[String], include: &[u16], exclude: &[u16]) -> Vec<u16> {
    let mut ports: Vec<u16> = socks
        .iter()
        .filter_map(|s| s.rsplit(':').next()?.parse::<u16>().ok())
        .filter(|p| {
            if !include.is_empty() {
                include.contains(p)
            } else {
                *p != 22 && !exclude.contains(p)
            }
        })
        .collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// Pure diff between the registry and a fresh observation, where `errored`
/// lists registered ports whose last add attempt failed: those are returned
/// as candidates again so the caller can retry them. Returns (to_attempt,
/// to_drop).
fn diff_ports(registered: &[u16], errored: &[u16], observed: &[u16]) -> (Vec<u16>, Vec<u16>) {
    let to_attempt: Vec<u16> = observed
        .iter()
        .copied()
        .filter(|p| !registered.contains(p) || errored.contains(p))
        .collect();
    let to_drop: Vec<u16> = registered
        .iter()
        .copied()
        .filter(|p| !observed.contains(p))
        .collect();
    (to_attempt, to_drop)
}

/// Everything a watcher needs beyond its channels: forward options, port
/// filters, and runtime knobs. Built once in `main` (per host) and passed
/// by value into `run`.
pub struct Settings {
    pub poll: Duration,
    pub opts: FwdOptions,
    /// only forward these ports (empty = all except excludes)
    pub include: Vec<u16>,
    pub exclude: Vec<u16>,
    /// ports to forward even when no remote listener is present (pinned)
    pub forward_always: Vec<u16>,
    /// reverse forward allowlist: (remote_port, local_port) pairs to expose
    /// via -R on the remote host
    pub remote: Vec<(u16, u16)>,
    /// dynamic SOCKS forward specs (`[bind:]port`) to start automatically
    pub dynamic: Vec<String>,
    /// desktop notifications on forward add/drop
    pub notify: bool,
    // CLI --poll, if given; wins over any config reload
    pub cli_poll: Option<u64>,
}

/// a wicket-owned reverse forward entry (config `remote` allowlist or
/// added interactively from the TUI)
fn owned_reverse(remote_port: u16, local_port: u16, spec: String) -> Forward {
    Forward {
        port: remote_port,
        remote: local_port,
        bind: "0.0.0.0".into(),
        since: Instant::now(),
        error: None,
        conflict: false,
        bind_failure: None,
        alt_local: None,
        attempts: 1,
        error_since: None,
        last_error: None,
        reverse: true,
        dynamic: false,
        manual: false,
        remote_proc: None,
        client_procs: Vec::new(),
        remote_details: None,
        client_details: Vec::new(),
        owned: true,
        raw_spec: Some(spec),
        conns: None,
        bytes_sent: 0,
        bytes_received: 0,
        rate_sent: None,
        rate_received: None,
    }
}

/// combined snapshot payload: wicket-owned local forwards first,
/// then read-only reverse forwards
fn snapshot(
    registry: &BTreeMap<u16, Forward>,
    rev: &BTreeMap<String, Forward>,
    rev_owned: &BTreeMap<String, Forward>,
    dynamic: &BTreeMap<u16, Forward>,
) -> Vec<Forward> {
    registry
        .values()
        .cloned()
        .chain(dynamic.values().cloned())
        .chain(rev_owned.values().cloned())
        .chain(rev.values().cloned())
        .collect()
}

/// mutable per-loop state threaded through command handling
struct Loop {
    paused: bool,
    registry: BTreeMap<u16, Forward>,
    /// dynamic SOCKS forwards, keyed by local port
    dynamic: BTreeMap<u16, Forward>,
    /// dynamic specs added interactively this session
    user_dynamic: Vec<String>,
    /// manual -L specs added interactively this session
    user_local: Vec<String>,
    /// config dynamic specs the user dropped this session
    dynamic_suppressed: std::collections::BTreeSet<String>,
    /// reverse forwards seen on the master, keyed by raw spec; read-only
    rev: BTreeMap<String, Forward>,
    /// wicket-owned reverse forwards (config `remote` allowlist or
    /// TUI-added), keyed by raw spec
    rev_owned: BTreeMap<String, Forward>,
    /// reverse pairs added interactively (Command::AddReverse); kept up
    /// across master restarts exactly like config `remote` entries
    user_remote: Vec<(u16, u16)>,
    /// config `remote` pairs the user dropped this session; not re-added
    /// until un-dropped (AddReverse) or the watcher restarts
    rev_suppressed: std::collections::BTreeSet<(u16, u16)>,
    master_failures: u32,
    next_master_attempt: Option<Instant>,
    /// previous throughput sample for rate computation
    last_throughput: Option<(crate::ssh::ThroughputMap, Instant)>,
}

pub fn run(ssh: Ssh, mut settings: Settings, tx: Sender<Event>, rx: Receiver<Command>) {
    let host = ssh.host.clone();
    // config hot-reload: track mtime, apply runtime-safe keys on change
    let cfg_path = crate::config::path();
    let mut cfg_mtime = std::fs::metadata(&cfg_path)
        .ok()
        .and_then(|m| m.modified().ok());
    let mut last_view = None::<String>;
    let mut last_level = None::<String>;
    // the initial config value, so an unrelated file edit doesn't stomp a
    // runtime toggle made via the settings panel
    let mut last_notify = Some(settings.notify);
    let mut last_icons = None::<bool>;
    let mut last_auto_update = None::<bool>;
    let mut last_view_titles = None::<bool>;
    let mut last_askpass_max = None::<u32>;
    let mut warned_restart_keys = false;
    let mut lp = Loop {
        paused: false,
        registry: BTreeMap::new(),
        dynamic: BTreeMap::new(),
        user_dynamic: Vec::new(),
        user_local: Vec::new(),
        dynamic_suppressed: std::collections::BTreeSet::new(),
        rev: BTreeMap::new(),
        rev_owned: BTreeMap::new(),
        user_remote: Vec::new(),
        rev_suppressed: std::collections::BTreeSet::new(),
        master_failures: 0,
        next_master_attempt: None,
        last_throughput: None,
    };
    let mut last_poll_error: Option<Instant> = None;
    let mut last_conn_poll: Option<Instant> = None;

    // wicket drives everything through ControlMaster multiplexing: with no
    // ControlPath there is no master socket, every `ssh -O` fails, and the
    // loop would just restart every poll forever. Refuse loudly, once —
    // before any "watching" banner or per-setting warnings, so the log
    // never claims a host is watched when it isn't.
    if ssh.control_path().is_none() {
        let _ = tx.send(Event::Master(host.clone(), Health::Down));
        let _ = tx.send(Event::Log(
            host.clone(),
            Level::Warn,
            "no ControlMaster/ControlPath in effective ssh config — not watching; \
             add `ControlMaster auto`, `ControlPath ~/.ssh/cm-%r@%h:%p` and \
             `ControlPersist 10m` to this host's stanza in ~/.ssh/config (see README)"
                .into(),
        ));
        let _ = tx.send(Event::Snapshot(host.clone(), Vec::new()));
        return;
    }

    let _ = tx.send(Event::Log(
        host.clone(),
        Level::Info,
        format!(
            "watching — polling every {}s; forwards survive Ctrl-C via ControlPersist",
            settings.poll.as_secs()
        ),
    ));

    // --- ssh config validation (ControlPath presence already verified) ---
    let hosts_cfg = sshconfig::parse();
    match sshconfig::lookup(&hosts_cfg, &ssh.host) {
        Some(entry) => {
            for w in entry.wicket_warnings() {
                let _ = tx.send(Event::Log(host.clone(), Level::Warn, w));
            }
        }
        None => {
            let _ = tx.send(Event::Log(
                host.clone(),
                Level::Warn,
                "not found in ~/.ssh/config — is the alias a typo?".into(),
            ));
        }
    }

    // --- SSH context detection (before reconcile tears anything down) ---
    let inbound = std::env::var("SSH_CONNECTION")
        .or_else(|_| std::env::var("SSH_CLIENT"))
        .ok()
        .map(|v| {
            let mut parts = v.split_whitespace();
            match (parts.next(), parts.next()) {
                (Some(from), Some(port)) => format!("inbound SSH session from {from}:{port}"),
                _ => "inbound SSH session".to_string(),
            }
        });

    let master_role = match (ssh.control_path(), ssh.check_master()) {
        (Some(path), true) => {
            format!("master already active at {path} — startup reconcile will reset it")
        }
        (Some(path), false) => {
            let socket_exists = std::path::Path::new(&path).exists();
            if socket_exists {
                format!("stale control socket at {path} will be replaced")
            } else {
                format!("will create master ({path})")
            }
        }
        (None, _) => "no ControlPath configured — master multiplexing disabled".to_string(),
    };

    let _ = tx.send(Event::Log(
        host.clone(),
        Level::Info,
        format!(
            "ssh context: {} | {}",
            inbound.as_deref().unwrap_or("no inbound SSH session"),
            master_role
        ),
    ));
    let _ = tx.send(Event::Meta(host.clone(), settings.poll.as_secs()));
    let _ = tx.send(Event::Context(host.clone(), inbound, master_role));

    // reconcile stale state: OpenSSH offers no way to list a master's
    // forwards, so closing any existing master tears down ALL of them —
    // including orphans from unclean exits. The settings.poll loop below then
    // re-forwards whatever is actually listening, from a clean slate.
    ssh.exit_master();
    let _ = tx.send(Event::Log(
        host.clone(),
        Level::Debug,
        "reconciled: closed any pre-existing master and its forwards".into(),
    ));

    loop {
        // wait for a command, or time out into a tick
        match rx.recv_timeout(settings.poll) {
            Ok(cmd) => {
                if process_command(&ssh, &mut settings, &tx, &mut lp, cmd) {
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        // drain anything queued while we were busy
        while let Ok(cmd) = rx.try_recv() {
            if process_command(&ssh, &mut settings, &tx, &mut lp, cmd) {
                return;
            }
        }

        if lp.paused {
            continue;
        }

        // --- hot config reload (mtime-based) ---
        // Runtime-safe keys are applied in place: poll (CLI still wins),
        // include/exclude, forward_always, per-host bind/map (new forwards
        // only), per-host remote allowlist, notify, askpass_max, view and
        // log level. Only host/hosts/import still need a restart.
        let mtime = std::fs::metadata(&cfg_path)
            .ok()
            .and_then(|m| m.modified().ok());
        if mtime != cfg_mtime {
            cfg_mtime = mtime;
            let cfg = crate::config::load();
            let mut update = ConfigUpdate::default();
            // precedence: CLI --poll > per-host > global; keep current on None
            if settings.cli_poll.is_none() {
                if let Some(secs) = cfg.host_poll.get(&host).copied().or(cfg.poll_secs) {
                    if secs > 0 && Duration::from_secs(secs) != settings.poll {
                        settings.poll = Duration::from_secs(secs);
                        let _ = tx.send(Event::Meta(host.clone(), secs));
                        let _ = tx.send(Event::Log(
                            host.clone(),
                            Level::Info,
                            format!("config reloaded: poll is now {secs}s"),
                        ));
                    }
                }
            }
            if cfg.include != settings.include || cfg.exclude != settings.exclude {
                settings.include = cfg.include.clone();
                settings.exclude = cfg.exclude.clone();
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Info,
                    "config reloaded: port filters updated".into(),
                ));
            }
            if cfg.forward_always != settings.forward_always {
                settings.forward_always = cfg.forward_always.clone();
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Info,
                    "config reloaded: pinned forwards updated".into(),
                ));
            }
            // bind/map apply to NEW forwards; existing ones keep the spec
            // they were added with until re-added
            let new_bind = cfg
                .host_bind
                .get(&host)
                .cloned()
                .unwrap_or_else(|| "127.0.0.1".into());
            let new_map = cfg.host_map.get(&host).cloned().unwrap_or_default();
            if new_bind != settings.opts.bind || new_map != settings.opts.map {
                settings.opts.bind = new_bind;
                settings.opts.map = new_map;
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Info,
                    "config reloaded: bind/map updated (applies to new forwards)".into(),
                ));
            }
            // reverse allowlist: the tick's desired-set sweep adds newly
            // listed pairs and cancels delisted ones; session suppressions
            // for pairs the config no longer lists are forgotten
            let new_remote = cfg.host_remote.get(&host).cloned().unwrap_or_default();
            if new_remote != settings.remote {
                settings.remote = new_remote;
                lp.rev_suppressed.retain(|p| settings.remote.contains(p));
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Info,
                    "config reloaded: reverse forward allowlist updated".into(),
                ));
            }
            let new_dynamic = cfg.host_dynamic.get(&host).cloned().unwrap_or_default();
            if new_dynamic != settings.dynamic {
                settings.dynamic = new_dynamic;
                lp.dynamic_suppressed
                    .retain(|d| settings.dynamic.contains(d));
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Info,
                    "config reloaded: dynamic forward list updated".into(),
                ));
            }
            if last_icons != Some(cfg.icons) {
                last_icons = Some(cfg.icons);
                update.icons = Some(cfg.icons);
            }
            if last_auto_update != Some(cfg.auto_update) {
                last_auto_update = Some(cfg.auto_update);
                update.auto_update = Some(cfg.auto_update);
            }
            if last_view_titles != Some(cfg.view_titles) {
                last_view_titles = Some(cfg.view_titles);
                update.view_titles = Some(cfg.view_titles);
            }
            if last_notify != Some(cfg.notify) {
                last_notify = Some(cfg.notify);
                settings.notify = cfg.notify;
                update.notify = Some(cfg.notify);
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Info,
                    format!(
                        "config reloaded: notifications {}",
                        if cfg.notify { "on" } else { "off" }
                    ),
                ));
            }
            let am = crate::config::askpass_max(&cfg);
            if last_askpass_max != Some(am) {
                last_askpass_max = Some(am);
                update.askpass_max = Some(am);
            }
            if cfg.view.is_some() && cfg.view != last_view {
                last_view = cfg.view.clone();
                update.view = cfg.view.clone();
            }
            if cfg.log_level.is_some() && cfg.log_level != last_level {
                last_level = cfg.log_level.clone();
                update.log_level = cfg.log_level.clone();
            }
            if update.view.is_some()
                || update.log_level.is_some()
                || update.notify.is_some()
                || update.icons.is_some()
                || update.auto_update.is_some()
                || update.view_titles.is_some()
                || update.askpass_max.is_some()
            {
                let _ = tx.send(Event::Config(update));
            }
            if !warned_restart_keys {
                warned_restart_keys = true;
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Info,
                    "config reload note: host/hosts/import changes need a restart".into(),
                ));
            }
        }

        // --- master ---
        if lp.next_master_attempt.is_some_and(|t| t > Instant::now()) {
            continue;
        }
        if !ssh.check_master() {
            let _ = tx.send(Event::Master(host.clone(), Health::Down));
            lp.registry.clear();
            lp.rev.clear();
            lp.rev_owned.clear();
            lp.dynamic.clear();
            let _ = tx.send(Event::Snapshot(
                host.clone(),
                snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
            ));
            if lp.master_failures == 0 {
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Warn,
                    "master down — restarting and re-forwarding everything".into(),
                ));
            }
            match ssh.start_master() {
                Ok(()) => {
                    lp.master_failures = 0;
                    lp.next_master_attempt = None;
                    let _ = tx.send(Event::Master(host.clone(), Health::Up));
                }
                Err(e) => {
                    lp.master_failures += 1;
                    let delay = master_backoff(lp.master_failures);
                    lp.next_master_attempt = Some(Instant::now() + delay);
                    let _ = tx.send(Event::Log(
                        host.clone(),
                        Level::Debug,
                        format!("master failed ({e}), retry in {}s", delay.as_secs()),
                    ));
                    continue;
                }
            }
        } else {
            lp.master_failures = 0;
            lp.next_master_attempt = None;
        }

        // --- settings.poll listeners, diff, act ---
        match ssh.remote_listeners() {
            Some(scan) => {
                let explorer_ports = crate::explorer::scan_remote(&scan, &host);
                let _ = tx.send(Event::Ports(host.clone(), explorer_ports));
                let listeners = scan.listeners;
                last_poll_error = None;
                // health is Up only when the settings.poll succeeds; a healthy master
                // with a failing settings.poll is Degraded (set in the None arm)
                let _ = tx.send(Event::Master(host.clone(), Health::Up));
                let socks: Vec<String> = listeners.iter().map(|l| l.addr_port.clone()).collect();
                let mut listener_procs: BTreeMap<u16, crate::process::ProcInfo> = BTreeMap::new();
                let mut listener_details: BTreeMap<u16, crate::process::ProcDetails> =
                    BTreeMap::new();
                for l in &listeners {
                    if let Some(proc) = l.first_proc() {
                        if let Some(port) =
                            parse_ports(std::slice::from_ref(&l.addr_port), &[], &[])
                                .first()
                                .copied()
                        {
                            listener_procs.entry(port).or_insert_with(|| proc.clone());
                            if let Some(detail) = proc.pid.and_then(|pid| scan.details.get(&pid)) {
                                listener_details.insert(port, detail.clone());
                            }
                        }
                    }
                }
                let ports = parse_ports(&socks, &settings.include, &settings.exclude);
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Debug,
                    format!("settings.poll ok — {} remote listener(s)", ports.len()),
                ));

                let registered: Vec<u16> = lp.registry.keys().copied().collect();
                // conflicted ports wait for the user instead of hot-retrying
                let errored: Vec<u16> = lp
                    .registry
                    .values()
                    .filter(|f| f.auto_retry())
                    .map(|f| f.port)
                    .collect();
                let (mut candidates, mut gone) = diff_ports(&registered, &errored, &ports);
                // pinned (forward_always) ports: keep them as candidates even when
                // no remote listener is present yet, and never drop them from `gone`
                let pinned: Vec<u16> = settings
                    .forward_always
                    .iter()
                    .filter(|p| !ports.contains(p) && !registered.contains(p))
                    .cloned()
                    .collect();
                candidates.extend(pinned);
                candidates.sort_unstable();
                candidates.dedup();
                gone.retain(|p| !settings.forward_always.contains(p));
                gone.retain(|p| !lp.registry.get(p).is_some_and(|f| f.manual));
                let mut changed = false;

                for p in candidates {
                    let retry_due = lp.registry.get(&p).is_none_or(|f| {
                        f.auto_retry() && f.error_since.unwrap_or(f.since).elapsed() >= RETRY_AFTER
                    });
                    if lp.registry.contains_key(&p) && !retry_due {
                        continue;
                    }
                    let prev = lp.registry.get(&p);
                    let fwd = Forward {
                        port: p,
                        remote: settings.opts.remote_for(p),
                        bind: settings.opts.bind.clone(),
                        // lifetime survives retries; only a true re-add
                        // (drop then rediscovery) starts a fresh clock
                        since: prev.map_or_else(Instant::now, |f| f.since),
                        error: None,
                        conflict: false,
                        bind_failure: None,
                        alt_local: prev.and_then(|f| f.alt_local),
                        attempts: prev.map_or(1, |f| f.attempts + 1),
                        error_since: None,
                        last_error: prev.and_then(|f| f.last_error),
                        reverse: false,
                        dynamic: false,
                        manual: false,
                        remote_proc: None,
                        client_procs: Vec::new(),
                        remote_details: None,
                        client_details: Vec::new(),
                        owned: true,
                        raw_spec: None,
                        conns: None,
                        bytes_sent: prev.map_or(0, |f| f.bytes_sent),
                        bytes_received: prev.map_or(0, |f| f.bytes_received),
                        rate_sent: None,
                        rate_received: None,
                    };
                    match ssh.add_forward(&fwd.spec()) {
                        Ok(()) => {
                            let recovered = prev.and_then(|f| f.error_since).map(|t| t.elapsed());
                            let _ = tx.send(Event::Log(
                                host.clone(),
                                Level::Info,
                                format!(
                                    "forwarded   :{p}   ({}:{} -> {}:{})",
                                    fwd.bind,
                                    fwd.local_port(),
                                    ssh.host,
                                    fwd.remote
                                ),
                            ));
                            lp.registry.insert(
                                p,
                                Forward {
                                    last_error: recovered.or(fwd.last_error),
                                    ..fwd
                                },
                            );
                            if settings.notify {
                                crate::ssh::notify(
                                    &format!("wicket: {host}"),
                                    &format!("port {p} forwarded (-> {}:{})", ssh.host, fwd.remote),
                                );
                            }
                            changed = true;
                        }
                        Err(err) => {
                            let (kind, owner) = classify_with_owner(&err, fwd.local_port());
                            // privileged local ports can't bind without root:
                            // auto-map to a free unprivileged local port once
                            if kind == BindFailure::PermissionDenied
                                && fwd.local_port() < 1024
                                && fwd.alt_local.is_none()
                            {
                                if let Some(alt) = pick_free_port(&fwd.bind, p) {
                                    let mut alt_fwd = fwd.clone();
                                    alt_fwd.alt_local = Some(alt);
                                    alt_fwd.attempts += 1;
                                    if ssh.add_forward(&alt_fwd.spec()).is_ok() {
                                        let _ = tx.send(Event::Log(
                                            host.clone(),
                                            Level::Info,
                                            format!(
                                                "forwarded   :{p}   (on local :{alt}; privileged local port auto-mapped)"
                                            ),
                                        ));
                                        lp.registry.insert(p, alt_fwd);
                                        changed = true;
                                        continue;
                                    }
                                }
                            }
                            let conflict = kind == BindFailure::PortInUse;
                            let first = !lp.registry.contains_key(&p)
                                || prev.and_then(|f| f.bind_failure) != Some(kind);
                            let detail = clean_ssh_error(&err);
                            let message = match kind {
                                BindFailure::PortInUse => {
                                    let mut m = format!(
                                        "local {}:{} already in use",
                                        fwd.bind,
                                        fwd.local_port()
                                    );
                                    if let Some(o) = &owner {
                                        m.push_str(&format!(
                                            " (held by {}{})",
                                            o.name,
                                            o.pid.map(|i| format!(" pid {i}")).unwrap_or_default()
                                        ));
                                    }
                                    m
                                }
                                BindFailure::PermissionDenied => format!(
                                    "cannot bind {}:{}: {}{}",
                                    fwd.bind,
                                    fwd.local_port(),
                                    if detail.is_empty() {
                                        "permission denied"
                                    } else {
                                        &detail
                                    },
                                    if fwd.local_port() < 1024 {
                                        " (privileged port <1024)"
                                    } else {
                                        ""
                                    }
                                ),
                                BindFailure::Remote => {
                                    format!("remote refused forwarding: {detail}")
                                }
                                BindFailure::Other => format!("add_forward failed: {detail}"),
                            };
                            lp.registry.insert(
                                p,
                                Forward {
                                    error: Some(message.clone()),
                                    conflict,
                                    bind_failure: Some(kind),
                                    // keep the original error start across retries
                                    // so last_error measures the whole episode
                                    error_since: prev
                                        .and_then(|f| f.error_since)
                                        .or(Some(Instant::now())),
                                    ..fwd
                                },
                            );
                            if first {
                                let hint = match kind {
                                    BindFailure::PortInUse => {
                                        "'a' retries on a free local port, 'd' drops, or map in config"
                                    }
                                    BindFailure::PermissionDenied => {
                                        "'a' retries on an unprivileged port (>=1024), add with a high local port, or set map in config"
                                    }
                                    BindFailure::Remote => {
                                        "check AllowTcpForwarding on the remote sshd"
                                    }
                                    BindFailure::Other => "see the inspector/details for stderr",
                                };
                                let retry_note = if kind.permanent() {
                                    ""
                                } else {
                                    " — retrying every 30s"
                                };
                                let _ = tx.send(Event::Log(
                                    host.clone(),
                                    Level::Warn,
                                    format!("⚠ :{p}   {message} — {hint}{retry_note}"),
                                ));
                            }
                            changed = true;
                        }
                    }
                }

                for p in gone {
                    // a port with a recorded error may never have been
                    // forwarded, so remove it even if cancel fails
                    let had_error = lp.registry.get(&p).and_then(|f| f.error.as_ref()).is_some();
                    // entry is always in the lp.registry for `gone` ports; the
                    // fallback is a bare identity spec that simply won't match
                    let spec = lp
                        .registry
                        .get(&p)
                        .map(|f| f.spec())
                        .unwrap_or_else(|| format!("127.0.0.1:{p}:127.0.0.1:{p}"));
                    if ssh.cancel_forward(&spec) || had_error {
                        lp.registry.remove(&p);
                        let _ = tx.send(Event::Log(
                            host.clone(),
                            Level::Info,
                            format!("dropped     :{p}   (app no longer listening)"),
                        ));
                        if settings.notify {
                            crate::ssh::notify(
                                &format!("wicket: {host}"),
                                &format!("port {p} dropped (app no longer listening)"),
                            );
                        }
                        changed = true;
                    }
                }

                for fwd in lp.registry.values_mut() {
                    let want = listener_procs.get(&fwd.remote).cloned();
                    if fwd.remote_proc != want {
                        fwd.remote_proc = want;
                        changed = true;
                    }
                    let want = listener_details.get(&fwd.remote).cloned();
                    if fwd.remote_details != want {
                        fwd.remote_details = want;
                        changed = true;
                    }
                }
                if changed {
                    let _ = tx.send(Event::Snapshot(
                        host.clone(),
                        snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
                    ));
                }
            }
            None => {
                let _ = tx.send(Event::Master(host.clone(), Health::Degraded));
                if last_poll_error.is_none_or(|t| t.elapsed() > Duration::from_secs(30)) {
                    let _ = tx.send(Event::Log(
                        host.clone(),
                        Level::Warn,
                        "settings.poll failed — is the host reachable? (retrying)".into(),
                    ));
                    last_poll_error = Some(Instant::now());
                }
            }
        }

        // --- wicket-owned reverse forwards ---
        // Desired pairs = config `remote` allowlist (minus pairs the user
        // dropped this session) + interactively added pairs. Each is ensured
        // active; failures retry every tick. Added after the local forwards
        // so the master is up.
        let desired: Vec<(u16, u16)> = settings
            .remote
            .iter()
            .copied()
            .filter(|p| !lp.rev_suppressed.contains(p))
            .chain(lp.user_remote.iter().copied())
            .collect();
        for &(remote_port, local_port) in &desired {
            let spec = format!("0.0.0.0:{remote_port}:127.0.0.1:{local_port}");
            if lp.rev_owned.contains_key(&spec) {
                continue; // already active
            }
            match ssh.add_reverse_forward(&spec) {
                Ok(()) => {
                    let _ = tx.send(Event::Log(
                        host.clone(),
                        Level::Info,
                        format!(
                            "reverse fwd :{remote_port}   (0.0.0.0:{remote_port} -> 127.0.0.1:{local_port})"
                        ),
                    ));
                    lp.rev_owned
                        .insert(spec.clone(), owned_reverse(remote_port, local_port, spec));
                    let _ = tx.send(Event::Snapshot(
                        host.clone(),
                        snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
                    ));
                }
                Err(e) => {
                    let _ = tx.send(Event::Log(
                        host.clone(),
                        Level::Warn,
                        format!("reverse fwd :{remote_port} failed: {e}"),
                    ));
                }
            }
        }
        // cancel owned reverse forwards that are no longer desired
        // (delisted from the config allowlist by a hot reload)
        let stale: Vec<String> = lp
            .rev_owned
            .iter()
            .filter(|(_, f)| !desired.contains(&(f.port, f.remote)))
            .map(|(s, _)| s.clone())
            .collect();
        for spec in stale {
            let _ = ssh.cancel_reverse_forward(&spec);
            if let Some(f) = lp.rev_owned.remove(&spec) {
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Info,
                    format!("reverse fwd :{} gone (no longer configured)", f.port),
                ));
                let _ = tx.send(Event::Snapshot(
                    host.clone(),
                    snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
                ));
            }
        }

        // --- reverse forwards: read-only view of `-R` entries on the master ---
        // OpenSSH offers no uptime for these, and they may belong to other
        // tools, so wicket never adds or cancels them — it only reports.
        // Wicket-owned reverse forwards (from `remote` config) are excluded.
        if let Some(listed) = ssh.list_forwards() {
            let observed: BTreeMap<String, Forward> = listed
                .into_iter()
                .filter(|l| l.reverse && !lp.rev_owned.contains_key(&l.spec))
                .map(|l| {
                    let target_port = l
                        .target
                        .rsplit(':')
                        .next()
                        .and_then(|p| p.parse::<u16>().ok())
                        .unwrap_or(l.port);
                    (
                        l.spec.clone(),
                        Forward {
                            port: l.port,
                            remote: target_port,
                            bind: l.bind,
                            since: Instant::now(),
                            error: None,
                            conflict: false,
                            bind_failure: None,
                            alt_local: None,
                            attempts: 1,
                            error_since: None,
                            last_error: None,
                            reverse: true,
                            dynamic: false,
                            manual: false,
                            remote_proc: None,
                            client_procs: Vec::new(),
                            remote_details: None,
                            client_details: Vec::new(),
                            owned: false,
                            raw_spec: Some(l.spec),
                            conns: None,
                            bytes_sent: 0,
                            bytes_received: 0,
                            rate_sent: None,
                            rate_received: None,
                        },
                    )
                })
                .collect();
            let mut changed = false;
            for (spec, fwd) in &observed {
                if !lp.rev.contains_key(spec) {
                    let _ = tx.send(Event::Log(
                        host.clone(),
                        Level::Info,
                        format!("reverse fwd :{}   ({spec}) — external, read-only", fwd.port),
                    ));
                    changed = true;
                }
            }
            for spec in lp.rev.keys().collect::<Vec<_>>() {
                if !observed.contains_key(spec) {
                    let _ = tx.send(Event::Log(
                        host.clone(),
                        Level::Info,
                        format!("reverse fwd gone ({spec})"),
                    ));
                    changed = true;
                }
            }
            if changed || lp.rev.len() != observed.len() {
                lp.rev = observed;
                let _ = tx.send(Event::Snapshot(
                    host.clone(),
                    snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
                ));
            }
        }

        // --- wicket-owned dynamic SOCKS forwards ---
        let dyn_desired: Vec<String> = settings
            .dynamic
            .iter()
            .filter_map(|s| parse_dynamic_spec(s).map(|(b, p)| format!("{b}:{p}")))
            .filter(|s| !lp.dynamic_suppressed.contains(s))
            .chain(lp.user_dynamic.iter().cloned())
            .fold(Vec::new(), |mut acc, s| {
                if !acc.contains(&s) {
                    acc.push(s);
                }
                acc
            });
        for spec in &dyn_desired {
            let Some((bind, port)) = parse_dynamic_spec(spec) else {
                continue;
            };
            if let Some(existing) = lp.dynamic.get_mut(&port) {
                // retry failed dynamic forwards after the normal backoff
                if existing.auto_retry()
                    && existing.error_since.unwrap_or(existing.since).elapsed() >= RETRY_AFTER
                {
                    existing.attempts += 1;
                    match ssh.add_dynamic_forward(&existing.spec()) {
                        Ok(()) => {
                            existing.error = None;
                            existing.bind_failure = None;
                            existing.error_since = None;
                            let _ = tx.send(Event::Log(
                                host.clone(),
                                Level::Info,
                                format!("dynamic SOCKS :{port} recovered"),
                            ));
                            let _ = tx.send(Event::Snapshot(
                                host.clone(),
                                snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
                            ));
                        }
                        Err(e) => {
                            let (kind, owner) = classify_with_owner(&e, existing.local_port());
                            existing.conflict = kind == BindFailure::PortInUse;
                            existing.bind_failure = Some(kind);
                            let detail = clean_ssh_error(&e);
                            existing.error = Some(if let Some(o) = owner {
                                format!(
                                    "local port {} in use by {}{}: {detail}",
                                    existing.local_port(),
                                    o.name,
                                    o.pid.map(|i| format!(" pid {i}")).unwrap_or_default()
                                )
                            } else {
                                format!("{:?}: {detail}", kind)
                            });
                            existing.error_since = Some(Instant::now());
                        }
                    }
                }
                continue;
            }
            let mut fwd = Forward {
                port,
                remote: 0,
                bind: bind.clone(),
                since: Instant::now(),
                error: None,
                conflict: false,
                bind_failure: None,
                alt_local: None,
                attempts: 1,
                error_since: None,
                last_error: None,
                reverse: false,
                dynamic: true,
                manual: false,
                remote_proc: None,
                client_procs: Vec::new(),
                remote_details: None,
                client_details: Vec::new(),
                owned: true,
                raw_spec: None,
                conns: None,
                bytes_sent: 0,
                bytes_received: 0,
                rate_sent: None,
                rate_received: None,
            };
            match ssh.add_dynamic_forward(&fwd.spec()) {
                Ok(()) => {
                    let _ = tx.send(Event::Log(
                        host.clone(),
                        Level::Info,
                        format!("dynamic SOCKS :{port}   (socks5h://{bind}:{port})"),
                    ));
                }
                Err(e) => {
                    let kind = classify_add_error(&e, fwd.local_port());
                    fwd.conflict = kind == BindFailure::PortInUse;
                    fwd.bind_failure = Some(kind);
                    let detail = clean_ssh_error(&e);
                    fwd.error = Some(format!("{:?}: {detail}", kind));
                    fwd.error_since = Some(Instant::now());
                    let _ = tx.send(Event::Log(
                        host.clone(),
                        Level::Warn,
                        format!("dynamic SOCKS :{port} failed: {e}"),
                    ));
                }
            }
            lp.dynamic.insert(port, fwd);
            let _ = tx.send(Event::Snapshot(
                host.clone(),
                snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
            ));
        }
        let stale_dyn: Vec<u16> = lp
            .dynamic
            .iter()
            .filter(|(port, f)| {
                !dyn_desired
                    .iter()
                    .any(|d| parse_dynamic_spec(d) == Some((f.bind.clone(), **port)))
            })
            .map(|(p, _)| *p)
            .collect();
        for port in stale_dyn {
            if let Some(f) = lp.dynamic.remove(&port) {
                let _ = ssh.cancel_dynamic_forward(&f.spec());
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Info,
                    format!("dynamic SOCKS :{port} gone"),
                ));
                let _ = tx.send(Event::Snapshot(
                    host.clone(),
                    snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
                ));
            }
        }

        // --- manual -L forwards added this session ---
        for spec in lp.user_local.clone() {
            let Some((bind, local, _rhost, rport)) = parse_local_spec(&spec) else {
                continue;
            };
            if let Some(existing) = lp.registry.get_mut(&local) {
                if !existing.manual {
                    continue;
                }
                if existing.auto_retry()
                    && existing.error_since.unwrap_or(existing.since).elapsed() >= RETRY_AFTER
                {
                    existing.attempts += 1;
                    match ssh.add_forward(&existing.spec()) {
                        Ok(()) => {
                            existing.error = None;
                            existing.bind_failure = None;
                            existing.error_since = None;
                            let _ = tx.send(Event::Log(
                                host.clone(),
                                Level::Info,
                                format!("manual forward :{local} recovered"),
                            ));
                            let _ = tx.send(Event::Snapshot(
                                host.clone(),
                                snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
                            ));
                        }
                        Err(e) => {
                            let (kind, owner) = classify_with_owner(&e, existing.local_port());
                            existing.conflict = kind == BindFailure::PortInUse;
                            existing.bind_failure = Some(kind);
                            let detail = clean_ssh_error(&e);
                            existing.error = Some(if let Some(o) = owner {
                                format!(
                                    "local port {} in use by {}{}: {detail}",
                                    existing.local_port(),
                                    o.name,
                                    o.pid.map(|i| format!(" pid {i}")).unwrap_or_default()
                                )
                            } else {
                                format!("{:?}: {detail}", kind)
                            });
                            existing.error_since = Some(Instant::now());
                        }
                    }
                }
                continue;
            }
            let mut fwd = Forward {
                port: local,
                remote: rport,
                bind: bind.clone(),
                since: Instant::now(),
                error: None,
                conflict: false,
                bind_failure: None,
                alt_local: None,
                attempts: 1,
                error_since: None,
                last_error: None,
                reverse: false,
                dynamic: false,
                manual: true,
                remote_proc: None,
                client_procs: Vec::new(),
                remote_details: None,
                client_details: Vec::new(),
                owned: true,
                raw_spec: None,
                conns: None,
                bytes_sent: 0,
                bytes_received: 0,
                rate_sent: None,
                rate_received: None,
            };
            match ssh.add_forward(&fwd.spec()) {
                Ok(()) => {
                    let _ = tx.send(Event::Log(
                        host.clone(),
                        Level::Info,
                        format!("forwarded   :{local}   (manual -L {spec})"),
                    ));
                }
                Err(e) => {
                    let (kind, owner) = classify_with_owner(&e, fwd.local_port());
                    fwd.conflict = kind == BindFailure::PortInUse;
                    fwd.bind_failure = Some(kind);
                    let detail = clean_ssh_error(&e);
                    fwd.error = Some(if let Some(o) = owner {
                        format!(
                            "local port {} already in use by {}{}",
                            fwd.local_port(),
                            o.name,
                            o.pid.map(|i| format!(" pid {i}")).unwrap_or_default()
                        )
                    } else {
                        format!("{:?}: {detail}", kind)
                    });
                    fwd.error_since = Some(Instant::now());
                    let _ = tx.send(Event::Log(
                        host.clone(),
                        Level::Warn,
                        format!("manual forward :{local} failed: {e}"),
                    ));
                }
            }
            lp.registry.insert(local, fwd);
            let _ = tx.send(Event::Snapshot(
                host.clone(),
                snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
            ));
        }

        // --- connection counts per local forward (throttled: every 5s) ---
        if last_conn_poll.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
            last_conn_poll = Some(Instant::now());
            if let Some(counts) = crate::ssh::local_conn_counts() {
                let procs = crate::process::local_client_procs();
                let mut changed = false;
                for fwd in lp.registry.values_mut().chain(lp.dynamic.values_mut()) {
                    let n = counts.get(&fwd.local_port()).copied().unwrap_or(0);
                    if fwd.conns != Some(n) {
                        fwd.conns = Some(n);
                        changed = true;
                    }
                    let known = procs
                        .as_ref()
                        .and_then(|m| m.get(&fwd.local_port()).cloned())
                        .unwrap_or_default();
                    let want: Vec<crate::process::ProcInfo> =
                        known.iter().map(|k| k.info.clone()).collect();
                    let want_details: Vec<crate::process::ProcDetails> =
                        known.iter().map(|k| k.details.clone()).collect();
                    if fwd.client_procs != want {
                        fwd.client_procs = want;
                        changed = true;
                    }
                    if fwd.client_details != want_details {
                        fwd.client_details = want_details;
                        changed = true;
                    }
                }
                if changed {
                    let _ = tx.send(Event::Snapshot(
                        host.clone(),
                        snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
                    ));
                }
            }
        }

        // --- throughput counters per local forward (throttled: every 2s) ---
        let throughput_due = lp
            .last_throughput
            .as_ref()
            .is_none_or(|(_, t)| t.elapsed() >= Duration::from_secs(2));
        if throughput_due {
            let now = Instant::now();
            if let Some(sample) = crate::ssh::local_throughput() {
                let mut changed = false;
                if let Some((prev, prev_t)) = lp.last_throughput.take() {
                    let dt = now.duration_since(prev_t).as_secs_f64();
                    if dt > 0.0 {
                        for fwd in lp.registry.values_mut().chain(lp.dynamic.values_mut()) {
                            let port = fwd.local_port();
                            let (sent, recv) = sample.get(&port).copied().unwrap_or((0, 0));
                            let (prev_sent, prev_recv) = prev.get(&port).copied().unwrap_or((0, 0));
                            // only count positive deltas (counter reset on reconnect)
                            let d_sent = sent.saturating_sub(prev_sent);
                            let d_recv = recv.saturating_sub(prev_recv);
                            fwd.bytes_sent = sent;
                            fwd.bytes_received = recv;
                            let new_rate_sent = (d_sent as f64 / dt) as u64;
                            let new_rate_recv = (d_recv as f64 / dt) as u64;
                            if fwd.rate_sent != Some(new_rate_sent)
                                || fwd.rate_received != Some(new_rate_recv)
                            {
                                fwd.rate_sent = Some(new_rate_sent);
                                fwd.rate_received = Some(new_rate_recv);
                                changed = true;
                            }
                        }
                    }
                } else {
                    // first sample: just store it, no rates yet
                    for fwd in lp.registry.values_mut() {
                        let port = fwd.local_port();
                        let (sent, recv) = sample.get(&port).copied().unwrap_or((0, 0));
                        fwd.bytes_sent = sent;
                        fwd.bytes_received = recv;
                    }
                }
                lp.last_throughput = Some((sample, now));
                if changed {
                    let _ = tx.send(Event::Snapshot(
                        host.clone(),
                        snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
                    ));
                }
            }
        }
    }
}

/// returns true when the watcher should exit (Stop command)
fn process_command(
    ssh: &Ssh,
    settings: &mut Settings,
    tx: &Sender<Event>,
    lp: &mut Loop,
    cmd: Command,
) -> bool {
    let host = &ssh.host;
    match cmd {
        Command::AddLocal(target, spec) => {
            if target != *host {
                return false;
            }
            let Some((bind, local, rhost, rport)) = parse_local_spec(&spec) else {
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Warn,
                    format!("add forward: invalid spec `{spec}` (expected [bind:]local:host:port)"),
                ));
                return false;
            };
            let normalized = format!("{bind}:{local}:{rhost}:{rport}");
            if lp.user_local.contains(&normalized) {
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Warn,
                    format!("forward :{local} already active"),
                ));
            } else {
                lp.user_local.push(normalized);
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Info,
                    format!("forward :{local} requested"),
                ));
            }
        }
        Command::AddDynamic(target, spec) => {
            if target != *host {
                return false;
            }
            let Some((bind, port)) = parse_dynamic_spec(&spec) else {
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Warn,
                    format!("dynamic SOCKS: invalid spec `{spec}` (expected [bind:]port)"),
                ));
                return false;
            };
            let normalized = format!("{bind}:{port}");
            lp.dynamic_suppressed.remove(&normalized);
            if lp.dynamic.contains_key(&port) || lp.user_dynamic.contains(&normalized) {
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Warn,
                    format!("dynamic SOCKS :{port} already active"),
                ));
            } else {
                lp.user_dynamic.push(normalized);
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Info,
                    format!("dynamic SOCKS :{port} requested"),
                ));
            }
        }
        Command::DropDynamic(target, port) => {
            if target != *host {
                return false;
            }
            let Some(f) = lp.dynamic.remove(&port) else {
                return false;
            };
            let spec = f.spec();
            let _ = ssh.cancel_dynamic_forward(&spec);
            let normalized = format!("{}:{port}", f.bind);
            lp.user_dynamic.retain(|d| d != &normalized);
            if settings
                .dynamic
                .iter()
                .any(|d| parse_dynamic_spec(d).is_some_and(|(b, p)| b == f.bind && p == port))
            {
                lp.dynamic_suppressed.insert(normalized);
            }
            let _ = tx.send(Event::Log(
                host.clone(),
                Level::Info,
                format!("dropped dynamic SOCKS :{port}"),
            ));
            let _ = tx.send(Event::Snapshot(
                host.clone(),
                snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
            ));
        }
        Command::SetNotify(on) => {
            settings.notify = on;
            let _ = tx.send(Event::Log(
                host.clone(),
                Level::Info,
                if on {
                    "notifications on".into()
                } else {
                    "notifications off".into()
                },
            ));
        }
        Command::TogglePause(target) => {
            if target != *host {
                return false;
            }
            lp.paused = !lp.paused;
            let _ = tx.send(Event::Log(
                host.clone(),
                Level::Info,
                if lp.paused {
                    "paused".into()
                } else {
                    "resumed".into()
                },
            ));
        }
        Command::RestartMaster(target) => {
            if target != *host {
                return false;
            }
            // manual restarts reset the backoff so they take effect now
            lp.master_failures = 0;
            lp.next_master_attempt = None;
            let _ = tx.send(Event::Log(
                host.clone(),
                Level::Info,
                "restarting master…".into(),
            ));
            ssh.exit_master();
            lp.registry.clear();
            lp.rev.clear();
            lp.rev_owned.clear();
            lp.dynamic.clear();
            let _ = tx.send(Event::Snapshot(
                host.clone(),
                snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
            ));
            match ssh.start_master() {
                Ok(()) => {
                    let _ = tx.send(Event::Master(host.clone(), Health::Up));
                    let _ = tx.send(Event::Log(
                        host.clone(),
                        Level::Info,
                        "master up — re-forwarding everything".into(),
                    ));
                }
                Err(e) => {
                    let _ = tx.send(Event::Master(host.clone(), Health::Down));
                    let _ = tx.send(Event::Log(
                        host.clone(),
                        Level::Warn,
                        format!("master failed: {e}"),
                    ));
                }
            }
        }
        Command::RetryAlt(target, port) => {
            if target != *host {
                return false;
            }
            let (prev, is_dynamic) = match lp.registry.get(&port) {
                Some(f) => (f.clone(), false),
                None => match lp.dynamic.get(&port) {
                    Some(f) => (f.clone(), true),
                    None => return false,
                },
            };
            let bind_blocked = prev.conflict
                || prev.bind_failure == Some(BindFailure::PermissionDenied)
                || (port < 1024 && prev.error.is_some());
            if !bind_blocked {
                return false;
            }
            let Some(alt) = pick_free_port(&prev.bind, port) else {
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Warn,
                    format!("⚠ :{port}   no free local port found near :{port}"),
                ));
                return false;
            };
            let mut fwd = prev;
            fwd.alt_local = Some(alt);
            fwd.attempts += 1;
            let result = if is_dynamic {
                ssh.add_dynamic_forward(&fwd.spec())
            } else {
                ssh.add_forward(&fwd.spec())
            };
            match result {
                Ok(()) => {
                    let recovered = fwd.error_since.map(|t| t.elapsed());
                    fwd.error = None;
                    fwd.conflict = false;
                    fwd.bind_failure = None;
                    fwd.error_since = None;
                    fwd.last_error = recovered.or(fwd.last_error);
                    let _ = tx.send(Event::Log(
                        host.clone(),
                        Level::Info,
                        format!("forwarded   :{port}   (on alternate local port {alt})"),
                    ));
                    if settings.notify {
                        crate::ssh::notify(
                            &format!("wicket: {host}"),
                            &format!("port {port} forwarded on local port {alt}"),
                        );
                    }
                }
                Err(err) => {
                    let kind = classify_add_error(&err, alt);
                    fwd.bind_failure = Some(kind);
                    fwd.conflict = kind == BindFailure::PortInUse;
                    let detail = clean_ssh_error(&err);
                    fwd.error = Some(match kind {
                        BindFailure::PortInUse => format!("local port {alt} also in use"),
                        BindFailure::PermissionDenied => {
                            format!("cannot bind local port {alt}: {detail}")
                        }
                        _ => format!("add_forward failed: {detail}"),
                    });
                    let _ = tx.send(Event::Log(
                        host.clone(),
                        Level::Warn,
                        format!("⚠ :{port}   alternate port {alt} failed: {err}"),
                    ));
                }
            }
            if is_dynamic {
                lp.dynamic.insert(port, fwd);
            } else {
                lp.registry.insert(port, fwd);
            }
            let _ = tx.send(Event::Snapshot(
                host.clone(),
                snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
            ));
        }
        Command::AddReverse(target, remote_port, local_port) => {
            if target != *host {
                return false;
            }
            let pair = (remote_port, local_port);
            if lp.rev_suppressed.remove(&pair) {
                // un-drop a config-owned pair; the next tick re-adds it
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Info,
                    format!(
                        "reverse fwd :{remote_port}   re-enabled (dropped earlier this session)"
                    ),
                ));
            } else if lp.rev_owned.values().any(|f| f.port == remote_port) {
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Warn,
                    format!("reverse fwd :{remote_port}   already active"),
                ));
            } else {
                if !settings.remote.contains(&pair) && !lp.user_remote.contains(&pair) {
                    lp.user_remote.push(pair);
                }
                let spec = format!("0.0.0.0:{remote_port}:127.0.0.1:{local_port}");
                match ssh.add_reverse_forward(&spec) {
                    Ok(()) => {
                        let _ = tx.send(Event::Log(
                            host.clone(),
                            Level::Info,
                            format!(
                                "reverse fwd :{remote_port}   (0.0.0.0:{remote_port} -> 127.0.0.1:{local_port})"
                            ),
                        ));
                        lp.rev_owned
                            .insert(spec.clone(), owned_reverse(remote_port, local_port, spec));
                        let _ = tx.send(Event::Snapshot(
                            host.clone(),
                            snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
                        ));
                    }
                    Err(e) => {
                        // stays in user_remote: retried every tick, exactly
                        // like a config `remote` pair
                        let _ = tx.send(Event::Log(
                            host.clone(),
                            Level::Warn,
                            format!("reverse fwd :{remote_port} failed: {e} (retrying)"),
                        ));
                    }
                }
            }
        }
        Command::DropReverse(target, remote_port) => {
            if target != *host {
                return false;
            }
            let Some(spec) = lp
                .rev_owned
                .iter()
                .find(|(_, f)| f.port == remote_port)
                .map(|(s, _)| s.clone())
            else {
                // unknown or external reverse forward — nothing to drop
                return false;
            };
            let pair = lp
                .rev_owned
                .get(&spec)
                .map(|f| (f.port, f.remote))
                .unwrap_or((remote_port, remote_port));
            let _ = ssh.cancel_reverse_forward(&spec);
            lp.rev_owned.remove(&spec);
            if settings.remote.contains(&pair) {
                // config-owned: remember the drop so the next tick doesn't
                // immediately re-add it; a restart restores it
                lp.rev_suppressed.insert(pair);
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Info,
                    format!(
                        "dropped reverse :{remote_port}   (this session — config re-adds it on restart)"
                    ),
                ));
            } else {
                lp.user_remote.retain(|p| *p != pair);
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Info,
                    format!("dropped reverse :{remote_port}   (manual)"),
                ));
            }
            let _ = tx.send(Event::Snapshot(
                host.clone(),
                snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
            ));
        }
        Command::Stop(target, drop_forwards) => {
            if target != *host {
                return false;
            }
            if drop_forwards {
                let n = lp.registry.len();
                for f in lp.registry.values() {
                    let _ = ssh.cancel_forward(&f.spec());
                }
                let rn = lp.rev_owned.len();
                for f in lp.rev_owned.values() {
                    let _ = ssh.cancel_reverse_forward(&f.spec());
                }
                let total = n + rn;
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Info,
                    format!("disconnected — dropped {total} forward(s)"),
                ));
            } else {
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Info,
                    "disconnected — forwards left up via ControlPersist".into(),
                ));
            }
            lp.registry.clear();
            lp.rev.clear();
            lp.rev_owned.clear();
            let _ = tx.send(Event::Snapshot(host.clone(), Vec::new()));
            return true;
        }
        Command::Drop(target, port) => {
            if target != *host {
                return false;
            }
            let had_error = lp
                .registry
                .get(&port)
                .and_then(|f| f.error.as_ref())
                .is_some();
            if lp.registry.get(&port).is_some_and(|f| f.manual) {
                lp.user_local
                    .retain(|s| parse_local_spec(s).is_none_or(|(_, l, _, _)| l != port));
            }
            let spec = lp.registry.get(&port).map(|f| f.spec());
            let cancelled = spec
                .as_deref()
                .map(|s| ssh.cancel_forward(s))
                .unwrap_or(false);
            if lp.registry.contains_key(&port) && (cancelled || had_error) {
                lp.registry.remove(&port);
                let _ = tx.send(Event::Log(
                    host.clone(),
                    Level::Info,
                    format!("dropped     :{port}   (manual)"),
                ));
                // full snapshot: registry-only would hide the reverse
                // forwards until the next tick
                let _ = tx.send(Event::Snapshot(
                    host.clone(),
                    snapshot(&lp.registry, &lp.rev, &lp.rev_owned, &lp.dynamic),
                ));
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both process-spawning tests mutate PATH/FAKE_SSH_STATE, which are
    /// process-global; they must not run concurrently.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn socks(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_ports_extracts_ports() {
        let s = socks(&["127.0.0.1:8080", "0.0.0.0:3000", "[::]:9090"]);
        assert_eq!(parse_ports(&s, &[], &[]), vec![3000, 8080, 9090]);
    }

    #[test]
    fn parse_ports_skips_ssh_and_junk() {
        let s = socks(&[
            "10.0.0.1:22",
            "not-a-socket",
            ":abc",
            "127.0.0.1:22",
            ":::8000",
            "",
        ]);
        assert_eq!(parse_ports(&s, &[], &[]), vec![8000]);
    }

    #[test]
    fn parse_ports_dedups_and_sorts() {
        let s = socks(&["a:9000", "b:80", "c:9000"]);
        assert_eq!(parse_ports(&s, &[], &[]), vec![80, 9000]);
    }

    #[test]
    fn parse_ports_include_whitelists() {
        let s = socks(&["a:22", "b:3000", "c:8080"]);
        assert_eq!(parse_ports(&s, &[22, 3000], &[]), vec![22, 3000]);
    }

    #[test]
    fn parse_ports_exclude_filters() {
        let s = socks(&["a:22", "b:25", "c:3000"]);
        assert_eq!(parse_ports(&s, &[], &[25]), vec![3000]);
    }

    #[test]
    fn diff_adds_new_and_drops_gone() {
        let (add, drop) = diff_ports(&[3000, 8080], &[], &[3000, 9090]);
        assert_eq!(add, vec![9090]);
        assert_eq!(drop, vec![8080]);
    }

    #[test]
    fn diff_unchanged_is_empty() {
        let (add, drop) = diff_ports(&[3000], &[], &[3000]);
        assert!(add.is_empty());
        assert!(drop.is_empty());
    }

    #[test]
    fn diff_errored_port_is_retried() {
        // 8080 is registered but errored -> attempted again; 3000 healthy -> untouched
        let (add, drop) = diff_ports(&[3000, 8080], &[8080], &[3000, 8080]);
        assert_eq!(add, vec![8080]);
        assert!(drop.is_empty());
    }

    #[test]
    fn commands_for_other_hosts_are_ignored() {
        use std::sync::mpsc::channel;

        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // a misrouted command must never touch this watcher (race-audit
        // invariant: commands are filtered by target host)
        let dir = std::env::temp_dir().join(format!("wicket-fakessh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("ssh");
        std::fs::write(
            &bin,
            "#!/bin/sh\ncase \"$1\" in\n  -G) echo 'controlpath /tmp/fake-ctrl-%r@%h:%p' ;;\nesac\nexit 0\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let old_path = std::env::var("PATH").unwrap();
        std::env::set_var("PATH", format!("{}:{}", dir.display(), old_path));

        let (tx, rx) = channel::<Event>();
        let (cmd_tx, cmd_rx) = channel::<Command>();
        let handle = std::thread::spawn(move || {
            run(
                crate::ssh::Ssh {
                    host: "host-a".into(),
                },
                Settings {
                    poll: Duration::from_millis(50),
                    opts: FwdOptions::default(),
                    include: Vec::new(),
                    exclude: Vec::new(),
                    forward_always: Vec::new(),
                    remote: Vec::new(),
                    dynamic: Vec::new(),
                    notify: false,
                    cli_poll: None,
                },
                tx,
                cmd_rx,
            )
        });
        // give the watcher a moment to enter its loop
        std::thread::sleep(Duration::from_millis(150));
        // send commands targeted at a DIFFERENT host; the watcher must not
        // pause, restart, or otherwise act on them
        cmd_tx.send(Command::TogglePause("host-b".into())).unwrap();
        cmd_tx
            .send(Command::RestartMaster("host-b".into()))
            .unwrap();
        cmd_tx.send(Command::Drop("host-b".into(), 8080)).unwrap();
        // watcher must still be alive and responsive to its own host
        cmd_tx.send(Command::TogglePause("host-a".into())).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut saw_pause = false;
        while std::time::Instant::now() < deadline && !saw_pause {
            if let Ok(Event::Log(_, _, m)) = rx.recv_timeout(Duration::from_millis(100)) {
                if m == "paused" {
                    saw_pause = true;
                }
            }
        }
        assert!(
            saw_pause,
            "watcher ignored or died on foreign-host commands"
        );
        // SetNotify is untargeted (broadcast): the watcher applies it and
        // confirms with a log line
        cmd_tx.send(Command::SetNotify(true)).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut saw_notify = false;
        while std::time::Instant::now() < deadline && !saw_notify {
            if let Ok(Event::Log(_, _, m)) = rx.recv_timeout(Duration::from_millis(100)) {
                if m == "notifications on" {
                    saw_notify = true;
                }
            }
        }
        assert!(saw_notify, "watcher did not apply SetNotify broadcast");
        // Stop for a foreign host is ignored; Stop for our host makes the
        // watcher log and EXIT while the command channel is still alive
        cmd_tx.send(Command::Stop("host-b".into(), false)).unwrap();
        cmd_tx.send(Command::Stop("host-a".into(), false)).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut saw_stop = false;
        while std::time::Instant::now() < deadline && !saw_stop {
            if let Ok(Event::Log(_, _, m)) = rx.recv_timeout(Duration::from_millis(100)) {
                if m.contains("disconnected") {
                    saw_stop = true;
                }
            }
        }
        assert!(saw_stop, "watcher did not acknowledge Stop");
        handle.join().unwrap(); // returns only because Stop ended the loop
        drop(cmd_tx);
        std::env::set_var("PATH", old_path);
    }

    #[test]
    fn watcher_refuses_host_without_controlpath() {
        use std::sync::mpsc::channel;
        // no controlpath in `ssh -G` output → multiplexing impossible → the
        // watcher must log once, mark Down, and EXIT instead of restarting
        // every poll forever
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("wicket-fakessh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("ssh");
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let old_path = std::env::var("PATH").unwrap();
        std::env::set_var("PATH", format!("{}:{}", dir.display(), old_path));

        let (tx, rx) = channel::<Event>();
        let (cmd_tx, cmd_rx) = channel::<Command>();
        let handle = std::thread::spawn(move || {
            run(
                crate::ssh::Ssh {
                    host: "host-a".into(),
                },
                Settings {
                    poll: Duration::from_millis(50),
                    opts: FwdOptions::default(),
                    include: Vec::new(),
                    exclude: Vec::new(),
                    forward_always: Vec::new(),
                    remote: Vec::new(),
                    dynamic: Vec::new(),
                    notify: false,
                    cli_poll: None,
                },
                tx,
                cmd_rx,
            )
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut saw_refusal = false;
        let mut saw_down = false;
        while std::time::Instant::now() < deadline && !(saw_refusal && saw_down) {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Event::Log(_, _, m)) if m.contains("not watching") => saw_refusal = true,
                Ok(Event::Master(_, Health::Down)) => saw_down = true,
                _ => {}
            }
        }
        assert!(saw_refusal, "watcher did not explain the refusal");
        assert!(saw_down, "watcher did not mark the host Down");
        // thread must exit on its own (no restart loop)
        drop(cmd_tx);
        let joined = handle.join();
        assert!(joined.is_ok(), "watcher thread panicked");
        std::env::set_var("PATH", old_path);
    }

    #[test]
    fn diff_errored_but_gone_is_dropped() {
        // 8080 was registered with an error and the app is gone -> dropped;
        // 3000 is newly observed -> attempted
        let (add, drop) = diff_ports(&[8080], &[8080], &[3000]);
        assert_eq!(add, vec![3000]);
        assert_eq!(drop, vec![8080]);
    }

    /// Reconnection stress test (backlog item 26): drives the REAL watcher
    /// loop against a fake `ssh` on PATH whose master state is just a file,
    /// kills the master underneath the watcher, and asserts it recovers and
    /// re-registers the forward without duplicate state.
    #[test]
    fn watcher_recovers_from_master_death() {
        use std::sync::mpsc::channel;
        use std::time::Duration;

        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("wicket-fakessh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join("master-up");
        let _ = std::fs::remove_file(&state);
        let bin = dir.join("ssh");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
# fake ssh: master liveness == existence of $FAKE_SSH_STATE file
case "$1" in
  -O)
    case "$2" in
      check) [ -f "$FAKE_SSH_STATE" ]; exit $? ;;
      forward|cancel) exit 0 ;;
      exit) rm -f "$FAKE_SSH_STATE"; exit 0 ;;
    esac ;;
  -MNf) touch "$FAKE_SSH_STATE"; exit 0 ;;
  -G) echo "controlpath $FAKE_SSH_STATE" ;;
  -o) echo 'LISTEN 0 128 127.0.0.1:8080 0.0.0.0:* users:(("node",pid=1,fd=3))' ;;
esac
exit 0
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::env::set_var("FAKE_SSH_STATE", &state);
        let old_path = std::env::var("PATH").unwrap();
        std::env::set_var("PATH", format!("{}:{}", dir.display(), old_path));

        let (tx, rx) = channel::<Event>();
        let (cmd_tx, cmd_rx) = channel::<Command>();
        let handle = std::thread::spawn(move || {
            run(
                crate::ssh::Ssh {
                    host: "fake".into(),
                },
                Settings {
                    poll: Duration::from_millis(50),
                    opts: FwdOptions::default(),
                    include: Vec::new(),
                    exclude: Vec::new(),
                    forward_always: Vec::new(),
                    remote: Vec::new(),
                    dynamic: Vec::new(),
                    notify: false,
                    cli_poll: None,
                },
                tx,
                cmd_rx,
            )
        });

        // phase 1: initial forward comes up (snapshots before the master is
        // ready are legitimately empty — wait for the port to appear)
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut seen = false;
        while std::time::Instant::now() < deadline && !seen {
            let snap = wait_for_snapshot(&rx, Duration::from_secs(1));
            if snap.iter().any(|f| f.port == 8080) {
                seen = true;
            }
        }
        assert!(seen, "initial forward of :8080 never appeared");

        // phase 2: kill the master (stale socket, no live ssh) — watcher
        // must notice, tear down, restart, and re-forward exactly once
        std::fs::remove_file(&state).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut saw_down = false;
        let mut recovered: Option<Vec<Forward>> = None;
        while std::time::Instant::now() < deadline && recovered.is_none() {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Event::Master(_, Health::Down)) => saw_down = true,
                Ok(Event::Snapshot(_, fs)) => {
                    if saw_down && fs.iter().any(|f| f.port == 8080) {
                        recovered = Some(fs);
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(saw_down, "watcher never reported the master down");
        let snap = recovered.expect("watcher did not re-forward after recovery");
        assert!(
            state.exists(),
            "watcher never restarted the master (check→-MNf loop broken)"
        );

        // phase 3: no duplicate forwards in the recovered lp.registry
        let n = snap.iter().filter(|f| f.port == 8080).count();
        assert_eq!(n, 1, "duplicate forward state after recovery");

        drop(cmd_tx); // disconnect -> watcher loop returns
        handle.join().unwrap();

        std::env::set_var("PATH", old_path);
        std::env::remove_var("FAKE_SSH_STATE");
    }

    /// Pinned forwards (forward_always): the watcher must attempt to forward
    /// a pinned port even when the remote has no listener for it yet, and it
    /// must never drop the forward when the remote listener disappears.
    #[test]
    fn pinned_forward_attempted_and_never_dropped() {
        use std::sync::mpsc::channel;
        use std::time::Duration;

        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("wicket-fakessh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join("master-up");
        let _ = std::fs::remove_file(&state);
        let bin = dir.join("ssh");
        // fake ssh: no remote listeners (empty `-o` output), master always up
        std::fs::write(
            &bin,
            r#"#!/bin/sh
case "$1" in
  -O)
    case "$2" in
      check) exit 0 ;;
      forward|cancel) exit 0 ;;
      exit) exit 0 ;;
    esac ;;
  -MNf) exit 0 ;;
  -G) echo "controlpath $FAKE_SSH_STATE" ;;
  -o) exit 0 ;;
esac
exit 0
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::env::set_var("FAKE_SSH_STATE", &state);
        let old_path = std::env::var("PATH").unwrap();
        std::env::set_var("PATH", format!("{}:{}", dir.display(), old_path));

        let (tx, rx) = channel::<Event>();
        let (cmd_tx, cmd_rx) = channel::<Command>();
        let handle = std::thread::spawn(move || {
            run(
                crate::ssh::Ssh {
                    host: "fake".into(),
                },
                Settings {
                    poll: Duration::from_millis(50),
                    opts: FwdOptions::default(),
                    include: Vec::new(),
                    exclude: Vec::new(),
                    // port 3000 is pinned: no remote listener, must still be attempted
                    forward_always: vec![3000],
                    remote: Vec::new(),
                    dynamic: Vec::new(),
                    notify: false,
                    cli_poll: None,
                },
                tx,
                cmd_rx,
            )
        });

        // the pinned port must appear in a snapshot even though the remote
        // has no listener on 3000
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut seen = false;
        while std::time::Instant::now() < deadline && !seen {
            let snap = wait_for_snapshot(&rx, Duration::from_secs(1));
            if snap.iter().any(|f| f.port == 3000) {
                seen = true;
            }
        }
        assert!(seen, "pinned forward of :3000 never appeared in a snapshot");

        drop(cmd_tx);
        handle.join().unwrap();

        std::env::set_var("PATH", old_path);
        std::env::remove_var("FAKE_SSH_STATE");
    }

    #[test]
    fn master_backoff_grows_and_caps() {
        // base per failure count: 10, 20, 40, 80, 160, 300(cap) — jitter ±10%
        for (failures, base) in [(1, 10), (2, 20), (3, 40), (4, 80), (5, 160), (6, 300)] {
            for _ in 0..20 {
                let d = master_backoff(failures).as_secs();
                let lo = base - base / 10;
                let hi = base + base / 10;
                assert!(
                    (lo..=hi).contains(&d),
                    "backoff({failures}) = {d}, want {lo}..={hi}"
                );
            }
        }
        // far beyond the clamp the cap still holds
        for _ in 0..20 {
            let d = master_backoff(50).as_secs();
            assert!((270..=330).contains(&d), "backoff(50) = {d}");
        }
    }

    #[test]
    fn retry_alt_rebinds_conflicted_forward_on_free_port() {
        use std::sync::mpsc::channel;

        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("wicket-fakessh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("ssh");
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let old_path = std::env::var("PATH").unwrap();
        std::env::set_var("PATH", format!("{}:{}", dir.display(), old_path));

        let ssh = crate::ssh::Ssh {
            host: "host-a".into(),
        };
        let mut settings = Settings {
            poll: Duration::from_millis(50),
            opts: FwdOptions::default(),
            include: Vec::new(),
            exclude: Vec::new(),
            forward_always: Vec::new(),
            remote: Vec::new(),
            dynamic: Vec::new(),
            notify: false,
            cli_poll: None,
        };
        let (tx, rx) = channel::<Event>();
        let mut lp = Loop {
            paused: false,
            registry: BTreeMap::new(),
            dynamic: BTreeMap::new(),
            user_dynamic: Vec::new(),
            user_local: Vec::new(),
            dynamic_suppressed: std::collections::BTreeSet::new(),
            rev: BTreeMap::new(),
            rev_owned: BTreeMap::new(),
            user_remote: Vec::new(),
            rev_suppressed: std::collections::BTreeSet::new(),
            master_failures: 0,
            next_master_attempt: None,
            last_throughput: None,
        };
        lp.registry.insert(
            8080,
            Forward {
                port: 8080,
                remote: 8080,
                bind: "127.0.0.1".into(),
                since: Instant::now(),
                error: Some("local port already in use".into()),
                conflict: true,
                bind_failure: None,
                alt_local: None,
                attempts: 1,
                error_since: Some(Instant::now()),
                last_error: None,
                reverse: false,
                dynamic: false,
                manual: false,
                remote_proc: None,
                client_procs: Vec::new(),
                remote_details: None,
                client_details: Vec::new(),
                owned: true,
                conns: None,
                bytes_sent: 0,
                bytes_received: 0,
                rate_sent: None,
                rate_received: None,
                raw_spec: None,
            },
        );

        // foreign host: ignored, registry untouched
        let stop = process_command(
            &ssh,
            &mut settings,
            &tx,
            &mut lp,
            Command::RetryAlt("host-b".into(), 8080),
        );
        assert!(!stop);
        assert!(lp.registry[&8080].conflict);

        // own host: rebound on an alternate port, error cleared
        let stop = process_command(
            &ssh,
            &mut settings,
            &tx,
            &mut lp,
            Command::RetryAlt("host-a".into(), 8080),
        );
        assert!(!stop);
        let f = &lp.registry[&8080];
        assert!(!f.conflict);
        assert!(f.error.is_none());
        let alt = f.alt_local.expect("alt port assigned");
        assert!(alt > 8080);
        assert_eq!(f.spec(), format!("127.0.0.1:{alt}:127.0.0.1:8080"));
        // a snapshot with the recovered forward went out
        let saw_snapshot = std::iter::from_fn(|| rx.try_recv().ok()).any(|ev| {
            matches!(ev, Event::Snapshot(_, fs) if fs.iter().any(|f| f.alt_local == Some(alt)))
        });
        assert!(saw_snapshot, "no snapshot with the recovered forward");

        std::env::set_var("PATH", old_path);
    }

    #[test]
    fn retry_alt_without_conflict_is_a_noop() {
        use std::sync::mpsc::channel;
        let ssh = crate::ssh::Ssh {
            host: "host-a".into(),
        };
        let mut settings = Settings {
            poll: Duration::from_millis(50),
            opts: FwdOptions::default(),
            include: Vec::new(),
            exclude: Vec::new(),
            forward_always: Vec::new(),
            remote: Vec::new(),
            dynamic: Vec::new(),
            notify: false,
            cli_poll: None,
        };
        let (tx, rx) = channel::<Event>();
        let mut lp = Loop {
            paused: false,
            registry: BTreeMap::new(),
            dynamic: BTreeMap::new(),
            user_dynamic: Vec::new(),
            user_local: Vec::new(),
            dynamic_suppressed: std::collections::BTreeSet::new(),
            rev: BTreeMap::new(),
            rev_owned: BTreeMap::new(),
            user_remote: Vec::new(),
            rev_suppressed: std::collections::BTreeSet::new(),
            master_failures: 0,
            next_master_attempt: None,
            last_throughput: None,
        };
        // unknown port and non-conflicted port: nothing happens, no events
        assert!(!process_command(
            &ssh,
            &mut settings,
            &tx,
            &mut lp,
            Command::RetryAlt("host-a".into(), 9999),
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn reverse_add_drop_lifecycle() {
        use std::sync::mpsc::channel;

        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("wicket-fakessh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("ssh");
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let old_path = std::env::var("PATH").unwrap();
        std::env::set_var("PATH", format!("{}:{}", dir.display(), old_path));

        let ssh = crate::ssh::Ssh {
            host: "host-a".into(),
        };
        let mut settings = Settings {
            poll: Duration::from_millis(50),
            opts: FwdOptions::default(),
            include: Vec::new(),
            exclude: Vec::new(),
            forward_always: Vec::new(),
            remote: vec![(7000, 4000)],
            dynamic: Vec::new(), // config-owned pair
            notify: false,
            cli_poll: None,
        };
        let (tx, rx) = channel::<Event>();
        let mut lp = Loop {
            paused: false,
            registry: BTreeMap::new(),
            dynamic: BTreeMap::new(),
            user_dynamic: Vec::new(),
            user_local: Vec::new(),
            dynamic_suppressed: std::collections::BTreeSet::new(),
            rev: BTreeMap::new(),
            rev_owned: BTreeMap::new(),
            user_remote: Vec::new(),
            rev_suppressed: std::collections::BTreeSet::new(),
            master_failures: 0,
            next_master_attempt: None,
            last_throughput: None,
        };
        // the config pair is active (as the tick loop would have added it)
        let spec = "0.0.0.0:7000:127.0.0.1:4000".to_string();
        lp.rev_owned
            .insert(spec.clone(), owned_reverse(7000, 4000, spec));

        // dropping a config-owned pair cancels it and suppresses re-adds
        assert!(!process_command(
            &ssh,
            &mut settings,
            &tx,
            &mut lp,
            Command::DropReverse("host-a".into(), 7000),
        ));
        assert!(lp.rev_owned.is_empty());
        assert!(lp.rev_suppressed.contains(&(7000, 4000)));

        // adding the same pair again un-drops it (the next tick re-adds it)
        assert!(!process_command(
            &ssh,
            &mut settings,
            &tx,
            &mut lp,
            Command::AddReverse("host-a".into(), 7000, 4000),
        ));
        assert!(!lp.rev_suppressed.contains(&(7000, 4000)));

        // a user pair is added immediately and recorded for re-adds across
        // master restarts
        assert!(!process_command(
            &ssh,
            &mut settings,
            &tx,
            &mut lp,
            Command::AddReverse("host-a".into(), 9090, 3000),
        ));
        assert!(lp.user_remote.contains(&(9090, 3000)));
        let f = &lp.rev_owned["0.0.0.0:9090:127.0.0.1:3000"];
        assert!(f.reverse && f.owned);
        assert_eq!((f.port, f.remote), (9090, 3000));
        // the snapshot carried the new owned reverse forward
        let saw = std::iter::from_fn(|| rx.try_recv().ok()).any(|ev| {
            matches!(ev, Event::Snapshot(_, fs)
                if fs.iter().any(|f| f.port == 9090 && f.reverse && f.owned))
        });
        assert!(saw, "no snapshot with the added reverse forward");

        // adding the same remote port again is refused with a warning
        assert!(!process_command(
            &ssh,
            &mut settings,
            &tx,
            &mut lp,
            Command::AddReverse("host-a".into(), 9090, 1234),
        ));
        assert_eq!(lp.rev_owned.len(), 1);

        // dropping a user pair removes it everywhere but never suppresses
        // (suppression is only for config-owned pairs)
        assert!(!process_command(
            &ssh,
            &mut settings,
            &tx,
            &mut lp,
            Command::DropReverse("host-a".into(), 9090),
        ));
        assert!(lp.rev_owned.is_empty());
        assert!(!lp.user_remote.contains(&(9090, 3000)));
        assert!(!lp.rev_suppressed.contains(&(9090, 3000)));

        // foreign host: ignored entirely
        assert!(!process_command(
            &ssh,
            &mut settings,
            &tx,
            &mut lp,
            Command::AddReverse("host-b".into(), 1234, 1234),
        ));
        assert!(lp.user_remote.is_empty());

        std::env::set_var("PATH", old_path);
    }

    /// Config hot reload: editing the config file mid-run must apply the
    /// runtime-safe keys — pinned forwards appear, reverse pairs are added
    /// AND cancelled when delisted, notify flips, and the restart note
    /// fires once.
    #[test]
    fn config_hot_reload_applies_runtime_keys() {
        use std::sync::mpsc::channel;

        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("wicket-fakessh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("ssh");
        // fake ssh: master always up, no remote listeners
        std::fs::write(
            &bin,
            "#!/bin/sh\ncase \"$1\" in\n  -G) echo 'controlpath /tmp/fake-ctrl-%r@%h:%p' ;;\nesac\nexit 0\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // isolated config location so the test controls the watched file
        let cfg_home = dir.join("xdg");
        std::fs::create_dir_all(cfg_home.join("wicket")).unwrap();
        let cfg_file = cfg_home.join("wicket/config.toml");
        std::fs::write(&cfg_file, "").unwrap();
        let old_path = std::env::var("PATH").unwrap();
        let old_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        std::env::set_var("PATH", format!("{}:{}", dir.display(), old_path));
        std::env::set_var("XDG_CONFIG_HOME", &cfg_home);

        let (tx, rx) = channel::<Event>();
        let (cmd_tx, cmd_rx) = channel::<Command>();
        let handle = std::thread::spawn(move || {
            run(
                crate::ssh::Ssh {
                    host: "fake".into(),
                },
                Settings {
                    poll: Duration::from_millis(50),
                    opts: FwdOptions::default(),
                    include: Vec::new(),
                    exclude: Vec::new(),
                    forward_always: Vec::new(),
                    remote: Vec::new(),
                    dynamic: Vec::new(),
                    notify: false,
                    cli_poll: None,
                },
                tx,
                cmd_rx,
            )
        });
        // sleeps between writes guarantee a distinct mtime even on
        // filesystems with 1s timestamp granularity
        std::thread::sleep(Duration::from_millis(1100));

        // edit: pinned port, reverse pair, notifications on
        std::fs::write(
            &cfg_file,
            "forward_always = [3000]\nfake.remote = \"7000=4000\"\nnotify = true\n",
        )
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let (mut pinned, mut rev, mut notified, mut noted) = (false, false, false, false);
        while std::time::Instant::now() < deadline && !(pinned && rev && notified && noted) {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Event::Snapshot(_, fs)) => {
                    if fs.iter().any(|f| f.port == 3000 && !f.reverse) {
                        pinned = true;
                    }
                    if fs.iter().any(|f| f.port == 7000 && f.reverse && f.owned) {
                        rev = true;
                    }
                }
                Ok(Event::Log(_, _, m)) => {
                    if m == "config reloaded: notifications on" {
                        notified = true;
                    }
                    if m.contains("need a restart") {
                        noted = true;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(
            pinned,
            "pinned forward from the reloaded config never appeared"
        );
        assert!(
            rev,
            "reverse forward from the reloaded config never appeared"
        );
        assert!(notified, "notify reload was not applied");
        assert!(noted, "restart note missing");

        // delist the reverse pair → the desired-set sweep cancels it
        std::thread::sleep(Duration::from_millis(1100));
        std::fs::write(&cfg_file, "forward_always = [3000]\nnotify = true\n").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut gone = false;
        while std::time::Instant::now() < deadline && !gone {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Event::Log(_, _, m)) if m.contains("reverse fwd :7000 gone") => gone = true,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(gone, "delisted reverse forward was not cancelled");

        cmd_tx.send(Command::Stop("fake".into(), false)).unwrap();
        handle.join().unwrap();
        std::env::set_var("PATH", old_path);
        match old_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn port_conflict_detection() {
        assert!(is_port_conflict(
            "bind [127.0.0.1]:8080: Address already in use"
        ));
        assert!(is_port_conflict("ADDRESS ALREADY IN USE"));
        assert!(!is_port_conflict("Connection refused"));
        assert!(!is_port_conflict(""));
    }

    #[test]
    fn pick_free_port_skips_bound_ports() {
        let held = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let p = held.local_addr().unwrap().port();
        let alt = pick_free_port("127.0.0.1", p).expect("a free port nearby");
        assert_ne!(alt, p);
        assert!(alt > p && alt < p.saturating_add(100));
        drop(held);
    }

    #[test]
    fn spec_uses_alternate_local_port() {
        let mut f = Forward {
            port: 8080,
            remote: 8080,
            bind: "127.0.0.1".into(),
            since: Instant::now(),
            error: Some("local port already in use".into()),
            conflict: true,
            bind_failure: None,
            alt_local: None,
            attempts: 1,
            error_since: None,
            last_error: None,
            reverse: false,
            dynamic: false,
            manual: false,
            remote_proc: None,
            client_procs: Vec::new(),
            remote_details: None,
            client_details: Vec::new(),
            owned: true,
            conns: None,
            bytes_sent: 0,
            bytes_received: 0,
            rate_sent: None,
            rate_received: None,
            raw_spec: None,
        };
        assert_eq!(f.spec(), "127.0.0.1:8080:127.0.0.1:8080");
        f.alt_local = Some(8081);
        assert_eq!(f.local_port(), 8081);
        assert_eq!(f.spec(), "127.0.0.1:8081:127.0.0.1:8080");
    }

    #[test]
    fn dynamic_spec_parses_bind_and_port() {
        assert_eq!(parse_dynamic_spec("1080"), Some(("127.0.0.1".into(), 1080)));
        assert_eq!(
            parse_dynamic_spec("0.0.0.0:1081"),
            Some(("0.0.0.0".into(), 1081))
        );
        assert_eq!(parse_dynamic_spec("[::1]:1082"), Some(("::1".into(), 1082)));
        assert_eq!(parse_dynamic_spec("0"), None);
        assert_eq!(parse_dynamic_spec("nope"), None);
        assert_eq!(parse_dynamic_spec(""), None);
    }

    #[test]
    fn local_spec_parses_and_drops_session_state() {
        assert_eq!(
            parse_local_spec("9000:127.0.0.1:8080"),
            Some(("127.0.0.1".into(), 9000, "127.0.0.1".into(), 8080))
        );
        assert_eq!(
            parse_local_spec("0.0.0.0:9000:10.0.0.5:80"),
            Some(("0.0.0.0".into(), 9000, "10.0.0.5".into(), 80))
        );
        assert_eq!(parse_local_spec("nope:1:2"), None);
        assert_eq!(parse_local_spec("0:1:2"), None);
        use std::sync::mpsc::channel;
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("wicket-fakessh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("ssh");
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let old_path = std::env::var("PATH").unwrap();
        std::env::set_var("PATH", format!("{}:{}", dir.display(), old_path));
        let ssh = crate::ssh::Ssh {
            host: "host-a".into(),
        };
        let mut settings = Settings {
            poll: Duration::from_millis(50),
            opts: FwdOptions::default(),
            include: Vec::new(),
            exclude: Vec::new(),
            forward_always: Vec::new(),
            remote: Vec::new(),
            dynamic: Vec::new(),
            notify: false,
            cli_poll: None,
        };
        let (tx, _rx) = channel::<Event>();
        let mut lp = Loop {
            paused: false,
            registry: BTreeMap::new(),
            dynamic: BTreeMap::new(),
            user_dynamic: Vec::new(),
            user_local: Vec::new(),
            dynamic_suppressed: std::collections::BTreeSet::new(),
            rev: BTreeMap::new(),
            rev_owned: BTreeMap::new(),
            user_remote: Vec::new(),
            rev_suppressed: std::collections::BTreeSet::new(),
            master_failures: 0,
            next_master_attempt: None,
            last_throughput: None,
        };
        process_command(
            &ssh,
            &mut settings,
            &tx,
            &mut lp,
            Command::AddLocal("host-a".into(), "9000:127.0.0.1:8080".into()),
        );
        assert_eq!(
            lp.user_local,
            vec!["127.0.0.1:9000:127.0.0.1:8080".to_string()]
        );
        let mut fwd = Forward {
            port: 9000,
            remote: 8080,
            bind: "127.0.0.1".into(),
            since: Instant::now(),
            error: None,
            conflict: false,
            bind_failure: None,
            alt_local: None,
            attempts: 1,
            error_since: None,
            last_error: None,
            reverse: false,
            dynamic: false,
            manual: true,
            remote_proc: None,
            client_procs: Vec::new(),
            remote_details: None,
            client_details: Vec::new(),
            owned: true,
            raw_spec: None,
            conns: None,
            bytes_sent: 0,
            bytes_received: 0,
            rate_sent: None,
            rate_received: None,
        };
        fwd.manual = true;
        lp.registry.insert(9000, fwd);
        process_command(
            &ssh,
            &mut settings,
            &tx,
            &mut lp,
            Command::Drop("host-a".into(), 9000),
        );
        assert!(lp.registry.is_empty());
        assert!(lp.user_local.is_empty());
    }

    #[test]
    fn dynamic_add_drop_lifecycle() {
        use std::sync::mpsc::channel;
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("wicket-fakessh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("ssh");
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let old_path = std::env::var("PATH").unwrap();
        std::env::set_var("PATH", format!("{}:{}", dir.display(), old_path));

        let ssh = crate::ssh::Ssh {
            host: "host-a".into(),
        };
        let mut settings = Settings {
            poll: Duration::from_millis(50),
            opts: FwdOptions::default(),
            include: Vec::new(),
            exclude: Vec::new(),
            forward_always: Vec::new(),
            remote: Vec::new(),
            dynamic: vec!["1080".into()],
            notify: false,
            cli_poll: None,
        };
        let (tx, rx) = channel::<Event>();
        let mut lp = Loop {
            paused: false,
            registry: BTreeMap::new(),
            dynamic: BTreeMap::new(),
            user_dynamic: Vec::new(),
            user_local: Vec::new(),
            dynamic_suppressed: std::collections::BTreeSet::new(),
            rev: BTreeMap::new(),
            rev_owned: BTreeMap::new(),
            user_remote: Vec::new(),
            rev_suppressed: std::collections::BTreeSet::new(),
            master_failures: 0,
            next_master_attempt: None,
            last_throughput: None,
        };
        let active = Forward {
            port: 1080,
            remote: 0,
            bind: "127.0.0.1".into(),
            since: Instant::now(),
            error: None,
            conflict: false,
            bind_failure: None,
            alt_local: None,
            attempts: 1,
            error_since: None,
            last_error: None,
            reverse: false,
            dynamic: true,
            manual: false,
            remote_proc: None,
            client_procs: Vec::new(),
            remote_details: None,
            client_details: Vec::new(),
            owned: true,
            raw_spec: None,
            conns: None,
            bytes_sent: 0,
            bytes_received: 0,
            rate_sent: None,
            rate_received: None,
        };
        lp.dynamic.insert(1080, active);
        assert!(process_command(
            &ssh,
            &mut settings,
            &tx,
            &mut lp,
            Command::DropDynamic("host-a".into(), 1080)
        )
        .eq(&false));
        assert!(lp.dynamic.is_empty());
        assert!(lp.dynamic_suppressed.contains("127.0.0.1:1080"));
        // adding an ad-hoc dynamic forward records it for the tick loop
        process_command(
            &ssh,
            &mut settings,
            &tx,
            &mut lp,
            Command::AddDynamic("host-a".into(), "1081".into()),
        );
        assert_eq!(lp.user_dynamic, vec!["127.0.0.1:1081".to_string()]);
        // wrong host is ignored
        process_command(
            &ssh,
            &mut settings,
            &tx,
            &mut lp,
            Command::AddDynamic("other".into(), "1082".into()),
        );
        assert_eq!(lp.user_dynamic.len(), 1);
        let events: Vec<Event> = rx.try_iter().collect();
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::Snapshot(_, fs) if fs.is_empty())));
    }

    #[test]
    fn dynamic_forward_and_remote_process_survive_master_restart() {
        use std::sync::mpsc::channel;
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("wicket-fakessh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join("master-up");
        let _ = std::fs::remove_file(&state);
        let bin = dir.join("ssh");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
case "$1" in
  -O)
    case "$2" in
      check) [ -f "$FAKE_SSH_STATE" ]; exit $? ;;
      forward|cancel) exit 0 ;;
      exit) rm -f "$FAKE_SSH_STATE"; exit 0 ;;
    esac ;;
  -MNf) touch "$FAKE_SSH_STATE"; exit 0 ;;
  -G) echo "controlpath $FAKE_SSH_STATE" ;;
  -o) echo 'LISTEN 0 128 127.0.0.1:3000 0.0.0.0:* users:(("node",pid=1,fd=3))' ;;
esac
exit 0
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::env::set_var("FAKE_SSH_STATE", &state);
        let old_path = std::env::var("PATH").unwrap();
        std::env::set_var("PATH", format!("{}:{}", dir.display(), old_path));

        let (tx, rx) = channel::<Event>();
        let (cmd_tx, cmd_rx) = channel::<Command>();
        std::thread::spawn(move || {
            run(
                crate::ssh::Ssh {
                    host: "fake".into(),
                },
                Settings {
                    poll: Duration::from_millis(50),
                    opts: FwdOptions::default(),
                    include: Vec::new(),
                    exclude: Vec::new(),
                    forward_always: Vec::new(),
                    remote: Vec::new(),
                    dynamic: vec!["1080".into()],
                    notify: false,
                    cli_poll: None,
                },
                tx,
                cmd_rx,
            )
        });
        let _ = cmd_tx;

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut found = None;
        while std::time::Instant::now() < deadline && found.is_none() {
            let snap = wait_for_snapshot(&rx, Duration::from_secs(1));
            if snap.iter().any(|f| f.port == 1080 && f.dynamic) {
                found = Some(snap);
            }
        }
        let snap = found.expect("dynamic forward never appeared");
        let local = snap.iter().find(|f| f.port == 3000).expect("local forward");
        assert_eq!(
            local.remote_proc.as_ref().map(|p| p.name.as_str()),
            Some("node")
        );

        // master dies and comes back: the dynamic forward is re-added
        std::fs::remove_file(&state).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut saw_empty = false;
        let mut came_back = false;
        while std::time::Instant::now() < deadline && !came_back {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Event::Snapshot(_, fs)) => {
                    if fs.is_empty() {
                        saw_empty = true;
                    } else if saw_empty && fs.iter().any(|f| f.port == 1080) {
                        came_back = true;
                    }
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
        assert!(saw_empty, "master down never cleared the snapshot");
        assert!(came_back, "dynamic forward was not re-added after restart");
    }

    fn wait_for_snapshot(rx: &std::sync::mpsc::Receiver<Event>, wait: Duration) -> Vec<Forward> {
        let deadline = std::time::Instant::now() + wait;
        while std::time::Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Event::Snapshot(_, fs)) => return fs,
                Ok(_) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        panic!("no snapshot within {wait:?}");
    }

    #[test]
    fn forward_errors_classify_and_privileged_alternates_are_unprivileged() {
        assert_eq!(
            classify_add_error("bind [127.0.0.1]:80: Permission denied", 80),
            BindFailure::PermissionDenied
        );
        assert_eq!(
            classify_add_error("mux_client_forward: forwarding request failed: bind [127.0.0.1]:25: Address already in use", 25),
            BindFailure::PortInUse
        );
        assert_eq!(
            classify_add_error("administratively prohibited", 8080),
            BindFailure::Remote
        );
        assert_eq!(classify_add_error("", 631), BindFailure::PermissionDenied);
        assert!(BindFailure::PermissionDenied.permanent());
        assert!(!BindFailure::Other.permanent());
        let alt = pick_free_port("127.0.0.1", 80).unwrap();
        assert!(alt >= 1024);
        let alt = pick_free_port("127.0.0.1", 631).unwrap();
        assert!(alt >= 1024);
        let mut fwd = Forward {
            port: 80,
            remote: 80,
            bind: "127.0.0.1".into(),
            since: Instant::now(),
            error: Some("cannot bind".into()),
            conflict: false,
            bind_failure: Some(BindFailure::PermissionDenied),
            alt_local: None,
            attempts: 1,
            error_since: Some(Instant::now()),
            last_error: None,
            reverse: false,
            dynamic: false,
            manual: false,
            remote_proc: None,
            client_procs: Vec::new(),
            remote_details: None,
            client_details: Vec::new(),
            owned: true,
            raw_spec: None,
            conns: None,
            bytes_sent: 0,
            bytes_received: 0,
            rate_sent: None,
            rate_received: None,
        };
        assert!(!fwd.auto_retry());
        fwd.bind_failure = Some(BindFailure::Other);
        assert!(fwd.auto_retry());
    }

    #[test]
    fn generic_forward_failure_detects_local_owner() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0u16)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (kind, owner) = classify_with_owner(
            "mux_client_forward: forwarding request failed: Port forwarding failed",
            port,
        );
        assert_eq!(kind, BindFailure::PortInUse);
        assert!(owner.is_some(), "expected the test process to own :{port}");
    }
}
