//! The private-data check over every tracked file, for CI and the land gates: it runs
//! `tools/private_check/scan.sh tree`, the one matcher the git hooks and devhub share. The rules
//! are `tools/private_check/rules` plus the untracked `~/.makepad/private_patterns`; scan.sh says
//! how they read and AGENTS.md says what to write instead.
use std::path::PathBuf;
use std::process::{Command, ExitCode};

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The POSIX shell scan.sh runs under: `sh`, or on Windows the one Git for Windows ships
/// (`<git>/mingw64/libexec/git-core` is git's exec path, `<git>/bin/sh.exe` its shell).
fn shell() -> Result<PathBuf, String> {
    if !cfg!(windows) {
        return Ok(PathBuf::from("sh"));
    }
    let exec = git(&["--exec-path"]).ok_or("git --exec-path failed")?;
    let mut root = PathBuf::from(exec);
    for _ in 0..3 {
        root.pop();
    }
    let sh = root.join("bin").join("sh.exe");
    if sh.is_file() {
        Ok(sh)
    } else {
        Err(format!("no Git for Windows shell at {}", sh.display()))
    }
}

fn main() -> ExitCode {
    let Some(top) = git(&["rev-parse", "--show-toplevel"]) else {
        eprintln!("private check: not inside a git checkout");
        return ExitCode::from(2);
    };
    let sh = match shell() {
        Ok(sh) => sh,
        Err(e) => {
            eprintln!("private check: {e}");
            return ExitCode::from(2);
        }
    };
    let scan = PathBuf::from(&top).join("tools").join("private_check").join("scan.sh");
    match Command::new(&sh).arg(&scan).arg("tree").current_dir(&top).status() {
        Ok(status) if status.success() => ExitCode::SUCCESS,
        Ok(status) => ExitCode::from(status.code().unwrap_or(1).clamp(1, 255) as u8),
        Err(e) => {
            eprintln!("private check: cannot run {} {}: {e}", sh.display(), scan.display());
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::Stdio;

    /// scan.sh over `input` with the tracked rules alone: its output.
    fn scan(args: &[&str], input: &str) -> String {
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scan.sh");
        let mut child = Command::new(shell().unwrap())
            .arg(script)
            .args(args)
            .env("MAKEPAD_PRIVATE_PATTERNS", "none")
            .env("MAKEPAD_NODES_CONF", "none")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
    }

    #[test]
    fn third_party_sources_are_not_cited_in_os_rust_files() {
        let cited = |path: &str, line: &str| {
            scan(&["diff"], &format!("+++ b/{path}\n@@ -0,0 +1 @@\n+{line}\n")).contains(&format!("{path}:1: third-party-source-cite"))
        };
        for line in ["// as Panfrost does", "// src/asahi/lib/x.h", "// `clk-rk3399.c`", "// (iwl-fh.h)", "// v5.xml:12", "// arm_init_sptm.c", "// src/gravity/lib/x.c", "// linux/drivers/gpu/drm/x/y.c:7", "// fw/api/tx.h"] {
            assert!(cited("os/drivers/new/src/lib.rs", line), "{line}");
            assert!(!cited("docs/notes.md", line) && !cited("libs/os/a.rs", line) && !cited("os/README.md", line), "{line}");
            assert!(!cited("THIRD_PARTY_NOTICES.md", line) && !cited("docs/legal/a.md", line), "{line}");
            assert!(!scan(&["text", "a message"], line).contains("third-party-source-cite"), "{line}");
        }
        for line in ["// RK3399 TRM, CRU_CLKGATE_CON12", "// clk-gate.count", "let v5 = xml;", "// docs/hw-specs/rk3399-mali-t860-midgard.md", "// os/drivers/net/wireless/src/lib.rs", "// THIRD_PARTY_NOTICES.md"] {
            assert!(!cited("os/drivers/new/src/lib.rs", line), "{line}");
        }
        // an allowed file is let through by its own path only
        assert!(!cited("os/platforms/apple/drivers/apple_agx/src/desc.rs", "// panfrost"));
        assert!(cited("os/platforms/rk3399/mali/src/desc.rs", "// panfrost"));
        // the notices file may name a dual licence, but holds no file under a copyleft header
        let notices = |line: &str| scan(&["diff"], &format!("+++ b/THIRD_PARTY_NOTICES.md\n@@ -0,0 +1 @@\n+{line}\n"));
        assert_eq!(notices("Dual-licensed `GPL-2.0 OR BSD-3-Clause`; used under BSD-3-Clause."), "");
        assert!(notices(concat!("SPDX-License", "-Identifier: GPL-2.0-only")).contains("copyleft-license"));
    }
}
