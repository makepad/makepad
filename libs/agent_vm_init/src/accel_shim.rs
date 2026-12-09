//! `softvm-accel-shim`: the guest side of `softvm.accel` (Plan §5.2).
//!
//! Installed as `/usr/local/bin/{rg,grep,find}` (ahead of `/usr/bin` on the
//! agents' `PATH`), it picks its tool from `argv[0]` and asks the host to run
//! it against the workspace overlay, through PID 1's accel broker. Whatever
//! it cannot hand over exactly, it hands to the real `/usr/bin/<tool>` with
//! `execv` and the same argv, before a byte of output: arguments that are not
//! UTF-8, `rg -h`/`--help`/`--version`, a `-` operand, an operand off the
//! workspace (by `st_dev`), a workspace that is not mounted, a broker that is
//! not there, and the host's own `Fallback`.
//!
//! Path operands are found the way the host's parser finds them (the same
//! flags take values: `rg -I` is `--no-filename` and takes none), then
//! `stat`ed for `rg` and `grep -r` (which follow operand symlinks) and
//! `lstat`ed for `find` (which does not, without `-H`/`-L`). The host gets
//! each operand's inode and its text; the guest kernel has already resolved
//! the path. `syncfs` on the workspace runs before `AccelOpen`, so the host
//! reads what the guest wrote.
//!
//! The workspace is `/workspace`, which must be a mount of its own and, on
//! Linux, a FUSE (virtio-fs) mount: its inode numbers are the host's.
//! `MAKEPAD_AGENT_VM_WORKSPACE` names another root, which must be all the
//! same. A command line above the protocol's `MAX_ACCEL_*` limits runs the
//! real tool too.
//!
//! Output is credit-gated: the shim grants credit for each stdout chunk it
//! wrote. A credit the broker no longer takes (it already sent the final
//! event and shut its side) does not end the run: the shim reads on to that
//! `Done` or `Fallback`. When its reader goes away (`rg foo | head`), the
//! write fails with `EPIPE`; the shim drops its socket (the broker turns that
//! into an `AccelCancel` for the host) and dies of `SIGPIPE`, as the real
//! tool does.
use crate::accel_broker::{ACCEL_ENV, ACCEL_SOCKET};
use crate::sys;
use makepad_agent_vm_proto::io::{read_frame, write_frame};
use makepad_agent_vm_proto::{
    AccelEventKind, AccelOpen, AccelTarget, Frame, FrameDecoder, Message, MAX_ACCEL_ARGS, MAX_ACCEL_ARG_BYTES, MAX_ACCEL_TARGETS,
};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where the real tools live.
pub const REAL_TOOL_DIR: &str = "/usr/bin";
/// The workspace mount, unless [`WORKSPACE_ENV`] names another.
pub const DEFAULT_WORKSPACE: &str = "/workspace";
pub const WORKSPACE_ENV: &str = "MAKEPAD_AGENT_VM_WORKSPACE";
/// Stdout credit granted up front (the accel's default window).
pub const INITIAL_CREDIT: u32 = 64 * 1024;
/// The most of a git or ripgrep config file read to look for ignore rules.
const CONFIG_READ_MAX: u64 = 256 * 1024;

/// The tool a shim run stands in for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShimTool {
    Rg,
    Grep,
    Find,
}

impl ShimTool {
    /// The tool `argv[0]` names by its base name.
    pub fn from_argv0(argv0: &str) -> Option<ShimTool> {
        match argv0.rsplit('/').next().unwrap_or(argv0) {
            "rg" => Some(ShimTool::Rg),
            "grep" => Some(ShimTool::Grep),
            "find" => Some(ShimTool::Find),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            ShimTool::Rg => "rg",
            ShimTool::Grep => "grep",
            ShimTool::Find => "find",
        }
    }

    /// `AccelOpen::tool`.
    pub fn wire(self) -> u8 {
        match self {
            ShimTool::Rg => 1,
            ShimTool::Grep => 2,
            ShimTool::Find => 3,
        }
    }

