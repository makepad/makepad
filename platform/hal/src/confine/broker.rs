//! The child of the pre-lock fork. Keep its entire call tree allocation-free. Only
//! fixed storage and async-signal-safe calls are usable in the broker loop.
//! The separately forked program compiles its own Seatbelt profile just before exec.
use core::{ffi::{c_char, c_int, c_void}, mem, ptr};

use super::wire::*;
use std::{ffi::{CStr, CString, OsStr}, os::unix::ffi::OsStrExt, path::Path};

#[cfg(target_os = "macos")]
mod abi {
    pub type ControlLen = u32;
    pub type IovLen = i32;
    pub const SOCKET: i32 = 0xffff;
    pub const NO_SIGNAL: i32 = 0x80000;
    pub const CTRUNC: i32 = 0x20;
    pub const PATH_MAX: usize = 1024;
    pub const DIRECTORY: i32 = 0x100000;
    pub const CREATE_TRUNC: i32 = 0x200 | 0x400;
    pub const NOFOLLOW_ANY: i32 = 0x20000000;
    pub const CLOEXEC: i32 = 0x1000000;
    pub const NONBLOCK: i32 = 4;
    extern "C" { pub fn __error() -> *const i32; }
    pub fn errno() -> i32 { unsafe { *__error() } }
}

#[cfg(all(target_os = "linux", not(makepad_os)))]
mod abi {
    pub type ControlLen = usize;
    pub type IovLen = usize;
    pub const SOCKET: i32 = 1;
    pub const NO_SIGNAL: i32 = 0x4000;
    pub const CTRUNC: i32 = 8;
    pub const PATH_MAX: usize = 4096;
    extern "C" { pub fn __errno_location() -> *const i32; }
    pub fn errno() -> i32 { unsafe { *__errno_location() } }
}
use abi::*;
pub(super) use abi::{NOFOLLOW_ANY, PATH_MAX};

#[repr(C)]
struct Iovec { data: *mut u8, len: usize }
#[repr(C)]
struct Message {
    name: *mut c_void, name_len: u32, iov: *mut Iovec, iov_len: IovLen,
    control: *mut c_void, control_len: ControlLen, flags: c_int,
}
#[repr(C)]
struct Rights { len: ControlLen, level: c_int, kind: c_int, fd: c_int }

#[repr(C)]
struct PollFd { fd: c_int, events: i16, revents: i16 }
#[cfg(target_os = "macos")]
type PollCount = u32;
#[cfg(all(target_os = "linux", not(makepad_os)))]
type PollCount = core::ffi::c_ulong;

extern "C" {
    fn recvmsg(fd: c_int, msg: *mut Message, flags: c_int) -> isize;
    fn sendmsg(fd: c_int, msg: *const Message, flags: c_int) -> isize;
    fn send(fd: c_int, data: *const u8, size: usize, flags: c_int) -> isize;
    fn read(fd: c_int, data: *mut c_void, size: usize) -> isize;
    pub(super) fn close(fd: c_int) -> c_int;
    pub(super) fn fork() -> c_int;
    pub(super) fn waitpid(pid: c_int, status: *mut c_int, flags: c_int) -> c_int;
    fn fchdir(fd: c_int) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn pipe(fds: *mut c_int) -> c_int;
    fn dup2(from: c_int, to: c_int) -> c_int;
    fn execve(path: *const c_char, argv: *const *const c_char, envp: *const *const c_char) -> c_int;
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn openat(dir: c_int, path: *const c_char, flags: c_int, ...) -> c_int;
    fn mkdirat(dir: c_int, path: *const c_char, mode: u16) -> c_int;
    fn unlinkat(dir: c_int, path: *const c_char, flags: c_int) -> c_int;
    fn renameat(from: c_int, old: *const c_char, to: c_int, new: *const c_char) -> c_int;
    fn flock(fd: c_int, operation: c_int) -> c_int;
    fn write(fd: c_int, data: *const c_void, size: usize) -> isize;
    fn lseek(fd: c_int, offset: i64, whence: c_int) -> i64;
    fn ftruncate(fd: c_int, length: i64) -> c_int;
    fn poll(fds: *mut PollFd, count: PollCount, timeout: c_int) -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn _exit(status: c_int) -> !;
}

fn retry(mut call: impl FnMut() -> isize) -> isize {
    loop {
        let n = call();
        if n >= 0 || errno() != 4 { return n; }
    }
}

fn send_all(fd: i32, mut bytes: &[u8]) -> bool {
    while !bytes.is_empty() {
        let n = retry(|| unsafe { send(fd, bytes.as_ptr(), bytes.len(), NO_SIGNAL) });
        if n <= 0 { return false; }
        bytes = &bytes[n as usize..];
    }
    true
}

fn read_all(fd: i32, mut bytes: &mut [u8]) -> bool {
    while !bytes.is_empty() {
        let n = retry(|| unsafe { read(fd, bytes.as_mut_ptr().cast(), bytes.len()) });
        if n <= 0 { return false; }
        bytes = &mut bytes[n as usize..];
    }
    true
}

// Associate rights with the first length byte only. A partial stream write of
// the remaining bytes can then be retried without sending the descriptor twice.
pub(super) fn send_frame(fd: i32, header: &[u8], body: &[u8], right: i32) -> bool {
    let Ok(len) = u32::try_from(header.len().saturating_add(body.len())) else { return false };
    let length = len.to_le_bytes();
    if right < 0 {
        if !send_all(fd, &length) { return false; }
    } else {
        let mut iov = Iovec { data: length.as_ptr().cast_mut(), len: 1 };
        let mut rights = Rights { len: (mem::offset_of!(Rights, fd) + 4) as _, level: SOCKET, kind: 1, fd: right };
        let msg = Message { name: ptr::null_mut(), name_len: 0, iov: &mut iov, iov_len: 1,
            control: ptr::from_mut(&mut rights).cast(), control_len: mem::size_of::<Rights>() as _, flags: 0 };
        if retry(|| unsafe { sendmsg(fd, &msg, NO_SIGNAL) }) != 1 || !send_all(fd, &length[1..]) { return false; }
    }
    send_all(fd, header) && send_all(fd, body)
}

pub(super) struct Frame { pub len: usize, pub right: i32, pub invalid: bool }

