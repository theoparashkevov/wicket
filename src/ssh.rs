//! Thin adapter over the OpenSSH client binary.
//!
//! wicket deliberately does NOT implement SSH itself: it drives the same
//! `ssh` CLI that the bash version used, so ControlMaster, ~/.ssh/config,
//! keys and agent behaviour are inherited unchanged. Swap this module if the
//! transport ever changes; nothing else should care.
//!
//! This module is the only place that spawns `ssh` processes; the
//! clipboard helper (which also spawns, but is unrelated to SSH) lives
//! in `clipboard.rs`.

use std::process::Command;

/// One forward entry as reported by `ssh -O forward`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedForward {
    /// true for `-R` (remote) forwards, false for `-L`/`-D`
    pub reverse: bool,
    /// true for `-D` (dynamic SOCKS) forwards
    pub dynamic: bool,
    /// full spec usable with `ssh -O cancel -L/-R/-D`
    pub spec: String,
    /// bind address of the listening side ("" when not shown)
    pub bind: String,
    /// listening-side port
    pub port: u16,
    /// target side as `host:port`
    pub target: String,
}

/// Parse `ssh -O forward` output. Lines look like:
/// `-L 127.0.0.1:8080 -> 127.0.0.1:8080`
/// `-R 0.0.0.0:9090 -> 127.0.0.1:9090`
/// Unparseable lines are skipped.
pub fn parse_forward_listing(out: &str) -> Vec<ListedForward> {
    let mut out_list = Vec::new();
    for line in out.lines() {
        let line = line.trim();
        let (reverse, dynamic, rest) = match line.strip_prefix("-R ") {
            Some(r) => (true, false, r),
            None => match line.strip_prefix("-L ") {
                Some(r) => (false, false, r),
                None => match line.strip_prefix("-D ") {
                    Some(r) => (false, true, r),
                    None => continue,
                },
            },
        };
        let (left, right) = match rest.split_once(" -> ") {
            Some((l, r)) => (l.trim(), r.trim()),
            None if dynamic => (rest.trim(), ""),
            None => continue,
        };
        let (bind, port) = match left.rsplit_once(':') {
            Some((b, p)) => (b.to_string(), p),
            None => (String::new(), left),
        };
        let Ok(port) = port.parse::<u16>() else {
            continue;
        };
        out_list.push(ListedForward {
            reverse,
            dynamic,
            spec: if dynamic {
                left.to_string()
            } else {
                format!("{left}:{right}")
            },
            bind,
            port,
            target: right.to_string(),
        });
    }
    out_list
}

pub struct Ssh {
    pub host: String,
}

impl Ssh {
    /// SSH_ASKPASS env for child ssh processes: points at the installed
    /// wrapper script (which re-execs wicket with the hidden --askpass
    /// flag). Only set when main has brought up the askpass socket (TUI
    /// mode); headless runs leave it unset so prompts fail fast instead of
    /// hanging.
    fn askpass_env(cmd: &mut Command, host: &str) {
        let Ok(helper) = std::env::var(crate::askpass::HELPER_ENV) else {
            return;
        };
        if helper.is_empty() {
            return;
        }
        cmd.env("SSH_ASKPASS", helper)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env(crate::askpass::HOST_ENV, host);
    }

    fn run(&self, args: &[String]) -> Option<std::process::Output> {
        let mut cmd = Command::new("ssh");
        Self::askpass_env(&mut cmd, &self.host);
        cmd.args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .ok()
    }

