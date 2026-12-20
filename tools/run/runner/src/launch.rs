//! Launch records: what `makepad app <id>` runs, and what `makepad` with no arguments runs.
//!
//! A launcher (the runner app) keeps one small text file per app it can start,
//! `<home>/apps/<id>.launch`. For `runner`, the running loader reads its own folder's
//! record. While a code switch is pending, ordinary starts read the confirmed backup and the
//! trial reads `runner.launch`. Each line is `key<TAB>value`:
//!
//! ```text
//! title   Calculator              the app's name (the OS identity shows it)
//! cwd     /path/to/workspace      the folder the command runs in (a checkout run); optional
//! env     NAME=value              an environment variable for the run; repeatable
//! arg     run                     the command line after the binary, one word per line
//! ```
//!
//! `makepad app <id>` reads that file, sets MAKEPAD_APP_ID=<id> (the platform names its windows
//! and its process after it: Linux app_id / WM_CLASS `nl.makepad.<id>`) and RELAX_HOME, and
//! runs the words as if they were its own command line. `makepad app --home <dir> <id>` reads the
//! record of that home and runs with RELAX_HOME=<dir>: what a start that cannot set the
//! environment passes (a Windows shortcut). The runner's pinned entries start the loader itself: a
//! macOS bundle whose executable is a symlink to it (its Info.plist's LSEnvironment sets
//! RELAX_APP and RELAX_HOME), a Linux .desktop file (`env RELAX_HOME=<home>`)
//! with `app <id>` or a Windows shortcut with `app --home <home> <id>`, so every app shares the
//! loader and its warm JIT cache.
//!
//! `makepad` with no arguments: the app RELAX_APP names, otherwise the launch record
//! `runner` in the loader folder, then the host's default (the `makepad` binary: the
//! runner of the checkout it was built from). The Runner's own run is O3-only with run-ahead O3,
//! as the records it writes for its apps are (`runner_boot`).
//!
//! A record grants nothing: an `arg` before `--` that is a grant (`--allow-*`: options.rs GRANTS)
//! is an error naming it, as a record is a file RELAX_HOME names, and a grant is the person's
//! word on the command line.
//!
//! A launcher that wants to follow a start sets RELAX_REPORT_TO=<file> in the environment
//! of the launch (macOS `open --env`): a `run` then reports to it as with `--report-to`, after a
//! first line `pid <pid>` that names the process.
use std::path::{Path, PathBuf};

/// An app id: letters, digits, `-` and `_` (a file name and an identifier part on every OS).
pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// One launch record (see the module doc).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Launch {
    pub id: String,
    pub title: String,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub args: Vec<String>,
}

/// `<home>/apps`
pub fn dir(home: &Path) -> PathBuf {
    home.join("apps")
}

// Mirrors commercial runner/src/jit_work.rs loader_source and running_dir.
fn loader_source(exe: &Path, home: &Path) -> Option<PathBuf> {
    let exe = exe.canonicalize().ok()?;
    let home = home.canonicalize().ok()?;
    let root = home.join("cache/loader");
    let host = if cfg!(windows) { "host/makepad.exe" } else { "host/makepad" };
    let (relative, binary) = if let Ok(relative) = exe.strip_prefix(home.join("target/loader")) {
        (relative, PathBuf::from(host))
    } else {
        (exe.strip_prefix(&root).ok()?, Path::new("target").join(host))
    };
    let mut parts = relative.components();
    let name = parts.next()?.as_os_str().to_str()?;
    let commit = name.len() == 40 && name.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c));
    if !(name == "src" || commit) || parts.as_path() != binary { return None; }
    let source = root.join(name);
    (source.is_dir() && source.canonicalize().ok()? == source).then_some(source)
}

pub fn path(home: &Path, id: &str) -> Option<PathBuf> {
    if id == "runner" {
        Some(loader_source(&relax_compiler::dirs::loader_exe().ok()?, home)?.join("runner.launch"))
    } else {
        Some(dir(home).join(format!("{id}.launch")))
    }
}

/// Identity of this loader when its start checked for a pending switch. Keep it through the
/// launch-record read even if the watcher finishes in between.
pub(super) struct RunnerStart {
    dir: Option<PathBuf>,
    pub(super) trial: bool,
}

