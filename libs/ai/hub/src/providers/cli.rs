//! Shared plumbing for the headless-CLI providers (`claude`, `codex`,
//! `grok`, `agy`): find the executable, spawn ONE process per turn in its own
//! process group with an empty working directory, stream its stdout and
//! stderr lines back without ever blocking the caller, and kill the whole
//! group on cancel.
//!
//! Why CLIs at all: they are the vendors' own logged-in clients. The broker
//! host authenticates each once (`claude login`, `codex login`, `grok`) and
//! from then on NO API key exists anywhere in our stack — not in server
//! config, not on the wire, not on a game client. A host without a CLI
//! reports that provider `Unavailable` and nothing else changes; a game
//! client never learns more than "available" or the reason it is not.
//!
//! The providers differ only in argv and in the line protocol they
//! print; `claude` and `grok` both speak the Anthropic Messages stream
//! format ([`crate::providers::claude::parse_stream_line`]), `codex` speaks
//! its own item/turn events ([`crate::providers::codex_cli`]) and `agy` its
//! own step events ([`crate::providers::agy_cli`]).

use std::ffi::{OsStr, OsString};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::OnceLock;

enum IoLine {
    Out(String),
    Err(String),
    Exit,
}

/// Resolve a CLI executable. A launch with no model
/// ([`super::no_model`]) finds none, wherever one is. An explicit
/// `env_override` path wins and, when it is not a file, nothing else is
/// tried — a wrong override must fail loudly, not fall back to whatever is
/// on `$PATH`. Otherwise `$PATH`, then the vendors' usual install dirs
/// (`extra` may use a leading `~`).
pub fn find_cli(env_override: &str, name: &str, extra: &[&str]) -> Option<PathBuf> {
    // USERPROFILE on Windows (HOME is usually unset there), HOME elsewhere.
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap_or_default();
    let provider = std::env::var_os(super::PROVIDER_ENV);
    find_cli_from(provider.as_deref(), std::env::var_os(env_override), std::env::var_os("PATH").as_deref(), Path::new(&home), name, extra)
}

/// [`find_cli`] with the provider, the override, `PATH` and the home dir given.
fn find_cli_from(provider: Option<&OsStr>, override_path: Option<OsString>, path: Option<&OsStr>, home: &Path, name: &str, extra: &[&str]) -> Option<PathBuf> {
    if super::no_model_in(provider).is_some() {
        return None;
    }
    if let Some(p) = override_path {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    find_cli_in(path, home, name, extra)
}

/// [`find_cli`] past the override, with `PATH` and the home dir given.
fn find_cli_in(path: Option<&OsStr>, home: &Path, name: &str, extra: &[&str]) -> Option<PathBuf> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("AppData").join("Local"));
    let app_data = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("AppData").join("Roaming"));
    find_cli_in_dirs(path, home, &local_app_data, &app_data, name, extra)
}

fn find_cli_in_dirs(
    path: Option<&OsStr>,
    home: &Path,
    local_app_data: &Path,
    app_data: &Path,
    name: &str,
    extra: &[&str],
) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = path.map(|path| std::env::split_paths(path).map(|dir| dir.join(name)).collect()).unwrap_or_default();
    let home_text = home.to_string_lossy();
    let local_text = local_app_data.to_string_lossy();
    let roaming_text = app_data.to_string_lossy();
    candidates.extend(extra.iter().map(|e| {
        let expanded = if let Some(rest) = e.strip_prefix("%LOCALAPPDATA%") {
            format!("{local_text}{rest}")
        } else if let Some(rest) = e.strip_prefix("%APPDATA%") {
            format!("{roaming_text}{rest}")
        } else {
            e.replacen('~', &home_text, 1)
        };
        PathBuf::from(expanded)
    }));
    candidates.push(home.join(".local/bin").join(name));
    candidates.push(PathBuf::from("/usr/local/bin").join(name));
    candidates.push(PathBuf::from("/opt/homebrew/bin").join(name));
    candidates.into_iter().find_map(executable)
}

