//! Process attribution: which program owns a port.
//!
//! Two sides are reported:
//! - remote listeners (`ss -tlnHp` on the host, parsed here) — the app a
//!   forward exists for;
//! - local clients (established connections to the forwarded local port,
//!   via local `ss`/`lsof`) — what is using the tunnel right now.
//!
//! Parsing is pure so it is unit-testable; only `local_client_procs`
//! spawns a process. Best-effort everywhere: processes owned by other users
//! are invisible and callers render them as unknown.

use std::collections::BTreeMap;
use std::process::Command;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcInfo {
    pub name: String,
    pub pid: Option<u32>,
}

/// everything we can learn about a pid beyond its name
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ProcDetails {
    pub user: String,
    pub ppid: Option<u32>,
    pub exe: String,
    pub cwd: String,
    /// full command line, NULs turned into spaces
    pub argv: String,
    /// process start time in epoch seconds (0 = unknown)
    pub started: u64,
    /// first cgroup line (container/systemd hint)
    pub cgroup: String,
}

impl ProcDetails {
    /// short container/systemd hint derived from the cgroup path
    pub fn container(&self) -> Option<String> {
        if self.cgroup.is_empty() {
            return None;
        }
        let trimmed = self.cgroup.trim();
        // docker/podman/k8s paths look like `0::/docker/<id>` or
        // `0::/kubepods/.../pod<pod-uid>/...` or `0::/system.slice/x.service`
        if let Some(rest) = trimmed.rsplit('/').next() {
            if rest.is_empty() || rest == "/" {
                return None;
            }
            return Some(rest.to_string());
        }
        None
    }
}

/// a process together with its details (local client lists)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownProc {
    pub info: ProcInfo,
    pub details: ProcDetails,
}

/// result of the combined remote scan: listeners plus detail records by pid
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ListenerScan {
    pub listeners: Vec<Listener>,
    pub details: BTreeMap<u32, ProcDetails>,
}

/// remote shell command: `ss -tlnHp` followed by per-pid `/proc` records
pub const REMOTE_SCAN_CMD: &str = r#"ss -tlnHp
echo '===WICKET-PROCS==='
for p in $(ss -tlnHp | grep -o 'pid=[0-9]*' | cut -d= -f2 | sort -u); do
  echo "WICKET_PID $p"
  echo "WICKET_USER $(ps -o user= -p $p 2>/dev/null | tr -d ' ')"
  echo "WICKET_EXE $(readlink /proc/$p/exe 2>/dev/null)"
  echo "WICKET_CWD $(readlink /proc/$p/cwd 2>/dev/null)"
  echo "WICKET_PPID $(awk '{print $4}' /proc/$p/stat 2>/dev/null)"
  echo "WICKET_START $(awk '{print $22}' /proc/$p/stat 2>/dev/null)"
  echo "WICKET_CGROUP $(head -n1 /proc/$p/cgroup 2>/dev/null)"
  printf 'WICKET_CMD '
  tr '\0\n\t' '   ' < /proc/$p/cmdline 2>/dev/null
  printf '
'
done"#;

/// parse the combined remote scan output into listeners + pid details
pub fn parse_listener_scan(out: &str) -> ListenerScan {
    let (ss_part, detail_part) = match out.split_once("===WICKET-PROCS===") {
        Some((a, b)) => (a, b),
        None => (out, ""),
    };
    let listeners = parse_ss_listeners(ss_part);
    let details = parse_proc_details(detail_part);
    ListenerScan { listeners, details }
}