pub(super) fn receive(fd: i32, bytes: &mut [u8; CAPACITY], accept_right: bool) -> Option<Frame> {
    let mut length = [0u8; 4];
    let mut iov = Iovec { data: length.as_mut_ptr(), len: 1 };
    let mut rights = Rights { len: 0, level: 0, kind: 0, fd: -1 };
    // The broker never receives rights. With no control buffer the kernel
    // discards any supplied handles; they never enter its descriptor table.
    let mut msg = Message { name: ptr::null_mut(), name_len: 0, iov: &mut iov, iov_len: 1,
        control: if accept_right { ptr::from_mut(&mut rights).cast() } else { ptr::null_mut() },
        control_len: if accept_right { mem::size_of::<Rights>() as _ } else { 0 }, flags: 0 };
    if retry(|| unsafe { recvmsg(fd, &mut msg, 0) }) != 1 { return None; }
    let right = if accept_right && rights.level == SOCKET && rights.kind == 1 &&
        rights.len as usize == mem::offset_of!(Rights, fd) + 4 { rights.fd } else { -1 };
    if right >= 0 && unsafe { fcntl(right, 2, 1) } < 0 {
        unsafe { close(right); }
        return None;
    }
    let mut invalid = msg.flags & CTRUNC != 0;
    let result = (|| {
        if !read_all(fd, &mut length[1..]) { return None; }
        let len = u32::from_le_bytes(length) as usize;
        let kept = len.min(bytes.len());
        if !read_all(fd, &mut bytes[..kept]) { return None; }
        let mut excess = len - kept;
        if excess > 0 {
            invalid = true;
            let mut drain = [0; 4096];
            while excess > 0 {
                let chunk = excess.min(drain.len());
                if !read_all(fd, &mut drain[..chunk]) { return None; }
                excess -= chunk;
            }
        }
        Some(Frame { len: kept, right, invalid })
    })();
    if result.is_none() && right >= 0 { unsafe { close(right); } }
    result
}

pub(super) fn reap(pid: i32) -> Option<i32> {
    let mut status = 0;
    (retry(|| unsafe { waitpid(pid, &mut status, 0) as isize }) == pid as isize).then_some(status)
}

// All pointers refer to C strings prepared before the fork, including envp's
// terminating null. The process owns its copy until _exit.
pub(super) struct Dialog<'a> {
    pub program: *const c_char,
    pub envp: *const *const c_char,
    pub app: &'a [u8],
    pub grants: &'a CStr,
    pub protected: &'a [CString],
}

