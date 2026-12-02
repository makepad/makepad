use makepad_hal::confine::{self, Access, PathRule, Rules, State};
use std::{env, fs, path::{Path, PathBuf}, process::Command};

struct Tree(PathBuf);

impl Tree {
    fn new(scenario: &str) -> Self {
        let id = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let parent = Path::new(env!("CARGO_TARGET_TMPDIR"));
        fs::create_dir_all(parent).unwrap();
        let tree = Self(parent.canonicalize().unwrap().join(format!("confine-{scenario}-{}-{id}", std::process::id())));
        fs::create_dir(&tree.0).unwrap();
        assert!(!tree.0.starts_with(env::current_exe().unwrap().canonicalize().unwrap().parent().unwrap()),
            "the fixture must be outside the readable executable directory");
        #[cfg(target_os = "macos")]
        assert_outside_darwin_dirs(&tree.0);
        for dir in ["fakehome/.ssh", "allowed/sub", "otherdrive"] {
            fs::create_dir_all(tree.0.join(dir)).unwrap();
        }
        for (file, bytes) in [("fakehome/secret.txt", "secret"), ("fakehome/.ssh/key", "key"),
            ("allowed/in.txt", "inside"), ("otherdrive/x.bin", "outside")] {
            fs::write(tree.0.join(file), bytes).unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(tree.0.join("fakehome/secret.txt"), tree.0.join("allowed/link")).unwrap();
        tree
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[cfg(target_os = "macos")]
fn assert_outside_darwin_dirs(root: &Path) {
    use std::{ffi::CStr, os::unix::ffi::OsStrExt};
    extern "C" { fn confstr(key: i32, buf: *mut std::ffi::c_char, len: usize) -> usize; }
    for (key, name) in [(65537, "DARWIN_TEMP"), (65538, "DARWIN_CACHE")] {
        let len = unsafe { confstr(key, std::ptr::null_mut(), 0) };
        assert_ne!(len, 0, "{name} must exist for the fixture check");
        let mut bytes = vec![0; len];
        assert_eq!(unsafe { confstr(key, bytes.as_mut_ptr().cast(), len) }, len, "{name} must be read in full");
        let dir = std::ffi::OsStr::from_bytes(CStr::from_bytes_with_nul(&bytes).unwrap().to_bytes());
        assert!(!root.starts_with(Path::new(dir).canonicalize().unwrap()), "the fixture must be outside {name}");
    }
}

#[cfg(target_os = "macos")]
fn test_command(name: &str) -> Command {
    test_command_at(name, env::current_exe().unwrap())
}

fn test_command_at(name: &str, exe: PathBuf) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(["--exact", name, "--nocapture"]);
    cmd
}

fn scenario(name: &str, child: impl FnOnce(&Path)) {
    scenario_from(name, |_| env::current_exe().unwrap(), child);
}

fn scenario_from(name: &str, executable: impl FnOnce(&Path) -> PathBuf, child: impl FnOnce(&Path)) {
    if env::var("MAKEPAD_CONFINE_TEST").as_deref() == Ok(name) {
        child(&PathBuf::from(env::var_os("MAKEPAD_CONFINE_TEST_ROOT").unwrap()));
        println!("verified {name}");
        return;
    }
    let tree = Tree::new(name);
    let output = test_command_at(name, executable(&tree.0))
        .env("MAKEPAD_CONFINE_TEST", name)
        .env("MAKEPAD_CONFINE_TEST_ROOT", &tree.0)
        .env("HOME", tree.0.join("fakehome"))
        .env("USERPROFILE", tree.0.join("fakehome"))
        .env_remove("MAKEPAD_CONFINE")
        .env_remove("MAKEPAD_CONFINED")
        .env_remove("MAKEPAD_CONFINE_TEST_REMAINING")
        .output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    println!("{stdout}{stderr}");
    assert!(output.status.success(), "{name} child exited with {}", output.status);
    assert!(stdout.lines().any(|s| after_marker(s, "verified ") == Some(name)), "{name} child must reach its final assertion");
    #[cfg(target_os = "macos")]
    for pid in stdout.lines().filter_map(|line| after_marker(line, "broker pid ")) {
        // output() has already seen EOF on the pipe inherited by this broker.
        broker_tests::wait_for_exit(pid.split_whitespace().next().expect("recorded broker pid").parse::<i32>().expect("recorded broker pid"));
    }
    if name == "macos_lock_is_adopted_after_exec" {
        assert_eq!(stdout.lines().filter(|s| after_marker(s, "inherited level ").is_some()).count(), 20,
            "each of twenty execs must verify the inherited lock");
        assert_eq!(stderr.matches("Seatbelt profile compile:").count(), 1, "the profile must compile only on the original launch");
    }
}

fn rules(root: &Path) -> Rules {
    let allowed = root.join("allowed");
    #[cfg(windows)]
    let path = {
        use std::os::windows::ffi::OsStrExt;
        allowed.as_os_str().encode_wide().flat_map(u16::to_le_bytes).collect()
    };
    #[cfg(not(windows))]
    let path = allowed.as_os_str().as_encoded_bytes().to_vec();
    Rules {
        app: "Town".into(),
        paths: vec![PathRule { path, access: Access::ReadWrite, sockets: false }], microphone: false,
        camera: false, screen_capture: false,
        protected: Vec::new(), grants: Vec::new(), children: Vec::new(),
    }
}

fn enter(root: &Path) -> State {
    let state = confine::decode(&confine::confine_enter(&confine::encode(&rules(root)))).unwrap();
    #[cfg(target_os = "macos")]
    if let Some(pid) = confine::macos::broker_pid() { println!("broker pid {pid}"); }
    println!("state {state:?}");
    state
}

#[cfg(target_os = "macos")]
fn assert_locked(root: &Path) {
    assert_eq!(enter(root), State::Locked {
        mechanism: confine::Mechanism::Seatbelt, level: 1, runtime_roots: false,
    }, "Seatbelt must report its profile level");
}

#[cfg(target_os = "macos")]
fn denied<T>(result: std::io::Result<T>, operation: &str) {
    match result {
        Err(e) => assert_eq!(e.raw_os_error(), Some(1), "{operation} must return EPERM, got {e}"),
        Ok(_) => panic!("{operation} succeeded outside the allowlist"),
    }
}

/// App sharing: a locked app still connects to another app's remote socket, which lies outside
/// every rule (`/tmp/makepad-<uid>/` on macOS), while that folder's listing stays closed.
#[cfg(target_os = "macos")]
#[test]
fn macos_lock_keeps_other_apps_sockets_reachable() {
    use std::{io::{Read, Write}, os::unix::net::{UnixListener, UnixStream}};
    scenario("macos_lock_keeps_other_apps_sockets_reachable", |root| {
        // A relative name keeps the socket path inside sun_path's 104 bytes on any fixture root.
        env::set_current_dir(root.join("otherdrive")).unwrap();
        let listener = UnixListener::bind("app.sock").unwrap();
        assert_locked(root);
        denied(fs::read_dir("."), "listing the other app's socket folder");
        let mut stream = UnixStream::connect("app.sock").expect("a locked app connects to another app's socket");
        stream.write_all(b"ping").unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        let mut bytes = [0; 4];
        peer.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"ping", "bytes cross the socket under the lock");
    });
}

#[cfg(target_os = "macos")]
#[test]
fn macos_lock_denies_outside_and_allows_inside() {
    use std::io::Read;
    let bundle_exe = |root: &Path| {
        let bundle = root.join("Fixture.app");
        let macos = bundle.join("Contents/MacOS");
        let resources = bundle.join("Contents/Resources");
        fs::create_dir_all(&macos).unwrap();
        fs::create_dir(&resources).unwrap();
        fs::write(resources.join("label.txt"), b"label").unwrap();
        fs::write(bundle.join("outside.txt"), b"outside").unwrap();
        std::os::unix::fs::symlink("../Resources", macos.join("resources")).unwrap();
        let exe = macos.join("fixture");
        fs::copy(env::current_exe().unwrap(), &exe).unwrap();
        exe
    };
    scenario_from("macos_lock_denies_outside_and_allows_inside", bundle_exe, |root| {
        let secret = root.join("fakehome/secret.txt");
        let mut open = fs::File::open(&secret).unwrap();
        // A marker supplied by a launcher must still result in a real profile compile.
        env::set_var("MAKEPAD_CONFINED", "1");
        assert_locked(root);
        let bundle = root.join("Fixture.app");
        assert_eq!(fs::read(bundle.join("Contents/MacOS/resources/label.txt")).expect("read the bundled resource under Seatbelt"), b"label");
        denied(fs::read(bundle.join("outside.txt")), "read above the bundle's Contents");
        denied(fs::read(&secret), "outside read");
        denied(fs::read(root.join("fakehome/.ssh/key")), "private key read");
        denied(fs::read(root.join("otherdrive/x.bin")), "other drive read");
        denied(fs::read(root.join("allowed/link")), "symlink crossing the rule");
        denied(fs::read_dir(root.join("fakehome")), "home listing");
        denied(fs::read_dir("/Volumes"), "volume listing");
        denied(fs::File::create(root.join("fakehome/new")), "outside create");
        assert_eq!(fs::metadata(&secret).unwrap().len(), 6, "metadata stays readable");
        let mut bytes = String::new();
        open.read_to_string(&mut bytes).unwrap();
        assert_eq!(bytes, "secret", "an already-open descriptor remains readable");
        let allowed = root.join("allowed");
        assert_eq!(fs::read(allowed.join("in.txt")).unwrap(), b"inside", "inside read");
        assert!(fs::read_dir(&allowed).unwrap().any(|e| e.unwrap().file_name() == "sub"), "inside listing");
        fs::write(allowed.join("new"), b"created").expect("inside create");
        fs::rename(allowed.join("new"), allowed.join("sub/moved")).expect("inside rename");
        fs::remove_file(allowed.join("sub/moved")).expect("inside remove");
    });
}

#[cfg(target_os = "macos")]
#[test]
fn macos_lock_closes_exec_and_launch() {
    use std::os::unix::process::CommandExt;
    let name = "macos_lock_closes_exec_and_launch";
    scenario(name, |root| {
        assert_locked(root);
        if env::var_os("MAKEPAD_CONFINE_TEST_REMAINING").is_some() {
            extern "C" { fn waitpid(pid: i32, status: *mut i32, flags: i32) -> i32; }
            let pid: i32 = env::var("MAKEPAD_CONFINE_TEST_BROKER_PID").unwrap().parse().unwrap();
            let mut status = -1;
            assert_eq!(unsafe { waitpid(pid, &mut status, 0) }, pid, "the original broker exits while the exec image still lives");
            assert_eq!(status, 0);
            assert!(!confine::confine_request(&[], &[]), "self-exec must not inherit a broker client");
            assert!(!confine::confine_recv(&mut Vec::new(), &mut Vec::new()), "an adopted lock has no broker to wait on");
            denied(fs::read(root.join("fakehome/secret.txt")), "outside read after self exec");
            return;
        }
        let shell = Command::new("/bin/sh").args(["-c", "exit 73"]).exec();
        assert_eq!(shell.raw_os_error(), Some(1), "exec of the shell must return EPERM, got {shell}");
        denied(Command::new("/usr/bin/open").arg("-h").status(), "launch of open");
        let err = test_command(name).env("MAKEPAD_CONFINE_TEST_REMAINING", "0")
            .env("MAKEPAD_CONFINE_TEST_BROKER_PID", confine::macos::broker_pid().unwrap().to_string()).exec();
        panic!("self exec failed: {err}");
    });
}

#[cfg(target_os = "macos")]
#[test]
fn macos_profile_is_refused_plainly() {
    scenario("macos_profile_is_refused_plainly", |root| {
        let state = confine::macos::apply_profile("(version 1) (", &[]);
        println!("state {state:?}");
        assert!(matches!(state, State::Refused(ref why) if !why.is_empty()), "the OS must explain its refusal");
        assert_eq!(fs::read(root.join("fakehome/secret.txt")).unwrap(), b"secret", "a failed compile leaves file access intact");
    });
}

#[cfg(target_os = "macos")]
#[test]
fn macos_lock_is_adopted_after_exec() {
    use std::os::unix::process::CommandExt;
    let name = "macos_lock_is_adopted_after_exec";
    scenario(name, |root| {
        let remaining = env::var("MAKEPAD_CONFINE_TEST_REMAINING").ok().map(|s| s.parse::<usize>().unwrap());
        // From the first exec on, the opt-out is set too: an inherited lock still reports Locked.
        if remaining.is_some() {
            env::set_var("MAKEPAD_CONFINE", "off");
        }
        assert_locked(root);
        denied(fs::read(root.join("fakehome/secret.txt")), "outside read at each exec");
        if remaining.is_some() { println!("inherited level 1"); }
        let remaining = remaining.unwrap_or(20);
        if remaining != 0 {
            let err = test_command(name).env("MAKEPAD_CONFINE_TEST_REMAINING", (remaining - 1).to_string()).exec();
            panic!("self exec with {remaining} left failed: {err}");
        }
    });
}

#[test]
fn lock_state_is_never_silent() {
    scenario("lock_state_is_never_silent", |root| {
        env::set_var("MAKEPAD_CONFINE", "off");
        assert_eq!(enter(root), State::TurnedOffAtLaunch, "launch opt-out is reported");
        assert_eq!(fs::read(root.join("fakehome/secret.txt")).unwrap(), b"secret", "launch opt-out leaves files readable");
        env::remove_var("MAKEPAD_CONFINE");
        #[cfg(any(target_os = "linux", windows))]
        {
            let os = if cfg!(windows) { "Windows" } else { "Linux" };
            assert_eq!(enter(root), State::Unsupported(format!("{os}: the file lock is not built yet")), "the missing OS lock is reported");
        }
    });
}

#[cfg(target_os = "macos")]
mod broker_tests {
    use super::*;
    use confine::wire::*;
    use std::{ffi::{c_char, c_void, CStr, CString}, io::{self, BufRead, Read, Write}, os::{fd::{FromRawFd, OwnedFd}, unix::ffi::OsStrExt}, ptr};