impl RunnerStart {
    pub(super) fn for_loader(home: &Path, exe: Option<&Path>) -> Self {
        let dir = exe.and_then(|exe| loader_source(exe, home));
        let trial = dir.as_deref().is_some_and(|dir| {
            let token = std::env::var(makepad_loader_switch::TRIAL_ENV).ok();
            makepad_loader_switch::is_trial(dir.parent().unwrap(), dir, token.as_deref())
        });
        Self { dir, trial }
    }

    fn current(home: &Path) -> Self {
        Self::for_loader(home, relax_compiler::dirs::loader_exe().ok().as_deref())
    }

    fn read(&self) -> Result<Launch, String> {
        let dir = self.dir.as_deref().ok_or("The loader has no Runner launch record")?;
        let text = makepad_loader_switch::read_record_for_start(dir.parent().unwrap(), dir, self.trial)
            .map_err(|e| format!("Runner launch record in {}: {e}", dir.display()))?;
        parse("runner", &text).map_err(|e| format!("Runner launch record in {}: {e}", dir.display()))
    }
}

/// Parses a launch record's text.
pub fn parse(id: &str, text: &str) -> Result<Launch, String> {
    let mut l = Launch { id: id.to_string(), ..Launch::default() };
    for (n, line) in text.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once('\t') else {
            return Err(format!("line {}: expected `key<TAB>value`", n + 1));
        };
        match key {
            "title" => l.title = value.to_string(),
            "cwd" => l.cwd = Some(PathBuf::from(value)),
            "env" => match value.split_once('=') {
                Some((k, v)) if !k.is_empty() => l.env.push((k.to_string(), v.to_string())),
                _ => return Err(format!("line {}: env wants NAME=value", n + 1)),
            },
            "arg" => {
                if !l.args.iter().any(|a| a == "--") && relax_compiler::options::is_grant_word(value) {
                    return Err(format!("line {}: `{value}` is a grant, which a launch record does not give: pass it on the command line", n + 1));
                }
                l.args.push(value.to_string())
            }
            _ => return Err(format!("line {}: unknown key `{key}`", n + 1)),
        }
    }
    if l.args.is_empty() {
        return Err("no command (`arg` lines)".to_string());
    }
    Ok(l)
}

/// The text of a launch record (what `parse` reads back).
pub fn format(l: &Launch) -> String {
    let mut s = String::new();
    if !l.title.is_empty() {
        s.push_str(&format!("title\t{}\n", one_line(&l.title)));
    }
    if let Some(cwd) = &l.cwd {
        s.push_str(&format!("cwd\t{}\n", one_line(&cwd.to_string_lossy())));
    }
    for (k, v) in &l.env {
        s.push_str(&format!("env\t{}={}\n", one_line(k), one_line(v)));
    }
    for a in &l.args {
        s.push_str(&format!("arg\t{}\n", one_line(a)));
    }
    s
}

fn one_line(s: &str) -> String {
    s.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }).collect()
}

/// Reads the record for this app and loader.
pub fn read(home: &Path, id: &str) -> Result<Launch, String> {
    if id == "runner" {
        return RunnerStart::current(home).read();
    }
    if !valid_id(id) {
        return Err(format!("`{id}` is not an app id"));
    }
    let p = path(home, id).ok_or("The loader has no Runner launch record")?;
    let text = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    parse(id, &text).map_err(|e| format!("{}: {e}", p.display()))
}

/// Writes `<home>/apps/<id>.launch` (beside it, then renamed: a reader never sees half a file).
pub fn write(home: &Path, l: &Launch) -> Result<(), String> {
    if !valid_id(&l.id) {
        return Err(format!("`{}` is not an app id", l.id));
    }
    if l.id == "runner" {
        return Err("The Runner launch record belongs to the loader release".into());
    }
    let d = dir(home);
    std::fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
    let p = d.join(format!("{}.launch", l.id));
    let part = d.join(format!("{}.launch.part", l.id));
    std::fs::write(&part, format(l)).and_then(|_| std::fs::rename(&part, &p)).map_err(|e| format!("{}: {e}", p.display()))
}

/// `[exe, "app", ["--home", <dir>,] <id>, extra...]`: the home it names, the id and where the
/// extra words start.
fn app_words(raw: &[Vec<u8>]) -> Result<(Option<PathBuf>, String, usize), String> {
    let usage = || "usage: makepad app [--home <dir>] <id>".to_string();
    let (home, at) = match raw.get(2).map(Vec::as_slice) {
        Some(b"--home") => (Some(raw.get(3).filter(|d| !d.is_empty()).ok_or_else(usage)?), 4),
        _ => (None, 2),
    };
    let id = raw.get(at).ok_or_else(usage)?;
    let os = |b: &Vec<u8>| PathBuf::from(String::from_utf8_lossy(b).into_owned());
    Ok((home.map(os), String::from_utf8_lossy(id).into_owned(), at + 1))
}

