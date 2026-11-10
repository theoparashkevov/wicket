//! Thin adapter over the OpenSSH client binary.
//!
//! wicket deliberately does NOT implement SSH itself: it drives the same
//! `ssh` CLI that the bash version used, so ControlMaster, ~/.ssh/config,
//! keys and agent behaviour are inherited unchanged. Swap this module if the
//! transport ever changes; nothing else should care.
//!
//! This is also the only module that spawns child processes at all — the
//! clipboard helper below lives here for that reason, not because it has
//! anything to do with SSH.

use std::process::Command;

/// One forward entry as reported by `ssh -O forward`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedForward {
    /// true for `-R` (remote) forwards, false for `-L`
    pub reverse: bool,
    /// full spec usable with `ssh -O cancel -L/-R`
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
        let (reverse, rest) = match line.strip_prefix("-R ") {
            Some(r) => (true, r),
            None => match line.strip_prefix("-L ") {
                Some(r) => (false, r),
                None => continue,
            },
        };
        let Some((left, right)) = rest.split_once(" -> ") else {
            continue;
        };
        let left = left.trim();
        let right = right.trim();
        let (bind, port) = match left.rsplit_once(':') {
            Some((b, p)) => (b.to_string(), p),
            None => (String::new(), left),
        };
        let Ok(port) = port.parse::<u16>() else {
            continue;
        };
        out_list.push(ListedForward {
            reverse,
            spec: format!("{left}:{right}"),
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
    fn run(&self, args: &[String]) -> Option<std::process::Output> {
        Command::new("ssh")
            .args(args)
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
        match self.run(&["-MNf".into(), self.host.clone()]) {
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

    /// Listening TCP sockets on the remote as `addr:port` strings.
    pub fn remote_listeners(&self) -> Option<Vec<String>> {
        let out = self.run(&[
            "-o".into(),
            "BatchMode=yes".into(),
            "-o".into(),
            "ConnectTimeout=5".into(),
            self.host.clone(),
            "ss -tlnH | awk '{print $4}'".into(),
        ])?;
        if !out.status.success() {
            return None;
        }
        Some(
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(|l| l.to_string())
                .collect(),
        )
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

    pub fn add_forward(&self, spec: &str) -> bool {
        self.run(&[
            "-O".into(),
            "forward".into(),
            "-L".into(),
            spec.to_string(),
            self.host.clone(),
        ])
        .map(|o| o.status.success())
        .unwrap_or(false)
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
}

/// Copy `text` to the system clipboard using the first available of
/// `wl-copy`, `xclip`, or `pbcopy`.
pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    fn try_copy(cmd: &str, args: &[&str], text: &str) -> bool {
        Command::new(cmd)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write;
                child
                    .stdin
                    .as_mut()
                    .expect("piped stdin")
                    .write_all(text.as_bytes())?;
                child.wait()
            })
            .map(|s| s.success())
            .unwrap_or(false)
    }

    if try_copy("wl-copy", &[], text)
        || try_copy("xclip", &["-selection", "clipboard"], text)
        || try_copy("pbcopy", &[], text)
    {
        Ok(())
    } else {
        Err("no clipboard tool found (tried wl-copy, xclip, pbcopy)".into())
    }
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
    fn parse_empty_output_is_empty() {
        assert!(parse_forward_listing("").is_empty());
        assert!(parse_forward_listing("mux_client: error\n").is_empty());
    }
}