    /// The real tool a fallback runs.
    pub fn real_path(self) -> PathBuf {
        Path::new(REAL_TOOL_DIR).join(self.name())
    }

    /// Whether path operands are `stat`ed (followed) rather than `lstat`ed.
    pub fn follows_operands(self) -> bool {
        self != ShimTool::Find
    }
}

/// The locale the tool would run in: `LC_ALL`, then `LC_CTYPE`, then `LANG`;
/// an empty variable counts as unset (POSIX), and none at all is `""`.
pub fn resolve_locale(var: &dyn Fn(&str) -> Option<String>) -> String {
    ["LC_ALL", "LC_CTYPE", "LANG"].iter().find_map(|name| var(name).filter(|v| !v.is_empty())).unwrap_or_default()
}

fn rg_short_takes_value(c: char) -> bool {
    matches!(c, 'm' | 'A' | 'B' | 'C' | 'g' | 't' | 'T' | 'e')
}

fn grep_short_takes_value(c: char) -> bool {
    matches!(c, 'm' | 'A' | 'B' | 'C' | 'e')
}

fn long_takes_value(rg: bool, name: &str) -> bool {
    let common = matches!(name, "max-count" | "after-context" | "before-context" | "context" | "regexp");
    let tool = if rg {
        matches!(name, "glob" | "type" | "type-not" | "max-depth" | "color")
    } else {
        matches!(name, "include" | "exclude" | "exclude-dir")
    };
    common || tool
}

/// The path operands of a `rg` or `grep` command line, found as the host's
/// parser finds them; `Err` names why the real tool runs instead.
fn search_operands(rg: bool, args: &[String]) -> Result<Vec<String>, &'static str> {
    let mut positionals = Vec::new();
    let (mut pattern_given, mut files, mut flags_done) = (false, false, false);
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        i += 1;
        if flags_done || !arg.starts_with('-') || arg == "-" {
            if arg == "-" {
                return Err("stdin operand");
            }
            positionals.push(arg.clone());
            continue;
        }
        if arg == "--" {
            flags_done = true;
            continue;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            match name {
                "help" => return Err("--help"),
                "version" => return Err("--version"),
                "files" if rg => files = true,
                _ => {}
            }
            if long_takes_value(rg, name) {
                if inline.is_none() {
                    args.get(i).ok_or("flag missing its value")?;
                    i += 1;
                }
                pattern_given |= name == "regexp";
            }
            continue;
        }
        for (at, c) in arg.char_indices().skip(1) {
            if rg && c == 'h' {
                // ripgrep's `-h` is its short help, not `--no-filename`.
                return Err("rg -h prints help");
            }
            if c == 'V' {
                return Err("--version");
            }
            if if rg { rg_short_takes_value(c) } else { grep_short_takes_value(c) } {
                if arg[at + c.len_utf8()..].is_empty() {
                    args.get(i).ok_or("flag missing its value")?;
                    i += 1;
                }
                pattern_given |= c == 'e';
                break;
            }
        }
    }
    if !pattern_given && !(rg && files) && !positionals.is_empty() {
        positionals.remove(0);
    }
    Ok(positionals)
}

/// The starting points of a `find` command line.
fn find_operands(args: &[String]) -> Result<Vec<String>, &'static str> {
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "-P" => i += 1,
            "-H" => return Err("find -H"),
            "-L" => return Err("find -L"),
            "--" => {
                i += 1;
                break;
            }
            a if a.starts_with("-D") || a.starts_with("-O") => return Err("find debug/optimisation options"),
            _ => break,
        }
    }
    let mut paths = Vec::new();
    while let Some(arg) = args.get(i) {
        if arg.starts_with('-') || matches!(arg.as_str(), "(" | "!" | ")") {
            break;
        }
        paths.push(arg.clone());
        i += 1;
    }
    Ok(paths)
}