/// parse `WICKET_*` records emitted by `REMOTE_SCAN_CMD`
pub fn parse_proc_details(out: &str) -> BTreeMap<u32, ProcDetails> {
    let mut map: BTreeMap<u32, ProcDetails> = BTreeMap::new();
    let mut current: Option<(u32, ProcDetails)> = None;
    for line in out.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(rest) = line.strip_prefix("WICKET_PID ") {
            if let Some((pid, d)) = current.take() {
                map.insert(pid, d);
            }
            if let Ok(pid) = rest.trim().parse::<u32>() {
                current = Some((pid, ProcDetails::default()));
            } else {
                current = None;
            }
            continue;
        }
        let Some((pid, d)) = current.as_mut() else {
            continue;
        };
        let _ = pid;
        let value = |prefix: &str| line.strip_prefix(prefix).map(str::trim);
        if let Some(v) = value("WICKET_USER ") {
            d.user = v.to_string();
        } else if let Some(v) = value("WICKET_EXE ") {
            d.exe = v.to_string();
        } else if let Some(v) = value("WICKET_CWD ") {
            d.cwd = v.to_string();
        } else if let Some(v) = value("WICKET_PPID ") {
            d.ppid = v.parse().ok();
        } else if let Some(v) = value("WICKET_START ") {
            d.started = v.parse().unwrap_or(0);
        } else if let Some(v) = value("WICKET_CGROUP ") {
            d.cgroup = v.to_string();
        } else if let Some(v) = value("WICKET_CMD ") {
            d.argv = v.to_string();
        } else if line == "WICKET_CMD" {
            d.argv = String::new();
        }
    }
    if let Some((pid, d)) = current {
        map.insert(pid, d);
    }
    map
}

/// convert a NUL-separated `/proc/<pid>/cmdline` payload into display text
pub fn cmdline_to_string(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    s.split('\0')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .replace(['\n', '\t', '\r'], " ")
}

/// `(ppid, starttime)` from `/proc/<pid>/stat`, tolerating spaces in comm
pub fn parse_proc_stat(stat: &str) -> (Option<u32>, u64) {
    let Some(close) = stat.rfind(')') else {
        return (None, 0);
    };
    let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    // rest[0] = state (field 3), rest[1] = ppid (4), rest[19] = starttime (22)
    let ppid = rest.get(1).and_then(|v| v.parse().ok());
    let start = rest.get(19).and_then(|v| v.parse().ok()).unwrap_or(0);
    (ppid, start)
}

/// uid from `/proc/<pid>/status` (`Uid:\t1000\t...`)
pub fn uid_from_status(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse().ok())
}

/// username for a uid from a passwd-format string
pub fn user_from_passwd(passwd: &str, uid: u32) -> Option<String> {
    passwd.lines().find_map(|l| {
        let mut parts = l.split(':');
        let name = parts.next()?;
        let _pass = parts.next()?;
        let id = parts.next()?.parse::<u32>().ok()?;
        (id == uid).then(|| name.to_string())
    })
}

/// best-effort local process details from `/proc` (Linux) or `ps` fallback
pub fn local_details(pid: u32) -> ProcDetails {
    #[cfg(target_os = "linux")]
    {
        let base = std::path::PathBuf::from(format!("/proc/{pid}"));
        let read = |name: &str| std::fs::read(base.join(name)).unwrap_or_default();
        let link = |name: &str| {
            std::fs::read_link(base.join(name))
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        };
        let status = String::from_utf8_lossy(&read("status")).into_owned();
        let stat = String::from_utf8_lossy(&read("stat")).into_owned();
        let (ppid, start) = parse_proc_stat(&stat);
        let user = uid_from_status(&status)
            .and_then(|uid| {
                std::fs::read_to_string("/etc/passwd")
                    .ok()
                    .and_then(|p| user_from_passwd(&p, uid))
            })
            .unwrap_or_default();
        let cgroup = String::from_utf8_lossy(&read("cgroup"))
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        let argv = cmdline_to_string(&read("cmdline"));
        ProcDetails {
            user,
            ppid,
            exe: link("exe"),
            cwd: link("cwd"),
            argv,
            started: start,
            cgroup,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let out = Command::new("ps")
            .args(["-o", "ppid=,user=,command=", "-p", &pid.to_string()])
            .output()
            .ok();
        if let Some(o) = out {
            if o.status.success() {
                let text = String::from_utf8_lossy(&o.stdout);
                let mut it = text.trim().splitn(3, char::is_whitespace);
                let ppid = it.next().and_then(|v| v.parse().ok());
                let user = it.next().unwrap_or("").to_string();
                let argv = it.next().unwrap_or("").trim().to_string();
                return ProcDetails {
                    user,
                    ppid,
                    argv,
                    ..Default::default()
                };
            }
        }
        ProcDetails::default()
    }
}

/// One listening socket from `ss -tlnHp`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listener {
    /// `addr:port`, the format the watcher's port parser consumes
    pub addr_port: String,
    /// all owner processes reported by `ss -p` (usually one, sometimes more)
    pub procs: Vec<ProcInfo>,
}

