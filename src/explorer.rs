//! Port/process explorer data: local listeners and remote listeners turned
//! into a uniform list of `PortEntry` records for the TUI.

use crate::process::{
    endpoint_port, local_details, local_listener_owner_from_lsof, KnownProc, ListenerScan,
};
use std::collections::BTreeMap;
use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortSource {
    Local,
    Remote,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortEntry {
    pub source: PortSource,
    /// `"local"` for local listeners, otherwise the watched ssh host
    pub host: String,
    pub port: u16,
    pub proto: String,
    pub bind: String,
    pub state: String,
    pub owners: Vec<KnownProc>,
}

impl PortEntry {
    pub fn primary(&self) -> Option<&KnownProc> {
        self.owners.first()
    }

    pub fn label(&self) -> String {
        self.primary()
            .map(|p| p.info.name.clone())
            .unwrap_or_else(|| "unknown".into())
    }
}

pub fn search_terms(entry: &PortEntry) -> String {
    let mut terms = vec![
        entry.port.to_string(),
        entry.proto.to_lowercase(),
        entry.bind.to_lowercase(),
        entry.host.to_lowercase(),
    ];
    for owner in &entry.owners {
        terms.push(owner.info.name.to_lowercase());
        if let Some(pid) = owner.info.pid {
            terms.push(pid.to_string());
        }
        terms.push(owner.details.user.to_lowercase());
        terms.push(owner.details.argv.to_lowercase());
    }
    terms.join(" ")
}

pub fn scan_remote(scan: &ListenerScan, host: &str) -> Vec<PortEntry> {
    let mut by_port: BTreeMap<u16, PortEntry> = BTreeMap::new();
    for listener in &scan.listeners {
        let Some(port) = endpoint_port(&listener.addr_port) else {
            continue;
        };
        let (bind, proto) = split_addr_proto(&listener.addr_port);
        let entry = by_port.entry(port).or_insert_with(|| PortEntry {
            source: PortSource::Remote,
            host: host.to_string(),
            port,
            proto: proto.to_string(),
            bind: bind.to_string(),
            state: "LISTEN".into(),
            owners: Vec::new(),
        });
        for info in &listener.procs {
            let details = info
                .pid
                .and_then(|pid| scan.details.get(&pid).cloned())
                .unwrap_or_default();
            if !entry.owners.iter().any(|o| o.info.pid == info.pid) {
                entry.owners.push(KnownProc {
                    info: info.clone(),
                    details,
                });
            }
        }
    }
    by_port.into_values().collect()
}

pub fn scan_local() -> Vec<PortEntry> {
    let raw = {
        let out = Command::new("ss")
            .args(["-tlnHp"])
            .stdin(std::process::Stdio::null())
            .output();
        if let Ok(out) = out {
            if out.status.success() {
                crate::process::parse_ss_listeners(&String::from_utf8_lossy(&out.stdout))
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        }
    };
    let mut by_port: BTreeMap<u16, PortEntry> = BTreeMap::new();
    for listener in &raw {
        let Some(port) = endpoint_port(&listener.addr_port) else {
            continue;
        };
        let (bind, proto) = split_addr_proto(&listener.addr_port);
        let entry = by_port.entry(port).or_insert_with(|| PortEntry {
            source: PortSource::Local,
            host: "local".into(),
            port,
            proto: proto.to_string(),
            bind: bind.to_string(),
            state: "LISTEN".into(),
            owners: Vec::new(),
        });
        for info in &listener.procs {
            let details = info.pid.map(local_details).unwrap_or_default();
            if !entry.owners.iter().any(|o| o.info.pid == info.pid) {
                entry.owners.push(KnownProc {
                    info: info.clone(),
                    details,
                });
            }
        }
    }
    if !by_port.is_empty() {
        return by_port.into_values().collect();
    }

    // lsof fallback (macOS / no ss): one line per listening socket
    let out = Command::new("lsof")
        .args(["-nP", "-iTCP", "-sTCP:LISTEN"])
        .stdin(std::process::Stdio::null())
        .output()
        .ok();
    if let Some(out) = out {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let Some((before, _)) = line.split_once(" (") else {
                    continue;
                };
                let Some(endpoint) = before.split_whitespace().last() else {
                    continue;
                };
                let Some(port) = endpoint_port(endpoint) else {
                    continue;
                };
                let Some(owner) = local_listener_owner_from_lsof(line, port) else {
                    continue;
                };
                let entry = by_port.entry(port).or_insert_with(|| PortEntry {
                    source: PortSource::Local,
                    host: "local".into(),
                    port,
                    proto: "tcp".into(),
                    bind: bind_of(endpoint).to_string(),
                    state: "LISTEN".into(),
                    owners: Vec::new(),
                });
                let details = owner.pid.map(local_details).unwrap_or_default();
                if !entry.owners.iter().any(|o| o.info.pid == owner.pid) {
                    entry.owners.push(KnownProc {
                        info: owner,
                        details,
                    });
                }
            }
        }
    }
    by_port.into_values().collect()
}

fn split_addr_proto(addr_port: &str) -> (String, String) {
    let (bind, _) = addr_port.rsplit_once(':').unwrap_or((addr_port, ""));
    let proto = if bind.contains(':') || addr_port.starts_with('[') {
        "tcp6"
    } else {
        "tcp"
    };
    (bind_of(bind).to_string(), proto.to_string())
}

fn bind_of(endpoint: &str) -> &str {
    let trimmed = endpoint.trim();
    trimmed
        .trim_start_matches('[')
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(trimmed)
        .trim_start_matches('*')
}

/// local scanning loop for the `main` thread
pub fn run_local_scanner(tx: std::sync::mpsc::Sender<crate::watcher::Event>) {
    loop {
        let ports = scan_local();
        let _ = tx.send(crate::watcher::Event::Ports("local".into(), ports));
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::{Listener, ProcInfo};

    #[test]
    fn remote_scan_groups_owners_and_details() {
        let scan = crate::process::ListenerScan {
            listeners: vec![
                Listener {
                    addr_port: "127.0.0.1:3000".into(),
                    procs: vec![
                        ProcInfo {
                            name: "node".into(),
                            pid: Some(42),
                        },
                        ProcInfo {
                            name: "worker".into(),
                            pid: Some(43),
                        },
                    ],
                },
                Listener {
                    addr_port: "[::]:8080".into(),
                    procs: vec![],
                },
            ],
            details: [(
                42,
                crate::process::ProcDetails {
                    user: "demo".into(),
                    argv: "node server.js".into(),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
        };
        let entries = scan_remote(&scan, "dev-box");
        assert_eq!(entries.len(), 2);
        let e3000 = entries.iter().find(|e| e.port == 3000).unwrap();
        assert_eq!(e3000.host, "dev-box");
        assert_eq!(e3000.owners.len(), 2);
        assert_eq!(e3000.owners[0].details.argv, "node server.js");
        assert!(search_terms(e3000).contains("node server.js"));
        assert!(entries.iter().any(|e| e.port == 8080));
    }
}
