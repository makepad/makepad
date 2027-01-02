//! `makepad test --serve <package>`: one-shot test calls answered by a resident process that keeps
//! the target's program compiled. One server per (workspace, target, profile, package, selected
//! target, flags), started by the first call and gone after RELAX_TEST_SERVE_IDLE_SECS (default
//! 600) without one.
//!
//! The client (test_pkg.rs) binds the socket and starts `makepad run --harness --test-serve=..`
//! with it, so a call made while the server boots waits in its backlog. A request carries the
//! client's stdin, stdout and stderr: the tests write to them directly, and the verdict comes back
//! as the exit status `makepad test` would have had. Before a run the server brings its program to
//! what the files say (reload.rs TestSync) and the program's statics to their first values. What
//! neither reaches ends it: it answers `retire`, and the client starts a fresh one.
//!
//! `--affected` runs the tests an edit may reach by the slots each executed when it last ran
//! (harness_reach.rs), and those that have not passed since an edit that did.

/// The option of the server's own run (`makepad run --harness --test-serve=<listener fd>:<folder>`).
pub(crate) const FLAG: &str = "--test-serve=";

/// The libtest options a request may carry. std reads its argv once in a process, so the server
/// applies them itself.
#[cfg(any(unix, test))]
#[derive(Default, Debug, PartialEq)]
struct Libtest {
    filters: Vec<String>,
    skip: Vec<String>,
    exact: bool,
    ignored: bool,
    include_ignored: bool,
    list: bool,
}

#[cfg(any(unix, test))]
impl Libtest {
    /// None: an option only a run of its own has (an output format, `--test-threads`,
    /// `--precompile`, an error). RUST_TEST_THREADS does reach a server, as its environment.
    fn parse(args: &[String]) -> Option<Self> {
        let mut o = Self::default();
        let mut args = args.iter();
        while let Some(a) = args.next() {
            match a.as_str() {
                "--exact" => o.exact = true,
                "--ignored" => o.ignored = true,
                "--include-ignored" => o.include_ignored = true,
                "--list" => o.list = true,
                "--nocapture" | "--no-capture" | "--show-output" => {}
                "--skip" => o.skip.push(args.next()?.clone()),
                a => {
                    if let Some(s) = a.strip_prefix("--skip=") { o.skip.push(s.into()); }
                    else if a.starts_with('-') { return None; }
                    else { o.filters.push(a.into()); }
                }
            }
        }
        Some(o)
    }

    /// What a run does with each of `tests` (name, `#[ignore]`), as libtest's filter_tests;
    /// `affected`: the ones `--affected` keeps.
    fn rows<'a>(&self, tests: impl Iterator<Item = (&'a str, bool)>, affected: Option<&[bool]>) -> Vec<Row> {
        let hit = |name: &str, f: &String| if self.exact { name == f } else { name.contains(f.as_str()) };
        tests.enumerate().map(|(i, (name, ignore))| {
            let named = self.filters.is_empty() || self.filters.iter().any(|f| hit(name, f));
            if !named || self.skip.iter().any(|f| hit(name, f)) || self.ignored && !ignore { return Row::Out; }
            let runs = !ignore || self.ignored || self.include_ignored;
            match affected {
                _ if !runs => Row::Ignored,
                Some(affected) if !affected[i] => Row::Unaffected,
                _ => Row::Run,
            }
        }).collect()
    }
}

#[cfg(any(unix, test))]
use crate::harness::Row;

/// The words after `test` when they ask about the servers themselves.
pub(crate) fn command(args: &[String]) -> Option<i32> {
    match args { [serve, what] if serve == "--serve" => match what.as_str() { "status" => Some(imp::status()), "stop" => Some(imp::stop_all()), _ => None }, _ => None }
}

pub(crate) use imp::{exited, reset_statics, start};
#[cfg(unix)]
pub(crate) use imp::{run, serve};

#[cfg(not(unix))]
mod imp {
    //! No Unix socket and no descriptors to pass: every call runs on its own (test_pkg.rs).
    pub(super) fn status() -> i32 { eprintln!("relax test --serve: no test servers on this system"); 0 }
    pub(super) fn stop_all() -> i32 { status() }
    pub(crate) fn start(_: &str) -> Result<(), String> { Err("test servers need Unix sockets".into()) }
    pub(crate) fn exited(_: i32) {}
    pub(crate) unsafe fn reset_statics() {}
}

/// What a server is for.
#[cfg(unix)]
pub(crate) struct Target<'a> {
    pub exe: &'a std::path::Path,
    pub triple: &'a str,
    pub package: &'a str,
    /// the test target, as its messages name it
    pub what: &'a str,
    /// the server's command line with these loader options and program words
    pub line: &'a dyn Fn(&str, &[String]) -> Vec<String>,
}