#[derive(Clone, Copy)]
enum Error { Failed(&'static [u8]), Profile(usize), Closed }
use Error::{Closed, Failed};

fn terminate(pid: i32) {
    unsafe { kill(pid, 9); }
    reap(pid);
}

fn settings_pane(body: &[u8]) -> Result<&'static CStr, Error> {
    let &[code] = body else { return Err(Failed(b"Expected one permission code.")) };
    super::permission_settings_url(u32::from(code)).ok_or(Failed(b"Unknown permission settings pane."))
}

fn open_permission_settings(socket: i32, config: &Dialog<'_>, body: &[u8]) -> Result<u8, Error> {
    let pane = settings_pane(body)?;
    let open = c"/usr/bin/open".as_ptr();
    let argv = [open, pane.as_ptr(), ptr::null()];
    // The launcher is ours to reap. Its child belongs to launchd after the
    // launcher exits. The close-on-exec pipe reports spawn success without
    // making the broker wait for Launch Services or System Settings to finish.
    let [reader, writer] = pipe_pair()?;
    let pid = unsafe { fork() };
    if pid < 0 { return Err(Failed(b"Could not launch System Settings.")); }
    if pid == 0 {
        unsafe {
            close(socket);
            close(reader.0);
            match fork() {
                0 => { execve(open, argv.as_ptr(), config.envp); }
                -1 => {}
                _ => _exit(0),
            }
            let _ = write_bytes(writer.0, b"!");
            _exit(127);
        }
    }
    drop(writer);
    let mut error = 0u8;
    let n = retry(|| unsafe { read(reader.0, (&mut error as *mut u8).cast(), 1) });
    if reap(pid) == Some(0) && n == 0 { Ok(DONE) }
    else { Err(Failed(b"Could not launch the permission settings pane.")) }
}

#[cfg(test)]
#[test]
fn confine_permission_panes_accept_only_a_single_known_code() {
    for (code, pane) in [(0, "Microphone"), (1, "Camera"), (5, "ScreenCapture")] {
        assert_eq!(settings_pane(&[code]).ok().unwrap().to_bytes(),
            format!("x-apple.systempreferences:com.apple.preference.security?Privacy_{pane}").as_bytes());
    }
    for body in [&[][..], &[2], &[255], &[0, 0], b"https://example.org"] {
        assert!(settings_pane(body).is_err());
    }
}

fn dialog(socket: i32, config: &Dialog<'_>, script: &[u8], args: &[&[u8]], out: &mut [u8]) -> Result<usize, Error> {
    let mut argv = [ptr::null(); 7];
    argv[0] = config.program;
    argv[1] = c"-e".as_ptr();
    argv[2] = script.as_ptr().cast();
    for (slot, arg) in argv[3..].iter_mut().zip(args) { *slot = arg.as_ptr().cast(); }
    let mut ends = [-1; 2];
    if unsafe { pipe(ends.as_mut_ptr()) } < 0 { return Err(Failed(b"Could not open the dialog pipe.")); }
    let pid = unsafe { fork() };
    if pid == 0 {
        unsafe {
            close(ends[0]);
            if ends[1] != 1 {
                if dup2(ends[1], 1) < 0 { _exit(127); }
                close(ends[1]);
            }
            close(socket);
            execve(config.program, argv.as_ptr(), config.envp);
            _exit(127);
        }
    }
    unsafe { close(ends[1]); }
    if pid < 0 {
        unsafe { close(ends[0]); }
        return Err(Failed(b"Could not start the dialog."));
    }
    // Even while the picker is on screen, app exit closes it and reaps its pid.
    // No second request is sent until this one has completed.
    let mut watches = [PollFd { fd: socket, events: 0, revents: 0 }, PollFd { fd: ends[0], events: 1, revents: 0 }];
    let result = (|| {
        let mut used = 0;
        loop {
            if retry(|| unsafe { poll(watches.as_mut_ptr(), 2, -1) as isize }) < 0 || watches[0].revents != 0 {
                return Err(Closed);
            }
            let n = retry(|| unsafe { read(ends[0], out[used..].as_mut_ptr().cast(), out.len() - used) });
            if n < 0 { return Err(Failed(b"Could not read the dialog answer.")); }
            if n == 0 { return Ok(used); }
            used += n as usize;
            if used == out.len() { return Err(Failed(b"The dialog answer is too long.")); }
        }
    })();
    unsafe { close(ends[0]); }
    if result.is_err() { terminate(pid); return result; }
    if reap(pid) != Some(0) { return Err(Failed(b"The dialog program failed.")); }
    let len = result?;
    Ok(if out[..len].last() == Some(&b'\n') { len - 1 } else { len })
}

// One encoded line, including multiple selections. Escape the delimiter,
// percent, and line ends in each path before joining. An empty line is Cancel.
#[cfg(target_os = "macos")]
const PICK_SCRIPT: &[u8] = concat!(r#"on replace_text(t, a, b)
    set AppleScript's text item delimiters to a
    set pieces to text items of t
    set AppleScript's text item delimiters to b
    set t to pieces as text
    set AppleScript's text item delimiters to ""
    return t
end replace_text
on run argv
    set k to item 1 of argv
    set promptText to item 2 of argv
    try
        if k is "folder" then
            set choices to {choose folder with prompt promptText}
        else if k is "save" then
            set choices to {choose file name with prompt promptText default name (item 3 of argv)}
        else if k is "multiple" then
            set choices to choose file with prompt promptText with multiple selections allowed
        else
            set choices to {choose file with prompt promptText}
        end if
    on error number -128
        return ""
    end try
    set output to ""
    repeat with f in choices
        set p to POSIX path of (contents of f)
        set p to my replace_text(p, "%", "%25")
        set p to my replace_text(p, "|", "%7C")
        set p to my replace_text(p, linefeed, "%0A")
        set p to my replace_text(p, return, "%0D")
        if output is not "" then set output to output & "|"
        set output to output & p
    end repeat
    return output
end run
"#, "\0").as_bytes();

// A field includes its terminator, ready for execve. Reject missing
// terminators and extra fields instead of ever shortening an argv item.
fn field<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let end = input.iter().position(|b| *b == 0)? + 1;
    let (word, rest) = input.split_at(end);
    *input = rest;
    Some(word)
}

#[cfg(target_os = "macos")]
fn decoded_path(encoded: &[u8], path: &mut [u8; PATH_MAX]) -> Result<usize, Error> {
    let mut src = encoded;
    let mut len = 0;
    while let Some((&b, rest)) = src.split_first() {
        if len + 1 >= path.len() { return Err(Failed(b"The selected path is too long.")); }
        if b == b'%' {
            let (value, suffix) = match rest {
                [b'2', b'5', tail @ ..] => (b'%', tail),
                [b'7', b'C', tail @ ..] => (b'|', tail),
                [b'0', b'A', tail @ ..] => (b'\n', tail),
                [b'0', b'D', tail @ ..] => (b'\r', tail),
                _ => return Err(Failed(b"The dialog returned an invalid path.")),
            };
            path[len] = value;
            src = suffix;
        } else {
            path[len] = b;
            src = rest;
        }
        len += 1;
    }
    path[len] = 0;
    Ok(len)
}

#[cfg(target_os = "macos")]
fn open_selected(socket: i32, header: [u8; HEADER], path: &[u8], flags: i32) -> Result<(), Error> {
    if path.first() != Some(&b'/') || path.last() != Some(&0) || path[..path.len()-1].contains(&0) {
        return Err(Failed(b"The dialog needs an absolute path."));
    }
    let fd = unsafe { open(path.as_ptr().cast(), flags | CLOEXEC | NONBLOCK, 0o600 as c_int) };
    if fd < 0 { return Err(Failed(b"The chosen item could not be opened.")); }
    send_selected(socket, header, path, Fd(fd))
}

fn send_selected(socket: i32, mut header: [u8; HEADER], path: &[u8], fd: Fd) -> Result<(), Error> {
    let mut name = &path[..path.len()-1];
    while name.len() > 1 && name.last() == Some(&b'/') { name = &name[..name.len()-1]; }
    if let Some(i) = name.iter().rposition(|b| *b == b'/') {
        if i + 1 < name.len() { name = &name[i+1..]; }
    }
    header[0] = FILE;
    let ok = send_frame(socket, &header, name, fd.0);
    if ok { Ok(()) } else { Err(Closed) }
}

#[cfg(target_os = "macos")]
const DROP_SCRIPT: &[u8] = concat!(r#"on run argv
    try
        set response to display dialog (item 1 of argv) buttons {"No", "Yes"} default button "No" cancel button "No"
        if button returned of response is "Yes" then return "yes"
    on error number -128
        return "no"
    end try
    return "no"
end run
"#, "\0").as_bytes();

struct Question {
    bytes: [u8; CAPACITY],
    len: usize,
}

impl Question {
    fn new(config: &Dialog<'_>, words: &[u8]) -> Result<Self, Error> {
        let mut q = Self { bytes: [0; CAPACITY], len: 0 };
        q.append(&config.app[..config.app.len()-1])?;
        q.append(words)?;
        Ok(q)
    }

    fn append(&mut self, part: &[u8]) -> Result<(), Error> {
        let end = self.len + part.len();
        if end >= self.bytes.len() { return Err(Failed(b"The dialog question is too long.")); }
        self.bytes[self.len..end].copy_from_slice(part);
        self.len = end;
        Ok(())
    }

    fn path(&mut self, path: &[u8]) -> Result<(), Error> {
        let text = core::str::from_utf8(path).map_err(|_| Failed(b"The path cannot be displayed as text."))?;
        for ch in text.chars() {
            let mut utf8 = [0; 4];
            if ch.is_control() || matches!(ch, ',' | '\\' | '\u{061c}' | '\u{200b}'..='\u{200f}' |
                '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}') {
                for c in ch.escape_unicode() { self.append(c.encode_utf8(&mut utf8).as_bytes())?; }
            } else {
                self.append(ch.encode_utf8(&mut utf8).as_bytes())?;
            }
        }
        Ok(())
    }

    fn text(&self) -> &[u8] { &self.bytes[..=self.len] }

    fn confirmed(&self, socket: i32, config: &Dialog<'_>) -> Result<bool, Error> {
        let mut output = [0; 16];
        let size = dialog(socket, config, DROP_SCRIPT, &[self.text()], &mut output)?;
        match &output[..size] {
            b"no" => Ok(false),
            b"yes" => Ok(true),
            _ => Err(Failed(b"The dialog did not return Yes or No.")),
        }
    }
}

fn valid_path(path: &[u8]) -> bool {
    path.first() == Some(&b'/') && path.len() < PATH_MAX && !path.contains(&0) &&
        !path.split(|b| *b == b'/').any(|part| part == b"." || part == b"..")
}

fn dropped(socket: i32, config: &Dialog<'_>, header: [u8; HEADER], paths: &[u8]) -> Result<(), Error> {
    if paths.is_empty() { return Ok(()); }
    let mut question = Question::new(config, b" wants to read: ")?;
    let mut remaining = paths;
    while !remaining.is_empty() {
        let item = field(&mut remaining).ok_or(Failed(b"A dropped path has no terminator."))?;
        let path = &item[..item.len()-1];
        if !valid_path(path) { return Err(Failed(b"A drop needs absolute paths without dot components.")); }
        question.path(path)?;
        if !remaining.is_empty() { question.append(b", ")?; }
    }
    if !question.confirmed(socket, config)? { return Ok(()); }
    let mut remaining = paths;
    while let Some(path) = field(&mut remaining) {
        // A link in an app-writable parent must not redirect the approved
        // spelling between the question and open. XNU checks the whole walk.
        open_selected(socket, header, path, NOFOLLOW_ANY)?;
    }
    Ok(())
}

struct Fd(i32);

// grants_dir returns an Option<Fd>, which JIT code reaches.
relax_api::option_layouts! { Fd }

impl Drop for Fd {
    fn drop(&mut self) { unsafe { close(self.0); } }
}

fn os_path(bytes: &[u8]) -> &Path { Path::new(OsStr::from_bytes(bytes)) }

fn c_path<'a>(bytes: &[u8], buffer: &'a mut [u8; PATH_MAX]) -> Result<&'a CStr, Error> {
    if bytes.len() >= buffer.len() { return Err(Failed(b"The path is too long.")); }
    buffer[..bytes.len()].copy_from_slice(bytes);
    buffer[bytes.len()] = 0;
    CStr::from_bytes_with_nul(&buffer[..=bytes.len()]).map_err(|_| Failed(b"The path contains NUL."))
}