/// Resolves `[exe, "app", [--home <dir>,] <id>, extra...]` or no arguments. No arguments run
/// RELAX_APP when it is set (and take it out of the environment), otherwise `runner` or the
/// host's `default`. None leaves the command line unchanged. The launch's environment and folder
/// are applied here.
pub fn resolve(raw: &[Vec<u8>], default: Option<fn() -> Option<Launch>>) -> Option<Result<Vec<Vec<u8>>, String>> {
    resolve_for_start(raw, default, None)
}

/// Select the record before applying any of its process-wide environment or directory changes.
fn record_for_app(home: &Path, id: Option<&str>, default: Option<fn() -> Option<Launch>>, start: Option<RunnerStart>) -> Option<Result<Launch, String>> {
    match id {
        None | Some("runner") => {
            let runner = start.unwrap_or_else(|| RunnerStart::current(home));
            let record = if id.is_none() && !runner.dir.as_ref().is_some_and(|dir| dir.join("runner.launch").is_file()) {
                default.and_then(|f| f()).map(Ok)
            } else {
                Some(runner.read())
            };
            record.map(|r| r.map(runner_boot))
        }
        Some(id) => Some(read(home, id)),
    }
}

/// The Runner's own run (its loader folder's record, or the host's default) boots as the apps it
/// starts do: O3-only with run-ahead O3 (`--o3-only --ahead`). Its first code is O3 code, which
/// the apps it starts then find in the shared code cache. A record that sets either keeps its own.
fn runner_boot(mut l: Launch) -> Launch {
    if l.args.first().is_some_and(|a| a == "run") {
        for name in ["RELAX_O3_ONLY", "RELAX_AHEAD_O3"] {
            if !l.env.iter().any(|(k, _)| k == name) { l.env.push((name.to_string(), "1".to_string())); }
        }
    }
    l
}

pub(super) fn resolve_for_start(raw: &[Vec<u8>], default: Option<fn() -> Option<Launch>>, start: Option<RunnerStart>) -> Option<Result<Vec<Vec<u8>>, String>> {
    let exe = raw.first().cloned().unwrap_or_default();
    let precompile = raw.get(1).is_some_and(|s| s == b"precompile") && raw.get(2).is_some_and(|s| s == b"--app");
    let (id, extra) = match raw.get(1).map(Vec::as_slice) {
        None => {
            // a macOS bundle's: Launch Services sets it (with RELAX_HOME) from the bundle's
            // LSEnvironment; the app's own children must not inherit it
            let bundle = std::env::var("RELAX_APP").ok();
            std::env::remove_var("RELAX_APP");
            if let Some(id) = bundle.as_deref() {
                if !valid_id(id) { return Some(Err(format!("RELAX_APP: not an app id: {id}"))); }
            }
            (bundle, raw.len())
        }
        Some(b"app") => {
            let (home, id, at) = match app_words(raw) { Ok(words) => words, Err(e) => return Some(Err(e)) };
            // the run and every program it starts keep their records in this home
            if let Some(home) = home {
                std::env::set_var("RELAX_HOME", home);
            }
            (Some(id), at)
        }
        Some(b"precompile") if precompile => {
            if raw.len() != 4 { return Some(Err("usage: makepad precompile --app <id>".into())); }
            (Some(String::from_utf8_lossy(&raw[3]).into_owned()), raw.len())
        }
        Some(_) => return None,
    };
    let launch = match record_for_app(&crate::fetch::home(), id.as_deref(), default, start)? {
        Ok(l) => l,
        Err(e) => return Some(Err(e)),
    };
    if precompile && launch.args.first().map(String::as_str) != Some("run") {
        return Some(Err("precompile requires a run launch record".into()));
    }
    Some(apply(&launch).map(|mut words| {
        // Apply exactly the run's workspace, environment and report destination.
        if precompile { words[0] = b"precompile".to_vec(); }
        let mut out = vec![exe];
        out.append(&mut words);
        // `makepad app <id> -- <program args>`: after the record's own words
        out.extend(raw[extra..].iter().cloned());
        out
    }))
}