    // An exec of this test binary with osascript's argv must answer before
    // libtest parses -e or writes its harness banner to the dialog's stdout.
    #[used]
    #[link_section = "__DATA,__mod_init_func"]
    static DIALOG_STUB: extern "C" fn() = dialog_stub;
    extern "C" fn dialog_stub() {
        extern "C" {
            fn _NSGetArgc() -> *const i32;
            fn _NSGetArgv() -> *const *const *const c_char;
            fn getenv(key: *const c_char) -> *const c_char;
            fn write(fd: i32, buf: *const c_void, size: usize) -> isize;
            fn _exit(status: i32) -> !;
        }
        unsafe {
            if *_NSGetArgc() < 4 { return; }
            let argv = *_NSGetArgv();
            if CStr::from_ptr(*argv.add(1)).to_bytes() != b"-e" { return; }
            let key = match CStr::from_ptr(*argv.add(3)).to_bytes() {
                b"folder" if *_NSGetArgc() == 6 => match CStr::from_ptr(*argv.add(4)).to_bytes() {
                    b"Town may read the folder you choose" => c"MAKEPAD_CONFINE_STUB_GRANT_READ",
                    b"Town may read and edit the folder you choose" => c"MAKEPAD_CONFINE_STUB_GRANT_EDIT",
                    _ => c"MAKEPAD_CONFINE_STUB_FOLDER",
                },
                b"save" => c"MAKEPAD_CONFINE_STUB_SAVE",
                _ => c"MAKEPAD_CONFINE_STUB_REPLY",
            };
            let reply = getenv(key.as_ptr());
            let reply = if reply.is_null() { getenv(c"MAKEPAD_CONFINE_STUB_REPLY".as_ptr()) } else { reply };
            if reply.is_null() { _exit(2); }
            let expected = getenv(c"MAKEPAD_CONFINE_STUB_QUESTION".as_ptr());
            if !expected.is_null() && (*_NSGetArgc() != 4 ||
                CStr::from_ptr(*argv.add(3)) != CStr::from_ptr(expected)) { _exit(4); }
            let value = CStr::from_ptr(reply).to_bytes();
            if write(1, value.as_ptr().cast(), value.len()) != value.len() as isize || write(1, b"\n".as_ptr().cast(), 1) != 1 { _exit(3); }
            _exit(0);
        }
    }

