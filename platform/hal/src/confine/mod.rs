//! Applies the launch lock and carries file requests and open descriptors across its broker socket.

use makepad_micro_serde::*;
use relax_api::relax_api;

#[cfg(target_os = "macos")]
pub mod macos;

// The Unix transport has Darwin and Linux ABIs. L1 will start its Linux
// endpoint when Linux confinement is available.
#[cfg(target_os = "macos")]
mod broker;

pub mod wire {
    pub const PICK_FILES: u8 = 1;
    pub const PICK_FOLDER: u8 = 2;
    pub const PICK_SAVE: u8 = 3;
    pub const OPEN_DROPPED: u8 = 4;
    pub const DONE: u8 = 5;
    pub const FAILED: u8 = 6;
    #[cfg(target_os = "macos")]
    pub(super) const FILE: u8 = 7;
    pub const GRANT_FOLDER: u8 = 8;
    pub const REVOKE_GRANT: u8 = 9;
    pub const CHANGED: u8 = 10;
    pub const RESTART_UNLOCKED: u8 = 11;
    pub const RUN_CHILD: u8 = 12;
    pub const OPEN_PERMISSION_SETTINGS: u8 = 13;
    pub const CHILD_PIPES: [&[u8]; 5] = [b"stdin", b"stdout", b"stderr", b"status", b"lifeline"];
    // A frame starts with a little-endian u32 length. Its body starts with the
    // operation, the origin and the little-endian u64 caller id. Strings end in NUL.
    pub const HEADER: usize = 10;
    pub const CAPACITY: usize = 32768;
}

/// Only these settings panes may be opened across the broker boundary.
#[cfg(any(target_os = "macos", windows))]
pub fn permission_settings_url(code: u32) -> Option<&'static std::ffi::CStr> {
    use crate::media::permission_kind::*;
    #[cfg(target_os = "macos")]
    let url = match code {
        AUDIO_INPUT => c"x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
        CAMERA => c"x-apple.systempreferences:com.apple.preference.security?Privacy_Camera",
        SCREEN_CAPTURE => c"x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
        _ => return None,
    };
    #[cfg(windows)]
    let url = match code {
        AUDIO_INPUT => c"ms-settings:privacy-microphone",
        CAMERA => c"ms-settings:privacy-webcam",
        SCREEN_CAPTURE => c"ms-settings:display",
        _ => return None,
    };
    Some(url)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, SerJson, DeJson)]
pub enum Access {
    Read,
    ReadWrite,
    ReadExec,
}

#[derive(Debug, PartialEq, Eq, SerJson, DeJson)]
pub struct PathRule {
    /// OS path bytes (UTF-16LE on Windows). Paths reach the OS losslessly.
    pub path: Vec<u8>,
    pub access: Access,
    pub sockets: bool,
}

#[derive(Debug, PartialEq, Eq, SerJson, DeJson)]
pub enum Arg { Fixed(String), Token, SshTarget }

#[derive(Debug, PartialEq, Eq, SerJson, DeJson)]
pub struct ChildProfile {
    pub name: String,
    pub program: Vec<u8>,
    pub argv: Vec<Arg>,
    pub rules: Vec<PathRule>,
    pub confirm: Option<String>,
    /// A preparation error disables only this profile.
    pub error: Option<String>,
}

pub fn valid_child_token(token: &[u8]) -> bool {
    !token.is_empty() && !token.starts_with(b"-") && token.iter().all(|b|
        b.is_ascii_alphanumeric() || b"._+@:[]-".contains(b))
}

/// A single SSH destination argument. All parsing borrows the request buffer,
/// including the standard library's IPv6 parser, so the broker need not allocate.
pub fn valid_ssh_target(token: &[u8]) -> bool {
    fn name(bytes: &[u8]) -> bool {
        !bytes.is_empty() && !bytes.starts_with(b"-") &&
            bytes.iter().all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(b))
    }
    let host = match token.iter().position(|&b| b == b'@') {
        Some(i) if name(&token[..i]) => &token[i + 1..],
        Some(_) => return false,
        None => token,
    };
    if let [b'[', addr @ .., b']'] = host {
        std::str::from_utf8(addr).is_ok_and(|s| s.parse::<std::net::Ipv6Addr>().is_ok())
    } else {
        name(host)
    }
}