fn parent_and_name(path: &CStr) -> Result<(&[u8], &CStr), Error> {
    let bytes = path.to_bytes();
    if !valid_path(bytes) { return Err(Failed(b"The path must be absolute and contain no dot components.")); }
    let slash = bytes.iter().rposition(|b| *b == b'/').unwrap();
    let name = CStr::from_bytes_with_nul(&path.to_bytes_with_nul()[slash+1..]).unwrap();
    if name.is_empty() { return Err(Failed(b"The file needs a name.")); }
    Ok((&bytes[..slash.max(1)], name))
}

fn directory(path: &CStr) -> Result<Fd, Error> {
    let fd = unsafe { open(path.as_ptr(), DIRECTORY | NOFOLLOW_ANY | CLOEXEC) };
    if fd < 0 { Err(Failed(b"The selected folder could not be opened without following links.")) } else { Ok(Fd(fd)) }
}

pub(super) fn fd_path(fd: i32, buffer: &mut [u8; PATH_MAX]) -> Option<&[u8]> {
    const F_GETPATH: i32 = 50;
    if unsafe { fcntl(fd, F_GETPATH, buffer.as_mut_ptr()) } < 0 { return None; }
    CStr::from_bytes_until_nul(buffer).ok().map(CStr::to_bytes)
}

fn save(socket: i32, config: &Dialog<'_>, header: [u8; HEADER], selected: &[u8]) -> Result<(), Error> {
    let path = CStr::from_bytes_with_nul(selected).map_err(|_| Failed(b"The selected path contains NUL."))?;
    let (parent, name) = parent_and_name(path)?;
    let mut buffer = [0; PATH_MAX];
    let dir = directory(c_path(parent, &mut buffer)?)?;
    let canonical = os_path(fd_path(dir.0, &mut buffer).ok_or(Failed(b"The save folder could not be resolved."))?);
    // Compare the directory the kernel opened, then use the same fd for creation.
    // This also handles alternate spellings of an existing directory on APFS.
    let protected_dir = os_path(config.grants.to_bytes()).parent();
    if protected_dir.is_some_and(|root| canonical.starts_with(root)) || config.protected.iter().any(|entry| {
        let protected = os_path(entry.to_bytes());
        protected.parent() == Some(canonical) && protected.file_name() == Some(OsStr::from_bytes(name.to_bytes()))
    }) {
        return Err(Failed(b"That location is reserved for file grants and cannot be chosen here."));
    }
    let fd = unsafe { openat(dir.0, name.as_ptr(), 1 | CREATE_TRUNC | NOFOLLOW_ANY | CLOEXEC | NONBLOCK, 0o600 as c_int) };
    if fd < 0 { return Err(Failed(b"The chosen item could not be opened.")); }
    send_selected(socket, header, selected, Fd(fd))
}

// Cooperating brokers lock the directory, whose inode survives replacement of the
// grants file. Duplicate checks, appends and replacements are serialized together.
fn grants_dir(path: &[u8], create: bool) -> Result<Option<Fd>, Error> {
    let mut buffer = [0; PATH_MAX];
    let path = c_path(path, &mut buffer)?;
    let dir = match directory(path) {
        Ok(dir) => dir,
        Err(_) if errno() == 2 && !create => return Ok(None),
        Err(_) if errno() == 2 => {
            let (parent, name) = parent_and_name(path)?;
            let mut storage = [0; PATH_MAX];
            let parent = directory(c_path(parent, &mut storage)?)?;
            if unsafe { mkdirat(parent.0, name.as_ptr(), 0o700) } < 0 && errno() != 17 {
                return Err(Failed(b"The grants folder could not be created."));
            }
            directory(path)?
        }
        Err(error) => return Err(error),
    };
    if retry(|| unsafe { flock(dir.0, 2) as isize }) < 0 { return Err(Failed(b"The grants folder could not be locked.")); }
    Ok(Some(dir))
}