impl Listener {
    pub fn first_proc(&self) -> Option<&ProcInfo> {
        self.procs.first()
    }
}

/// port part of an `ss` / `lsof` endpoint (`0.0.0.0:80`, `[::]:80`, `*:80`)
pub fn endpoint_port(addr: &str) -> Option<u16> {
    let addr = addr.trim();
    let (_host, port) = addr.rsplit_once(':')?;
    port.parse::<u16>().ok()
}

/// owner of a local listening port from `ss -tlnHp` output
pub fn local_listener_owner_from_ss(out: &str, port: u16) -> Option<ProcInfo> {
    parse_ss_listeners(out).into_iter().find_map(|l| {
        (endpoint_port(&l.addr_port) == Some(port))
            .then_some(l.first_proc().cloned())
            .flatten()
    })
}

/// owner of a local listening port from `lsof -nP -iTCP:<port> -sTCP:LISTEN`
pub fn local_listener_owner_from_lsof(out: &str, port: u16) -> Option<ProcInfo> {
    for line in out.lines() {
        let Some((before, _state)) = line.split_once(" (") else {
            continue;
        };
        let Some(endpoint) = before.split_whitespace().last() else {
            continue;
        };
        if endpoint_port(endpoint) != Some(port) {
            continue;
        }
        let mut cols = before.split_whitespace();
        let Some(name) = cols.next() else { continue };
        let pid = cols.next().and_then(|p| p.parse::<u32>().ok());
        return Some(ProcInfo {
            name: name.to_string(),
            pid,
        });
    }
    None
}

/// best-effort local listener owner for error messages (never affects fwd)
pub fn local_port_owner(port: u16) -> Option<ProcInfo> {
    if let Ok(out) = Command::new("ss")
        .args(["-tlnHp"])
        .stdin(std::process::Stdio::null())
        .output()
    {
        if out.status.success() {
            if let Some(p) =
                local_listener_owner_from_ss(&String::from_utf8_lossy(&out.stdout), port)
            {
                return Some(p);
            }
        }
    }
    let out = Command::new("lsof")
        .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN"])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    local_listener_owner_from_lsof(&String::from_utf8_lossy(&out.stdout), port)
}