/// Applies a launch's identity, environment and folder to this process; returns its words.
fn apply(l: &Launch) -> Result<Vec<Vec<u8>>, String> {
    std::env::set_var("MAKEPAD_APP_ID", &l.id);
    if !l.title.is_empty() {
        std::env::set_var("MAKEPAD_APP_TITLE", &l.title);
    }
    // the .ico the runner made for the app's Start menu entry: its windows' relaunch icon
    #[cfg(windows)]
    {
        let ico = dir(&crate::fetch::home()).join(format!("{}.ico", l.id));
        if ico.is_file() {
            std::env::set_var("MAKEPAD_APP_ICON", ico);
        }
    }
    for (k, v) in &l.env {
        std::env::set_var(k, v);
    }
    if let Some(cwd) = &l.cwd {
        std::env::set_current_dir(cwd).map_err(|e| format!("{}: {e}", cwd.display()))?;
    }
    let mut words: Vec<Vec<u8>> = l.args.iter().map(|a| a.as_bytes().to_vec()).collect();
    // a launcher following the start (RELAX_REPORT_TO): the run reports to that file
    if let Some(report) = std::env::var_os("RELAX_REPORT_TO") {
        if words.first().map(Vec::as_slice) == Some(b"run") && !words.iter().take_while(|w| w.as_slice() != b"--").any(|w| w == b"--report-to") {
            let report = report.to_string_lossy().into_owned();
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&report) {
                let _ = f.write_all(format!("pid\t{}\t0\n", std::process::id()).as_bytes());
            }
            words.insert(1, b"--report-to".to_vec());
            words.insert(2, report.into_bytes());
        }
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let l = Launch {
            id: "calculator".into(),
            title: "Calculator".into(),
            cwd: Some(PathBuf::from("/w/makepad")),
            env: vec![("RELAX_EDITS".into(), "/e/calc".into())],
            args: vec!["run".into(), "--quiet".into(), "makepad-app-calculator".into(), "--features".into(), "standalone".into()],
        };
        assert_eq!(parse("calculator", &format(&l)).unwrap(), l);
        assert_eq!(path(Path::new("install"), &l.id), Some(PathBuf::from("install/apps/calculator.launch")));
    }

    #[test]
    fn installed_loader_finds_its_own_folder() {
        let temp = std::env::temp_dir().join(format!("runner-record-{}", std::process::id()));
        let home = temp.join("install");
        let host = if cfg!(windows) { "host/makepad.exe" } else { "host/makepad" };
        let commit = "0123456789abcdef0123456789abcdef01234567";
        for name in ["src", commit, "bad"] {
            let source = home.join("cache/loader").join(name);
            std::fs::create_dir_all(&source).unwrap();
            for target in [home.join("target/loader").join(name), source.join("target")] {
                let exe = target.join(host);
                std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
                std::fs::write(&exe, []).unwrap();
                assert_eq!(loader_source(&exe, &home), (name != "bad").then(|| source.canonicalize().unwrap()), "{}", exe.display());
            }
        }
        let checkout = temp.join("checkout/target").join(host);
        std::fs::create_dir_all(checkout.parent().unwrap()).unwrap();
        std::fs::write(&checkout, []).unwrap();
        assert_eq!(loader_source(&checkout, &home), None);

        use makepad_loader_switch::{begin_code_switch, begin_switch, confirm_boot, write_trial, Lock, TRIAL_ENV};
        struct RestoreMarker(Option<std::ffi::OsString>);
        impl Drop for RestoreMarker {
            fn drop(&mut self) {
                match &self.0 {
                    Some(value) => std::env::set_var(TRIAL_ENV, value),
                    None => std::env::remove_var(TRIAL_ENV),
                }
            }
        }
        let _marker = RestoreMarker(std::env::var_os(TRIAL_ENV));
        std::env::remove_var(TRIAL_ENV);
        let root = home.join("cache/loader");
        let exe = home.join("target/loader").join(commit).join(host);
        let words = ["app".into(), "--home".into(), home.to_str().unwrap().into(), "runner".into()];
        let start = || crate::settle_installation(&words, Some(&exe));
        let record = |reader| record_for_app(&home, Some("runner"), None, Some(reader)).unwrap().unwrap();
        std::fs::write(root.join(commit).join(".built"), commit).unwrap();
        begin_switch(&Lock::acquire(&root).unwrap(), commit, "arg\tconfirmed").unwrap();
        let loader_trial = start();
        assert!(loader_trial.trial, "the new loader folder identifies a legacy trial without a marker");
        assert!(root.join("pending").is_file(), "the trial loader skips settlement even with a free switch lock");
        assert_eq!(record(loader_trial).args, ["confirmed"], "the new loader resolves its own record");

        let watcher = Lock::acquire(&root).unwrap();
        confirm_boot(&watcher).unwrap();
        let token = write_trial(&watcher).unwrap();
        begin_code_switch(&watcher, commit, "arg\ttrial").unwrap();
        for (marker, expected) in [(None, "confirmed"), (Some(token.as_str()), "trial"), (Some("stale"), "confirmed")] {
            match marker {
                Some(value) => std::env::set_var(TRIAL_ENV, value),
                None => std::env::remove_var(TRIAL_ENV),
            }
            let reader = start();
            std::env::remove_var(TRIAL_ENV);
            assert_eq!(record(reader).args, [expected], "use the identity from settlement for marker {marker:?}");
            assert!(root.join("pending").is_file(), "a read leaves the live switch pending");
        }
        drop(watcher);
        assert_eq!(record(start()).args, ["confirmed"], "an ordinary start recovers after the watcher exits");
        assert!(!root.join("pending").exists() && root.join("rolled-back").is_file(), "the ordinary loader settled the switch");
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn the_runner_boots_o3_only_and_ahead() {
        fn checkout() -> Option<Launch> {
            Some(Launch { id: "runner".into(), args: vec!["run".into(), "--quiet".into(), "makepad-runner".into()], ..Launch::default() })
        }
        let var = |k: &str, v: &str| (k.to_string(), v.to_string());
        let home = std::env::temp_dir().join(format!("runner-boot-{}", std::process::id()));
        let runner = record_for_app(&home, None, Some(checkout), Some(RunnerStart { dir: None, trial: false })).unwrap().unwrap();
        assert_eq!(runner.env, [var("RELAX_O3_ONLY", "1"), var("RELAX_AHEAD_O3", "1")]);
        assert_eq!(runner.args, ["run", "--quiet", "makepad-runner"], "its words are its record's");
        let own = runner_boot(Launch { env: vec![var("RELAX_O3_ONLY", "0")], ..checkout().unwrap() });
        assert_eq!(own.env, [var("RELAX_O3_ONLY", "0"), var("RELAX_AHEAD_O3", "1")], "a record's own setting stays");
        // an app runs as the record the Runner wrote for it says
        std::fs::create_dir_all(dir(&home)).unwrap();
        std::fs::write(dir(&home).join("calc.launch"), "arg\trun\narg\tcalc\n").unwrap();
        assert!(record_for_app(&home, Some("calc"), None, None).unwrap().unwrap().env.is_empty());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn app_words_name_a_home() {
        let w = |s: &[&str]| s.iter().map(|a| a.as_bytes().to_vec()).collect::<Vec<_>>();
        assert_eq!(app_words(&w(&["makepad", "app", "calculator"])).unwrap(), (None, "calculator".into(), 3));
        let (home, id, at) = app_words(&w(&["makepad", "app", "--home", "C:\\Users\\A B\\makepad-runner", "runner", "--", "x"])).unwrap();
        assert_eq!((home, id.as_str(), at), (Some(PathBuf::from("C:\\Users\\A B\\makepad-runner")), "runner", 5));
        assert!(app_words(&w(&["makepad", "app"])).is_err());
        assert!(app_words(&w(&["makepad", "app", "--home", "/h"])).is_err(), "a home without an id");
        assert!(app_words(&w(&["makepad", "app", "--home", "", "runner"])).is_err(), "an empty home");
    }

    #[test]
    fn refuses() {
        assert!(parse("x", "title\tX\n").is_err());
        assert!(parse("x", "arg\trun\nbogus\tv\n").is_err());
        assert!(parse("x", "env\tnovalue\narg\trun\n").is_err());
        // a grant is the person's word on the command line, never a record's; the program's own
        // words after `--` are its own
        let e = parse("x", "arg\trun\narg\t--allow-c\narg\tapp\n").unwrap_err();
        assert!(e.contains("line 2: `--allow-c` is a grant"), "{e}");
        assert!(parse("x", "arg\trun\narg\t--allow-module-fuel=9\narg\tapp\n").is_err());
        assert!(parse("x", "arg\trun\narg\tapp\narg\t--\narg\t--allow-c\n").is_ok());
        assert!(!valid_id("../etc"));
        assert!(!valid_id(""));
        assert!(valid_id("stage_2-x"));
    }
}
