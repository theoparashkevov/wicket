//! System clipboard helper. Lives in its own module: it spawns child
//! processes like `ssh.rs` does, but has nothing to do with SSH.

use std::process::Command;

/// Copy `text` to the system clipboard using the first available of
/// `wl-copy`, `xclip`, or `pbcopy`.
pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    copy_with(
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("pbcopy", &[]),
        ],
        text,
    )
}

fn copy_with(tools: &[(&str, &[&str])], text: &str) -> Result<(), String> {
    fn try_copy(cmd: &str, args: &[&str], text: &str) -> bool {
        Command::new(cmd)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write;
                if let Some(mut stdin) = child.stdin.take() {
                    stdin.write_all(text.as_bytes())?;
                } // stdin dropped here → EOF, so readers like cat can exit
                child.wait()
            })
            .map(|s| s.success())
            .unwrap_or(false)
    }

    if tools.iter().any(|(cmd, args)| try_copy(cmd, args, text)) {
        Ok(())
    } else {
        Err(format!(
            "no clipboard tool found (tried {})",
            tools.iter().map(|(c, _)| *c).collect::<Vec<_>>().join(", ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::copy_with;

    #[test]
    fn succeeds_with_first_working_tool() {
        // `cat` reads stdin and exits 0 — a stand-in for a working tool
        assert!(copy_with(&[("cat", &[])], "hello").is_ok());
    }

    #[test]
    fn falls_through_to_the_next_tool() {
        assert!(copy_with(&[("wicket-no-such-binary-xyz", &[]), ("cat", &[])], "hello").is_ok());
    }

    #[test]
    fn errors_when_no_tool_works_and_names_them() {
        let err = copy_with(
            &[
                ("wicket-no-such-binary-xyz", &[]),
                ("wicket-also-missing", &[]),
            ],
            "hello",
        )
        .unwrap_err();
        assert!(err.contains("wicket-no-such-binary-xyz"));
        assert!(err.contains("wicket-also-missing"));
    }
}