/// The path operands of `args` (`argv[1..]`) for `tool`.
pub fn path_operands(tool: ShimTool, args: &[String]) -> Result<Vec<String>, &'static str> {
    match tool {
        ShimTool::Find => find_operands(args),
        ShimTool::Rg => search_operands(true, args),
        ShimTool::Grep => search_operands(false, args),
    }
}

/// `(st_dev, st_ino)` of `path`: `stat` when `follow`, else `lstat`.
pub fn stat_dev_ino(path: &Path, follow: bool) -> io::Result<(u64, u64)> {
    let meta = if follow { fs::metadata(path)? } else { fs::symlink_metadata(path)? };
    Ok((meta.dev(), meta.ino()))
}

/// The workspace mount the host serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    pub root: PathBuf,
    pub dev: u64,
}

impl Workspace {
    /// `root` if it is a mount of its own (another `st_dev` than its parent):
    /// an unmounted workspace directory sits on the root file system, whose
    /// inodes the host knows nothing of. With `require_fuse` it must also be
    /// a FUSE mount on Linux (virtio-fs, the only file system the host's
    /// inode numbers name).
    pub fn mounted(root: &Path, require_fuse: bool) -> Option<Workspace> {
        let (dev, _) = stat_dev_ino(root, true).ok()?;
        let (parent_dev, _) = stat_dev_ino(&root.join(".."), true).ok()?;
        #[cfg(target_os = "linux")]
        if require_fuse && sys::fs_magic(root).ok()? != sys::FUSE_SUPER_MAGIC {
            return None;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = require_fuse;
        (dev != parent_dev).then(|| Workspace { root: root.to_path_buf(), dev })
    }
}

/// The inode of every operand, which must all be on the workspace.
pub fn operand_targets(tool: ShimTool, paths: &[String], ws: &Workspace) -> Result<Vec<AccelTarget>, &'static str> {
    paths
        .iter()
        .map(|path| {
            let (dev, ino) = stat_dev_ino(Path::new(path), tool.follows_operands()).map_err(|_| "operand cannot be statted")?;
            if dev != ws.dev {
                return Err("operand outside the workspace");
            }
            Ok(AccelTarget { ino, display: path.clone() })
        })
        .collect()
}

/// Whether ignore rules from outside the workspace's own files apply:
/// `RIPGREP_CONFIG_PATH`, a global git excludes file, or a non-empty
/// `.git/info/exclude` (the host falls back for `rg` then). The git configs
/// read are the global ones and the workspace's `.git/config`; one longer
/// than what is read of it may set one past that point: it counts as
/// setting one.
pub fn external_ignore_cfg(var: &dyn Fn(&str) -> Option<String>, ws: &Path) -> bool {
    let set = |name: &str| var(name).filter(|v| !v.is_empty());
    if set("RIPGREP_CONFIG_PATH").is_some() {
        return true;
    }
    let non_empty = |path: &Path| fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0);
    let home = set("HOME").map(PathBuf::from);
    let config_home = set("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| home.as_ref().map(|h| h.join(".config")));
    if config_home.as_ref().is_some_and(|dir| non_empty(&dir.join("git/ignore"))) {
        return true;
    }
    let configs = [home.map(|h| h.join(".gitconfig")), config_home.map(|dir| dir.join("git/config")), Some(ws.join(".git/config"))];
    // A regular file only (never a FIFO that would block), read up to a
    // bound.
    let names_excludes = |path: &PathBuf| {
        let mut text = Vec::new();
        fs::metadata(path).is_ok_and(|m| m.is_file())
            && File::open(path).and_then(|file| file.take(CONFIG_READ_MAX + 1).read_to_end(&mut text)).is_ok()
            && (text.len() as u64 > CONFIG_READ_MAX || text.to_ascii_lowercase().windows(12).any(|w| w == b"excludesfile"))
    };
    configs.iter().flatten().any(names_excludes) || non_empty(&ws.join(".git/info/exclude"))
}