/// Nerd Font devicon for a process name; None = render the text name.
pub fn icon_for(name: &str) -> Option<&'static str> {
    let n = name.to_ascii_lowercase();
    let has = |prefix: &str| n == prefix || n.starts_with(&format!("{prefix}-"));
    let contains = |needle: &str| n.contains(needle);
    if has("node")
        || contains("nodejs")
        || has("bun")
        || has("deno")
        || has("npm")
        || has("vite")
        || has("next-server")
        || has("astro")
        || has("svelte")
        || has("vue")
        || has("nuxt")
    {
        Some("\u{e718}")
    } else if n.starts_with("python")
        || has("uvicorn")
        || has("gunicorn")
        || has("flask")
        || has("fastapi")
        || has("django")
        || has("jupyter")
    {
        Some("\u{e73c}")
    } else if has("ruby") || has("puma") || has("rails") || has("unicorn") {
        Some("\u{e739}")
    } else if has("java") || has("gradle") || has("mvn") {
        Some("\u{e738}")
    } else if has("go") || has("main") {
        Some("\u{e724}")
    } else if has("rust") || has("cargo") || n.starts_with("wicket") {
        Some("\u{e7a8}")
    } else if has("php") || has("php-fpm") {
        Some("\u{e73d}")
    } else if has("nginx") {
        Some("\u{e776}")
    } else if has("docker")
        || has("docker-proxy")
        || has("containerd")
        || has("podman")
        || has("kubectl")
        || has("kind")
        || has("kubelet")
    {
        Some("\u{e7b0}")
    } else if has("caddy") || has("traefik") || has("envoy") || has("haproxy") {
        Some("\u{f0ac}")
    } else if n.starts_with("postgres") {
        Some("\u{e76e}")
    } else if n.starts_with("mysql") || n.starts_with("mariadb") {
        Some("\u{e704}")
    } else if n.starts_with("redis") || n.starts_with("valkey") {
        Some("\u{e76d}")
    } else if n.starts_with("mongod")
        || n.starts_with("mongo")
        || n.starts_with("sqlite")
        || has("clickhouse")
        || has("kafka")
        || has("rabbitmq")
        || has("ollama")
        || has("vllm")
    {
        Some("\u{f1c0}")
    } else if n.starts_with("sshd") || has("systemd") {
        Some("\u{f023}")
    } else if has("bash") || has("sh") || has("zsh") || has("fish") || has("tmux") {
        Some("\u{f489}")
    } else {
        None
    }
}

/// Parse an `ss -p` process column, e.g.
/// `users:(("node",pid=1234,fd=20),("node",pid=1235,fd=21))`.
/// Returns the distinct process entries; quoted names may contain escaped
/// quotes (`\"`) or spaces.
pub fn parse_ss_procs(field: &str) -> Vec<ProcInfo> {
    let Some(start) = field.find("users:((") else {
        return Vec::new();
    };
    let rest = &field[start + "users:((".len()..];
    let mut out: Vec<ProcInfo> = Vec::new();
    let mut chars = rest.chars().peekable();
    loop {
        // read the quoted name
        while matches!(chars.peek(), Some(&c) if c != '"') {
            if chars.peek().is_none() {
                return out;
            }
            chars.next();
        }
        if chars.peek() != Some(&'"') {
            break;
        }
        chars.next();
        let mut name = String::new();
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    if let Some(next) = chars.next() {
                        name.push(next);
                    }
                }
                '"' => break,
                c => name.push(c),
            }
        }
        // read up to the closing paren of this entry: `,pid=123,fd=4)`
        let mut tail = String::new();
        let mut closed = false;
        for c in chars.by_ref() {
            if c == ')' {
                closed = true;
                break;
            }
            tail.push(c);
        }
        let pid = tail
            .split(',')
            .find_map(|p| p.trim().strip_prefix("pid="))
            .and_then(|p| p.parse::<u32>().ok());
        if !name.is_empty() && !out.iter().any(|p| p.name == name && p.pid == pid) {
            out.push(ProcInfo { name, pid });
        }
        if !closed {
            break;
        }
        // entries are separated by `,(`; stop at the end of `users:((...))`
        while matches!(chars.peek(), Some(&c) if c == ',' || c == '(') {
            chars.next();
        }
        if !matches!(chars.peek(), Some(&'"')) {
            break;
        }
    }
    out
}

/// The remainder of an ss line after its first `n` whitespace-separated
/// fields, preserving spaces inside the process column.
fn after_fields(line: &str, n: usize) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut seen = 0;
    while i < bytes.len() && seen < n {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        seen += 1;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    &line[i..]
}