fn write_bytes(fd: i32, mut bytes: &[u8]) -> Result<(), Error> {
    while !bytes.is_empty() {
        let n = retry(|| unsafe { write(fd, bytes.as_ptr().cast(), bytes.len()) });
        if n <= 0 { return Err(Failed(b"The grants file could not be written.")); }
        bytes = &bytes[n as usize..];
    }
    Ok(())
}

fn matches_row(line: &[u8], access: Option<u8>, path: &[u8]) -> bool {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    matches!(line, [kind @ (b'r' | b'w'), b':', value @ ..] if access.is_none_or(|a| a == *kind) && value == path)
}

// Compare complete rows only. Once a row cannot fit, stream it verbatim until
// its newline. Keep the final newline state for appending to old files.
fn scan_rows(input: &Fd, output: Option<&Fd>, access: Option<u8>, path: &[u8]) -> Result<(bool, bool), Error> {
    let mut block = [0; 4096];
    let mut line = [0; PATH_MAX + 4];
    let mut used = 0;
    let mut long = false;
    let mut found = false;
    let mut needs_newline = false;
    loop {
        let n = retry(|| unsafe { read(input.0, block.as_mut_ptr().cast(), block.len()) });
        if n < 0 { return Err(Failed(b"The grants file could not be read.")); }
        if n == 0 { break; }
        for part in block[..n as usize].split_inclusive(|b| *b == b'\n') {
            needs_newline = part.last() != Some(&b'\n');
            if !long && part.len() > line.len() - used {
                if let Some(out) = output { write_bytes(out.0, &line[..used])?; }
                used = 0;
                long = true;
            }
            if long {
                if let Some(out) = output { write_bytes(out.0, part)?; }
                long = needs_newline;
            } else {
                line[used..used + part.len()].copy_from_slice(part);
                used += part.len();
                if !needs_newline {
                    if matches_row(&line[..used], access, path) { found = true; }
                    else if let Some(out) = output { write_bytes(out.0, &line[..used])?; }
                    used = 0;
                }
            }
        }
    }
    if used != 0 {
        if matches_row(&line[..used], access, path) { found = true; }
        else if let Some(out) = output { write_bytes(out.0, &line[..used])?; }
    }
    Ok((found, needs_newline))
}

fn update_grants(file: &CStr, path: &[u8], access: Option<u8>) -> Result<u8, Error> {
    const CREATE: i32 = 0x200;
    const APPEND: i32 = 8;
    const EXCLUSIVE: i32 = 0x800;
    let (parent, name) = parent_and_name(file)?;
    let Some(dir) = grants_dir(parent, access.is_some())? else { return Ok(DONE) };
    let flags = NOFOLLOW_ANY | CLOEXEC;
    let fd = unsafe { openat(dir.0, name.as_ptr(), flags) };
    let input = if fd >= 0 { Some(Fd(fd)) } else if errno() == 2 { None }
        else { return Err(Failed(b"The grants file could not be opened.")); };
    if let Some(access) = access {
        let (found, needs_newline) = match input {
            Some(input) => scan_rows(&input, None, Some(access), path)?,
            None => (false, false),
        };
        if found { return Ok(DONE); }
        let fd = unsafe { openat(dir.0, name.as_ptr(), 1 | flags | APPEND | CREATE, 0o600 as c_int) };
        if fd < 0 { return Err(Failed(b"The grants file could not be opened for writing.")); }
        let mut row = [0; PATH_MAX + 4];
        let start = usize::from(needs_newline);
        row[0] = b'\n';
        row[start..start+2].copy_from_slice(&[access, b':']);
        let end = start + 2 + path.len();
        row[start+2..end].copy_from_slice(path);
        row[end] = b'\n';
        let output = Fd(fd);
        let old_end = unsafe { lseek(output.0, 0, 2) };
        if old_end < 0 { return Err(Failed(b"The end of the grants file could not be found.")); }
        if let Err(error) = write_bytes(output.0, &row[..=end]) {
            if retry(|| unsafe { ftruncate(output.0, old_end) as isize }) < 0 {
                return Err(Failed(b"The incomplete grants row could not be removed."));
            }
            return Err(error);
        }
        return Ok(CHANGED);
    }
    let Some(input) = input else { return Ok(DONE) };
    let mut storage = [0; PATH_MAX];
    let len = name.to_bytes().len();
    if len + 4 >= PATH_MAX { return Err(Failed(b"The grants file name is too long.")); }
    storage[..len].copy_from_slice(name.to_bytes());
    storage[len..len+4].copy_from_slice(b".new");
    let new = CStr::from_bytes_with_nul(&storage[..=len+4]).unwrap();
    if unsafe { unlinkat(dir.0, new.as_ptr(), 0) } < 0 && errno() != 2 {
        return Err(Failed(b"The old temporary grants file could not be removed."));
    }
    let fd = unsafe { openat(dir.0, new.as_ptr(), 1 | flags | CREATE | EXCLUSIVE, 0o600 as c_int) };
    if fd < 0 { return Err(Failed(b"The temporary grants file could not be created.")); }
    let result = scan_rows(&input, Some(&Fd(fd)), None, path);
    if let Ok((true, _)) = result {
        if unsafe { renameat(dir.0, new.as_ptr(), dir.0, name.as_ptr()) } == 0 { return Ok(CHANGED); }
    }
    if unsafe { unlinkat(dir.0, new.as_ptr(), 0) } < 0 { return Err(Failed(b"The temporary grants file could not be removed.")); }
    if result?.0 { Err(Failed(b"The grants file could not be replaced.")) } else { Ok(DONE) }
}

fn grant_path(path: &[u8]) -> Result<(), Error> {
    if !valid_path(path) || path.contains(&b'\n') || path.contains(&b'\r') || core::str::from_utf8(path).is_err() {
        return Err(Failed(b"A grant needs an absolute text path without dot components, line breaks or NUL."));
    }
    Ok(())
}

