//! The Mac login password, asked in a system dialog only when `bless --stdinpass`
//! needs the Machine Owner: `osascript` shows a top-level `display dialog` (no
//! `tell application`, so no Automation consent) with the prompt as its one
//! argument. The answer goes straight from the pipe into a `Secret`; nothing
//! keeps it. The worker calls this, never the UI thread, and never in Dry Run.
#![forbid(unsafe_code)]

use crate::worker::Secret;
use makepad_os_apple_installer::{InstallerError, Result};
use std::io::Read;
use std::process::{Command, Stdio};

const OSASCRIPT: &str = "/usr/bin/osascript";

/// Constant: the prompt arrives as `argv`, so no text is ever spliced into the script.
const SCRIPT: &str = r#"on run argv
return text returned of (display dialog (item 1 of argv) default answer "" with hidden answer with title "MakepadOS Installer" buttons {"Cancel", "Continue"} default button "Continue" cancel button "Cancel")
end run"#;

/// Asks `user` for the password; `Ok(None)` when they cancel.
pub type AskOwner = fn(user: &str) -> Result<Option<Secret>>;

fn prompt(user: &str) -> String {
    let who = if user.is_empty() { String::new() } else { format!(" ({user})") };
    format!("Apple Silicon requires your Mac login password{who} once to authorize the startup disk.\n\nIt is never stored.")
}

fn args(user: &str) -> [String; 3] {
    ["-e".into(), SCRIPT.into(), prompt(user)]
}

/// `osascript` prints the answer and one newline; Cancel and Esc end it with error -128.
fn answer(success: bool, mut out: Secret, stderr: &[u8]) -> Result<Option<Secret>> {
    if !success {
        let detail = String::from_utf8_lossy(stderr);
        if detail.contains("-128") {
            return Ok(None);
        }
        return Err(InstallerError::ToolFailed { tool: "osascript", detail: detail.trim().to_owned() });
    }
    if out.0.last() == Some(&b'\n') {
        out.0.pop();
    }
    if out.0.is_empty() {
        return Err(InstallerError::ElevatedRejected("no password was entered".into()));
    }
    Ok(Some(out))
}

/// Blocks until the dialog is answered.
pub fn ask(user: &str) -> Result<Option<Secret>> {
    let io = |e: std::io::Error| InstallerError::Io(format!("password dialog: {e}"));
    let mut child = Command::new(OSASCRIPT)
        .args(args(user))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(io)?;
    // Room for any password without a reallocation leaving a copy behind.
    let mut out = Secret(Vec::with_capacity(4096));
    let mut stderr = Vec::new();
    let read = child.stdout.take().map_or(Ok(0), |mut pipe| pipe.read_to_end(&mut out.0));
    let read = read.and_then(|_| child.stderr.take().map_or(Ok(0), |mut pipe| pipe.read_to_end(&mut stderr)));
    let status = child.wait().map_err(io)?;
    read.map_err(io)?;
    answer(status.success(), out, &stderr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prompt_is_one_argument_and_cancel_is_not_an_error() {
        let hostile = "o'neil\" & (do shell script \"id\") & \"";
        let [flag, script, text] = args(hostile);
        assert_eq!((flag.as_str(), script.as_str()), ("-e", SCRIPT), "the script never changes with the user");
        assert_eq!(
            text,
            format!("Apple Silicon requires your Mac login password ({hostile}) once to authorize the startup disk.\n\nIt is never stored.")
        );
        assert!(!prompt("").contains("()"), "no empty brackets without a user name");
        assert!(SCRIPT.contains("display dialog (item 1 of argv)") && SCRIPT.contains("with hidden answer"));
        assert!(!SCRIPT.contains("tell "), "a top-level dialog asks for no Automation consent");

        let cancelled = b"0:150: execution error: User canceled. (-128)\n";
        assert!(matches!(answer(false, Secret::default(), cancelled), Ok(None)), "Cancel and Esc are a clean no");
        assert!(matches!(
            answer(false, Secret::default(), b"osascript: no display\n"),
            Err(InstallerError::ToolFailed { tool: "osascript", .. })
        ));
        let typed = answer(true, Secret(b" pass word \n\n".to_vec()), b"").unwrap().unwrap();
        assert_eq!(typed.0, b" pass word \n", "only the one trailing newline goes; spaces stay");
        assert!(matches!(answer(true, Secret(b"\n".to_vec()), b""), Err(InstallerError::ElevatedRejected(_))));
    }
}