#[derive(Debug, PartialEq, Eq, SerJson, DeJson)]
pub struct Rules {
    pub app: String,
    pub paths: Vec<PathRule>,
    pub microphone: bool,
    pub camera: bool,
    pub screen_capture: bool,
    pub children: Vec<ChildProfile>,
    pub grants: Vec<u8>,
    /// The grants file's destination and any links whose replacement would redirect it.
    pub protected: Vec<Vec<u8>>,
}

#[derive(Debug, PartialEq, Eq, SerJson, DeJson)]
pub enum Mechanism {
    Seatbelt,
}

#[derive(Debug, PartialEq, Eq, SerJson, DeJson)]
pub enum State {
    Locked { mechanism: Mechanism, level: u32, runtime_roots: bool },
    NotAsked,
    TurnedOffAtLaunch,
    Unsupported(String),
    Refused(String),
    Incomplete(String),
}

pub fn decode<T: DeJson>(wire: &[u8]) -> Result<T, String> {
    let json = std::str::from_utf8(wire).map_err(|e| e.to_string())?;
    T::deserialize_json_strict(json).map_err(|e| e.to_string())
}

pub fn encode<T: SerJson>(value: &T) -> Vec<u8> {
    value.serialize_json().into_bytes()
}

/// Checked before the app opens its grants file or creates a temporary directory. An inherited
/// lock is checked first: a locked process that re-executes itself with `MAKEPAD_CONFINE=off`
/// is still locked, and its state must say so.
pub fn launch_state() -> Option<State> {
    #[cfg(target_os = "macos")]
    if macos::inherited() {
        return Some(macos::locked());
    }
    if std::env::var_os("MAKEPAD_CONFINE").as_deref() == Some("off".as_ref()) {
        return Some(State::TurnedOffAtLaunch);
    }
    None
}

#[cfg(target_os = "macos")]
fn apply(rules: Rules) -> State {
    macos::enter(rules)
}

#[cfg(not(target_os = "macos"))]
fn apply(_rules: Rules) -> State {
    let platform = match std::env::consts::OS {
        "linux" => "Linux",
        "windows" => "Windows",
        other => other,
    };
    State::Unsupported(format!("{platform}: the file lock is not built yet"))
}

#[relax_api]
fn confine_enter_native(wire: &[u8], answer: &mut [usize; 3]) {
    let state = launch_state().unwrap_or_else(|| decode(wire).map(apply).unwrap_or_else(State::Refused));
    *answer = relax_api::vec_to_words(encode(&state));
}

pub fn confine_enter(wire: &[u8]) -> Vec<u8> {
    let mut answer = [0; 3];
    confine_enter_native(wire, &mut answer);
    // The native op transfers ownership of this byte buffer to its caller.
    unsafe { relax_api::vec_from_words(answer) }
}

#[cfg(target_os = "macos")]
mod client {
    use super::{broker, wire, Rules};
    use std::{
        collections::VecDeque, env, ffi::CString, io::{self, Read, Write},
        net::Shutdown, os::{fd::{AsRawFd, FromRawFd, IntoRawFd}, unix::{ffi::OsStrExt, net::UnixStream}},
        sync::{Mutex, OnceLock},
    };

    static CLIENT: OnceLock<Client> = OnceLock::new();

    pub(super) struct Started { socket: UnixStream, pid: i32 }

    impl Started {
        pub(super) fn install(self) -> Result<i32, String> {
            let pid = self.pid;
            // UnixStream::pair creates close-on-exec descriptors. A child that
            // execs inherits the lock; only the original app owns the broker.
            let installed = Client::new(self.socket, pid).and_then(|client|
                CLIENT.set(client).map_err(|_| io::Error::other("a broker is already installed"))
            );
            if let Err(e) = installed {
                broker::reap(pid);
                return Err(e.to_string());
            }
            Ok(pid)
        }
        pub(super) fn discard(self) {
            drop(self.socket);
            broker::reap(self.pid);
        }
    }