fn grants(socket: i32, config: &Dialog<'_>, op: u8, mut body: &[u8]) -> Result<u8, Error> {
    if config.grants.is_empty() { return Err(Failed(b"This app has no grants file.")); }
    let bad = Failed(b"The broker request is malformed.");
    if op == REVOKE_GRANT {
        let item = field(&mut body).ok_or(bad)?;
        if !body.is_empty() { return Err(bad); }
        let path = &item[..item.len()-1];
        grant_path(path)?;
        let mut question = Question::new(config, b" wants to stop using ")?;
        question.path(path)?;
        if !question.confirmed(socket, config)? { return Ok(DONE); }
        return update_grants(config.grants, path, None);
    }
    let words: &[u8] = match body {
        b"r" => b" may read the folder you choose",
        b"w" => b" may read and edit the folder you choose",
        _ => return Err(bad),
    };
    let prompt = Question::new(config, words)?;
    let mut output = [0; CAPACITY];
    let len = dialog(socket, config, PICK_SCRIPT, &[b"folder\0", prompt.text(), b"\0"], &mut output)?;
    if len == 0 { return Ok(DONE); }
    if output[..len].contains(&b'|') { return Err(Failed(b"Choose exactly one folder to grant.")); }
    let mut buffer = [0; PATH_MAX];
    let len = decoded_path(&output[..len], &mut buffer)?;
    grant_path(&buffer[..len])?;
    let dir = directory(CStr::from_bytes_with_nul(&buffer[..=len]).unwrap())?;
    let selected = fd_path(dir.0, &mut buffer).ok_or(Failed(b"The selected folder could not be resolved."))?;
    grant_path(selected)?;
    if body == b"w" && config.protected.iter().any(|entry| os_path(entry.to_bytes()).starts_with(os_path(selected))) {
        return Err(Failed(b"Allowing edits here would also allow writing the grants file."));
    }
    update_grants(config.grants, selected, Some(body[0]))
}

#[cfg(target_os = "macos")]
fn handle(socket: i32, config: &Dialog<'_>, header: [u8; HEADER], mut body: &[u8]) -> Result<(), Error> {
    if header[0] == OPEN_DROPPED { return dropped(socket, config, header, body); }
    let bad = Failed(b"The broker request is malformed.");
    let kind: &[u8] = match header[0] {
        PICK_FILES => match body.split_first() {
            Some((&flag, rest)) if flag <= 1 => { body = rest; if flag == 1 { b"multiple\0" } else { b"file\0" } }
            _ => return Err(bad),
        },
        PICK_FOLDER => b"folder\0",
        PICK_SAVE => b"save\0",
        _ => return Err(Failed(b"The broker does not support this request.")),
    };
    let title = field(&mut body).ok_or(bad)?;
    let title = if title.len() == 1 { config.app } else { title };
    let name = if header[0] == PICK_SAVE { field(&mut body).ok_or(bad)? } else { b"\0" };
    if !body.is_empty() { return Err(bad); }
    let mut output = [0; CAPACITY];
    let size = dialog(socket, config, PICK_SCRIPT, &[kind, title, name], &mut output)?;
    if size == 0 { return Ok(()); }
    if kind != b"multiple\0" && output[..size].contains(&b'|') {
        return Err(Failed(b"The dialog returned more than one item."));
    }
    let flags = match header[0] { PICK_FOLDER => DIRECTORY, _ => 0 };
    let mut path = [0; PATH_MAX];
    for encoded in output[..size].split(|b| *b == b'|') {
        let len = decoded_path(encoded, &mut path)?;
        if header[0] == PICK_SAVE {
            save(socket, config, header, &path[..=len])?;
        } else {
            open_selected(socket, header, &path[..=len], flags | NOFOLLOW_ANY)?;
        }
    }
    Ok(())
}

// All five pairs are owned on every early return. Keep pipe fds above stdio
// even when the launcher started the app with a standard descriptor closed.
fn pipe_pair() -> Result<[Fd; 2], Error> {
    let mut pair = [-1; 2];
    if unsafe { pipe(pair.as_mut_ptr()) } < 0 { return Err(Failed(b"Could not open the child pipes.")); }
    let mut pair = pair.map(Fd);
    for end in &mut pair {
        if end.0 < 3 {
            let fd = unsafe { fcntl(end.0, 67 /* F_DUPFD_CLOEXEC */, 3) };
            if fd < 0 { return Err(Failed(b"Could not move a child pipe.")); }
            *end = Fd(fd);
        } else if unsafe { fcntl(end.0, 2 /* F_SETFD */, 1) } < 0 {
            return Err(Failed(b"Could not protect a child pipe."));
        }
    }
    Ok(pair)
}

#[repr(C, packed(4))]
struct Kevent { ident: usize, filter: i16, flags: u16, fflags: u32, data: isize, user: *mut c_void }

extern "C" {
    fn kqueue() -> i32;
    fn kevent(kq: i32, changes: *const Kevent, nchanges: i32, events: *mut Kevent, count: i32, timeout: *const c_void) -> i32;
    fn setpgid(pid: i32, group: i32) -> i32;
    fn __getdirentries64(fd: i32, buf: *mut u8, size: usize, base: *mut i64) -> isize;
}

// Walk Darwin's fd directory with the same 64-bit directory entries as
// readdir, without a libc DIR allocation. This includes launcher-owned fds
// above a subsequently lowered descriptor limit. No threads race this walk.
fn protect_inherited_fds() -> bool {
    let dir = Fd(unsafe { open(c"/dev/fd".as_ptr(), DIRECTORY | CLOEXEC) });
    if dir.0 < 0 { return false; }
    let mut buffer = [0u8; 4096];
    let mut base = 0;
    loop {
        let n = retry(|| unsafe { __getdirentries64(dir.0, buffer.as_mut_ptr(), buffer.len(), &mut base) });
        if n < 0 { return false; }
        if n == 0 { return true; }
        let mut entries = &buffer[..n as usize];
        while !entries.is_empty() {
            // struct dirent: ino64, seekoff64, reclen16, namlen16, type8, name.
            if entries.len() < 21 { return false; }
            let size = u16::from_ne_bytes([entries[16], entries[17]]) as usize;
            let len = u16::from_ne_bytes([entries[18], entries[19]]) as usize;
            if size > entries.len() || size < 21 + len { return false; }
            let name = &entries[21..21 + len];
            if name != b"." && name != b".." {
                let Some(fd) = core::str::from_utf8(name).ok().and_then(|s| s.parse::<i32>().ok()) else { return false };
                if fd >= 3 && unsafe { fcntl(fd, 2, 1) } < 0 { return false; }
            }
            entries = &entries[size..];
        }
    }
}