    #[used]
    #[link_section = "__DATA,__mod_init_func"]
    static CHILD_STUB: extern "C" fn() = child_stub;

    extern "C" fn child_stub() {
        extern "C" {
            fn _NSGetArgc() -> *const i32;
            fn _NSGetArgv() -> *const *const *const c_char;
            fn getenv(key: *const c_char) -> *const c_char;
            fn getppid() -> i32;
            fn pause() -> i32;
            fn _exit(status: i32) -> !;
        }
        unsafe {
            if *_NSGetArgc() != 3 { return; }
            let argv = *_NSGetArgv();
            if CStr::from_ptr(*argv.add(1)) != c"--confine-child-stub" { return; }
            let mut stdout = fs::File::from_raw_fd(1);
            match CStr::from_ptr(*argv.add(2)).to_bytes() {
                b"echo" => {
                    let root = getenv(c"MAKEPAD_CONFINE_TEST_ROOT".as_ptr());
                    if root.is_null() { _exit(2); }
                    let root = Path::new(std::ffi::OsStr::from_bytes(CStr::from_ptr(root).to_bytes()));
                    match fs::File::open(root.join("fakehome/secret.txt")) {
                        Err(e) if e.raw_os_error() == Some(1) => writeln!(stdout, "secret EPERM").unwrap(),
                        other => writeln!(stdout, "secret {other:?}").unwrap(),
                    }
                    writeln!(stdout, "rule {}", fs::read_to_string(root.join("otherdrive/x.bin")).unwrap()).unwrap();
                    io::copy(&mut fs::File::from_raw_fd(0), &mut stdout).unwrap();
                    fs::File::from_raw_fd(2).write_all(b"err\n").unwrap();
                    _exit(3);
                }
                b"hang" => {
                    writeln!(stdout, "pid {} {}", std::process::id(), getppid()).unwrap();
                    loop { pause(); }
                }
                target => { stdout.write_all(target).unwrap(); _exit(0); }
            }
        }
    }

