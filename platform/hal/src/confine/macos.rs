use super::{Access, Arg, ChildProfile, Mechanism, PathRule, Rules, State};
use std::{
    env,
    ffi::{CStr, CString, OsStr},
    fmt::Write,
    fs, io,
    os::{raw::{c_char, c_int}, unix::ffi::{OsStrExt}},
    path::{Path, PathBuf},
    ptr,
    time::Instant,
};

extern "C" {
    fn confstr(name: c_int, buf: *mut c_char, len: usize) -> usize;
    fn sandbox_init_with_parameters(
        profile: *const c_char, flags: u64, parameters: *const *const c_char, error: *mut *mut c_char,
    ) -> c_int;
    fn sandbox_free_error(error: *mut c_char);
}

const CS_DARWIN_USER_TEMP_DIR: c_int = 65537;
const CS_DARWIN_USER_CACHE_DIR: c_int = 65538;

pub(super) fn locked() -> State {
    State::Locked { mechanism: Mechanism::Seatbelt, level: 1, runtime_roots: false }
}

#[relax_api::relax_api]
pub(super) fn inherited() -> bool {
    // Seatbelt allows stat everywhere. Only a denied directory listing tests the lock.
    env::var_os("MAKEPAD_CONFINED").as_deref() == Some(OsStr::new("1"))
        && env::var_os("HOME").is_some_and(|home| {
            Path::new(&home).is_absolute()
                && fs::read_dir(home).err().and_then(|e| e.raw_os_error()) == Some(1)
        })
}

fn darwin_dir(name: c_int) -> Result<PathBuf, String> {
    let len = unsafe { confstr(name, ptr::null_mut(), 0) };
    if len == 0 {
        return Err(format!("confstr({name}): {}", io::Error::last_os_error()));
    }
    let mut bytes = vec![0u8; len];
    if unsafe { confstr(name, bytes.as_mut_ptr().cast(), bytes.len()) } != len {
        return Err(format!("confstr({name}) did not return the directory"));
    }
    let path = CStr::from_bytes_with_nul(&bytes).map_err(|e| e.to_string())?;
    Ok(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}

fn canonical(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!("expected an absolute path: {}", path.display()));
    }
    fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Writable roots supplied by the Seatbelt profile in addition to the app's rules.
pub fn writable_roots() -> Result<[PathBuf; 2], String> {
    Ok([canonical(&darwin_dir(CS_DARWIN_USER_TEMP_DIR)?)?, canonical(&darwin_dir(CS_DARWIN_USER_CACHE_DIR)?)?])
}

/// Finish a checked component walk on the same object that the kernel opened.
/// A link introduced during the walk must never become a new rule target.
pub fn canonical_rule_path(path: &Path) -> io::Result<PathBuf> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    use super::broker::{fd_path, NOFOLLOW_ANY, PATH_MAX};
    const O_EVTONLY: i32 = 0x8000;
    let fd = fs::OpenOptions::new().read(true).custom_flags(NOFOLLOW_ANY | O_EVTONLY).open(path)?;
    let mut buffer = [0; PATH_MAX];
    let bytes = fd_path(fd.as_raw_fd(), &mut buffer).ok_or_else(io::Error::last_os_error)?;
    Ok(OsStr::from_bytes(bytes).into())
}

fn parameter(params: &mut Vec<CString>, name: &str, path: &Path) -> Result<(), String> {
    params.push(CString::new(name).map_err(|e| e.to_string())?);
    params.push(CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?);
    Ok(())
}

/// A bundle keeps its resources beside MacOS, under the same Contents directory.
fn executable_read_root(exe: &Path) -> Result<&Path, String> {
    let dir = exe.parent().ok_or("the executable has no parent directory")?;
    if let Some(contents) = dir.parent() {
        if dir.ends_with("Contents/MacOS") && contents.parent().and_then(Path::extension) == Some(OsStr::new("app")) {
            return Ok(contents);
        }
    }
    Ok(dir)
}