#[cfg(unix)]
mod imp {
    use super::*;
    use crate::json::Json;
    use crate::serve_os;
    use crate::serve_rpc::{quote, string};
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc, Mutex, OnceLock};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    // -------------------------------------------------------------- the folder of a server

    fn servers() -> PathBuf { crate::dirs::relax_dir().join("test-serve") }

    /// What the client wrote of the server it started (`endpoint`, owner-only).
    struct Endpoint { socket: PathBuf, token: String, digest: String, pid: u32, package: String, what: String, since: u64 }

    impl Endpoint {
        fn read(dir: &Path) -> Option<Self> {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let path = dir.join("endpoint");
            let m = std::fs::symlink_metadata(&path).ok()?;
            if !m.is_file() || m.uid() != serve_os::uid() || m.permissions().mode() & 0o077 != 0 { return None; }
            let j = crate::json::parse(&std::fs::read(path).ok()?).ok()?;
            let text = |k| string(&j, k).ok().map(str::to_string);
            let num = |k| match j.get(k) { Some(Json::Num(n)) => Some(*n as u64), _ => None };
            let (socket, token) = (text("socket")?, text("token")?);
            if !socket.starts_with('/') || socket.contains('\n') { return None; }
            if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
            Some(Self { socket: socket.into(), token, digest: text("digest")?, pid: num("pid")? as u32,
                package: text("package")?, what: text("target")?, since: num("since")? })
        }

        fn write(&self, dir: &Path) -> Result<(), String> {
            let text = format!("{{\"socket\":{},\"token\":{},\"digest\":{},\"pid\":{},\"package\":{},\"target\":{},\"since\":{}}}\n",
                quote(&self.socket.to_string_lossy()), quote(&self.token), quote(&self.digest), self.pid, quote(&self.package), quote(&self.what), self.since);
            let path = dir.join("endpoint");
            let _ = std::fs::remove_file(&path);
            crate::os::proc::create_private(&path).and_then(|mut f| f.write_all(text.as_bytes())).map_err(|e| format!("{}: {e}", path.display()))
        }

        fn connect(&self) -> Option<UnixStream> {
            UnixStream::connect(&self.socket).ok().filter(|s| serve_os::own_user_peer(s.as_raw_fd()))
        }

        /// Ends the server: asked, then by signals. `now`: a run under way ends too, else it
        /// finishes. The connection ends with the process.
        fn stop(&self, now: bool) {
            let Some(mut s) = self.connect() else { return };
            if send(&s, &format!("{{\"op\":\"stop\",\"now\":{now},\"token\":{}}}\n", quote(&self.token))).is_err() { return; }
            let mut wait = |after: Option<Duration>| {
                let _ = s.set_read_timeout(after);
                !matches!(read_some(&mut s, &mut [0u8; 64]), Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut))
            };
            if wait(if now { Some(Duration::from_secs(5)) } else { None }) { return; }
            serve_os::stop(self.pid);
            if wait(Some(Duration::from_secs(2))) { return; }
            serve_os::stop_now(self.pid);
            wait(Some(Duration::from_secs(5)));
        }
    }

    /// The folder's lock: one client at a time connects to its server or starts one.
    fn lock(dir: &Path, wait: bool) -> Result<Option<std::fs::File>, String> {
        use std::os::unix::fs::MetadataExt;
        let path = dir.join("lock");
        loop {
            crate::pack::ensure_private_dir(dir)?;
            let err = |e: std::io::Error| format!("{}: {e}", path.display());
            let f = match crate::os::proc::create_private(&path) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    // (gone again: its holder removed the folder)
                    let Ok(m) = std::fs::symlink_metadata(&path) else { continue };
                    if !m.is_file() { return Err(format!("{} is no file", path.display())); }
                    match std::fs::OpenOptions::new().write(true).open(&path) {
                        Ok(f) => f,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(err(e)),
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(err(e)),
            };
            if wait { f.lock().map_err(|e| e.to_string())?; } else if f.try_lock().is_err() { return Ok(None); }
            // (its last holder may have removed the folder)
            let held = f.metadata().map_err(|e| e.to_string())?;
            if std::fs::symlink_metadata(&path).is_ok_and(|m| (m.dev(), m.ino()) == (held.dev(), held.ino())) { return Ok(Some(f)); }
        }
    }

    /// Removes the socket at `path`, if one is there, and nothing that is no socket.
    fn remove_socket(path: &Path) -> Result<(), String> {
        use std::os::unix::fs::FileTypeExt;
        match std::fs::symlink_metadata(path) {
            Ok(m) if m.file_type().is_socket() => std::fs::remove_file(path).map_err(|e| format!("{}: {e}", path.display())),
            Ok(_) => Err(format!("{} exists and is no socket", path.display())),
            Err(_) => Ok(()),
        }
    }

    /// Removes a server's folder; its lock is held.
    fn clear(dir: &Path) {
        if let Some(ep) = Endpoint::read(dir) { let _ = remove_socket(&ep.socket); }
        for f in ["endpoint", "log", "lock"] { let _ = std::fs::remove_file(dir.join(f)); }
        let _ = std::fs::remove_dir(dir);
    }

    // -------------------------------------------------------------- descriptors over the socket

    #[repr(C)]
    struct IoVec { base: *mut u8, len: usize }
    #[cfg(target_vendor = "apple")]
    #[repr(C)]
    struct MsgHdr { name: *mut u8, name_len: u32, iov: *mut IoVec, iov_len: i32, control: *mut u8, control_len: u32, flags: i32 }
    #[cfg(not(target_vendor = "apple"))]
    #[repr(C)]
    struct MsgHdr { name: *mut u8, name_len: u32, iov: *mut IoVec, iov_len: usize, control: *mut u8, control_len: usize, flags: i32 }
    /// `struct cmsghdr` with its descriptors (CMSG_DATA follows the header at once on both systems):
    /// room for more than one message can carry, so none is cut off.
    #[cfg(target_vendor = "apple")]
    #[repr(C)]
    struct Control { len: u32, level: i32, kind: i32, fds: [RawFd; 512] }
    #[cfg(not(target_vendor = "apple"))]
    #[repr(C)]
    struct Control { len: usize, level: i32, kind: i32, fds: [RawFd; 512] }
    const SOL_SOCKET: i32 = if cfg!(target_vendor = "apple") { 0xffff } else { 1 };
    const SCM_RIGHTS: i32 = 1;
    const MSG_CTRUNC: i32 = if cfg!(target_vendor = "apple") { 0x20 } else { 8 };
    const CONTROL_HEAD: usize = std::mem::offset_of!(Control, fds);

    /// A request line longer than this is a broken peer's (serve_rpc.rs has the same limit).
    const LIMIT: usize = 64 * 1024 * 1024;

    extern "C" {
        fn sendmsg(fd: i32, msg: *const MsgHdr, flags: i32) -> isize;
        fn recvmsg(fd: i32, msg: *mut MsgHdr, flags: i32) -> isize;
        fn recv(fd: i32, buf: *mut u8, len: usize, flags: i32) -> isize;
        fn dup2(from: i32, to: i32) -> i32;
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }

    /// F_SETFD, with FD_CLOEXEC or without.
    fn close_on_exec(fd: RawFd, on: bool) { unsafe { fcntl(fd, 2, on as i32) }; }

    /// A system call's answer, asked again when a signal interrupted it.
    fn uninterrupted(mut call: impl FnMut() -> isize) -> std::io::Result<usize> {
        loop {
            let n = call();
            if n >= 0 { return Ok(n as usize); }
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted { return Err(e); }
        }
    }

    fn read_some(mut s: impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            match s.read(buf) { Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {} r => return r }
        }
    }

    /// Sends `line`, its first bytes with the descriptors `fds` (a run's: stdin, stdout, stderr).
    pub(super) fn send_with(s: &UnixStream, line: &str, fds: &[RawFd]) -> std::io::Result<()> {
        let mut iov = IoVec { base: line.as_ptr() as *mut u8, len: line.len() };
        let len = CONTROL_HEAD + std::mem::size_of_val(fds);
        let mut control = Control { len: len as _, level: SOL_SOCKET, kind: SCM_RIGHTS, fds: [-1; 512] };
        control.fds[..fds.len()].copy_from_slice(fds);
        let msg = MsgHdr { name: std::ptr::null_mut(), name_len: 0, iov: &mut iov, iov_len: 1,
            control: &mut control as *mut Control as *mut u8, control_len: len.next_multiple_of(std::mem::align_of::<Control>()) as _, flags: 0 };
        // SAFETY: the message and what it points at live across the call.
        let n = uninterrupted(|| unsafe { sendmsg(s.as_raw_fd(), &msg, 0) })?;
        if n == 0 { return Err(std::io::ErrorKind::WriteZero.into()); }
        (&*s).write_all(&line.as_bytes()[n..])
    }

    /// The first bytes of a request and the descriptors that came with them (three or none),
    /// `known` from the moment they are open. Those of a message refused are closed.
    pub(super) fn receive(s: &UnixStream, known: &Mutex<BTreeSet<RawFd>>) -> std::io::Result<(Vec<u8>, Stdio)> {
        const MSG_PEEK: i32 = 2;
        // MSG_CMSG_CLOEXEC: no process started meanwhile inherits them
        const FLAGS: i32 = if cfg!(any(target_os = "linux", target_os = "android")) { 0x4000_0000 } else { 0 };
        // (waits for the request without the lock)
        // SAFETY: one byte into a buffer of one.
        uninterrupted(|| unsafe { recv(s.as_raw_fd(), [0u8].as_mut_ptr(), 1, MSG_PEEK) })?;
        let mut buf = vec![0u8; 64 * 1024];
        let mut iov = IoVec { base: buf.as_mut_ptr(), len: buf.len() };
        let mut control = Control { len: 0, level: 0, kind: 0, fds: [-1; 512] };
        let mut msg = MsgHdr { name: std::ptr::null_mut(), name_len: 0, iov: &mut iov, iov_len: 1,
            control: &mut control as *mut Control as *mut u8, control_len: std::mem::size_of::<Control>() as _, flags: 0 };
        let mut known = known.lock().unwrap();
        // SAFETY: the message and what it points at live across the call; the kernel writes at most the lengths given.
        let n = uninterrupted(|| unsafe { recvmsg(s.as_raw_fd(), &mut msg, FLAGS) })?;
        buf.truncate(n);
        let sent = msg.control_len as usize >= CONTROL_HEAD;
        let rights = sent && control.level == SOL_SOCKET && control.kind == SCM_RIGHTS;
        let count = if rights { (control.len as usize).saturating_sub(CONTROL_HEAD) / std::mem::size_of::<RawFd>() } else { 0 };
        // SAFETY: descriptors the kernel just opened for this call alone.
        let fds: Vec<OwnedFd> = control.fds.iter().take(count).filter(|fd| **fd >= 0).map(|&fd| unsafe { OwnedFd::from_raw_fd(fd) }).collect();
        if FLAGS == 0 { for fd in &fds { close_on_exec(fd.as_raw_fd(), true); } }
        if msg.flags & MSG_CTRUNC != 0 || sent != rights || !matches!(fds.len(), 0 | 3) { return Err(std::io::ErrorKind::InvalidData.into()); }
        known.extend(fds.iter().map(|fd| fd.as_raw_fd()));
        Ok((buf, Stdio(fds)))
    }

    fn send(s: &UnixStream, line: &str) -> std::io::Result<()> { (&*s).write_all(line.as_bytes()) }

    // -------------------------------------------------------------- the client

    /// What a server answers from: the compiler, its environment and cargo's configuration. A
    /// server of another one is replaced.
    fn digest(exe: &Path, removed: &BTreeSet<&str>) -> String {
        let mut h = crate::sip::Sip128::new();
        h.str(crate::jit::PROVENANCE);
        h.str(&exe.to_string_lossy());
        h.str(&format!("{:?}", std::fs::metadata(exe).map(|m| (m.modified().ok(), m.len())).ok()));
        let mut env: Vec<_> = std::env::vars_os().filter(|(k, _)| !k.to_str().is_some_and(|k| removed.contains(k) || matches!(k, "_" | "SHLVL" | "PWD" | "OLDPWD"))).collect();
        env.sort();
        for (k, v) in env { h.str(&format!("{k:?}={v:?}")); }
        for f in [".cargo/config.toml", ".cargo/config"] { h.str(&std::fs::read_to_string(Path::new(&crate::run::workspace_dir()).join(f)).unwrap_or_default()); }
        format!("{:032x}", h.finish128())
    }

    enum Answer { Exit(i32), Retire(String), Ended { started: bool }, Stopped }

    fn follow(s: UnixStream, stopped: &dyn Fn() -> bool) -> Answer {
        let _ = s.set_read_timeout(Some(Duration::from_millis(250)));
        let mut r = BufReader::new(s);
        let (mut started, mut line) = (false, Vec::new());
        loop {
            match r.read_until(b'\n', &mut line) {
                Ok(_) if line.last() == Some(&b'\n') => {
                    let Ok(j) = crate::json::parse(&line) else { return Answer::Ended { started } };
                    line.clear();
                    if let Some(Json::Num(code)) = j.get("exit") { return Answer::Exit(*code as i32); }
                    if let Some(Json::Str(why)) = j.get("retire") { return Answer::Retire(why.clone()); }
                    started = true;
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted) => {
                    // (the dropped connection ends the run)
                    if stopped() { return Answer::Stopped; }
                }
                _ => return Answer::Ended { started },
            }
        }
    }

    /// Runs `args`' tests in the target's server, started when none is there. None: this call
    /// needs a run of its own (its options, or no server could take it).
    pub(crate) fn run(target: Target, affected: bool, args: &[String], stopped: &dyn Fn() -> bool) -> Option<i32> {
        if Libtest::parse(args).is_none() {
            eprintln!("test-serve: `{}` has options a test server does not take; running without it", args.join(" "));
            return None;
        }
        match ask(&target, affected, args, stopped) {
            Ok(code) => code,
            Err(e) => { eprintln!("test-serve: {e}; running without a test server"); None }
        }
    }

    fn ask(target: &Target, affected: bool, args: &[String], stopped: &dyn Fn() -> bool) -> Result<Option<i32>, String> {
        let removed: BTreeSet<&str> = ["RELAX_RUN_OWNER"].into_iter().chain(crate::options::GRANTS.iter().map(|g| g.1))
            .chain(crate::progenv::host_env().detached_remove.iter().copied()).collect();
        let digest = digest(target.exe, &removed);
        let mut h = crate::sip::Sip128::new();
        h.str(&std::fs::canonicalize(crate::run::workspace_dir()).map_err(|e| e.to_string())?.to_string_lossy());
        h.str(target.triple);
        for w in (target.line)("", &[]) { h.str(&w); }
        crate::pack::ensure_private_dir(&crate::dirs::relax_dir())?;
        crate::pack::ensure_private_dir(&servers())?;
        let dir = servers().join(format!("{:016x}", h.finish128() as u64));
        // the server that took no run of this call: it is ending
        let mut gone: Option<String> = None;
        for _ in 0..3 {
            let held = lock(&dir, true)?;
            let running = Endpoint::read(&dir).and_then(|ep| {
                if gone.as_ref() == Some(&ep.token) { ep.stop(true); return None; }
                if ep.digest == digest { return ep.connect().map(|s| (ep, s)); }
                if ep.connect().is_some() {
                    eprintln!("test-serve: the test server (pid {}) runs another compiler or environment: replacing it", ep.pid);
                    ep.stop(false);
                }
                None
            });
            let (ep, conn, mut child) = match running {
                Some((ep, conn)) => (ep, conn, None),
                None => {
                    let (ep, conn, child) = spawn(target, &dir, &digest, &removed)?;
                    (ep, conn, Some(child))
                }
            };
            let args = args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(",");
            let sent = send_with(&conn, &format!("{{\"op\":\"run\",\"token\":{},\"affected\":{affected},\"args\":[{args}]}}\n", quote(&ep.token)), &[0, 1, 2]);
            drop(held);
            match sent.map_or(Answer::Ended { started: false }, |()| follow(conn, stopped)) {
                Answer::Exit(code) => return Ok(Some(code)),
                Answer::Stopped => return Ok(Some(101)),
                Answer::Retire(why) => {
                    eprintln!("test-serve: {why}: a fresh process takes this run");
                    // (a server that just loaded these files: the next would say the same)
                    if child.is_some() { return Ok(None); }
                }
                Answer::Ended { started: true } => {
                    forget(&dir, &ep.token);
                    eprintln!("relax test: the test server of {} (pid {}) ended in the run (a test aborted it, or it was killed): no test result is from it", target.what, ep.pid);
                    return Ok(Some(101));
                }
                Answer::Ended { started: false } => {
                    forget(&dir, &ep.token);
                    // it ended before its first test: its exit status is the build's, whose errors it printed
                    if let Some(child) = &mut child {
                        let status = child.wait().map_err(|e| e.to_string())?;
                        return match status.code() {
                            Some(code) => Ok(Some(if code == 0 { 101 } else { code })),
                            None => Err(format!("the test server ended with {status}")),
                        };
                    }
                }
            }
            gone = Some(ep.token);
        }
        Err("no test server stayed up".into())
    }

    /// Removes the folder of a server that ended, unless another took its place.
    fn forget(dir: &Path, token: &str) {
        if let Ok(Some(_held)) = lock(dir, false) {
            if Endpoint::read(dir).is_none_or(|ep| ep.token == token) { clear(dir); }
        }
    }

    fn spawn(target: &Target, dir: &Path, digest: &str, removed: &BTreeSet<&str>) -> Result<(Endpoint, UnixStream, std::process::Child), String> {
        let token = serve_os::token().map_err(|e| e.to_string())?;
        // (`sun_path` holds 104 bytes on macOS)
        let near = dir.join("sock");
        let socket = if near.as_os_str().len() <= 96 { near } else { serve_os::short_socket_dir()?.join(format!("t{}.sock", &token[..16])) };
        // an earlier server's endpoint goes first: the new one never reads its token
        if let Some(old) = Endpoint::read(dir) { let _ = remove_socket(&old.socket); }
        let endpoint = dir.join("endpoint");
        match std::fs::remove_file(&endpoint) { Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(format!("{}: {e}", endpoint.display())), _ => {} }
        remove_socket(&socket)?;
        let listener = UnixListener::bind(&socket).map_err(|e| format!("{}: {e}", socket.display()))?;
        let mut child = None;
        let started = launch(target, dir, digest, removed, &listener, (socket.clone(), token), &mut child);
        if started.is_err() {
            if let Some(mut child) = child.take() { serve_os::stop_now(child.id()); let _ = child.wait(); }
            let _ = remove_socket(&socket);
            let _ = std::fs::remove_file(&endpoint);
        }
        let (ep, conn) = started?;
        Ok((ep, conn, child.unwrap()))
    }

    /// `spawn` from its bound socket on. `child`: the process, from the moment it runs.
    fn launch(target: &Target, dir: &Path, digest: &str, removed: &BTreeSet<&str>, listener: &UnixListener, (socket, token): (PathBuf, String), child: &mut Option<std::process::Child>) -> Result<(Endpoint, UnixStream), String> {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::process::CommandExt;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
        let fd = listener.as_raw_fd();
        let mut cmd = std::process::Command::new(target.exe);
        cmd.args((target.line)(&format!("{FLAG}{fd}:{}", dir.display()), &["--skip".into(), crate::harness::LEFT_OUT.into()]));
        // its build's output is this call's, until its first request brings the same descriptors
        cmd.stdin(std::process::Stdio::null());
        serve_os::detach(&mut cmd);
        // SAFETY: fcntl(2) alone, on a descriptor this process holds open.
        unsafe { cmd.pre_exec(move || { close_on_exec(fd, false); Ok(()) }) };
        for k in removed { cmd.env_remove(k); }
        let pid = child.insert(cmd.spawn().map_err(|e| format!("starting {}: {e}", target.exe.display()))?).id();
        let since = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let ep = Endpoint { socket, token, digest: digest.into(), pid, package: target.package.into(), what: target.what.into(), since };
        ep.write(dir)?;
        let conn = ep.connect().ok_or("its socket does not answer")?;
        Ok((ep, conn))
    }

    fn folders() -> Vec<PathBuf> {
        let mut v: Vec<_> = std::fs::read_dir(servers()).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        v.sort();
        v
    }

    fn rss_mb(pid: u32) -> Option<u64> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        return std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?.lines().find_map(|l| l.strip_prefix("VmRSS:"))?.split_whitespace().next()?.parse::<u64>().ok().map(|kb| kb / 1024);
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        return String::from_utf8(std::process::Command::new("ps").args(["-o", "rss=", "-p", &pid.to_string()]).output().ok()?.stdout).ok()?.trim().parse::<u64>().ok().map(|kb| kb / 1024);
    }

    pub(super) fn status() -> i32 {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let mut any = false;
        for dir in folders() {
            let Some(ep) = Endpoint::read(&dir) else { continue };
            if ep.connect().is_none() { forget(&dir, &ep.token); continue; }
            any = true;
            println!("test-serve: pid {}  {} ({})  up {} s  rss {}", ep.pid, ep.package, ep.what, now.saturating_sub(ep.since), rss_mb(ep.pid).map_or("?".into(), |mb| format!("{mb} MB")));
        }
        if !any { println!("test-serve: no test server runs in {}", servers().display()); }
        0
    }

    pub(super) fn stop_all() -> i32 {
        let mut stopped = 0;
        for dir in folders() {
            let Ok(Some(_held)) = lock(&dir, true) else { continue };
            if let Some(ep) = Endpoint::read(&dir) {
                if ep.connect().is_some() { ep.stop(true); stopped += 1; }
            }
            clear(&dir);
        }
        println!("test-serve: stopped {stopped} test server{}", if stopped == 1 { "" } else { "s" });
        0
    }

    // -------------------------------------------------------------- the server

    #[derive(Clone, Copy, PartialEq)]
    enum Phase { Queued, Running, Done }

    /// A caller's stdin, stdout and stderr: known as this server's for as long as they are open
    /// (`sockets`), so they open and close under `Server::stdio`.
    pub(super) struct Stdio(Vec<OwnedFd>);
    impl Drop for Stdio {
        fn drop(&mut self) {
            let Some(server) = SERVER.get() else { return };
            let mut known = server.stdio.lock().unwrap();
            for fd in self.0.drain(..) { known.remove(&fd.as_raw_fd()); }
        }
    }

    struct Job { conn: UnixStream, stdio: Stdio, phase: Mutex<Phase>, affected: bool, opts: Libtest }

    impl Job {
        fn end(&self, reply: &str) {
            *self.phase.lock().unwrap() = Phase::Done;
            let _ = send(&self.conn, reply);
            let _ = self.conn.shutdown(std::net::Shutdown::Both);
        }

        /// This process takes no more runs: the client asks another.
        fn refuse(&self) {
            let mut phase = self.phase.lock().unwrap();
            if *phase != Phase::Queued { return; }
            *phase = Phase::Done;
            let _ = self.conn.shutdown(std::net::Shutdown::Both);
        }
    }

    enum Event { Run(Arc<Job>), Stop }

    struct Server {
        dir: PathBuf,
        socket: Option<PathBuf>,
        token: OnceLock<String>,
        events: Mutex<mpsc::Receiver<Event>>,
        stdio: Mutex<BTreeSet<RawFd>>,
        /// it takes no more runs
        closing: AtomicBool,
        /// the clients that wait for a verdict
        clients: AtomicUsize,
    }

    impl Server {
        /// Takes no more runs from here on, and leaves the folder to the next server.
        fn close(&self) {
            self.closing.store(true, Ordering::SeqCst);
            forget(&self.dir, self.token.get().map_or("", String::as_str));
        }

        /// Whether `supplied` is the token, compared in constant time.
        fn authorized(&self, supplied: &str) -> bool {
            self.token.get().is_some_and(|token| supplied.len() == token.len() && supplied.bytes().zip(token.bytes()).fold(0u8, |v, (a, b)| v | (a ^ b)) == 0)
        }
    }

    static SERVER: OnceLock<Server> = OnceLock::new();
    /// The request being answered.
    static ACTIVE: Mutex<Option<Arc<Job>>> = Mutex::new(None);

    /// This process is a test server (`spec`: its flag's value): it takes connections from now on,
    /// while its program loads.
    pub(crate) fn start(spec: &str) -> Result<(), String> {
        let _k = crate::zone_alloc::kept();
        let (fd, dir) = spec.split_once(':').and_then(|(fd, dir)| Some((fd.parse::<RawFd>().ok().filter(|&fd| fd > 2)?, PathBuf::from(dir)))).ok_or("not a test server's start")?;
        close_on_exec(fd, true);
        // SAFETY: the descriptor its client passed for it alone (`spawn`).
        let listener = unsafe { UnixListener::from_raw_fd(fd) };
        let socket = listener.local_addr().map_err(|e| format!("the test server's socket: {e}"))?.as_pathname().map(Path::to_path_buf);
        let (tx, rx) = mpsc::channel();
        SERVER.set(Server { dir, socket, token: OnceLock::new(), events: Mutex::new(rx), stdio: Mutex::default(), closing: AtomicBool::new(false), clients: AtomicUsize::new(0) }).map_err(|_| "a second test server in one process")?;
        std::thread::Builder::new().name("test-serve".into()).spawn(move || {
            for conn in listener.incoming().flatten() {
                let tx = tx.clone();
                let _ = std::thread::Builder::new().name("test-serve-call".into()).spawn(move || { let _ = take(conn, tx); });
            }
        }).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// One connection: its request is queued, then its end is waited for. A client gone before its
    /// verdict ends the run, and with it this process, as its own process would have ended.
    fn take(conn: UnixStream, tx: mpsc::Sender<Event>) -> Option<()> {
        let server = SERVER.get()?;
        if !serve_os::own_user_peer(conn.as_raw_fd()) { return None; }
        let (mut line, stdio) = receive(&conn, &server.stdio).ok()?;
        while line.last() != Some(&b'\n') {
            let mut more = [0u8; 4096];
            let n = read_some(&conn, &mut more).ok().filter(|&n| n > 0)?;
            if line.len() + n > LIMIT { return None; }
            line.extend_from_slice(&more[..n]);
        }
        let j = crate::json::parse(&line).ok()?;
        // (its client wrote the endpoint before it connected)
        if server.token.get().is_none() { let _ = server.token.set(Endpoint::read(&server.dir)?.token); }
        if !server.authorized(string(&j, "token").ok()?) { return None; }
        if string(&j, "op").ok()? == "stop" {
            let running = ACTIVE.lock().unwrap().is_some();
            // (a program that still loads looks at no event)
            if matches!(j.get("now"), Some(Json::Bool(true))) && (running || !crate::harness::live::serving()) { die(); }
            let _ = tx.send(Event::Stop);
            // open until the process ends: its client waits for that
            loop { std::thread::park(); }
        }
        let args: Vec<String> = j.get("args")?.arr().iter().map(|a| a.str().to_string()).collect();
        if stdio.0.len() != 3 { return None; }
        let job = Arc::new(Job { conn, stdio, phase: Mutex::new(Phase::Queued), affected: matches!(j.get("affected"), Some(Json::Bool(true))), opts: Libtest::parse(&args)? });
        server.clients.fetch_add(1, Ordering::SeqCst);
        tx.send(Event::Run(job.clone())).ok()?;
        // (after the send: what `serve` did not find queued as it closed is refused here)
        if server.closing.load(Ordering::SeqCst) { job.refuse(); }
        while read_some(&job.conn, &mut [0u8; 64]).is_ok_and(|n| n > 0) {}
        let others = server.clients.fetch_sub(1, Ordering::SeqCst) > 1;
        let mut phase = job.phase.lock().unwrap();
        if *phase == Phase::Running { die(); }
        if *phase == Phase::Queued {
            // (`serve` makes a run ACTIVE before it takes the run's descriptors)
            let active = ACTIVE.lock().unwrap();
            if active.is_none() && !crate::harness::live::serving() {
                // still loading, for this client alone or for others too: its output was this one's
                if !others { drop(active); die(); }
                stdio_to_log(&server.dir);
            }
        }
        *phase = Phase::Done;
        Some(())
    }

    /// Ends this process and what its tests started in its group, now.
    fn die() -> ! {
        let server = SERVER.get().unwrap();
        forget(&server.dir, server.token.get().map_or("", String::as_str));
        let pid = std::process::id();
        crate::reload::host::end_group(pid);
        serve_os::stop_now(pid);
        loop { std::thread::park(); }
    }

    /// The process's stdin, stdout and stderr between requests.
    fn stdio_to_log(dir: &Path) {
        let null = std::fs::File::open("/dev/null");
        let log = std::fs::OpenOptions::new().append(true).open(dir.join("log")).or_else(|_| crate::os::proc::create_private(&dir.join("log")))
            .or_else(|_| std::fs::OpenOptions::new().write(true).open("/dev/null"));
        if let (Ok(null), Ok(log)) = (null, log) {
            for (from, to) in [(&null, 0), (&log, 1), (&log, 2)] { unsafe { dup2(from.as_raw_fd(), to) }; }
        }
    }

    /// The program exits in a test (`process::exit`, any thread): `code` is the run's verdict, as
    /// it is that of a run of its own.
    pub(crate) fn exited(code: i32) {
        if SERVER.get().is_none() || crate::owner::in_fork_child() { return; }
        let Some(job) = ACTIVE.lock().unwrap().take() else { return };
        let _ = std::io::stdout().flush();
        SERVER.get().unwrap().close();
        job.end(&format!("{{\"exit\":{}}}\n", crate::hot_failure::verdict(code).code()));
    }

    /// The process's state outside the program's statics that a test can leave behind.
    struct Outside { dir: Option<PathBuf>, base: BTreeMap<Vec<u8>, Vec<u8>>, env: BTreeMap<Vec<u8>, Option<Vec<u8>>>, sockets: BTreeSet<RawFd> }

    impl Outside {
        fn now() -> Self {
            use std::os::unix::ffi::OsStringExt;
            Self { dir: std::env::current_dir().ok(), base: std::env::vars_os().map(|(k, v)| (k.into_vec(), v.into_vec())).collect(),
                env: crate::progenv::own().into_iter().collect(), sockets: sockets() }
        }

        /// What an earlier run left that a fresh process does not have.
        fn carried(&self, up: *mut crate::jit::Unit) -> Option<String> {
            if crate::harness::live::faulted() { return Some("an earlier run had a hardware fault".into()); }
            if crate::run::bodies_failed() { return Some("an earlier run met code that does not compile".into()); }
            let threads = crate::harness::live::leftover_threads(up);
            if let Some(name) = threads.first() { return Some(format!("a thread an earlier test started still runs ({name})")); }
            let now = Self::now();
            let moved = now.env.iter().find(|(k, v)| match self.env.get(*k) { Some(was) => was != *v, None => self.base.get(*k) != v.as_ref() }).map(|(k, _)| k)
                .or_else(|| now.base.iter().find(|(k, v)| self.base.get(*k) != Some(*v)).map(|(k, _)| k))
                .or_else(|| self.base.keys().find(|k| !now.base.contains_key(*k)));
            if let Some(k) = moved { return Some(format!("an earlier test changed the environment ({})", String::from_utf8_lossy(k))); }
            if !now.sockets.is_subset(&self.sockets) { return Some("an earlier test left a socket open".into()); }
            if let Some(dir) = &self.dir { let _ = std::env::set_current_dir(dir); }
            None
        }
    }

    /// The open sockets that are not this server's own: its listener and connections have its
    /// socket's address, its callers' streams are `Server::stdio`. Nor those of the process's own
    /// remote endpoint, which a node's hub dials whenever it finds the process.
    fn sockets() -> BTreeSet<RawFd> {
        let server = SERVER.get().unwrap();
        let folder = if cfg!(any(target_os = "linux", target_os = "android")) { "/proc/self/fd" } else { "/dev/fd" };
        let endpoint = makepad_remote::carrier::unix::paths(std::process::id()).0;
        let known = server.stdio.lock().unwrap();
        let open: Vec<RawFd> = std::fs::read_dir(folder).into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect();
        open.into_iter().filter(|fd| *fd > 2 && !known.contains(fd)).filter(|&fd| {
            // SAFETY: only asked for its address, which fails for what is no open socket; never closed here.
            let s = std::mem::ManuallyDrop::new(unsafe { UnixStream::from_raw_fd(fd) });
            match s.local_addr() {
                Ok(a) => a.as_pathname().is_none_or(|p| p != endpoint && Some(p) != server.socket.as_deref()),
                // (no OS error: a socket of another family)
                Err(e) => e.raw_os_error().is_none(),
            }
        }).collect()
    }

    /// Answers requests with the tests of `krate` until none came for the idle time.
    pub(crate) unsafe fn serve(u: &mut crate::jit::Unit, up: *mut crate::jit::Unit, krate: u32, label: &str, mut sync: crate::reload::TestSync) -> i32 {
        let server = SERVER.get().unwrap();
        let idle = std::env::var("RELAX_TEST_SERVE_IDLE_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(600);
        let mut served = match crate::harness::Served::new(u, up, krate) {
            Ok(s) => s,
            Err(e) => { eprintln!("relax test: {e}"); return 101; }
        };
        let outside = Outside::now();
        let mut runs = 0;
        let events = server.events.lock().unwrap();
        while let Ok(Event::Run(job)) = events.recv_timeout(Duration::from_secs(idle)) {
            {
                let mut phase = job.phase.lock().unwrap();
                if *phase != Phase::Queued { drop(phase); if runs == 0 { stdio_to_log(&server.dir); } continue; }
                *phase = Phase::Running;
            }
            *ACTIVE.lock().unwrap() = Some(job.clone());
            let _ = send(&job.conn, "{\"started\":true}\n");
            for (fd, to) in job.stdio.0.iter().zip(0..) { dup2(fd.as_raw_fd(), to); }
            let answer = match if runs == 0 { None } else { outside.carried(up) } {
                Some(why) => Err(why),
                None => answer(&job, up, krate, label, &mut served, &mut sync, &mut runs),
            };
            let _ = std::io::stdout().flush();
            stdio_to_log(&server.dir);
            // (a thread's exit answered meanwhile: the process is ending)
            if ACTIVE.lock().unwrap().take().is_none() { loop { std::thread::park(); } }
            match answer {
                Ok((code, None)) => job.end(&format!("{{\"exit\":{code}}}\n")),
                Ok((code, Some(_))) => { leave(server, &events); job.end(&format!("{{\"exit\":{code}}}\n")); return 0; }
                Err(why) => { leave(server, &events); job.end(&format!("{{\"retire\":{}}}\n", quote(&why))); return 0; }
            }
            drop(job);
            let reading = std::time::Instant::now();
            served.read_reach();
            if u.session.options.verbose { eprintln!("relax test timing: reach_ms={:.3}", reading.elapsed().as_secs_f64() * 1e3); }
        }
        leave(server, &events);
        0
    }

    /// This process ends: the runs still queued are another's.
    fn leave(server: &Server, events: &mpsc::Receiver<Event>) {
        server.close();
        while let Ok(event) = events.try_recv() { if let Event::Run(job) = event { job.refuse(); } }
    }

    /// The exit status of one request, and why this process takes no other. Err: a fresh process
    /// has to answer it.
    unsafe fn answer(job: &Job, up: *mut crate::jit::Unit, krate: u32, label: &str, served: &mut crate::harness::Served, sync: &mut crate::reload::TestSync, runs: &mut u32) -> Result<(i32, Option<String>), String> {
        use crate::reload::TestStep;
        let began = std::time::Instant::now();
        let step = sync.step(up);
        let stepped = began.elapsed();
        if let Some(path) = sync.read_moved() {
            if !crate::run::silent() && job.affected { eprintln!("test-serve: {path}, which the tests read, changed: every test may see it"); }
            served.all_changed();
        }
        let edit = match step {
            TestStep::Same => if *runs == 0 { "cold start (".to_string() } else { "warm, no edit (".to_string() },
            TestStep::Patched { changed, everything, items, ms } => {
                if everything.is_some() { served.all_changed(); } else { served.changed(&changed); }
                format!("warm edit (hot-patched {items} item{} in {ms:.1} ms, ", if items == 1 { "" } else { "s" })
            }
            TestStep::Refused { errors, broken } => {
                for e in &errors { eprintln!("{e}"); }
                eprintln!("error: no test ran: the edited code does not compile");
                return Ok((101, broken));
            }
            TestStep::Restart(why) => return Err(why),
        };
        let affected = job.affected.then(|| served.affected());
        let rows = job.opts.rows(served.tests(), affected.as_deref());
        if job.opts.list {
            let mut names: Vec<&str> = served.tests().zip(&rows).filter(|(_, r)| !matches!(r, Row::Out | Row::Unaffected)).map(|(t, _)| t.0).collect();
            names.sort_unstable();
            for n in &names { println!("{n}: test"); }
            println!("\n{} tests, 0 benchmarks", names.len());
            return Ok((0, None));
        }
        let run = rows.iter().filter(|r| **r == Row::Run).count();
        let named = rows.iter().filter(|r| **r != Row::Out).count();
        let nothing = run == 0 && rows.contains(&Row::Unaffected);
        if *runs > 0 && !nothing {
            // a fresh process's statics, and what its constructors make of them before a test
            crate::harness::live::fresh_statics(up)?;
            crate::sections::run_constructors(up, krate, None)?;
        }
        if !crate::run::silent() {
            let tests = if nothing { "0 affected tests".to_string() } else if job.affected { format!("running {run} of {named} affected tests") } else { format!("running {run} tests") };
            eprintln!("test-serve: {edit}{tests})");
            if !nothing { eprintln!("     Running {label}"); }
        }
        if (&*up).session.options.verbose {
            eprintln!("relax test timing: step_ms={:.3} ready_ms={:.3}", stepped.as_secs_f64() * 1e3, began.elapsed().as_secs_f64() * 1e3);
        }
        if nothing { return Ok((0, None)); }
        let began = SystemTime::now();
        *runs += 1;
        let ran = served.run(&rows);
        sync.note_reads(began);
        let (code, broken) = match ran {
            Err(e) => { eprintln!("relax test: {e}"); (101, Some(e)) }
            // (also a harness that ran nothing: a RUST_TEST_THREADS it does not take)
            Ok((harness, _)) if harness != 0 => (101, None),
            // filters that ran no test are no pass (harness.rs `run`)
            Ok((_, results)) if !job.opts.filters.is_empty() && !results.contains(&Some(true)) => (makepad_remote::hot::NO_TESTS_EXIT, None),
            Ok(_) => (0, None),
        };
        let code = crate::check::finish_test_deps(code);
        crate::run::run_errors();
        Ok((crate::hot_failure::verdict(code).code(), broken))
    }

    /// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
    pub(crate) unsafe fn reset_statics() {
        use relax_session::reset_static as reset;
        reset(&SERVER, OnceLock::new());
        reset(&ACTIVE, Mutex::new(None));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(words: &[&str]) -> Vec<String> { words.iter().map(|w| w.to_string()).collect() }

    #[test]
    fn libtest_options_choose_the_rows() {
        let tests = [("a::one", false), ("a::two", false), ("a::one_more", true)];
        let rows = |args: &[&str], affected: Option<&[bool]>| Libtest::parse(&owned(args)).unwrap().rows(tests.into_iter(), affected);
        use Row::*;
        assert_eq!(rows(&[], None), [Run, Run, Ignored]);
        assert_eq!(rows(&["one", "--nocapture"], None), [Run, Out, Ignored]);
        assert_eq!(rows(&["a::one", "--exact"], None), [Run, Out, Out]);
        assert_eq!(rows(&["--skip", "two", "--include-ignored"], None), [Run, Out, Run]);
        assert_eq!(rows(&["--skip=two", "--ignored"], None), [Out, Out, Run]);
        assert_eq!(rows(&[], Some(&[false, true, true])), [Unaffected, Run, Ignored]);
        assert_eq!(rows(&["one", "--include-ignored"], Some(&[false, true, true])), [Unaffected, Out, Run]);
        // a run of its own has these, or says what is wrong with them
        for args in [&["-q"][..], &["--format", "terse"], &["--test-threads", "2"], &["--test-threads=2"], &["--skip"], &["--precompile"]] {
            assert_eq!(Libtest::parse(&owned(args)), None, "{args:?}");
        }
    }

    #[cfg(unix)]
    const WORDS: &str = "RELAX_TEST_SERVE_WORDS";

    /// The loader the end-to-end tests start (`Workspace::new` writes its script): this test
    /// binary, running the command line in WORDS.
    #[cfg(unix)]
    #[test]
    fn loader_child() {
        let Ok(words) = std::env::var(WORDS) else { return };
        std::env::remove_var(WORDS);
        let args: Vec<String> = std::iter::once("makepad").chain(words.split_terminator('\u{1f}')).map(str::to_string).collect();
        let sess = crate::session_from_env(&args).unwrap();
        let mut rest = args[2..].to_vec();
        let own: Vec<String> = crate::os::proc::args_bytes().iter().skip_while(|a| *a != b"--").map(|a| String::from_utf8_lossy(a).into_owned()).collect();
        if own.len() > 1 { rest.extend(own); }
        crate::os::proc::exit(match args[1].as_str() {
            "run" => crate::run::cmd_run(&sess, &rest),
            _ => crate::test_pkg::cmd_test_package_with_session(&sess, &rest, &[]),
        });
    }

    /// A package of its own in a temporary folder, with its own run dir. Dropped, it stops the
    /// servers started for it.
    #[cfg(unix)]
    struct Workspace { dir: std::path::PathBuf, env: Vec<(&'static str, &'static str)> }

    #[cfg(unix)]
    impl Workspace {
        fn new(name: &str, source: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("relax-ts-{name}-{}", std::process::id()));
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"served\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n").unwrap();
            let loader = dir.join("loader");
            std::fs::write(&loader, format!("#!/bin/sh\nwords=\nwhile [ $# -gt 0 ] && [ \"$1\" != -- ]; do words=\"$words$1\u{1f}\"; shift; done\n[ $# -gt 0 ] && shift\n\
                {WORDS}=\"$words\" exec '{}' --exact test_serve::tests::loader_child --nocapture --test-threads=1 -- \"$@\"\n", std::env::current_exe().unwrap().display())).unwrap();
            std::fs::set_permissions(&loader, std::fs::Permissions::from_mode(0o755)).unwrap();
            let w = Self { dir, env: vec![("RELAX_TEST_SERVE_IDLE_SECS", "120")] };
            w.write(source);
            w
        }

        fn write(&self, source: &str) { std::fs::write(self.dir.join("src/lib.rs"), source).unwrap(); }

        fn command(&self, args: &[&str]) -> std::process::Command {
            let loader = self.dir.join("loader");
            let mut cmd = std::process::Command::new(&loader);
            cmd.arg("test").args(args).current_dir(&self.dir).env("RELAX_LOADER", &loader).env("RELAX_CACHE_DIR", self.dir.join("target/run"))
                .env("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std")).envs(self.env.iter().copied());
            cmd
        }

        fn test(&self, args: &[&str]) -> (i32, String) {
            let mut cmd = self.command(args);
            // (a caller's streams may be sockets, which are none a test left open)
            let (stdin, _other) = std::os::unix::net::UnixStream::pair().unwrap();
            let out = cmd.stdin(std::os::fd::OwnedFd::from(stdin)).output().unwrap();
            let all = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            (out.status.code().unwrap_or(-1), all)
        }

        /// The one server's folder, once its client wrote its endpoint: the endpoint's fields.
        fn endpoint(&self) -> crate::json::Json {
            wait_for("a server's endpoint", || {
                let dir = std::fs::read_dir(self.dir.join("target/run/test-serve")).ok()?.flatten().next()?.path();
                crate::json::parse(&std::fs::read(dir.join("endpoint")).ok()?).ok()
            })
        }

        fn no_server_left(&self) -> Option<()> {
            (std::fs::read_dir(self.dir.join("target/run/test-serve")).ok()?.count() == 0).then_some(())
        }

        /// `test --serve served <args>`: its exit status is `code` and its output has all of `says`.
        fn serve(&self, args: &[&str], code: i32, says: &[&str]) -> String {
            let t0 = std::time::Instant::now();
            let (got, out) = self.test(&[&["--serve", "served"], args].concat());
            eprintln!("serve {args:?}: exit {got} in {:.0} ms", t0.elapsed().as_secs_f64() * 1e3);
            assert_eq!(got, code, "{args:?}:\n{out}");
            for s in says { assert!(out.contains(s), "{args:?} does not say {s:?}:\n{out}"); }
            out
        }
    }

    #[cfg(unix)]
    fn wait_for<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
        let t0 = std::time::Instant::now();
        loop {
            if let Some(found) = look() { return found; }
            assert!(t0.elapsed().as_secs() < 60, "no sign of {what}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[cfg(unix)]
    impl Drop for Workspace {
        fn drop(&mut self) {
            let _ = self.test(&["--serve", "stop"]);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_server_follows_edits_as_a_fresh_run_does() {
        isolated_test!(a_server_follows_edits_as_a_fresh_run_does);
        let source = |one: &str, more: &str| format!("pub fn one() -> u32 {{ {one} }}\npub struct Two;\nimpl Two {{ pub fn get(&self) -> u32 {{ 2 }} }}\n\
            #[cfg(test)]\nmod tests {{\n    use std::sync::atomic::{{AtomicUsize, Ordering}};\n    static COUNTER: AtomicUsize = AtomicUsize::new(0);\n\
            \x20   #[test] fn one_is() {{ assert_eq!(super::one(), 1); }}\n    #[test] fn two_is() {{ assert_eq!(super::Two.get(), 2); }}\n\
            \x20   #[test] fn counts() {{ assert_eq!(COUNTER.fetch_add(1, Ordering::SeqCst), 0); }}\n{more}}}\n");
        let w = Workspace::new("edits", &source("1", ""));
        w.serve(&[], 0, &["cold start (running 3 tests)", "3 passed"]);
        w.serve(&[], 0, &["warm, no edit (running 3 tests)", "3 passed"]);
        w.serve(&["--affected"], 0, &["0 affected tests"]);
        w.serve(&["--", "no_such_test"], makepad_remote::hot::NO_TESTS_EXIT, &["no test matched"]);
        w.serve(&["--", "--list"], 0, &["tests::one_is: test", "3 tests, 0 benchmarks"]);
        // only the test that reaches the edited fn, failing and passing again
        w.write(&source("let x = 5; x", ""));
        let out = w.serve(&["--affected"], 101, &["warm edit (hot-patched 1 item", "running 1 of 3 affected tests", "test tests::one_is ... FAILED"]);
        assert!(!out.contains("tests::two_is"), "{out}");
        w.serve(&["--affected"], 101, &["running 1 of 3 affected tests"]);
        w.write(&source("2 - 1", ""));
        w.serve(&["--affected"], 0, &["running 1 of 3 affected tests", "1 passed"]);
        // a method, and an edit another call took meanwhile
        w.write(&source("2 - 1", "").replace("{ 2 }", "{ 1 + 1 }"));
        w.serve(&["--", "counts"], 0, &["1 passed", "2 filtered out"]);
        w.serve(&["--affected"], 0, &["running 1 of 3 affected tests", "test tests::two_is ... ok"]);
        // what rustc rejects runs no test, and leaves the server as it was
        w.write(&source("\"text\"", ""));
        let out = w.serve(&["--affected"], 101, &["E0308"]);
        assert!(!out.contains("test result"), "{out}");
        w.write(&source("let mut v = vec![1]; let r = &v[0]; v.push(2); *r", ""));
        let out = w.serve(&[], 101, &["E0502"]);
        assert!(!out.contains("test result"), "{out}");
        w.write(&source("1", ""));
        w.serve(&[], 0, &["3 passed"]);
        // a new test needs a fresh process, which a call finds by itself
        w.write(&source("1", "    #[test] fn added() {}\n"));
        w.serve(&["--affected"], 0, &["a fresh process takes this run", "cold start (", "test tests::added ... ok"]);
        let (code, out) = w.test(&["--serve", "status"]);
        assert!(code == 0 && out.contains("served (the lib's unit tests)") && out.contains("pid "), "{out}");
        let (code, out) = w.test(&["--serve", "stop"]);
        assert!(code == 0 && out.contains("stopped 1 test server"), "{out}");
        assert_eq!(std::fs::read_dir(w.dir.join("target/run/test-serve")).unwrap().count(), 0, "a stopped server leaves nothing");
    }

    /// A test that ends its process ends the server with the run's verdict, and the next call
    /// starts another.
    #[cfg(unix)]
    #[test]
    fn a_test_that_ends_the_process_fails_its_run() {
        isolated_test!(a_test_that_ends_the_process_fails_its_run);
        let source = |end: &str| format!("#[test]\nfn ends() {{ {end} }}\n");
        let w = Workspace::new("ends", &source("std::process::exit(3)"));
        w.serve(&[], 101, &["exited with status 3"]);
        w.write(&source("std::process::abort()"));
        w.serve(&[], 101, &["cold start (", "no test result is from it"]);
        w.write(&source(""));
        w.serve(&[], 0, &["cold start (", "1 passed"]);
        // a thread it leaves running is no fresh process's
        w.write(&source("std::thread::spawn(|| std::thread::park());"));
        w.serve(&[], 0, &["1 passed"]);
        w.serve(&[], 0, &["a thread an earlier test started still runs", "1 passed"]);
    }

    /// What a run leaves of the environment is no fresh process's, and neither is a harness that
    /// refused to run a pass.
    #[cfg(unix)]
    #[test]
    fn a_changed_environment_takes_a_fresh_process() {
        isolated_test!(a_changed_environment_takes_a_fresh_process);
        let mut w = Workspace::new("env", "#[test]\nfn sets() {\n    assert!(std::env::var_os(\"SERVED_TEST_VAR\").is_none());\n    std::env::set_var(\"SERVED_TEST_VAR\", \"1\");\n}\n\
            #[test]\nfn removes() { assert!(std::env::var_os(\"SERVED_GIVEN\").is_some()); std::env::remove_var(\"SERVED_GIVEN\"); }\n");
        w.env.push(("SERVED_GIVEN", "1"));
        for test in ["sets", "removes"] {
            w.serve(&["--", test], 0, &["1 passed"]);
            w.serve(&["--", test], 0, &["an earlier test changed the environment (SERVED_", "cold start (", "1 passed"]);
        }
        w.serve(&["--", "--test-threads=1", "sets"], 0, &["options a test server does not take", "1 passed"]);
        w.env.push(("RUST_TEST_THREADS", "abc"));
        w.serve(&["--", "no_such_test"], 101, &["RUST_TEST_THREADS"]);
    }

    /// `#[ignore]`d tests count as libtest counts them, and an idle server ends and leaves nothing.
    #[cfg(unix)]
    #[test]
    fn ignored_tests_stay_ignored_and_an_idle_server_ends() {
        isolated_test!(ignored_tests_stay_ignored_and_an_idle_server_ends);
        let mut w = Workspace::new("idle", "#[test]\nfn runs() {}\n#[test]\n#[ignore]\nfn slow() {}\n");
        w.serve(&["--affected"], 0, &["1 passed; 0 failed; 1 ignored"]);
        w.serve(&["--affected", "--", "slow"], makepad_remote::hot::NO_TESTS_EXIT, &["0 passed; 0 failed; 1 ignored"]);
        w.serve(&["--affected"], 0, &["0 affected tests"]);
        w.env = vec![("RELAX_TEST_SERVE_IDLE_SECS", "1")];
        w.serve(&[], 0, &["replacing it", "1 passed"]);
        wait_for("the idle server's end", || w.no_server_left());
    }

    /// Only the token's holder is answered, over a socket whose folder is too long to hold it.
    #[cfg(unix)]
    #[test]
    fn a_server_answers_its_token_alone() {
        isolated_test!(a_server_answers_its_token_alone);
        use std::io::{Read, Write};
        let w = Workspace::new(&"long".repeat(20), "#[test]\nfn runs() {}\n");
        w.serve(&[], 0, &["1 passed"]);
        let at = w.endpoint();
        let (socket, token) = (at.get("socket").unwrap().str().to_string(), at.get("token").unwrap().str().to_string());
        assert!(std::path::Path::new(&socket).starts_with(crate::serve_os::short_socket_dir().unwrap()), "{socket}");
        let wrong = format!("{}{}", &token[..63], if token.ends_with('0') { '1' } else { '0' });
        for token in [&wrong[..], &token[..63], ""] {
            let mut s = std::os::unix::net::UnixStream::connect(&socket).unwrap();
            writeln!(s, "{{\"op\":\"stop\",\"now\":true,\"token\":\"{token}\"}}").unwrap();
            assert_eq!(s.read(&mut [0u8; 64]).unwrap(), 0, "closed with no answer");
        }
        w.serve(&[], 0, &["warm, no edit (", "1 passed"]);
        w.test(&["--serve", "stop"]);
        assert!(!std::path::Path::new(&socket).exists(), "a stopped server's socket is gone");
    }

    /// The descriptors of a message that is no request are closed.
    #[cfg(unix)]
    #[test]
    fn a_refused_message_leaves_no_descriptor_open() {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;
        let known = std::sync::Mutex::default();
        for n in [1, 3, 4, 40] {
            let (client, server) = UnixStream::pair().unwrap();
            let (mut kept, sent) = UnixStream::pair().unwrap();
            kept.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            imp::send_with(&client, "line\n", &vec![sent.as_raw_fd(); n]).unwrap();
            drop(sent);
            let got = imp::receive(&server, &known);
            assert_eq!(got.is_ok(), n == 3, "{n} descriptors");
            drop(got);
            assert_eq!(kept.read(&mut [0u8; 1]).unwrap(), 0, "{n} descriptors: one is still open");
        }
    }

    /// While its program loads, a server ends at once for `stop`, and goes on without the client
    /// that started it when another waits.
    #[cfg(unix)]
    #[test]
    fn a_loading_server_stops_at_once_and_outlives_its_first_client() {
        isolated_test!(a_loading_server_stops_at_once_and_outlives_its_first_client);
        use std::io::{BufRead, BufReader};
        use std::os::fd::AsRawFd;
        let w = Workspace::new("loads", "#[test]\nfn runs() {}\n");
        // the build script holds the program's load until the file `.go` is there
        std::fs::write(w.dir.join("build.rs"), "fn main() {\n    println!(\"cargo:rerun-if-changed=build.rs\");\n    for _ in 0..6000 {\n        \
            if std::path::Path::new(\".go\").exists() { return; }\n        std::thread::sleep(std::time::Duration::from_millis(10));\n    }\n}\n").unwrap();
        let start = || {
            let mut cmd = w.command(&["--serve", "served"]);
            cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap()
        };
        let pid = |at: &crate::json::Json| match at.get("pid") { Some(crate::json::Json::Num(n)) => *n as u32, _ => panic!("no pid") };
        let mut first = start();
        let loading = pid(&w.endpoint());
        let t0 = std::time::Instant::now();
        let (code, out) = w.test(&["--serve", "stop"]);
        assert!(code == 0 && out.contains("stopped 1 test server"), "{out}");
        assert!(t0.elapsed().as_secs_f64() < 4.0, "stop waited {:?} for a server that loads", t0.elapsed());
        wait_for("the first server's end", || (!crate::serve_os::alive(loading)).then_some(()));
        // (its client runs the tests itself now)
        let _ = first.kill();
        let _ = first.wait();

        let mut first = start();
        let at = w.endpoint();
        let second = std::os::unix::net::UnixStream::connect(at.get("socket").unwrap().str()).unwrap();
        let null = std::fs::File::options().read(true).write(true).open("/dev/null").unwrap();
        imp::send_with(&second, &format!("{{\"op\":\"run\",\"token\":\"{}\",\"affected\":false,\"args\":[]}}\n", at.get("token").unwrap().str()), &[null.as_raw_fd(); 3]).unwrap();
        // (time for the server to queue it)
        std::thread::sleep(std::time::Duration::from_millis(500));
        let _ = first.kill();
        let _ = first.wait();
        std::thread::sleep(std::time::Duration::from_millis(200));
        std::fs::write(w.dir.join(".go"), "").unwrap();
        let answer: Vec<String> = BufReader::new(second).lines().map_while(Result::ok).collect();
        assert_eq!(answer, ["{\"started\":true}", "{\"exit\":0}"], "the second client's run");
        assert_eq!(pid(&w.endpoint()), pid(&at), "the same server");
    }
}