    pub(super) fn wait_for_exit(pid: i32) {
        use std::os::fd::AsRawFd;
        #[repr(C, packed(4))]
        struct Kevent { ident: usize, filter: i16, flags: u16, fflags: u32, data: isize, user: *mut c_void }
        extern "C" {
            fn kqueue() -> i32;
            fn kevent(kq: i32, change: *const Kevent, nchanges: i32, event: *mut Kevent, count: i32, timeout: *const c_void) -> i32;
        }
        let kq = unsafe { kqueue() };
        assert!(kq >= 0, "create the process-exit observer");
        let kq = unsafe { OwnedFd::from_raw_fd(kq) };
        let mut ev = Kevent { ident: pid as usize, filter: -5, flags: 0x11, fflags: 0x80000000, data: 0, user: ptr::null_mut() };
        let rc = unsafe { kevent(kq.as_raw_fd(), &ev, 1, ptr::null_mut(), 0, ptr::null()) };
        if rc < 0 {
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(3), "broker {pid} must already be gone");
            return;
        }
        loop {
            let rc = unsafe { kevent(kq.as_raw_fd(), ptr::null(), 0, &mut ev, 1, ptr::null()) };
            if rc < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted { continue; }
            assert_eq!(rc, 1, "wait for broker {pid} to exit");
            assert!(ev.ident == pid as usize && ev.fflags & 0x80000000 != 0, "exit event belongs to broker {pid}");
            break;
        }
    }

    fn lock(root: &Path, answer: &std::ffi::OsStr) {
        env::set_var("MAKEPAD_CONFINE_STUB_REPLY", answer);
        lock_rules(rules(root));
    }

    fn lock_rules(rules: Rules) -> i32 {
        let program = CString::new(env::current_exe().unwrap().as_os_str().as_bytes()).unwrap();
        let (state, pid) = confine::macos::enter_with_dialog_program(rules, &program);
        println!("broker pid {pid}");
        assert!(pid > 0 && matches!(state, State::Locked { .. }), "app must have a live pre-lock broker: {state:?}");
        pid
    }

    fn request(op: u8, body: &[u8]) -> (Vec<u8>, Vec<fs::File>) {
        let mut request = vec![op, 0];
        request.extend(17u64.to_le_bytes());
        request.extend_from_slice(body);
        assert!(confine::confine_request(&request, &[]), "enqueue the broker request");
        let (mut wire, mut fds) = (Vec::new(), Vec::new());
        assert!(confine::confine_recv(&mut wire, &mut fds), "the live broker must answer");
        let files = fds.into_iter().map(|fd| unsafe { fs::File::from_raw_fd(fd) }).collect();
        assert_eq!(wire[1..HEADER], request[1..HEADER], "the answer keeps its origin and caller id");
        (wire, files)
    }

