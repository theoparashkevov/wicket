//! SSH_ASKPASS bridge: lets the TUI answer ssh's password / key-passphrase
//! prompts even though the terminal is owned by the TUI in raw mode.
//!
//! Flow: `ssh.rs` spawns every ssh with `SSH_ASKPASS=<wicket itself>` and
//! `SSH_ASKPASS_REQUIRE=force` (OpenSSH ≥ 8.4). When ssh needs a secret it
//! execs `wicket --askpass <prompt>`, which connects to a per-user Unix
//! socket (`serve()` below, owned by the main thread's event loop) and
//! forwards the request as `Event::AskPass`. The TUI shows a popup; the
//! reply travels back over the socket and the helper prints it for ssh.
//!
//! Wire protocol (both directions length-prefixed, little-endian u32):
//! request = host, prompt; reply = secret (empty = cancel).

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::Duration;

use crate::watcher::Event;

/// env var the helper uses to find the socket (set by main for children)
pub const SOCK_ENV: &str = "WICKET_ASKPASS_SOCK";
/// env var `ssh.rs` sets per-spawn so the popup can name the host
pub const HOST_ENV: &str = "WICKET_ASKPASS_HOST";

/// how long `serve` waits for the TUI to answer before cancelling a request
const REPLY_TIMEOUT: Duration = Duration::from_secs(600);

pub fn socket_path() -> PathBuf {
    let who = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "user".into());
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(format!("{dir}/wicket-askpass-{who}.sock"))
}

fn write_frame(stream: &mut UnixStream, parts: &[&str]) -> std::io::Result<()> {
    let mut buf = Vec::new();
    for p in parts {
        buf.extend_from_slice(&(p.len() as u32).to_le_bytes());
        buf.extend_from_slice(p.as_bytes());
    }
    stream.write_all(&buf)
}

/// read exactly `n` length-prefixed parts (the peer keeps the stream open,
/// so reading-until-EOF would deadlock)
fn read_parts(stream: &mut UnixStream, n: usize) -> std::io::Result<Vec<String>> {
    let mut parts = Vec::with_capacity(n);
    for _ in 0..n {
        let mut len = [0u8; 4];
        stream.read_exact(&mut len)?;
        let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
        stream.read_exact(&mut buf)?;
        parts.push(String::from_utf8_lossy(&buf).into_owned());
    }
    Ok(parts)
}

/// Entry point for the hidden `wicket --askpass <prompt…>` re-exec.
/// Prints the secret on stdout (exit 0), or exits 1 on cancel/error —
/// ssh then fails the connection normally.
pub fn run_helper(prompt: &str) -> i32 {
    let Some(sock) = std::env::var(SOCK_ENV).ok().filter(|s| !s.is_empty()) else {
        eprintln!("wicket-askpass: {SOCK_ENV} not set");
        return 1;
    };
    let host = std::env::var(HOST_ENV).unwrap_or_default();
    let Ok(mut stream) = UnixStream::connect(&sock) else {
        eprintln!("wicket-askpass: cannot connect to {sock}");
        return 1;
    };
    if write_frame(&mut stream, &[&host, prompt]).is_err() {
        return 1;
    }
    match read_parts(&mut stream, 1) {
        Ok(parts) if parts.first().is_some_and(|s| !s.is_empty()) => {
            println!("{}", parts[0]);
            0
        }
        _ => 1,
    }
}

/// Accept askpass requests and forward them to the TUI as `Event::AskPass`.
/// Runs on its own thread for the lifetime of the TUI; the process exit
/// reaps it. Stale socket files from a previous run are removed first.
pub fn serve(listener: UnixListener, ev_tx: Sender<Event>) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let ev_tx = ev_tx.clone();
        std::thread::spawn(move || {
            let Ok(parts) = read_parts(&mut stream, 2) else {
                return;
            };
            let (host, prompt) = match parts.as_slice() {
                [h, p, ..] => (h.clone(), p.clone()),
                _ => return,
            };
            let (reply_tx, reply_rx) = std::sync::mpsc::channel::<Option<String>>();
            if ev_tx.send(Event::AskPass(host, prompt, reply_tx)).is_err() {
                return; // TUI gone
            }
            let reply = reply_rx.recv_timeout(REPLY_TIMEOUT).unwrap_or(None);
            let secret = reply.unwrap_or_default();
            let _ = write_frame(&mut stream, &[&secret]);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn frame_roundtrip() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        write_frame(&mut a, &["dev-teo", "password: «ü»"]).unwrap();
        drop(a);
        let parts = read_parts(&mut b, 2).unwrap();
        assert_eq!(parts, vec!["dev-teo", "password: «ü»"]);
    }

    #[test]
    fn helper_fails_without_socket_env() {
        std::env::remove_var(SOCK_ENV);
        assert_eq!(run_helper("prompt"), 1);
    }

    #[test]
    fn serve_forwards_request_and_returns_reply() {
        let path =
            std::env::temp_dir().join(format!("wicket-askpass-test-{}-1.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let (ev_tx, ev_rx) = channel::<Event>();
        std::thread::spawn(move || serve(listener, ev_tx));

        let mut client = UnixStream::connect(&path).unwrap();
        write_frame(&mut client, &["dev", "pw?"]).unwrap();
        let Event::AskPass(host, prompt, reply) = ev_rx.recv().unwrap() else {
            panic!("expected AskPass event");
        };
        assert_eq!(host, "dev");
        assert_eq!(prompt, "pw?");
        reply.send(Some("s3cret".into())).unwrap();

        let parts = read_parts(&mut client, 1).unwrap();
        assert_eq!(parts, vec!["s3cret"]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn serve_cancels_when_tui_drops_sender() {
        let path =
            std::env::temp_dir().join(format!("wicket-askpass-test-{}-2.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let (ev_tx, ev_rx) = channel::<Event>();
        std::thread::spawn(move || serve(listener, ev_tx));
        drop(ev_rx); // TUI gone before any request arrives

        let mut client = UnixStream::connect(&path).unwrap();
        write_frame(&mut client, &["dev", "pw?"]).unwrap();
        // the handler's event send fails, it closes the stream; the helper
        // side sees EOF instead of hanging
        assert!(read_parts(&mut client, 1).is_err());
        let _ = std::fs::remove_file(&path);
    }
}