fn profile(exe: &Path, paths: &[PathRule], protected: &[Vec<u8>], app: Option<&Rules>)
    -> Result<(String, Vec<CString>), String> {
    let home = env::var_os("HOME").ok_or("HOME is missing")?;
    let mut params = Vec::new();
    parameter(&mut params, "SELF_EXE", exe)?;
    parameter(&mut params, "SELF_DIR", executable_read_root(exe)?)?;
    parameter(&mut params, "HOME", &canonical(Path::new(&home))?)?;
    let protected: Vec<PathBuf> = protected.iter().map(|p| OsStr::from_bytes(p).into()).collect();
    for (key, dir) in ["DARWIN_TEMP", "DARWIN_CACHE"].into_iter().zip(writable_roots()?) {
        if let Some(path) = protected.iter().find(|path| path.starts_with(&dir)) {
            return Err(format!("the grants location {} would be writable under {key}", path.display()));
        }
        parameter(&mut params, key, &dir)?;
    }
    let mut profile = String::from(include_str!("app.sb"));
    if let Some(rules) = app {
        if rules.microphone {
            profile.push_str("(allow device-microphone)\n");
        }
        if rules.camera {
            profile.push_str(r#"(allow device-camera)
(allow mach-lookup (global-name-regex #"^com\.apple\.cmio\.") (global-name "com.apple.applecamerad"))
"#);
        }
        if rules.screen_capture {
            profile.push_str(r#"(allow mach-lookup (global-name-regex #"^com\.apple\.screencapturekit\.") (global-name "com.apple.replayd") (global-name-regex #"^com\.apple\.CoreDisplay\."))
"#);
        }
    } else {
        // Later SBPL rules win over the blanket /bin and /usr/bin exec denial.
        profile.push_str("(allow process-exec (literal (param \"SELF_EXE\")))\n");
    }
    for (i, rule) in paths.iter().enumerate() {
        let path = PathBuf::from(OsStr::from_bytes(&rule.path));
        if canonical(&path)? != path {
            return Err(format!("{}: rule path changed after canonicalisation", path.display()));
        }
        let info = fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if rule.access == Access::ReadWrite && protected.iter().any(|p| p.starts_with(&path)) {
            return Err(format!("{} would allow writing the grants file", path.display()));
        }
        let filter = if info.is_dir() { "subpath" } else { "literal" };
        let name = format!("P{i}");
        parameter(&mut params, &name, &path)?;
        let operations = match rule.access {
            Access::Read => "file-read*",
            Access::ReadWrite => "file-read* file-write*",
            Access::ReadExec => "file-read* process-exec",
        };
        writeln!(profile, "(allow {operations} ({filter} (param \"{name}\")))").unwrap();
        if rule.sockets {
            writeln!(profile, "(allow network-bind network-outbound network-inbound ({filter} (param \"{name}\")))").unwrap();
        }
    }
    Ok((profile, params))
}

#[cfg(test)]
#[test]
fn confine_profile_camera_and_screen_capture_rules() {
    let exe = env::current_exe().unwrap();
    let mut rules = Rules {
        app: "test".into(), paths: vec![], protected: vec![], children: vec![], grants: vec![],
        microphone: false, camera: false, screen_capture: false,
    };
    for (camera, screen_capture) in [(false, false), (true, false), (false, true), (true, true)] {
        rules.camera = camera;
        rules.screen_capture = screen_capture;
        let (text, _) = profile(&exe, &[], &[], Some(&rules)).unwrap();
        for service in ["(allow device-camera)", r"com\.apple\.cmio\.", "com.apple.applecamerad"] {
            assert_eq!(text.contains(service), camera, "{service}");
        }
        for service in [r"com\.apple\.screencapturekit\.", "com.apple.replayd", r"com\.apple\.CoreDisplay\."] {
            assert_eq!(text.contains(service), screen_capture, "{service}");
        }
    }
    let (child, _) = profile(&exe, &[], &[], None).unwrap();
    assert!(!child.contains("(allow device-camera)") && !child.contains("com.apple.replayd"));
}

pub(super) struct Child {
    pub exe: CString,
    pub words: Vec<Option<CString>>,
    // The broker fills these preallocated slots for each request before forking.
    pub argv: Vec<*const c_char>,
    pub text: CString,
    _params: Vec<CString>,
    pub params: Vec<*const c_char>,
}

fn child_profile(child: &ChildProfile, protected: &[Vec<u8>]) -> Result<Child, String> {
    if let Some(error) = &child.error { return Err(error.clone()); }
    if child.name.is_empty() || child.name.contains('\0') || child.confirm.as_ref().is_some_and(|s| s.contains('\0')) {
        return Err("invalid child profile name or confirmation".into());
    }
    let path = canonical(Path::new(OsStr::from_bytes(&child.program)))?;
    let (text, params) = profile(&path, &child.rules, protected, None)?;
    let exe = CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    let words = child.argv.iter().map(|arg| match arg {
        Arg::Fixed(s) => CString::new(s.as_bytes()).map(Some),
        Arg::Token | Arg::SshTarget => Ok(None),
    }).collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
    let mut argv = vec![ptr::null(); words.len() + 2];
    argv[0] = exe.as_ptr();
    let mut pointers: Vec<_> = params.iter().map(|s| s.as_ptr()).collect();
    pointers.push(ptr::null());
    Ok(Child { exe, words, argv, text: CString::new(text).map_err(|e| e.to_string())?, _params: params, params: pointers })
}

pub(super) struct Registered<'a> {
    pub spec: &'a ChildProfile,
    pub setup: Result<Child, String>,
}

pub(super) fn children(rules: &Rules) -> Vec<Registered<'_>> {
    rules.children.iter().map(|spec| Registered {
        setup: child_profile(spec, &rules.protected).map_err(|why| format!("{}: {why}", spec.name)),
        spec,
    }).collect()
}

/// Applies the same profile compiler used at launch. The native integration test also
/// feeds it a malformed profile to exercise the OS error buffer.
#[doc(hidden)]
pub fn apply_profile(profile: &str, parameters: &[CString]) -> State {
    let profile = match CString::new(profile) {
        Ok(profile) => profile,
        Err(e) => return State::Refused(e.to_string()),
    };
    if parameters.len() % 2 != 0 {
        return State::Refused("a sandbox parameter is missing its value".into());
    }
    let mut params: Vec<_> = parameters.iter().map(|s| s.as_ptr()).collect();
    params.push(ptr::null());
    let start = Instant::now();
    let result = compile(&profile, &params);
    eprintln!("[confine] Seatbelt profile compile: {:?}", start.elapsed());
    match result { Ok(()) => locked(), Err(why) => State::Refused(why) }
}

pub(super) fn compile(profile: &CStr, params: &[*const c_char]) -> Result<(), String> {
    let mut error = ptr::null_mut();
    let rc = unsafe { sandbox_init_with_parameters(profile.as_ptr(), 0, params.as_ptr(), &mut error) };
    let errno = io::Error::last_os_error();
    let diagnostic = if error.is_null() {
        None
    } else {
        let text = unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned();
        unsafe { sandbox_free_error(error) };
        Some(text)
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(diagnostic.filter(|s| !s.is_empty()).unwrap_or_else(|| {
            format!("sandbox_init_with_parameters returned {rc}: {errno}")
        }))
    }
}

pub(super) fn enter(rules: Rules) -> State {
    enter_with_program(rules, c"/usr/bin/osascript").0
}

/// Runs the launch path with the integration test's dialog executable. The
/// program is captured before the fork and can never be supplied by a request.
#[doc(hidden)]
pub fn enter_with_dialog_program(rules: Rules, program: &CStr) -> (State, i32) {
    let mut answer = [0; 3];
    let pid = enter_with_dialog_native(&super::encode(&rules), program.to_bytes_with_nul(), &mut answer);
    let bytes: Vec<u8> = unsafe { relax_api::vec_from_words(answer) };
    (super::decode(&bytes).unwrap_or_else(State::Refused), pid)
}

#[relax_api::relax_api]
fn enter_with_dialog_native(rules: &[u8], program: &[u8], answer: &mut [usize; 3]) -> i32 {
    let (state, pid) = if let Some(state) = super::launch_state() {
        (state, -1)
    } else {
        match (super::decode(rules), CStr::from_bytes_with_nul(program)) {
            (Ok(rules), Ok(program)) => enter_with_program(rules, program),
            (Err(why), _) => (State::Refused(why), -1),
            (_, Err(why)) => (State::Refused(why.to_string()), -1),
        }
    };
    *answer = relax_api::vec_to_words(super::encode(&state));
    pid
}

/// The native test parent observes this child's exit after the app's output pipe closes.
#[doc(hidden)]
pub fn broker_pid() -> Option<i32> {
    let pid = installed_broker_pid();
    (pid > 0).then_some(pid)
}

#[relax_api::relax_api]
fn installed_broker_pid() -> i32 { super::client::pid() }

fn enter_with_program(rules: Rules, program: &CStr) -> (State, i32) {
    let app_profile = env::current_exe().map_err(|e| e.to_string()).and_then(|path| canonical(&path))
        .and_then(|exe| profile(&exe, &rules.paths, &rules.protected, Some(&rules)));
    let (text, params) = match app_profile {
        Ok(profile) => profile,
        Err(why) => return (State::Refused(why), -1),
    };
    let broker = match super::client::start(&rules, program) {
        Ok(started) => started,
        Err(why) => return (State::Refused(why), -1),
    };
    let state = apply_profile(&text, &params);
    if matches!(state, State::Locked { .. }) {
        env::set_var("MAKEPAD_CONFINED", "1");
        // A broker setup failure after Seatbelt succeeds must never report an
        // unlocked process. Its requests will receive the dead-broker action.
        match broker.install() {
            Ok(pid) => (state, pid),
            Err(why) => { eprintln!("[confine] could not install the file broker: {why}"); (state, -1) }
        }
    } else {
        broker.discard();
        (state, -1)
    }
}
