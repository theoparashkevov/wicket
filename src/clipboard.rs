//! System clipboard helper. Lives in its own module: it spawns child
//! processes like `ssh.rs` does, but has nothing to do with SSH.

use std::process::Command;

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
