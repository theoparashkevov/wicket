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

    pub fn add_forward(&self, port: u16) -> bool {
        let spec = format!("{port}:127.0.0.1:{port}");
        self.run(&[
            "-O".into(),
            "forward".into(),
            "-L".into(),
            spec,
            self.host.clone(),
        ])
        .map(|o| o.status.success())
        .unwrap_or(false)
    }

    pub fn cancel_forward(&self, port: u16) -> bool {
        let spec = format!("{port}:127.0.0.1:{port}");
        self.run(&[
            "-O".into(),
            "cancel".into(),
            "-L".into(),
            spec,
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