fn child_exec(child: &super::macos::Child, envp: *const *const c_char, cwd: &CStr,
    io: &[Fd; 3], failure: i32) -> ! {
    let fail = |message: &[u8]| -> ! {
        let _ = write_bytes(failure, message);
        unsafe { _exit(127) }
    };
    if unsafe { setpgid(0, 0) } < 0 { fail(b"failed Could not enter the child process group.\n"); }
    for (i, end) in io.iter().enumerate() {
        if unsafe { dup2(end.0, i as i32) } < 0 { fail(b"failed Could not connect child stdio.\n"); }
    }
    if !cwd.is_empty() {
        // Pin the checked directory, rejecting links on the whole walk.
        let Ok(dir) = directory(cwd) else { fail(b"failed Could not open the child working directory.\n") };
        if unsafe { fchdir(dir.0) } < 0 { fail(b"failed Could not enter the child working directory.\n"); }
    }
    if !protect_inherited_fds() { fail(b"failed Could not protect inherited descriptors.\n"); }
    // The sole allocating operation after the broker fork is the profile
    // compile in C, a fork of the single-threaded broker about to execve.
    // It never runs in the broker's request loop.
    if super::macos::compile(&child.text, &child.params).is_err() {
        fail(b"failed Seatbelt refused the child profile.\n");
    }
    unsafe { execve(child.exe.as_ptr(), child.argv.as_ptr(), envp); }
    fail(b"failed Could not execute the child program.\n")
}

enum ChildEvent { Exited, Abandoned, Failed }

fn child_event(pid: i32, life: i32) -> ChildEvent {
    const NOTE_EXIT: u32 = 0x80000000;
    const EV_EOF: u16 = 0x8000;
    let kq = Fd(unsafe { kqueue() });
    if kq.0 < 0 { return ChildEvent::Failed; }
    let mut proc = Kevent { ident: pid as usize, filter: -5, flags: 1, fflags: NOTE_EXIT, data: 0, user: ptr::null_mut() };
    let life = Kevent { ident: life as usize, filter: -1, flags: 1 | 0x20 /* EV_CLEAR */, fflags: 0, data: 0, user: ptr::null_mut() };
    let add = |ev: &Kevent| retry(|| unsafe { kevent(kq.0, ev, 1, ptr::null_mut(), 0, ptr::null()) as isize });
    if add(&proc) < 0 {
        return if errno() == 3 /* ESRCH */ { ChildEvent::Exited } else { ChildEvent::Failed };
    }
    if add(&life) < 0 { return ChildEvent::Failed; }
    loop {
        if retry(|| unsafe { kevent(kq.0, ptr::null(), 0, &mut proc, 1, ptr::null()) as isize }) != 1 {
            return ChildEvent::Failed;
        }
        if proc.filter == -5 && proc.fflags & NOTE_EXIT != 0 { return ChildEvent::Exited; }
        if proc.filter == -1 && proc.flags & EV_EOF != 0 { return ChildEvent::Abandoned; }
    }
}

fn supervise(child: &super::macos::Child, envp: *const *const c_char, cwd: &CStr, ends: [Fd; 5]) -> ! {
    let [stdin, stdout, stderr, status, life] = ends;
    let io = [stdin, stdout, stderr];
    let finish = |line: &[u8]| -> ! {
        let _ = write_bytes(status.0, line);
        unsafe { _exit(0) }
    };
    // Private, close-on-exec diagnostic pipe distinguishes setup failure from
    // a program that really exits 127. Only the supervisor writes app status.
    let Ok([failure, report]) = pipe_pair() else { finish(b"failed Could not open the child setup pipe.\n") };
    let pid = unsafe { fork() };
    if pid < 0 { finish(b"failed Could not fork the child.\n"); }
    if pid == 0 { child_exec(child, envp, cwd, &io, report.0); }
    drop(io);
    drop(report);
    // Establish the group from either side of the fork. An immediate
    // lifeline EOF can arrive before C gets its first turn. EACCES means C
    // already exec'd (after its own setpgid); ESRCH means it already exited.
    let grouped = unsafe { setpgid(pid, pid) };
    let event = if grouped == 0 || matches!(errno(), 13 | 3) { child_event(pid, life.0) } else { ChildEvent::Failed };
    // The unreaped child reserves its pid during both signals.
    unsafe { kill(pid, 9); kill(-pid, 9); }
    let result = reap(pid);
    match event {
        ChildEvent::Abandoned => unsafe { _exit(0) },
        ChildEvent::Failed => finish(b"failed Could not monitor the child.\n"),
        ChildEvent::Exited => {}
    }
    let mut line = [0; 128]; // every child_exec failure is one short, atomic pipe write
    let n = retry(|| unsafe { read(failure.0, line.as_mut_ptr().cast(), line.len()) });
    if n > 0 { finish(&line[..n as usize]); }
    let Some(status) = result else { finish(b"failed Could not reap the child.\n") };
    if n < 0 { finish(b"failed Could not read the child setup result.\n"); }
    use std::io::Write;
    let mut buffer = &mut line[..];
    let signal = status & 0x7f;
    let _ = if signal == 0 { writeln!(buffer, "exit {}", (status >> 8) & 0xff) } else { writeln!(buffer, "signal {signal}") };
    let len = 128 - buffer.len();
    finish(&line[..len])
}

