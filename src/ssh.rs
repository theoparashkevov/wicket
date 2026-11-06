//! Thin adapter over the OpenSSH client binary.
//!
//! wicket deliberately does NOT implement SSH itself: it drives the same
//! `ssh` CLI that the bash version used, so ControlMaster, ~/.ssh/config,
//! keys and agent behaviour are inherited unchanged. Swap this module if the
//! transport ever changes; nothing else should care.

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