/// The file that runs `candidate`. On Windows a command is a file named
/// with one of the PATHEXT extensions (`claude` installs as `claude.exe`,
/// a package manager's install as `claude.cmd` beside an extensionless
/// shell shim that Windows cannot start), so those names are tried in
/// PATHEXT's order.
fn executable(candidate: PathBuf) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let pathext = std::env::var("PATHEXT").unwrap_or_default();
        // Only what CreateProcess starts (std runs .bat/.cmd through cmd).
        let mut exts: Vec<String> = pathext
            .split(';')
            .map(|ext| ext.trim().to_ascii_lowercase())
            .filter(|ext| matches!(ext.as_str(), ".com" | ".exe" | ".bat" | ".cmd"))
            .collect();
        for ext in [".exe", ".cmd"] {
            if !exts.iter().any(|e| e == ext) {
                exts.push(ext.to_string());
            }
        }
        exts.iter()
            .map(|ext| {
                let mut file = candidate.clone().into_os_string();
                file.push(ext);
                PathBuf::from(file)
            })
            .find(|file| file.is_file())
    }
    #[cfg(not(windows))]
    candidate.is_file().then_some(candidate)
}

/// An empty, PRIVATE working directory for ONE CLI turn. Every CLI here
/// has file tools of some kind; pointing them at an empty directory means
/// there is nothing to read and nothing of ours to touch. Per-turn and
/// mode 0700: turns never see each other's leftovers, and no other user on
/// the host can read a prompt file staged inside it. The dir is handed to
/// [`CliTurn::spawn`], which removes it when the turn is reaped or killed.
pub fn turn_dir(name: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir()
        .join("makepad-asset-chat")
        .join(format!("{name}-{}-{n}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    dir
}

/// The command for one CLI turn: `env_clear` plus the minimal allowlist
/// each vendor CLI was VERIFIED to need (2026-08-26, macOS: claude needs
/// HOME + USER/LOGNAME for its keychain credentials; codex and grok need
/// only HOME for `~/.codex` / `~/.grok`; all need PATH; agy runs with this
/// set, 2026-11-30). Everything else —
/// tokens, cloud credentials, proxy settings, our own MAKEPAD_* config —
/// never reaches the child. TERM is pinned to `dumb` so no CLI tries to
/// render.
pub fn cli_command(exe: &std::path::Path, cwd: &std::path::Path) -> Command {
    let mut command = Command::new(exe);
    command.current_dir(cwd);
    command.env_clear();
    #[cfg(unix)]
    const KEEP: &[&str] = &["HOME", "PATH", "USER", "LOGNAME"];
    // Windows processes need the system set to start at all; keep the
    // narrow standard set the loaders, TLS/crypto stores and CLIs rely on.
    #[cfg(not(unix))]
    const KEEP: &[&str] = &[
        "PATH", "PATHEXT", "OS", "SYSTEMROOT", "SYSTEMDRIVE", "WINDIR", "COMSPEC",
        "PROGRAMFILES", "PROGRAMFILES(X86)", "PROGRAMDATA", "COMMONPROGRAMFILES",
        "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE",
        "USERPROFILE", "HOME", "APPDATA", "LOCALAPPDATA", "TEMP", "TMP",
        "USERNAME", "USERDOMAIN", "HOMEDRIVE", "HOMEPATH",
    ];
    for key in KEEP {
        if let Ok(value) = std::env::var(key) {
            command.env(key, value);
        }
    }
    command.env("TERM", "dumb");
    command
}

/// How much CLI stderr / vendor error text is kept in the SERVER log.
const LOG_DETAIL_BYTES: usize = 500;

/// Log a bounded copy of the trimmed CLI error detail on the broker host.
fn log_cli_error(what: &str, detail: &str) {
    if !detail.is_empty() {
        let mut bounded = String::new();
        for c in detail.chars() {
            if c.is_control() {
                continue;
            }
            if bounded.len() + c.len_utf8() > LOG_DETAIL_BYTES {
                break;
            }
            bounded.push(c);
        }
        // Server-side only: the broker host's log, never a wire payload.
        eprintln!("chat {what} CLI error: {bounded}");
    }
}

/// Map a CLI failure to one of three FIXED public categories and log the
/// bounded raw detail server-side. Raw CLI stderr and vendor `result`
/// strings never cross the wire: they can carry env fragments, tokens,
/// paths, or prompt text, and no denylist proves they do not.
///
/// - auth-smelling detail → `authentication required` (the operator must
///   log the CLI in on the broker host);
/// - a process that died without a protocol result → `<what> CLI exited`;
/// - anything else the vendor reported → `provider unavailable`.
pub fn categorize_cli_error(what: &str, detail: &str, exited_without_result: bool) -> String {
    let detail = detail.trim();
    log_cli_error(what, detail);
    let lower = detail.to_ascii_lowercase();
    let auth = ["not logged in", "logged out", "login", "log in", "sign in", "access token", "auth", "credential",
        "api key", "api_key", "unauthorized", "401", "forbidden"]
        .iter()
        .any(|m| lower.contains(m));
    if auth {
        "authentication required".to_string()
    } else if exited_without_result {
        format!("{what} CLI exited")
    } else {
        "provider unavailable".to_string()
    }
}

/// Trust a CLI's authentication failure kind over its wording. Fall back to
/// the phrase list for other kinds and for CLIs such as Codex, whose
/// `exec --json` errors carry only a message.
pub fn categorize_cli_failure(what: &str, kind: Option<&str>, detail: &str, exited_without_result: bool) -> String {
    if matches!(kind, Some("authentication_failed" | "oauth_org_not_allowed" | "cloud_credential_error")) {
        log_cli_error(what, detail.trim());
        "authentication required".to_string()
    } else {
        categorize_cli_error(what, detail, exited_without_result)
    }
}

/// One in-flight CLI process and its line streams.
pub struct CliTurn {
    child: Child,
    rx: Receiver<IoLine>,
    /// Bounded stderr; server-side log material only (see
    /// [`categorize_cli_error`]), never a wire payload.
    pub stderr_tail: String,
    /// The protocol reported its end; later lines are ignored.
    pub finished: bool,
    /// The per-turn 0700 working directory, removed when the turn is
    /// reaped or killed.
    turn_dir: Option<PathBuf>,
}

/// What [`CliTurn::drain`] hands back: protocol lines, and whether stdout
/// closed (the process is gone or going).
pub struct Drained {
    pub lines: Vec<String>,
    pub exited: bool,
}

impl CliTurn {
    /// Spawn `command` with piped stdio in a fresh process group. A `stdin`
    /// prompt is written from a helper thread and the pipe closed after it
    /// (the CLIs that read the prompt from stdin need the EOF to start).
    /// `turn_dir` is the per-turn working directory to remove when the
    /// turn ends, however it ends.
    pub fn spawn(
        command: Command,
        stdin: Option<String>,
        what: &str,
        turn_dir: Option<PathBuf>,
    ) -> Result<CliTurn, String> {
        CliTurn::start(command, stdin, false, what, turn_dir)
    }

    fn start(
        mut command: Command,
        stdin: Option<String>,
        keep_stdin: bool,
        what: &str,
        turn_dir: Option<PathBuf>,
    ) -> Result<CliTurn, String> {
        command
            .stdin(if stdin.is_some() || keep_stdin { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            // Own process group so cancel can address CLI descendants.
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            // Avoid flashing a console window when GUI apps spawn a CLI.
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
                if let Some(dir) = &turn_dir {
                    let _ = std::fs::remove_dir_all(dir);
                }
                return Err(format!("failed to start {what}: {e}"));
            }
        };
        let mut child = child;
        // (Taken only for a prompt: a live process keeps its pipe.)
        if let Some((text, mut pipe)) = stdin.and_then(|text| Some((text, child.stdin.take()?))) {
            std::thread::spawn(move || {
                let _ = pipe.write_all(text.as_bytes());
            });
        }
        let (tx, rx) = channel();
        // Only the stdout reader signals Exit: stderr can hit EOF before the
        // final stdout result line is forwarded, and an early Exit would
        // mark the turn errored and drop the real result.
        spawn_reader(child.stdout.take(), tx.clone(), IoLine::Out, true);
        spawn_reader(child.stderr.take(), tx, IoLine::Err, false);
        Ok(CliTurn { child, rx, stderr_tail: String::new(), finished: false, turn_dir })
    }

    /// [`Self::spawn`] for a process that stays up across turns: stdin
    /// stays open, and each line sent on the returned channel is written to
    /// it (from a writer thread that lives as long as the process; dropping
    /// the sender closes stdin).
    pub fn spawn_live(command: Command, what: &str, turn_dir: Option<PathBuf>) -> Result<(CliTurn, Sender<String>), String> {
        let mut turn = CliTurn::start(command, None, true, what, turn_dir)?;
        let (tx, rx) = channel::<String>();
        if let Some(mut pipe) = turn.child.stdin.take() {
            std::thread::spawn(move || {
                for line in rx {
                    if pipe.write_all(line.as_bytes()).and_then(|_| pipe.flush()).is_err() {
                        return;
                    }
                }
            });
        }
        Ok((turn, tx))
    }

    /// Whether the process is still running.
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Non-blocking: everything that arrived since the last call.
    pub fn drain(&mut self) -> Drained {
        let mut out = Drained { lines: Vec::new(), exited: false };
        while let Ok(line) = self.rx.try_recv() {
            match line {
                IoLine::Out(line) => {
                    if !self.finished && !line.trim().is_empty() {
                        out.lines.push(line);
                    }
                }
                IoLine::Err(line) => {
                    if self.stderr_tail.len() < 4096 {
                        self.stderr_tail.push_str(&line);
                        self.stderr_tail.push('\n');
                    }
                }
                IoLine::Exit => out.exited = true,
            }
        }
        out
    }

    /// The PUBLIC error for a process that closed stdout without a result
    /// line: a fixed category; the stderr tail goes to the server log only.
    pub fn exit_error(&self, what: &str) -> String {
        categorize_cli_error(what, &self.stderr_tail, true)
    }

    /// Reap a finished process and remove its turn directory. Never waits:
    /// a process still exiting (the CLI goes on for a second or so after
    /// its result line) is reaped on the reaper thread.
    pub fn wait(mut self) {
        match self.child.try_wait() {
            Ok(Some(_)) | Err(_) => self.cleanup(),
            Ok(None) => reap_later(self),
        }
    }

    /// Kill the process and everything it spawned (the group we created),
    /// then remove its turn directory.
    pub fn kill_group(mut self) {
        #[cfg(unix)]
        let pid = self.child.id();
        let _ = self.child.kill();
        // std has no group kill; /bin/kill does.
        #[cfg(unix)]
        {
            let _ = Command::new("/bin/kill")
                .args(["-KILL", "--", &format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = self.child.wait();
        self.cleanup();
    }

    fn cleanup(&mut self) {
        if let Some(dir) = self.turn_dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Finished turns whose processes have not exited yet, reaped (waited for,
/// their turn directories removed) on one long-lived thread, so whoever
/// polls a turn never waits for a process to exit.
fn reap_later(turn: CliTurn) {
    static REAPER: OnceLock<Option<Sender<CliTurn>>> = OnceLock::new();
    let reaper = REAPER.get_or_init(|| {
        let (tx, rx) = channel::<CliTurn>();
        let spawned = std::thread::Builder::new().name("cli-reaper".into()).spawn(move || {
            for mut turn in rx {
                let _ = turn.child.wait();
                turn.cleanup();
            }
        });
        spawned.ok().map(|_| tx)
    });
    let turn = match reaper {
        Some(tx) => match tx.send(turn) {
            Ok(()) => return,
            Err(failed) => failed.0,
        },
        None => turn,
    };
    // No reaper thread: reap here, as before.
    let mut turn = turn;
    let _ = turn.child.wait();
    turn.cleanup();
}

fn spawn_reader<R: std::io::Read + Send + 'static>(
    stream: Option<R>,
    tx: Sender<IoLine>,
    wrap: fn(String) -> IoLine,
    signal_exit: bool,
) {
    let Some(stream) = stream else {
        return;
    };
    std::thread::spawn(move || {
        let reader = std::io::BufReader::new(stream);
        for line in reader.lines() {
            match line {
                Ok(line) => {
                    if tx.send(wrap(line)).is_err() {
                        return;
                    }
                }
                Err(_) => break,
            }
        }
        if signal_exit {
            let _ = tx.send(IoLine::Exit);
        }
    });
}

/// Quote as a TOML basic string (for `codex --config key=value`, whose
/// value is parsed as TOML rather than raw text).
pub fn toml_basic_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_basic_string_escapes_what_toml_needs() {
        assert_eq!(toml_basic_string("plain"), "\"plain\"");
        assert_eq!(toml_basic_string("a \"q\" \\ b\nc\t"), "\"a \\\"q\\\" \\\\ b\\nc\\t\"");
        assert_eq!(toml_basic_string("\u{1}"), "\"\\u0001\"");
    }

    #[test]
    fn cli_commands_start_from_a_cleared_env() {
        let cwd = std::env::temp_dir();
        let command = cli_command(std::path::Path::new("/bin/echo"), &cwd);
        let mut keys: Vec<String> = Vec::new();
        for (key, value) in command.get_envs() {
            let key = key.to_string_lossy().to_string();
            assert!(value.is_some(), "{key} must be set, not merely removed");
            keys.push(key);
        }
        // env_clear means get_envs lists EXACTLY what the child will see.
        #[cfg(unix)]
        for key in &keys {
            assert!(
                matches!(key.as_str(), "HOME" | "PATH" | "USER" | "LOGNAME" | "TERM"),
                "unexpected env var {key} would leak into the CLI"
            );
        }
        assert!(keys.iter().any(|k| k == "TERM"));
        // Nothing secret-shaped survives even if the parent holds it.
        assert!(!keys.iter().any(|k| k.contains("KEY") || k.contains("TOKEN")));
    }

    #[test]
    fn cli_errors_map_to_fixed_public_categories() {
        let expired_token = "Your access token could not be refreshed. Please log out and sign in again.";
        // Auth-smelling detail, however spelled, is the auth category.
        for detail in [
            "Not logged in · Please run /login",
            "error: 401 Unauthorized",
            "missing API key",
            expired_token,
        ] {
            assert_eq!(categorize_cli_error("grok", detail, false), "authentication required");
            assert_eq!(categorize_cli_error("grok", detail, true), "authentication required");
        }
        // A death without a result is named as such; the stderr detail
        // itself never appears in the public string.
        let public = categorize_cli_error("codex", "GH_TOKEN=abc panic at src/main.rs:1", true);
        assert_eq!(public, "codex CLI exited");
        // Any other vendor-reported error is the generic category.
        assert_eq!(
            categorize_cli_error("Claude Code", "quota exceeded for org acme", false),
            "provider unavailable"
        );
        assert_eq!(categorize_cli_error("codex", "", true), "codex CLI exited");
        assert_eq!(
            categorize_cli_failure("Claude Code", Some("authentication_failed"), "Failed to authenticate: your login expired", false),
            "authentication required"
        );
        for kind in ["authentication_failed", "oauth_org_not_allowed", "cloud_credential_error"] {
            assert_eq!(categorize_cli_failure("Claude Code", Some(kind), "", false), "authentication required");
        }
        assert_eq!(
            categorize_cli_failure("Claude Code", Some("rate_limit"), "quota exceeded for org acme", false),
            "provider unavailable"
        );
        assert_eq!(categorize_cli_failure("codex", None, expired_token, false), "authentication required");
    }

    #[test]
    fn turn_dirs_are_fresh_and_private() {
        let a = turn_dir("test");
        let b = turn_dir("test");
        assert_ne!(a, b, "every turn gets its own directory");
        assert!(a.is_dir() && b.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&a).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "turn dir must be private (0700)");
        }
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn a_wrong_override_never_falls_back_and_none_finds_nothing() {
        let root = std::env::temp_dir().join(format!("makepad-find-cli-override-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (bin, nowhere) = (root.join("bin"), root.join("nowhere"));
        std::fs::create_dir_all(&bin).unwrap();
        // The CLI on PATH: a file the test writes (on Windows a command is a
        // file named with a PATHEXT extension).
        let cli = bin.join(if cfg!(windows) { "fake-cli.exe" } else { "fake-cli" });
        std::fs::write(&cli, b"").unwrap();
        let path = std::env::join_paths([&bin]).unwrap();
        // The override names a directory, not a file: the PATH binary may
        // not be substituted for it.
        assert_eq!(find_cli_from(None, Some(root.clone().into_os_string()), Some(&path), &nowhere, "fake-cli", &[]), None);
        // Without it, the PATH binary is found, also under a named provider.
        assert_eq!(find_cli_from(None, None, Some(&path), &nowhere, "fake-cli", &[]), Some(cli.clone()));
        assert_eq!(find_cli_from(Some(OsStr::new("claude-cli")), None, Some(&path), &nowhere, "fake-cli", &[]), Some(cli.clone()));
        // agy's own place under the home is covered by the same rule.
        let agy = nowhere.join(".local/bin").join(if cfg!(windows) { "agy.exe" } else { "agy" });
        std::fs::create_dir_all(agy.parent().unwrap()).unwrap();
        std::fs::write(&agy, b"").unwrap();
        assert_eq!(find_cli_from(None, None, None, &nowhere, "agy", &["~/.local/bin/agy"]).as_deref(), Some(agy.as_path()));
        assert_eq!(find_cli_from(Some(OsStr::new("none")), None, None, &nowhere, "agy", &["~/.local/bin/agy"]), None, "none finds no agy");
        // A launch with no model (MAKEPAD_AI_PROVIDER=none) finds no CLI: not
        // on PATH, and not at an override that names the file itself.
        for none in ["none", " none\n"] {
            assert_eq!(find_cli_from(Some(OsStr::new(none)), None, Some(&path), &nowhere, "fake-cli", &[]), None, "{none:?} finds no CLI on PATH");
            assert_eq!(find_cli_from(Some(OsStr::new(none)), Some(cli.clone().into_os_string()), Some(&path), &nowhere, "fake-cli", &[]), None, "{none:?} ignores the override");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn windows_finds_a_cli_by_its_pathext_name() {
        let root = std::env::temp_dir().join(format!("makepad-find-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (exe_dir, cmd_dir, home) = (root.join("exe"), root.join("cmd"), root.join("home"));
        let local_bin = home.join(".local/bin");
        for dir in [&exe_dir, &cmd_dir, &local_bin] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(exe_dir.join("fake-cli.exe"), b"").unwrap();
        // A package manager's install: an extensionless shell shim Windows cannot start, and its .cmd.
        std::fs::write(cmd_dir.join("fake-cli"), b"").unwrap();
        std::fs::write(cmd_dir.join("fake-cli.cmd"), b"").unwrap();
        std::fs::write(local_bin.join("fake-cli.exe"), b"").unwrap();
        let nowhere = root.join("nowhere");

        let path = std::env::join_paths([&exe_dir]).unwrap();
        assert_eq!(find_cli_in(Some(&path), &nowhere, "fake-cli", &[]), Some(exe_dir.join("fake-cli.exe")));
        let path = std::env::join_paths([&cmd_dir, &exe_dir]).unwrap();
        assert_eq!(find_cli_in(Some(&path), &nowhere, "fake-cli", &[]), Some(cmd_dir.join("fake-cli.cmd")));
        // Not on PATH: ~/.local/bin, where the claude installer puts claude.exe.
        let path = std::env::join_paths([&nowhere]).unwrap();
        assert_eq!(find_cli_in(Some(&path), &home, "fake-cli", &[]), Some(local_bin.join("fake-cli.exe")));
        assert_eq!(find_cli_in(Some(&path), &nowhere, "fake-cli", &[]), None);
        // %LOCALAPPDATA%\agy\bin\agy.exe, where the official Antigravity CLI Windows installer puts agy.
        let local_app = root.join("local_app");
        let agy_bin = local_app.join("agy").join("bin");
        std::fs::create_dir_all(&agy_bin).unwrap();
        std::fs::write(agy_bin.join("agy.exe"), b"").unwrap();
        assert_eq!(
            find_cli_in_dirs(Some(&path), &nowhere, &local_app, &nowhere, "agy", &["%LOCALAPPDATA%/agy/bin/agy"]),
            Some(agy_bin.join("agy.exe")),
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