    pub(super) fn start(rules: &Rules, program: &std::ffi::CStr) -> Result<Started, String> {
        let app = CString::new(rules.app.as_str()).map_err(|e| e.to_string())?;
        let grants = CString::new(rules.grants.as_slice()).map_err(|e| e.to_string())?;
        let protected = rules.protected.iter().map(|p| CString::new(p.as_slice()))
            .collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
        let environment: Vec<CString> = env::vars_os().map(|(key, value)| {
            let mut pair = key.as_bytes().to_vec();
            pair.push(b'=');
            pair.extend_from_slice(value.as_bytes());
            CString::new(pair).map_err(|e| e.to_string())
        }).collect::<Result<_, _>>()?;
        let mut envp: Vec<_> = environment.iter().map(|s| s.as_ptr()).collect();
        envp.push(std::ptr::null());
        let exe = env::current_exe().and_then(std::fs::canonicalize).map_err(|e| e.to_string())?;
        let exe = CString::new(exe.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        let args = env::args_os().map(|s| CString::new(s.as_bytes()))
            .collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
        let mut argv: Vec<_> = args.iter().map(|s| s.as_ptr()).collect();
        argv.push(std::ptr::null());
        let mut restart_env: Vec<_> = environment.iter().filter(|s| {
            !s.as_bytes().starts_with(b"MAKEPAD_CONFINED=") && !s.as_bytes().starts_with(b"MAKEPAD_CONFINE_REPORT=")
        }).map(|s| s.as_ptr()).collect();
        restart_env.push(std::ptr::null());
        let cwd = std::fs::File::open(".").map_err(|e| e.to_string())?;
        let restart = broker::Restart { exe: &exe, cwd: cwd.as_raw_fd(), argv: argv.as_ptr(), envp: restart_env.as_ptr() };
        let mut children = super::macos::children(rules);
        let (socket, child) = UnixStream::pair().map_err(|e| e.to_string())?;
        let child = child.into_raw_fd();
        let pid = unsafe { broker::fork() };
        if pid == 0 {
            unsafe { broker::close(socket.as_raw_fd()); }
            broker::run(child, broker::Dialog {
                grants: &grants, protected: &protected, app: app.as_bytes_with_nul(),
                program: program.as_ptr(), envp: envp.as_ptr(),
            }, restart, &mut children);
        }
        let error = io::Error::last_os_error();
        unsafe { broker::close(child); }
        if pid < 0 { return Err(format!("could not fork the file broker: {error}")); }
        Ok(Started { socket, pid })
    }

    struct Queue {
        requests: VecDeque<Vec<u8>>,
        dead: bool,
    }

    struct Client {
        pid: i32,
        socket: UnixStream,
        notify: UnixStream,
        notified: UnixStream,
        queue: Mutex<Queue>,
    }

    impl Client {
        fn new(socket: UnixStream, pid: i32) -> io::Result<Self> {
            let (notify, notified) = UnixStream::pair()?;
            notify.set_nonblocking(true)?;
            notified.set_nonblocking(true)?;
            Ok(Self { pid, socket, notify, notified, queue: Mutex::new(Queue { requests: VecDeque::new(), dead: false }) })
        }
        // One notification byte while the queue is nonempty. All socket writes
        // that could wait for the broker are performed by the reader worker.
        fn enqueue(&self, bytes: Vec<u8>) -> bool {
            let mut queue = self.queue.lock().unwrap();
            if queue.dead { return false; }
            if queue.requests.is_empty() && (&self.notify).write_all(&[1]).is_err() { return false; }
            queue.requests.push_back(bytes);
            true
        }

        fn next(&self) -> Option<Vec<u8>> {
            if !broker::request_ready(self.socket.as_raw_fd(), self.notified.as_raw_fd()) { return None; }
            let mut queue = self.queue.lock().unwrap();
            let request = queue.requests.pop_front()?;
            if queue.requests.is_empty() && (&self.notified).read_exact(&mut [0]).is_err() { return None; }
            Some(request)
        }

        fn receive(&self) -> Option<(Vec<u8>, Vec<i32>)> {
            use std::os::fd::OwnedFd;
            let request = self.next()?;
            let fd = self.socket.as_raw_fd();
            if !broker::send_frame(fd, &[], &request, -1) { return None; }
            let grants = matches!(request.first(), Some(&wire::GRANT_FOLDER | &wire::REVOKE_GRANT));
            let child = request.first() == Some(&wire::RUN_CHILD);
            let allows_files = matches!(request.first(), Some(&wire::PICK_FILES | &wire::PICK_FOLDER | &wire::PICK_SAVE | &wire::OPEN_DROPPED));
            let mut names = Vec::new();
            let mut files = Vec::new();
            let mut buffer = [0; wire::CAPACITY];
            loop {
                let frame = broker::receive(fd, &mut buffer, true)?;
                let file = (frame.right >= 0).then(|| unsafe { OwnedFd::from_raw_fd(frame.right) });
                if frame.invalid || frame.len < wire::HEADER || request.len() < wire::HEADER ||
                    buffer[1..wire::HEADER] != request[1..wire::HEADER] { return None; }
                let body = &buffer[wire::HEADER..frame.len];
                match (buffer[0], file) {
                    (wire::FILE, Some(file)) if child && wire::CHILD_PIPES.get(files.len()) == Some(&body) => {
                        files.push(file);
                    }
                    (wire::FILE, Some(file)) if allows_files && !body.is_empty() && !body.contains(&0) => {
                        names.extend_from_slice(body);
                        names.push(0);
                        files.push(file);
                    }
                    (wire::DONE, None) if body.is_empty() && (!child || files.len() == wire::CHILD_PIPES.len()) => {
                        let mut answer = buffer[..wire::HEADER].to_vec();
                        answer.extend(names);
                        return Some((answer, files.into_iter().map(OwnedFd::into_raw_fd).collect()));
                    }
                    (wire::CHANGED, None) if grants && body.is_empty() => return Some((buffer[..wire::HEADER].to_vec(), Vec::new())),
                    (wire::FAILED, None) if !body.is_empty() && !body.contains(&0) && std::str::from_utf8(body).is_ok() => return Some((buffer[..frame.len].to_vec(), Vec::new())),
                    _ => return None,
                }
            }
        }
    }

    pub(super) fn pid() -> i32 { CLIENT.get().map_or(-1, |client| client.pid) }

    pub(super) fn request(bytes: &[u8], fds: &[i32]) -> bool {
        fds.is_empty() && CLIENT.get().is_some_and(|c| c.enqueue(bytes.to_vec()))
    }

    pub(super) fn recv() -> Option<(Vec<u8>, Vec<i32>)> {
        let c = CLIENT.get()?;
        let answer = c.receive();
        if answer.is_none() {
            let discarded = {
                let mut queue = c.queue.lock().unwrap();
                if queue.dead { return None; }
                queue.dead = true;
                std::mem::take(&mut queue.requests)
            };
            drop(discarded);
            let _ = c.socket.shutdown(Shutdown::Both);
            broker::reap(c.pid);
        }
        answer
    }
}

#[relax_api]
pub fn confine_request(wire: &[u8], fds: &[i32]) -> bool {
    #[cfg(target_os = "macos")]
    { client::request(wire, fds) }
    #[cfg(not(target_os = "macos"))]
    { let _ = (wire, fds); false }
}

#[relax_api]
fn confine_recv_native(bytes: &mut [usize; 3], fds: &mut [usize; 3]) -> bool {
    #[cfg(target_os = "macos")]
    if let Some((answer, files)) = client::recv() {
        *bytes = relax_api::vec_to_words(answer);
        *fds = relax_api::vec_to_words(files);
        return true;
    }
    let _ = (bytes, fds);
    false
}

/// Waits on the dedicated reader, including when the app is idle. On success,
/// ownership of each returned descriptor passes to the caller.
pub fn confine_recv(out: &mut Vec<u8>, fds: &mut Vec<i32>) -> bool {
    let mut bytes = [0; 3];
    let mut files = [0; 3];
    if !confine_recv_native(&mut bytes, &mut files) { return false; }
    *out = unsafe { relax_api::vec_from_words(bytes) };
    *fds = unsafe { relax_api::vec_from_words(files) };
    true
}