/// What the tool's standard streams are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StdioKind {
    pub stdin_is_tty: bool,
    pub stdout_is_tty: bool,
    /// Stdin is a regular file, a FIFO or a socket: what ripgrep reads as
    /// input when no path is given.
    pub stdin_is_pipe_or_file: bool,
}

impl StdioKind {
    /// This process's streams (`isatty`, and `fstat` of stdin).
    pub fn probe() -> StdioKind {
        let stdin_type = io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .ok()
            .and_then(|fd| File::from(fd).metadata().ok())
            .map(|meta| meta.file_type());
        StdioKind {
            stdin_is_tty: io::stdin().is_terminal(),
            stdout_is_tty: io::stdout().is_terminal(),
            stdin_is_pipe_or_file: stdin_type.is_some_and(|t| t.is_file() || t.is_fifo() || t.is_socket()),
        }
    }
}

/// Whether a command line fits the protocol's `AccelOpen` limits.
fn within_limits(args: &[String], targets: &[AccelTarget]) -> bool {
    let bytes = args.iter().map(String::len).chain(targets.iter().map(|t| t.display.len())).sum::<usize>();
    args.len() <= MAX_ACCEL_ARGS && targets.len() <= MAX_ACCEL_TARGETS && bytes <= MAX_ACCEL_ARG_BYTES
}

/// The `AccelOpen` for a run, or why the real tool runs instead. The
/// working directory may be off the workspace only when operands name
/// where to search. Only `rg` reads ignore rules from outside the
/// workspace, so only `rg` looks for them.
pub fn build_open(
    tool: ShimTool,
    args: &[String],
    ws: &Workspace,
    var: &dyn Fn(&str) -> Option<String>,
    stdio: StdioKind,
) -> Result<Message, &'static str> {
    let paths = path_operands(tool, args)?;
    let targets = operand_targets(tool, &paths, ws)?;
    if !within_limits(args, &targets) {
        return Err("command line above the accel limits");
    }
    let (cwd_dev, cwd_ino) = stat_dev_ino(Path::new("."), true).map_err(|_| "no working directory")?;
    let cwd_ino = match (cwd_dev == ws.dev, targets.is_empty()) {
        (true, _) => cwd_ino,
        (false, false) => 0,
        (false, true) => return Err("working directory outside the workspace"),
    };
    Ok(Message::AccelOpen(AccelOpen {
        tool: tool.wire(),
        cwd_ino,
        args: args.to_vec(),
        targets,
        stdin_is_tty: stdio.stdin_is_tty,
        stdout_is_tty: stdio.stdout_is_tty,
        stdin_is_pipe_or_file: stdio.stdin_is_pipe_or_file,
        locale: resolve_locale(var),
        has_external_ignore_cfg: tool == ShimTool::Rg && external_ignore_cfg(var, &ws.root),
        initial_credit: INITIAL_CREDIT,
    }))
}

/// How a session with the broker ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Exit with this code.
    Exit(i32),
    /// Run the real tool: nothing was written yet.
    Fallback,
    /// Stdout's reader is gone: die of `SIGPIPE`.
    BrokenPipe,
}