/// Parse `ss -tlnHp` into listener address strings plus optional owners.
pub fn parse_ss_listeners(out: &str) -> Vec<Listener> {
    let mut listeners = Vec::new();
    for line in out.lines() {
        let mut cols = line.split_whitespace();
        let _state = cols.next();
        let _recv = cols.next();
        let _send = cols.next();
        let Some(local) = cols.next() else { continue };
        let _peer = cols.next();
        let proc_field = after_fields(line, 5);
        let procs = parse_ss_procs(proc_field);
        listeners.push(Listener {
            addr_port: local.to_string(),
            procs,
        });
    }
    listeners
}

/// Parse `ss -tnpH state established` into per-local-port client processes.
/// Only connections whose local side is a listening port of interest will
/// match later; here every local port is keyed.
pub fn parse_ss_local_clients(out: &str) -> BTreeMap<u16, Vec<ProcInfo>> {
    let mut map: BTreeMap<u16, Vec<ProcInfo>> = BTreeMap::new();
    for line in out.lines() {
        let mut cols = line.split_whitespace();
        let Some(state) = cols.next() else { continue };
        if state == "LISTEN" || state == "UNCONN" {
            continue;
        }
        let _recv = cols.next();
        let _send = cols.next();
        let Some(_local) = cols.next() else { continue };
        let Some(peer) = cols.next() else { continue };
        let proc_field = after_fields(line, 5);
        // the forwarded listener is the peer side of the client connection
        let Some((_, port)) = peer.rsplit_once(':') else {
            continue;
        };
        let Ok(port) = port.parse::<u16>() else {
            continue;
        };
        for p in parse_ss_procs(proc_field) {
            let entry = map.entry(port).or_default();
            if entry.len() < 2 && !entry.iter().any(|e| e.name == p.name) {
                entry.push(p);
            }
        }
    }
    map
}

/// Parse `lsof -nP -iTCP -sTCP:ESTABLISHED` (macOS fallback) into per-local
/// port client processes. Command is the first column, PID the second.
pub fn parse_lsof_local_clients(out: &str) -> BTreeMap<u16, Vec<ProcInfo>> {
    let mut map: BTreeMap<u16, Vec<ProcInfo>> = BTreeMap::new();
    for line in out.lines() {
        let Some((before_state, _)) = line.split_once(" (") else {
            continue;
        };
        let mut cols = before_state.split_whitespace();
        let Some(name) = cols.next() else { continue };
        let pid = cols.next().and_then(|p| p.parse::<u32>().ok());
        let Some(endpoint) = cols.last() else {
            continue;
        };
        // the forwarded listener is the target side of the connection
        let target = endpoint.split_once("->").map_or(endpoint, |(_, r)| {
            r.trim_end_matches(|c: char| !c.is_ascii_digit() && c != ':')
        });
        let Some((_, port)) = target.rsplit_once(':') else {
            continue;
        };
        let Ok(port) = port.parse::<u16>() else {
            continue;
        };
        let entry = map.entry(port).or_default();
        if entry.len() < 2 && !entry.iter().any(|e| e.name == name) {
            entry.push(ProcInfo {
                name: name.to_string(),
                pid,
            });
        }
    }
    map
}

/// Local processes with established connections, keyed by local port.
/// Linux: `ss -tnpH` (needs root to see other users' sockets); macOS:
/// `lsof`. None when neither tool is available.
pub fn local_client_procs() -> Option<BTreeMap<u16, Vec<KnownProc>>> {
    let raw = {
        let out = Command::new("ss")
            .args(["-tnpH", "state", "established"])
            .stdin(std::process::Stdio::null())
            .output();
        if let Ok(out) = out {
            if out.status.success() {
                parse_ss_local_clients(&String::from_utf8_lossy(&out.stdout))
            } else {
                parse_lsof_fallback()?
            }
        } else {
            parse_lsof_fallback()?
        }
    };
    let mut out: BTreeMap<u16, Vec<KnownProc>> = BTreeMap::new();
    for (port, procs) in raw {
        let known = procs
            .into_iter()
            .map(|info| {
                let details = info.pid.map(local_details).unwrap_or_default();
                KnownProc { info, details }
            })
            .collect();
        out.insert(port, known);
    }
    Some(out)
}