    #[test]
    fn broker_opens_only_what_the_person_chose() {
        scenario("broker_tests::broker_opens_only_what_the_person_chose", |root| {
            let secret = root.join("fakehome/secret.txt");
            let folder = root.join("fakehome");
            env::set_var("MAKEPAD_CONFINE_STUB_FOLDER", &folder);
            env::set_var("MAKEPAD_CONFINE_STUB_SAVE", &secret);
            lock(root, secret.as_os_str());
            denied(fs::File::open(&secret), "direct open after picking");
            let (answer, mut files) = request(PICK_FILES, b"\0Choose a file\0");
            assert_eq!(answer[0], DONE, "picker answer: {}", String::from_utf8_lossy(&answer[HEADER..]));
            assert_eq!(&answer[HEADER..], b"secret.txt\0", "picker exposes the display name");
            assert_eq!(files.len(), 1);
            let mut content = String::new();
            files[0].read_to_string(&mut content).expect("read the chosen descriptor under Seatbelt");
            assert_eq!(content, "secret");
            let (answer, files) = request(PICK_FOLDER, b"Choose a folder\0");
            assert_eq!(&answer[HEADER..], b"fakehome\0");
            assert!(files.len() == 1 && files[0].metadata().unwrap().is_dir(), "folder picker returns an open directory");
            let (answer, mut files) = request(PICK_SAVE, b"Save file\0secret.txt\0");
            assert_eq!(&answer[HEADER..], b"secret.txt\0");
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].metadata().unwrap().len(), 0, "save truncates the chosen file");
            std::io::Write::write_all(&mut files[0], b"updated").expect("the selected save descriptor is writable");
            denied(fs::File::create(&secret), "direct save is still denied");
        });
    }

    #[test]
    fn broker_refuses_a_long_message() {
        scenario("broker_tests::broker_refuses_a_long_message", |root| {
            lock(root, "".as_ref());
            let (answer, files) = request(PICK_FOLDER, &vec![b'x'; CAPACITY + 1]);
            assert!(answer[0] == FAILED && !answer[HEADER..].is_empty() && files.is_empty(), "the oversized request returns its error");
            let (answer, files) = request(PICK_FOLDER, b"Choose a folder\0");
            assert!(answer[0] == DONE && files.is_empty(), "the next complete frame is a cancelled picker");
        });
    }

    #[test]
    fn broker_refuses_a_drop_without_a_yes() {
        let name = "broker_tests::broker_refuses_a_drop_without_a_yes";
        for reply in ["no", "yes"] {
            // Re-exec the scenario with its own captured dialog reply.
            if env::var("MAKEPAD_CONFINE_TEST").as_deref() == Ok(name) {
                let reply = env::var("MAKEPAD_CONFINE_TEST_DROP").unwrap();
                scenario(name, |root| {
                    let a = root.join("fakehome/secret.txt");
                    let b = root.join("otherdrive/x.bin");
                    env::set_var("MAKEPAD_CONFINE_STUB_QUESTION", format!("Town wants to read: {}, {}", a.display(), b.display()));
                    lock(root, reply.as_ref());
                    let mut paths = Vec::new();
                    for path in [&a, &b] { paths.extend_from_slice(path.as_os_str().as_bytes()); paths.push(0); }
                    let (answer, files) = request(OPEN_DROPPED, &paths);
                    assert_eq!(answer[0], DONE, "drop answer: {}", String::from_utf8_lossy(&answer[HEADER..]));
                    if reply == "no" {
                        assert!(files.is_empty() && answer.len() == HEADER, "No returns no names or descriptors");
                    } else {
                        assert_eq!(&answer[HEADER..], b"secret.txt\0x.bin\0");
                        let contents: Vec<_> = files.into_iter().map(|mut f| {
                            let mut s = String::new();
                            f.read_to_string(&mut s).unwrap();
                            s
                        }).collect();
                        assert_eq!(contents, ["secret", "outside"], "Yes opens both named files");
                    }
                });
                return;
            }
            let tree = Tree::new(reply);
            let output = test_command(name)
                .env("MAKEPAD_CONFINE_TEST_DROP", reply).env("MAKEPAD_CONFINE_TEST", name)
                .env("MAKEPAD_CONFINE_TEST_ROOT", &tree.0).env("HOME", tree.0.join("fakehome"))
                .env_remove("MAKEPAD_CONFINE").env_remove("MAKEPAD_CONFINED").output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && stdout.lines().any(|s| after_marker(s, "verified ") == Some(name)),
                "the {reply} scenario must finish: {stdout} {}", String::from_utf8_lossy(&output.stderr));
            let pid = stdout.lines().find_map(|s| after_marker(s, "broker pid ")).unwrap();
            wait_for_exit(pid.split_whitespace().next().unwrap().parse::<i32>().unwrap());
        }
    }

    fn status(op: u8, body: &[u8], expected: u8) {
        let (answer, files) = request(op, body);
        assert!(files.is_empty() && answer.len() == HEADER && answer[0] == expected,
            "expected status {expected}, got {answer:?}");
    }

    #[test]
    fn broker_preserves_unrelated_rows_during_grant_changes() {
        scenario("broker_tests::broker_preserves_unrelated_rows_during_grant_changes", |root| {
            let selected = root.join("otherdrive");
            let path = selected.display();
            let kept = format!("r:{path}/sibling\nr:{path}{}\r\n", "x".repeat(8192));
            let grants = root.join("makepad/confine/Town.grants");
            fs::create_dir_all(grants.parent().unwrap()).unwrap();
            fs::write(&grants, format!("{kept}r:{path}")).unwrap();
            fs::write(grants.with_extension("grants.new"), b"stale replacement").unwrap();
            let mut rules = rules(root);
            rules.grants = grants.as_os_str().as_bytes().to_vec();
            rules.protected.push(rules.grants.clone());
            rules.paths.push(PathRule { path: rules.grants.clone(), access: Access::Read, sockets: false });
            env::set_var("MAKEPAD_CONFINE_STUB_GRANT_READ", "");
            env::set_var("MAKEPAD_CONFINE_STUB_GRANT_EDIT", &selected);
            env::set_var("MAKEPAD_CONFINE_STUB_REPLY", "yes");
            lock_rules(rules);
            status(GRANT_FOLDER, b"r", DONE);
            status(GRANT_FOLDER, b"w", CHANGED);
            status(GRANT_FOLDER, b"w", DONE);
            assert_eq!(fs::read_to_string(&grants).unwrap(), format!("{kept}r:{path}\nw:{path}\n"),
                "an append terminates the old row and writes the edit grant exactly once");
            let item = CString::new(selected.as_os_str().as_bytes()).unwrap();
            status(REVOKE_GRANT, item.as_bytes_with_nul(), CHANGED);
            assert_eq!(fs::read_to_string(&grants).unwrap(), kept,
                "revoke removes both access modes and preserves longer rows byte for byte");
        });
    }

    #[test]
    fn grants_are_written_only_by_the_broker() {
        use std::os::fd::AsRawFd;
        extern "C" { fn openat(dir: i32, path: *const c_char, flags: i32, ...) -> i32; }
        let name = "broker_tests::grants_are_written_only_by_the_broker";
        if env::var("MAKEPAD_CONFINE_TEST").as_deref() != Ok(name) {
            let tree = Tree::new("grants");
            fs::create_dir_all(tree.0.join("makepad/confine")).unwrap();
            let output = test_command(name).env("MAKEPAD_CONFINE_TEST", name)
                .env("MAKEPAD_CONFINE_TEST_ROOT", &tree.0).env("HOME", tree.0.join("fakehome"))
                .current_dir(&tree.0).env_remove("MAKEPAD_CONFINE").env_remove("MAKEPAD_CONFINED").output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            println!("{stdout}{}", String::from_utf8_lossy(&output.stderr));
            assert!(output.status.success(), "the first app must exit normally");
            for stage in ["one", "two"] {
                assert_eq!(stdout.lines().filter(|s| after_marker(s, "verified grants stage ") == Some(stage)).count(), 1);
            }
            let pids: Vec<_> = stdout.lines().filter_map(|s| after_marker(s, "broker pid ")).collect();
            assert_eq!(pids.len(), 2, "each launch must have its own broker");
            for pid in pids { wait_for_exit(pid.split_whitespace().next().unwrap().parse::<i32>().unwrap()); }
            return;
        }
        let root = PathBuf::from(env::var_os("MAKEPAD_CONFINE_TEST_ROOT").unwrap());
        let grants = root.join("makepad/confine/Town.grants");
        let selected = root.join("otherdrive");
        let marker = root.join("allowed/stage");
        let second = marker.exists();
        if second {
            assert_eq!(env::current_dir().unwrap(), root, "the restart uses the launch directory");
            assert_eq!(fs::read_to_string(&marker).unwrap(), std::process::id().to_string(),
                "the original broker execs the fresh app in place");
            assert!(env::var_os("MAKEPAD_CONFINED").is_none() && env::var_os("MAKEPAD_CONFINE_REPORT").is_none(),
                "the restarted app probes its own lock");
        } else {
            env::set_var("MAKEPAD_CONFINED", "1");
            env::set_var("MAKEPAD_CONFINE_REPORT", "previous launch");
        }
        let mut rules = rules(&root);
        rules.grants = grants.as_os_str().as_bytes().to_vec();
        rules.protected.push(rules.grants.clone());
        if second {
            let rows = fs::read_to_string(&grants).unwrap();
            assert_eq!(rows, format!("r:{}\n", selected.display()), "only the selected grant is present once");
            rules.paths.push(PathRule { path: rules.grants.clone(), access: Access::Read, sockets: false });
            for row in rows.lines() {
                let path = row.strip_prefix("r:").expect("the saved grant is read-only").as_bytes().to_vec();
                rules.paths.push(PathRule { path, access: Access::Read, sockets: false });
            }
            env::set_var("MAKEPAD_CONFINE_STUB_QUESTION", format!("Town wants to stop using {}", selected.display()));
        }
        env::set_var("MAKEPAD_CONFINE_STUB_REPLY", "yes");
        env::set_var("MAKEPAD_CONFINE_STUB_GRANT_READ", &selected);
        env::set_var("MAKEPAD_CONFINE_STUB_GRANT_EDIT", root.join("makepad"));
        env::set_var("MAKEPAD_CONFINE_STUB_SAVE", &grants);
        env::set_var("MAKEPAD_CONFINE_STUB_FOLDER", grants.parent().unwrap());
        let pid = lock_rules(rules);
        if !second {
            fs::write(marker, pid.to_string()).unwrap();
            env::set_current_dir(root.join("allowed")).unwrap();
            denied(fs::File::create(&grants), "creating the grants file");
            denied(fs::read(selected.join("x.bin")), "reading before the grant takes effect");
            status(GRANT_FOLDER, b"r", CHANGED);
            status(GRANT_FOLDER, b"r", DONE);
            denied(fs::OpenOptions::new().append(true).open(&grants), "appending to the grants file");
            let (answer, files) = request(GRANT_FOLDER, b"w");
            assert!(files.is_empty() && answer[0] == FAILED);
            assert_eq!(&answer[HEADER..], b"Allowing edits here would also allow writing the grants file.");
            let (answer, files) = request(PICK_SAVE, b"Save\0Town.grants\0");
            assert!(files.is_empty() && answer[0] == FAILED);
            assert_eq!(&answer[HEADER..], b"That location is reserved for file grants and cannot be chosen here.");
            let (answer, dirs) = request(PICK_FOLDER, b"Choose a folder\0");
            assert_eq!(answer[0], DONE);
            assert_eq!(dirs.len(), 1);
            let fd = unsafe { openat(dirs[0].as_raw_fd(), c"Town.grants".as_ptr(), 1) };
            assert!(fd < 0, "the selected directory must not confer write access to the grants file");
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(1), "fd-relative write open returns EPERM");
            status(RESTART_UNLOCKED, &[], DONE);
            println!("verified grants stage one");
        } else {
            assert_eq!(fs::read(selected.join("x.bin")).unwrap(), b"outside");
            denied(fs::write(&grants, b""), "writing the existing grants file");
            denied(fs::hard_link(&grants, root.join("allowed/grants-link")), "hard-linking the protected grants file into the writable folder");
            println!("hard-linking the protected grants file into the writable folder returned EPERM");
            let path = CString::new(selected.as_os_str().as_bytes()).unwrap();
            status(REVOKE_GRANT, path.as_bytes_with_nul(), CHANGED);
            assert!(fs::read(&grants).unwrap().is_empty(), "revocation removed the grant");
            status(REVOKE_GRANT, path.as_bytes_with_nul(), DONE);
            println!("verified grants stage two");
        }
    }

    fn lock_with_children(root: &Path) -> i32 {
        use confine::{Arg, ChildProfile};
        let mut rules = rules(root);
        rules.children = vec![
            ChildProfile {
                name: "stub".into(), program: env::current_exe().unwrap().as_os_str().as_bytes().to_vec(),
                argv: vec![Arg::Fixed("--confine-child-stub".into()), Arg::Token],
                rules: vec![PathRule { path: root.join("otherdrive").as_os_str().as_bytes().to_vec(), access: Access::Read, sockets: false }],
                confirm: Some("Town wants to run the stub with".into()), error: None,
            },
            ChildProfile {
                name: "target".into(), program: env::current_exe().unwrap().as_os_str().as_bytes().to_vec(),
                argv: vec![Arg::Fixed("--confine-child-stub".into()), Arg::SshTarget],
                rules: vec![], confirm: None, error: None,
            },
            ChildProfile { name: "cat".into(), program: b"/bin/cat".to_vec(),
                argv: vec![], rules: vec![], confirm: None, error: None },
            ChildProfile { name: "missing".into(), program: root.join("absent-program").as_os_str().as_bytes().to_vec(),
                argv: vec![], rules: vec![], confirm: None, error: None },
        ];
        lock_rules(rules)
    }

    fn run_child(profile: &str, cwd: Option<&Path>, tokens: &[&str]) -> (Vec<u8>, Vec<fs::File>) {
        let mut body = profile.as_bytes().to_vec();
        body.push(0);
        if let Some(path) = cwd { body.extend(path.as_os_str().as_bytes()); }
        body.push(0);
        for token in tokens { body.extend(token.as_bytes()); body.push(0); }
        request(RUN_CHILD, &body)
    }

    fn read_pipe(mut file: fs::File) -> String {
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        text
    }

    fn child_pipes(profile: &str, cwd: Option<&Path>, tokens: &[&str]) -> [fs::File; 5] {
        let (answer, files) = run_child(profile, cwd, tokens);
        assert_eq!(answer[0], DONE, "RunChild {profile}: {}", String::from_utf8_lossy(&answer[HEADER..]));
        files.try_into().expect("stdin, stdout, stderr, status and lifeline")
    }

    #[test]
    fn broker_checks_child_tokens() {
        let name = "broker_tests::broker_checks_child_tokens";
        if env::var("MAKEPAD_CONFINE_TEST").as_deref() != Ok(name) {
            for reply in ["yes", "no"] {
                let tree = Tree::new(reply);
                let output = test_command(name).env("MAKEPAD_CONFINE_TEST", name)
                    .env("MAKEPAD_CONFINE_TEST_ROOT", &tree.0).env("HOME", tree.0.join("fakehome"))
                    .env("MAKEPAD_CONFINE_STUB_REPLY", reply)
                    .env_remove("MAKEPAD_CONFINE").env_remove("MAKEPAD_CONFINED").output().unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                assert!(output.status.success() && stdout.lines().any(|s| after_marker(s, "verified ") == Some(name)),
                    "{reply}: {stdout} {}", String::from_utf8_lossy(&output.stderr));
                wait_for_exit(recorded_pid(&stdout, "broker pid "));
            }
            return;
        }
        scenario(name, |root| {
            let yes = env::var("MAKEPAD_CONFINE_STUB_REPLY").unwrap() == "yes";
            env::set_var("MAKEPAD_CONFINE_STUB_QUESTION", "Town wants to run the stub with echo");
            lock_with_children(root);
            denied(fs::read(root.join("otherdrive/x.bin")), "app reading the child-only rule");
            let outside = root.join("allowed");
            let inside = root.join("otherdrive");
            let dotted = inside.join("./sub");
            for target in ["user@-alias", "alias:path", "-oProxyCommand=x", "a@b@c", "[:::]", "@alias"] {
                let (answer, files) = run_child("target", None, &[target]);
                assert!(answer[0] == FAILED && &answer[HEADER..] == b"The child request contains an invalid token." && files.is_empty(),
                    "broker must refuse {target} before it starts the stub");
            }
            for target in ["user@alias", "alias", "user@[::1]", "[::ffff:192.0.2.1]"] {
                let [_stdin, stdout, _stderr, status, _life] = child_pipes("target", None, &[target]);
                assert_eq!(read_pipe(stdout), target, "stub receives the whole SSH destination");
                assert_eq!(read_pipe(status), "exit 0\n");
            }
            for (profile, cwd, tokens) in [
                ("stub", None, &["-oProxyCommand=x"][..]), ("nope", None, &["echo"][..]),
                ("stub", None, &["echo", "echo"][..]), ("stub", Some(outside.as_path()), &["echo"][..]),
                ("stub", Some(dotted.as_path()), &["echo"][..]),
            ] {
                let (answer, files) = run_child(profile, cwd, tokens);
                assert!(answer[0] == FAILED && answer.len() > HEADER && files.is_empty(),
                    "invalid child request {profile} {cwd:?} {tokens:?} must fail before launch");
            }
            let (answer, files) = run_child("missing", None, &[]);
            assert!(answer[0] == FAILED && answer[HEADER..].starts_with(b"missing: ") && files.is_empty(),
                "a profile that failed at launch retains its diagnostic");
            if !yes {
                let (answer, files) = run_child("stub", None, &["echo"]);
                assert!(answer[0] == FAILED && answer.len() > HEADER && files.is_empty(), "No declines the run");
                return;
            }
            let [mut stdin, stdout, stderr, status, _life] = child_pipes("stub", Some(&inside), &["echo"]);
            stdin.write_all(b"batch\n").unwrap();
            drop(stdin);
            assert_eq!(read_pipe(stdout), "secret EPERM\nrule outside\nbatch\n");
            assert_eq!(read_pipe(stderr), "err\n");
            assert_eq!(read_pipe(status), "exit 3\n");

            let [mut stdin, stdout, stderr, status, _life] = child_pipes("cat", None, &[]);
            stdin.write_all(b"cat input\n").unwrap();
            drop(stdin);
            assert_eq!(read_pipe(stdout), "cat input\n");
            assert_eq!(read_pipe(stderr), "");
            assert_eq!(read_pipe(status), "exit 0\n");
        });
    }

    fn recorded_pid(stdout: &str, prefix: &str) -> i32 {
        let pid = stdout.lines().find_map(|s| after_marker(s, prefix)).expect(prefix)
            .split_whitespace().next().unwrap().parse::<i32>().unwrap();
        assert!(pid > 0, "{prefix}must identify a process");
        pid
    }

    #[test]
    fn broker_child_dies_with_its_app() {
        use std::os::unix::process::ExitStatusExt;
        extern "C" { fn kill(pid: i32, sig: i32) -> i32; }
        let name = "broker_tests::broker_child_dies_with_its_app";
        if env::var("MAKEPAD_CONFINE_TEST").as_deref() != Ok(name) {
            let tree = Tree::new("lifeline");
            use std::process::Stdio;
            let mut app = test_command(name).env("MAKEPAD_CONFINE_TEST", name)
                .env("MAKEPAD_CONFINE_TEST_ROOT", &tree.0).env("HOME", tree.0.join("fakehome"))
                .env_remove("MAKEPAD_CONFINE").env_remove("MAKEPAD_CONFINED")
                .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
            let mut lines = io::BufReader::new(app.stdout.take().unwrap()).lines().map(Result::unwrap);
            let child = recorded_pid(&lines.find(|line| after_marker(line, "child pid ").is_some()).expect("picker finished"), "child pid ");
            let supervisor = recorded_pid(&lines.next().unwrap(), "supervisor pid ");
            let broker = recorded_pid(&lines.next().unwrap(), "broker pid ");
            let alive = unsafe { kill(child, 0) };
            let probe_error = io::Error::last_os_error();
            app.stdin.take().unwrap().write_all(b"Y").unwrap();
            assert_eq!(app.wait().unwrap().signal(), Some(9), "the app must die by SIGKILL");
            for pid in [child, supervisor, broker] { wait_for_exit(pid); }
            assert_eq!(alive, 0, "the child must still run after the picker: {probe_error}");
            return;
        }
        let root = PathBuf::from(env::var_os("MAKEPAD_CONFINE_TEST_ROOT").unwrap());
        env::set_var("MAKEPAD_CONFINE_STUB_REPLY", "yes");
        env::set_var("MAKEPAD_CONFINE_STUB_FOLDER", root.join("fakehome"));
        let broker = lock_with_children(&root);
        let [_stdin, stdout, _stderr, _status, _life] = child_pipes("stub", None, &["hang"]);
        let mut line = String::new();
        io::BufReader::new(stdout).read_line(&mut line).unwrap();
        let (child, supervisor) = line.trim_end().strip_prefix("pid ").expect("child pid line").split_once(' ').unwrap();
        let child: i32 = child.parse().unwrap();
        let supervisor: i32 = supervisor.parse().unwrap();
        assert!(child > 0 && supervisor > 0);
        let (answer, files) = request(PICK_FOLDER, b"Choose a folder\0");
        assert_eq!(answer[0], DONE);
        assert!(files.len() == 1 && files[0].metadata().unwrap().is_dir(), "broker answers while the child runs");
        println!("child pid {child}\nsupervisor pid {supervisor}\nbroker pid {broker}");
        io::stdout().flush().unwrap();
        let mut ack = [0];
        io::stdin().read_exact(&mut ack).unwrap();
        assert_eq!(&ack, b"Y", "the parent has checked the child");
        unsafe { kill(std::process::id() as i32, 9); }
        // SIGKILL reaches the whole process asynchronously: wait for it here.
        loop { std::thread::park(); }
    }

    #[test]
    fn broker_ends_with_its_app() {
        scenario("broker_tests::broker_ends_with_its_app", |root| lock(root, "".as_ref()));
    }
}

fn after_marker<'a>(line: &'a str, marker: &str) -> Option<&'a str> {
    line.find(marker).map(|start| line[start + marker.len()..].trim_end())
}