/// Sends `open` on `stream` and relays the run: stdout chunks (each one
/// credited back once written), stderr, and the end. Once a credit cannot
/// be sent (the broker shut its side after the final event), no more are,
/// and the run still ends with the final event the broker sent.
pub fn run_session<S: Read + Write>(
    stream: &mut S,
    open: &Message,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Outcome {
    if write_frame(stream, 0, open).is_err() {
        return Outcome::Fallback;
    }
    let mut decoder = FrameDecoder::new();
    let mut emitted = false;
    let mut credit_open = true;
    let cut_short = |emitted: bool| if emitted { Outcome::Exit(2) } else { Outcome::Fallback };
    loop {
        let kind = match read_frame(stream, &mut decoder) {
            Ok(Some(Frame { message: Message::AccelEvent(kind), .. })) => kind,
            // The broker went away or spoke out of turn.
            _ => return cut_short(emitted),
        };
        match kind {
            AccelEventKind::Stdout(data) if data.is_empty() => {}
            AccelEventKind::Stdout(data) => {
                emitted = true;
                match stdout.write_all(&data).and_then(|()| stdout.flush()) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::BrokenPipe => return Outcome::BrokenPipe,
                    Err(err) => {
                        let _ = writeln!(stderr, "softvm-accel-shim: writing output: {err}");
                        return Outcome::Exit(2);
                    }
                }
                let bytes = u32::try_from(data.len()).unwrap_or(u32::MAX);
                if credit_open && write_frame(stream, 0, &Message::AccelCredit { bytes }).is_err() {
                    credit_open = false;
                }
            }
            AccelEventKind::Stderr(data) => {
                emitted |= !data.is_empty();
                let _ = stderr.write_all(&data).and_then(|()| stderr.flush());
            }
            AccelEventKind::Done(code) => return Outcome::Exit(code),
            AccelEventKind::Fallback if emitted => {
                let _ = writeln!(stderr, "softvm-accel-shim: the host gave up after output began");
                return Outcome::Exit(2);
            }
            AccelEventKind::Fallback => return Outcome::Fallback,
        }
    }
}

/// Runs the real tool in place of this process, with the same argv.
pub fn exec_real(tool: ShimTool, argv0: &OsString, args: &[OsString]) -> ! {
    let real = tool.real_path();
    let me = std::env::current_exe().and_then(fs::canonicalize).ok();
    if me.is_some() && fs::canonicalize(&real).ok() == me {
        eprintln!("softvm-accel-shim: {} is this shim; there is no real {} to run", real.display(), tool.name());
        std::process::exit(2);
    }
    let err = Command::new(&real).arg0(argv0).args(args).exec();
    eprintln!("softvm-accel-shim: cannot run {}: {err}", real.display());
    std::process::exit(if err.kind() == io::ErrorKind::NotFound { 127 } else { 126 })
}

/// The whole shim: `argv` is this process's, `argv[0]` naming the tool.
pub fn shim_main(argv: Vec<OsString>) -> ! {
    let argv0 = argv.first().cloned().unwrap_or_default();
    let Some(tool) = argv0.to_str().and_then(ShimTool::from_argv0) else {
        eprintln!("softvm-accel-shim: run it as rg, grep or find (a link named so)");
        std::process::exit(2);
    };
    let rest = argv.get(1..).unwrap_or(&[]);
    let fallback = || -> ! { exec_real(tool, &argv0, rest) };
    let Some(args) = rest.iter().map(|a| a.to_str().map(str::to_string)).collect::<Option<Vec<_>>>() else {
        fallback()
    };
    let var = |name: &str| std::env::var(name).ok();
    let root = var(WORKSPACE_ENV).filter(|v| !v.is_empty()).unwrap_or_else(|| DEFAULT_WORKSPACE.to_string());
    let Some(ws) = Workspace::mounted(Path::new(&root), true) else { fallback() };
    let Ok(open) = build_open(tool, &args, &ws, &var, StdioKind::probe()) else { fallback() };
    if sys::syncfs_path(&ws.root).is_err() {
        fallback();
    }
    let socket = var(ACCEL_ENV).filter(|v| !v.is_empty()).unwrap_or_else(|| ACCEL_SOCKET.to_string());
    let Ok(mut stream) = UnixStream::connect(&socket) else { fallback() };
    // Stdout unbuffered, written chunk by chunk as credit comes back.
    let mut stdout: Box<dyn Write> = match io::stdout().as_fd().try_clone_to_owned() {
        Ok(fd) => Box::new(File::from(fd)),
        Err(_) => Box::new(io::stdout()),
    };
    match run_session(&mut stream, &open, &mut stdout, &mut io::stderr()) {
        Outcome::Exit(code) => std::process::exit(code),
        Outcome::Fallback => {
            drop(stream);
            fallback()
        }
        Outcome::BrokenPipe => {
            // The broker sees the socket close and cancels the host's run.
            drop(stream);
            sys::die_of_sigpipe()
        }
    }
}