    pub fn check_master(&self) -> bool {
        self.run(&["-O".into(), "check".into(), self.host.clone()])
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    pub fn start_master(&self) -> Result<(), String> {
        // accept-new: brand-new host keys are auto-saved, CHANGED keys are
        // rejected with a captured error. Without this, ssh asks its
        // yes/no question on /dev/tty, which the TUI owns — the prompt is
        // invisible, eats keystrokes, and paints over the screen.
        match self.run(&[
            "-MNf".into(),
            "-o".into(),
            "StrictHostKeyChecking=accept-new".into(),
            self.host.clone(),
        ]) {
            Some(o) if o.status.success() => Ok(()),
            Some(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
            None => Err("failed to spawn ssh".into()),
        }
    }

    pub fn exit_master(&self) {
        let _ = self.run(&["-O".into(), "exit".into(), self.host.clone()]);
    }

    /// Resolved ControlPath for this host (`ssh -G`), if configured.
    pub fn control_path(&self) -> Option<String> {
        let out = self.run(&["-G".into(), self.host.clone()])?;
        if !out.status.success() {
            return None;
        }
        let path = String::from_utf8_lossy(&out.stdout)
            .lines()
            .find_map(|l| l.trim().strip_prefix("controlpath ").map(str::to_string))?;
        if path == "none" {
            None
        } else {
            Some(path)
        }
    }

    /// Listening TCP sockets on the remote, with owning process when the
    /// SSH user can see it (`ss -tlnHp`). The address strings keep the same
    /// `addr:port` format the port parser already understands.
    pub fn remote_listeners(&self) -> Option<crate::process::ListenerScan> {
        let out = self.run(&[
            "-o".into(),
            "BatchMode=yes".into(),
            "-o".into(),
            "ConnectTimeout=5".into(),
            self.host.clone(),
            crate::process::REMOTE_SCAN_CMD.into(),
        ])?;
        if !out.status.success() {
            return None;
        }
        Some(crate::process::parse_listener_scan(
            &String::from_utf8_lossy(&out.stdout),
        ))
    }

    /// All forwards registered on the master (`ssh -O forward`).
    /// None when the master is unreachable.
    pub fn list_forwards(&self) -> Option<Vec<ListedForward>> {
        let out = self.run(&["-O".into(), "forward".into(), self.host.clone()])?;
        if !out.status.success() {
            return None;
        }
        Some(parse_forward_listing(&String::from_utf8_lossy(&out.stdout)))
    }

    /// Err carries ssh's stderr so callers can tell e.g. a local port
    /// conflict ("Address already in use") apart from other failures.
    pub fn add_forward(&self, spec: &str) -> Result<(), String> {
        match self.run(&[
            "-O".into(),
            "forward".into(),
            "-L".into(),
            spec.to_string(),
            self.host.clone(),
        ]) {
            Some(o) if o.status.success() => Ok(()),
            Some(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
            None => Err("failed to spawn ssh".into()),
        }
    }

    pub fn cancel_forward(&self, spec: &str) -> bool {
        self.run(&[
            "-O".into(),
            "cancel".into(),
            "-L".into(),
            spec.to_string(),
            self.host.clone(),
        ])
        .map(|o| o.status.success())
        .unwrap_or(false)
    }

    /// Add a reverse (-R) forward: expose `remote_port` on the remote host,
    /// tunneling to `local_port` on this machine.
    pub fn add_reverse_forward(&self, spec: &str) -> Result<(), String> {
        match self.run(&[
            "-O".into(),
            "forward".into(),
            "-R".into(),
            spec.to_string(),
            self.host.clone(),
        ]) {
            Some(o) if o.status.success() => Ok(()),
            Some(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
            None => Err("failed to spawn ssh".into()),
        }
    }

    pub fn cancel_reverse_forward(&self, spec: &str) -> bool {
        self.run(&[
            "-O".into(),
            "cancel".into(),
            "-R".into(),
            spec.to_string(),
            self.host.clone(),
        ])
        .map(|o| o.status.success())
        .unwrap_or(false)
    }

    /// Add a dynamic (-D) SOCKS5 forward on the master.
    pub fn add_dynamic_forward(&self, spec: &str) -> Result<(), String> {
        match self.run(&[
            "-O".into(),
            "forward".into(),
            "-D".into(),
            spec.to_string(),
            self.host.clone(),
        ]) {
            Some(o) if o.status.success() => Ok(()),
            Some(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
            None => Err("failed to spawn ssh".into()),
        }
    }

    pub fn cancel_dynamic_forward(&self, spec: &str) -> bool {
        self.run(&[
            "-O".into(),
            "cancel".into(),
            "-D".into(),
            spec.to_string(),
            self.host.clone(),
        ])
        .map(|o| o.status.success())
        .unwrap_or(false)
    }
}

/// Parse `ss -tnH` output into per-local-port counts of established
/// connections (LISTEN sockets are skipped, so a forwarded port with no
/// active users counts 0).
pub fn parse_ss_conn_counts(out: &str) -> std::collections::BTreeMap<u16, usize> {
    let mut counts = std::collections::BTreeMap::new();
    for line in out.lines() {
        let mut cols = line.split_whitespace();
        let Some(state) = cols.next() else { continue };
        if state == "LISTEN" || state == "UNCONN" {
            continue;
        }
        let Some(local) = cols.nth(2) else { continue };
        let Some((_, port)) = local.rsplit_once(':') else {
            continue;
        };
        let Ok(port) = port.parse::<u16>() else {
            continue;
        };
        *counts.entry(port).or_insert(0) += 1;
    }
    counts
}

/// Established-connection counts per local port. Linux: `ss`; macOS and
/// other systems without `ss`: `lsof` fallback. None when neither exists;
/// callers degrade silently.
pub fn local_conn_counts() -> Option<std::collections::BTreeMap<u16, usize>> {
    let out = Command::new("ss")
        .args(["-tnH"])
        .stdin(std::process::Stdio::null())
        .output();
    match out {
        Ok(out) if out.status.success() => {
            return Some(parse_ss_conn_counts(&String::from_utf8_lossy(&out.stdout)));
        }
        // spawn error or failure — fall through to lsof (macOS has no ss)
        _ => {}
    }
    let out = Command::new("lsof")
        .args(["-iTCP", "-sTCP:ESTABLISHED", "-P", "-n"])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(parse_lsof_conn_counts(&String::from_utf8_lossy(
        &out.stdout,
    )))
}

/// Parse `lsof -iTCP -sTCP:ESTABLISHED -P -n` output (macOS fallback) into
/// per-local-port counts. The endpoint column looks like
/// `TCP 127.0.0.1:8080->127.0.0.1:51000 (ESTABLISHED)` — only the local
/// side (before `->`) is counted.
pub fn parse_lsof_conn_counts(out: &str) -> std::collections::BTreeMap<u16, usize> {
    let mut counts = std::collections::BTreeMap::new();
    for line in out.lines() {
        // the endpoint column (`host:port->host:port`) is the last token
        // before lsof's `(<state>)` suffix
        let Some((before_state, _)) = line.split_once(" (") else {
            continue;
        };
        let Some(endpoint) = before_state.split_whitespace().last() else {
            continue;
        };
        let local = endpoint.split_once("->").map_or(endpoint, |(l, _)| l);
        let Some((_, port)) = local.rsplit_once(':') else {
            continue;
        };
        let Ok(port) = port.parse::<u16>() else {
            continue;
        };
        *counts.entry(port).or_insert(0) += 1;
    }
    counts
}

/// Per-forward throughput sample: (bytes_sent, bytes_received) per local port.
/// Returned by `local_throughput`; the watcher diffs consecutive samples to
/// compute rates.
pub type ThroughputMap = std::collections::BTreeMap<u16, (u64, u64)>;

/// Parse `ss -tni` output into per-local-port (bytes_sent, bytes_received).
/// `ss -tni` prints one socket per two lines: the header line has
/// `Local Address:Port`, the continuation line has `bytes_sent:N bytes_received:N`.
/// Unparseable lines are skipped; sockets without byte counters are skipped.
pub fn parse_ss_throughput(out: &str) -> ThroughputMap {
    let mut map = ThroughputMap::new();
    let mut current_port: Option<u16> = None;
    for line in out.lines() {
        let trimmed = line.trim();
        // header line: starts with a state keyword (ESTAB, LISTEN, etc.)
        // and contains the local address:port
        if !line.starts_with(' ') && !line.starts_with('\t') {
            current_port = None;
            // find the local address:port column — it's the 4th field
            let mut cols = trimmed.split_whitespace();
            let _state = cols.next();
            let _recv_q = cols.next();
            let _send_q = cols.next();
            if let Some(local) = cols.next() {
                if let Some((_, port_str)) = local.rsplit_once(':') {
                    if let Ok(port) = port_str.parse::<u16>() {
                        current_port = Some(port);
                    }
                }
            }
            continue;
        }
        // continuation line: indented, has bytes_sent / bytes_received
        if let Some(port) = current_port {
            let mut sent = None;
            let mut received = None;
            for token in trimmed.split_whitespace() {
                if let Some(v) = token.strip_prefix("bytes_sent:") {
                    sent = v.parse::<u64>().ok();
                } else if let Some(v) = token.strip_prefix("bytes_received:") {
                    received = v.parse::<u64>().ok();
                }
            }
            if let (Some(s), Some(r)) = (sent, received) {
                map.entry(port)
                    .and_modify(|e| {
                        e.0 += s;
                        e.1 += r;
                    })
                    .or_insert((s, r));
            }
        }
    }
    map
}

/// Throughput counters per local port. Linux only (`ss -tni`); None on
/// macOS or when `ss` is unavailable. Callers degrade silently.
pub fn local_throughput() -> Option<ThroughputMap> {
    let out = Command::new("ss")
        .args(["-tniH"])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(parse_ss_throughput(&String::from_utf8_lossy(&out.stdout)))
}

/// Send a desktop notification via the first available of `notify-send`
/// (Linux) or `osascript` (macOS). Silently does nothing when no tool
/// exists or the spawn fails — notifications are best-effort.
pub fn notify(title: &str, body: &str) {
    let ok = Command::new("notify-send")
        .args([title, body])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        return;
    }
    let script = format!("display notification {:?} with title {:?}", body, title);
    let _ = Command::new("osascript")
        .args(["-e", &script])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mixed_listing() {
        let out = "-L 127.0.0.1:8080 -> 127.0.0.1:8080\n\
                   -R 0.0.0.0:9090 -> 127.0.0.1:9090\n";
        let list = parse_forward_listing(out);
        assert_eq!(list.len(), 2);
        assert!(!list[0].reverse);
        assert_eq!(list[0].bind, "127.0.0.1");
        assert_eq!(list[0].port, 8080);
        assert_eq!(list[0].target, "127.0.0.1:8080");
        assert_eq!(list[0].spec, "127.0.0.1:8080:127.0.0.1:8080");
        assert!(list[1].reverse);
        assert_eq!(list[1].bind, "0.0.0.0");
        assert_eq!(list[1].port, 9090);
        assert_eq!(list[1].spec, "0.0.0.0:9090:127.0.0.1:9090");
    }

    #[test]
    fn parse_handles_port_only_bind_and_junk() {
        let out = "-R 9090 -> localhost:9090\n\
                   garbage line\n\
                   -R :abc -> x:1\n\
                   -L\n\
                   -R 127.0.0.1:70000 -> x:1\n";
        let list = parse_forward_listing(out);
        assert_eq!(list.len(), 1);
        assert!(list[0].reverse);
        assert_eq!(list[0].bind, "");
        assert_eq!(list[0].port, 9090);
        assert_eq!(list[0].spec, "9090:localhost:9090");
    }

    #[test]
    fn parses_dynamic_forward_listing() {
        let list = parse_forward_listing("-D 127.0.0.1:1080\n");
        assert_eq!(list.len(), 1);
        assert!(list[0].dynamic);
        assert!(!list[0].reverse);
        assert_eq!(list[0].bind, "127.0.0.1");
        assert_eq!(list[0].port, 1080);
        assert_eq!(list[0].spec, "127.0.0.1:1080");
    }

    #[test]
    fn parse_empty_output_is_empty() {
        assert!(parse_forward_listing("").is_empty());
        assert!(parse_forward_listing("mux_client: error\n").is_empty());
    }

    #[test]
    fn ss_counts_skip_listen_and_group_by_port() {
        let out = "LISTEN 0 100 127.0.0.1:8080 0.0.0.0:*\n\
                   ESTAB 0 0 127.0.0.1:8080 127.0.0.1:51000\n\
                   ESTAB 0 0 127.0.0.1:8080 127.0.0.1:51001\n\
                   ESTAB 0 0 [::1]:9090 [::1]:52000\n\
                   UNCONN 0 0 127.0.0.1:5353 0.0.0.0:*\n\
                   junk\n";
        let counts = parse_ss_conn_counts(out);
        assert_eq!(counts.get(&8080), Some(&2));
        assert_eq!(counts.get(&9090), Some(&1));
        assert_eq!(counts.get(&5353), None);
        assert_eq!(counts.get(&8080), Some(&2));
    }

    #[test]
    fn ss_counts_empty_is_empty() {
        assert!(parse_ss_conn_counts("").is_empty());
    }

    #[test]
    fn lsof_counts_parse_endpoints() {
        let out = "COMMAND  PID USER   FD   TYPE DEVICE SIZE/OFF     NODE NAME\n\
                   ssh     123 teo    12u  IPv4 0x1234      0t0      TCP 127.0.0.1:8080->127.0.0.1:51000 (ESTABLISHED)\n\
                   ssh     123 teo    13u  IPv6 0x1235      0t0      TCP [::1]:8080->[::1]:51001 (ESTABLISHED)\n\
                   ssh     123 teo    14u  IPv4 0x1236      0t0      TCP 127.0.0.1:9090->192.168.1.1:443 (ESTABLISHED)\n";
        let counts = parse_lsof_conn_counts(out);
        assert_eq!(counts.get(&8080), Some(&2));
        assert_eq!(counts.get(&9090), Some(&1));
    }

    #[test]
    fn lsof_counts_empty_is_empty() {
        assert!(parse_lsof_conn_counts("").is_empty());
    }

    #[test]
    fn throughput_parses_bytes_per_port() {
        let out = "ESTAB 0 0 127.0.0.1:8080 127.0.0.1:51000\n\
                   \t cubic wscale:7,7 bytes_sent:1024 bytes_acked:1024 bytes_received:2048 segs_out:10\n\
                   ESTAB 0 0 127.0.0.1:8080 127.0.0.1:51001\n\
                   \t cubic wscale:7,7 bytes_sent:512 bytes_acked:512 bytes_received:256 segs_out:5\n\
                   ESTAB 0 0 127.0.0.1:9090 127.0.0.1:52000\n\
                   \t cubic wscale:7,7 bytes_sent:100 bytes_acked:100 bytes_received:200 segs_out:2\n";
        let map = parse_ss_throughput(out);
        // two connections on :8080 — bytes summed
        assert_eq!(map.get(&8080), Some(&(1536, 2304)));
        assert_eq!(map.get(&9090), Some(&(100, 200)));
    }

    #[test]
    fn throughput_skips_sockets_without_counters() {
        let out = "ESTAB 0 0 127.0.0.1:8080 127.0.0.1:51000\n\
                   \t cubic wscale:7,7 rto:204 rtt:0.045/0.022\n\
                   ESTAB 0 0 127.0.0.1:9090 127.0.0.1:52000\n\
                   \t cubic wscale:7,7 bytes_sent:100 bytes_received:200\n";
        let map = parse_ss_throughput(out);
        assert_eq!(map.get(&8080), None);
        assert_eq!(map.get(&9090), Some(&(100, 200)));
    }

    #[test]
    fn throughput_empty_is_empty() {
        assert!(parse_ss_throughput("").is_empty());
    }
}
