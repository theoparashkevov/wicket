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

/// One listening socket from `ss -tlnHp`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listener {
    /// `addr:port`, the format the watcher's port parser consumes
    pub addr_port: String,
    pub proc: Option<ProcInfo>,
}

/// Nerd Font devicon for a process name; None = render the text name.
pub fn icon_for(name: &str) -> Option<&'static str> {
    let n = name.to_ascii_lowercase();
    let has = |prefix: &str| n == prefix || n.starts_with(&format!("{prefix}-"));
    let contains = |needle: &str| n.contains(needle);
    if has("node") || contains("nodejs") || has("bun") || has("deno") || has("npm") {
        Some("\u{e718}")
    } else if n.starts_with("python") || has("uvicorn") || has("gunicorn") || has("flask") {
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
    } else if has("docker") || has("docker-proxy") || has("containerd") {
        Some("\u{e7b0}")
    } else if n.starts_with("postgres") {
        Some("\u{e76e}")
    } else if n.starts_with("mysql") || n.starts_with("mariadb") {
        Some("\u{e704}")
    } else if n.starts_with("redis") || n.starts_with("valkey") {
        Some("\u{e76d}")
    } else if n.starts_with("mongod") || n.starts_with("mongo") {
        Some("\u{f1c0}")
    } else if n.starts_with("sshd") {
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
        let proc = parse_ss_procs(proc_field).into_iter().next();
        listeners.push(Listener {
            addr_port: local.to_string(),
            proc,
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
pub fn local_client_procs() -> Option<BTreeMap<u16, Vec<ProcInfo>>> {
    let out = Command::new("ss")
        .args(["-tnpH", "state", "established"])
        .stdin(std::process::Stdio::null())
        .output();
    if let Ok(out) = out {
        if out.status.success() {
            return Some(parse_ss_local_clients(&String::from_utf8_lossy(
                &out.stdout,
            )));
        }
    }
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
        assert_eq!(l[0].proc.as_ref().unwrap().name, "node");
        assert_eq!(l[1].addr_port, "[::]:8080");
        assert_eq!(l[1].proc.as_ref().unwrap().name, "python3");
        assert_eq!(l[2].addr_port, "127.0.0.1:5432");
        assert!(l[2].proc.is_none());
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
}