fn parse_lsof_fallback() -> Option<BTreeMap<u16, Vec<ProcInfo>>> {
    let out = Command::new("lsof")
        .args(["-iTCP", "-sTCP:ESTABLISHED", "-P", "-n"])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(parse_lsof_local_clients(&String::from_utf8_lossy(
        &out.stdout,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_and_multiple_ss_owners() {
        let p = parse_ss_procs(r#"users:(("node",pid=1234,fd=20),("node",pid=1235,fd=21))"#);
        assert_eq!(
            p,
            vec![
                ProcInfo {
                    name: "node".into(),
                    pid: Some(1234)
                },
                ProcInfo {
                    name: "node".into(),
                    pid: Some(1235)
                }
            ]
        );
        assert!(parse_ss_procs("").is_empty());
        assert!(parse_ss_procs("users:(())").is_empty());
    }

    #[test]
    fn parses_quoted_names_with_spaces_and_escapes() {
        let p = parse_ss_procs(r#"users:(("Web Content",pid=7,fd=3))"#);
        assert_eq!(p[0].name, "Web Content");
        let p = parse_ss_procs(r#"users:(("a\"b",pid=8,fd=3))"#);
        assert_eq!(p[0].name, "a\"b");
    }

    #[test]
    fn parses_listeners_with_and_without_process_columns() {
        let out = "\
LISTEN 0 511 0.0.0.0:3000 0.0.0.0:* users:((\"node\",pid=42,fd=20))
LISTEN 0 128 [::]:8080 [::]:* users:((\"python3\",pid=9,fd=4))
LISTEN 0 128 127.0.0.1:5432 0.0.0.0:*
";
        let l = parse_ss_listeners(out);
        assert_eq!(l.len(), 3);
        assert_eq!(l[0].addr_port, "0.0.0.0:3000");
        assert_eq!(l[0].first_proc().unwrap().name, "node");
        assert_eq!(l[1].addr_port, "[::]:8080");
        assert_eq!(l[1].first_proc().unwrap().name, "python3");
        assert_eq!(l[2].addr_port, "127.0.0.1:5432");
        assert!(l[2].first_proc().is_none());
    }

    #[test]
    fn parses_local_clients_by_local_port() {
        let out = "\
ESTAB 0 0 127.0.0.1:51000 127.0.0.1:3000 users:((\"firefox\",pid=100,fd=60))
ESTAB 0 0 127.0.0.1:51001 127.0.0.1:3000 users:((\"curl\",pid=200,fd=3))
ESTAB 0 0 127.0.0.1:51002 127.0.0.1:3000 users:((\"curl\",pid=201,fd=4))
ESTAB 0 0 [::1]:51003 [::1]:3000 users:((\"node\",pid=300,fd=5))
";
        let m = parse_ss_local_clients(out);
        let p3000 = &m[&3000];
        assert_eq!(p3000.len(), 2);
        assert_eq!(p3000[0].name, "firefox");
        assert_eq!(p3000[1].name, "curl");
    }

    #[test]
    fn parses_lsof_local_clients() {
        let out = "\
firefox 100 teo 40u IPv4 0x1 0t0 TCP 127.0.0.1:51000->127.0.0.1:3000 (ESTABLISHED)
curl 200 teo 3u IPv4 0x2 0t0 TCP 127.0.0.1:51001->127.0.0.1:3000 (ESTABLISHED)
";
        let m = parse_lsof_local_clients(out);
        let p = &m[&3000];
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].name, "firefox");
        assert_eq!(p[0].pid, Some(100));
        assert_eq!(p[1].name, "curl");
    }

    #[test]
    fn icons_map_known_processes_and_fall_back() {
        assert!(icon_for("node").is_some());
        assert!(icon_for("python3.12").is_some());
        assert!(icon_for("postgres").is_some());
        assert!(icon_for("nginx").is_some());
        assert!(icon_for("totally-unknown-binary").is_none());
        assert_eq!(icon_for("NODE"), icon_for("node"));
    }

    #[test]
    fn parses_remote_scan_details() {
        let out = "LISTEN 0 128 127.0.0.1:3000 0.0.0.0:* users:((\"node\",pid=42,fd=20))\n===WICKET-PROCS===\nWICKET_PID 42\nWICKET_USER teo\nWICKET_EXE /usr/bin/node\nWICKET_CWD /home/teo/app\nWICKET_PPID 1\nWICKET_START 123456\nWICKET_CGROUP 0::/system.slice/app.service\nWICKET_CMD node server.js --port 3000\n";
        let scan = parse_listener_scan(out);
        assert_eq!(scan.listeners.len(), 1);
        assert_eq!(scan.listeners[0].first_proc().unwrap().pid, Some(42));
        let d = scan.details.get(&42).unwrap();
        assert_eq!(d.user, "teo");
        assert_eq!(d.exe, "/usr/bin/node");
        assert_eq!(d.cwd, "/home/teo/app");
        assert_eq!(d.ppid, Some(1));
        assert_eq!(d.started, 123456);
        assert_eq!(d.argv, "node server.js --port 3000");
        assert_eq!(d.container().as_deref(), Some("app.service"));
    }

    #[test]
    fn remote_scan_handles_missing_sections_and_empty_cmd() {
        let scan = parse_listener_scan("LISTEN 0 128 127.0.0.1:80 0.0.0.0:*\n");
        assert_eq!(scan.listeners.len(), 1);
        assert!(scan.details.is_empty());
        let scan =
            parse_listener_scan("===WICKET-PROCS===\nWICKET_PID 7\nWICKET_USER root\nWICKET_CMD\n");
        let d = scan.details.get(&7).unwrap();
        assert_eq!(d.user, "root");
        assert_eq!(d.argv, "");
    }

    #[test]
    fn proc_helpers_handle_comm_spaces_and_cmdlines() {
        let mut fields = vec!["S", "1"];
        fields.extend(std::iter::repeat_n("0", 17));
        fields.push("9876");
        fields.push("21");
        let stat = format!("123 (my app) {}", fields.join(" "));
        let (ppid, start) = parse_proc_stat(&stat);
        assert_eq!(ppid, Some(1));
        assert_eq!(start, 9876);
        assert_eq!(
            cmdline_to_string(b"node\0server.js\0--port\x003000\0"),
            "node server.js --port 3000"
        );
        assert_eq!(
            uid_from_status("Name:\tnode\nUid:\t1000\t1000\t1000\t1000\n"),
            Some(1000)
        );
        assert_eq!(
            user_from_passwd(
                "root:x:0:0::/root:/bin/sh\nteo:x:1000:1000::/home/teo:/bin/sh\n",
                1000
            )
            .as_deref(),
            Some("teo")
        );
    }

    #[test]
    fn icons_cover_more_services() {
        for name in [
            "uvicorn", "deno", "caddy", "kubectl", "ollama", "valkey", "jupyter",
        ] {
            assert!(icon_for(name).is_some(), "{name} should have an icon");
        }
    }

    #[test]
    fn local_listener_owner_parsers() {
        let ss = "LISTEN 0 128 127.0.0.1:80 0.0.0.0:* users:((\"nginx\",pid=123,fd=6))\n";
        let p = local_listener_owner_from_ss(ss, 80).unwrap();
        assert_eq!(p.name, "nginx");
        assert_eq!(p.pid, Some(123));
        assert!(local_listener_owner_from_ss(ss, 81).is_none());
        let lsof = "nginx 123 teo 6u IPv4 0x1 0t0 TCP 127.0.0.1:80 (LISTEN)\n";
        let p = local_listener_owner_from_lsof(lsof, 80).unwrap();
        assert_eq!(p.name, "nginx");
        assert!(local_listener_owner_from_lsof(lsof, 8080).is_none());
    }
}