fn run_child(socket: i32, config: &Dialog<'_>, children: &mut [super::macos::Registered<'_>],
    mut header: [u8; HEADER], mut body: &[u8]) -> Result<u8, Error> {
    let malformed = Failed(b"The child request is malformed.");
    let name = field(&mut body).ok_or(malformed)?;
    let cwd = CStr::from_bytes_with_nul(field(&mut body).ok_or(malformed)?).map_err(|_| malformed)?;
    let (index, registration) = children.iter_mut().enumerate().find(|(_, r)| r.spec.name.as_bytes() == &name[..name.len()-1])
        .ok_or(Failed(b"The requested child profile is unknown."))?;
    let child = registration.setup.as_mut().map_err(|_| Error::Profile(index))?;
    if !cwd.is_empty() {
        let bytes = cwd.to_bytes();
        if !valid_path(bytes) || !registration.spec.rules.iter().any(|r| os_path(bytes).starts_with(os_path(&r.path))) {
            return Err(Failed(b"The requested working directory is outside the child profile."));
        }
    }
    let mut question = Question { bytes: [0; CAPACITY], len: 0 };
    if let Some(prompt) = &registration.spec.confirm { question.path(prompt.as_bytes())?; }
    for ((word, kind), slot) in child.words.iter().zip(&registration.spec.argv).zip(&mut child.argv[1..]) {
        *slot = if let Some(fixed) = word { fixed.as_ptr() } else {
            let token = field(&mut body).ok_or(Failed(b"The child request is missing a token."))?;
            let text = &token[..token.len()-1];
            let valid = match kind {
                super::Arg::SshTarget => super::valid_ssh_target(text),
                super::Arg::Token => super::valid_child_token(text),
                super::Arg::Fixed(_) => false,
            };
            if !valid { return Err(Failed(b"The child request contains an invalid token.")); }
            if registration.spec.confirm.is_some() { question.append(b" ")?; question.path(text)?; }
            token.as_ptr().cast()
        };
    }
    if !body.is_empty() { return Err(Failed(b"The child request has extra tokens.")); }
    if registration.spec.confirm.is_some() && !question.confirmed(socket, config)? {
        return Err(Failed(b"The person declined to run the program."));
    }
    let [input, stdin] = pipe_pair()?;
    let [stdout, output] = pipe_pair()?;
    let [stderr, error] = pipe_pair()?;
    let [status, result] = pipe_pair()?;
    let [line, lifeline] = pipe_pair()?;
    let app = [stdin, stdout, stderr, status, lifeline];
    let ends = [input, output, error, result, line];
    let first = unsafe { fork() };
    if first < 0 { return Err(Failed(b"Could not fork the child supervisor.")); }
    if first == 0 {
        let second = unsafe { fork() };
        if second == 0 {
            unsafe { close(socket); }
            drop(app);
            supervise(child, config.envp, cwd, ends)
        }
        unsafe { _exit(if second < 0 { 1 } else { 0 }) }
    }
    drop(ends);
    if reap(first) != Some(0) { return Err(Failed(b"Could not start the child supervisor.")); }
    header[0] = FILE;
    for (end, label) in app.into_iter().zip(CHILD_PIPES) {
        if !send_frame(socket, &header, label, end.0) { return Err(Closed); }
    }
    Ok(DONE)
}

pub(super) struct Restart<'a> {
    pub exe: &'a CStr,
    pub cwd: i32,
    pub argv: *const *const c_char,
    pub envp: *const *const c_char,
}

pub(super) fn run(socket: i32, config: Dialog<'_>, restart: Restart<'_>, children: &mut [super::macos::Registered<'_>]) -> ! {
    let mut restart_requested = false;
    let mut buffer = [0; CAPACITY];
    while let Some(frame) = receive(socket, &mut buffer, false) {
        let mut header = [0; HEADER];
        let result = if frame.len < HEADER {
            Err(Failed(b"The broker request has no complete header."))
        } else {
            header.copy_from_slice(&buffer[..HEADER]);
            if frame.invalid {
                Err(Failed(b"The broker request exceeds its buffer or supplied unexpected descriptors."))
            } else {
                #[cfg(target_os = "macos")]
                {
                    let body = &buffer[HEADER..frame.len];
                    match header[0] {
                        OPEN_PERMISSION_SETTINGS => open_permission_settings(socket, &config, body),
                        RUN_CHILD => run_child(socket, &config, children, header, body),
                        RESTART_UNLOCKED if body.is_empty() => Ok(DONE),
                        RESTART_UNLOCKED => Err(Failed(b"The restart request must have an empty body.")),
                        GRANT_FOLDER | REVOKE_GRANT => grants(socket, &config, header[0], body),
                        _ => handle(socket, &config, header, body).map(|()| DONE),
                    }
                }
                #[cfg(all(target_os = "linux", not(makepad_os)))]
                { let _ = &config; Err(Failed(b"The Linux broker picker is not built yet.")) }
            }
        };
        let restart_ack = header[0] == RESTART_UNLOCKED && matches!(result, Ok(DONE));
        let body: &[u8] = match result {
            Ok(op) => { header[0] = op; &[] }
            Err(Failed(why)) => { header[0] = FAILED; why }
            Err(Error::Profile(index)) => {
                header[0] = FAILED;
                children[index].setup.as_ref().err().unwrap().as_bytes()
            }
            Err(Closed) => break,
        };
        if !send_frame(socket, &header, body, -1) { break; }
        restart_requested |= restart_ack;
    }
    if restart_requested {
        // A broken frame, send error or cancelled dialog can also end the loop.
        // Wait for EOF before replacing this broker, even on those paths.
        loop {
            let n = retry(|| unsafe { read(socket, buffer.as_mut_ptr().cast(), buffer.len()) });
            if n < 0 { unsafe { _exit(1) } }
            if n == 0 { break; }
        }
        unsafe {
            close(socket);
            if fchdir(restart.cwd) == 0 {
                execve(restart.exe.as_ptr(), restart.argv, restart.envp);
            }
            let _ = write_bytes(2, b"The file broker could not restart the app.\n");
            _exit(127);
        }
    }
    unsafe { _exit(0) }
}

// Parent reader only. EOF on the peer wakes it even when no request is queued.
pub(super) fn request_ready(socket: i32, notified: i32) -> bool {
    let mut watches = [PollFd { fd: socket, events: 1, revents: 0 }, PollFd { fd: notified, events: 1, revents: 0 }];
    retry(|| unsafe { poll(watches.as_mut_ptr(), 2, -1) as isize }) > 0 &&
        watches[0].revents == 0 && watches[1].revents == 1
}
