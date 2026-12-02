//! The file access an app requests at launch and the lock the OS actually applied.

use crate::{makepad_live_id::LiveId, Cx};
use std::{fs::File, path::PathBuf, sync::{Arc, Mutex, OnceLock}};
#[cfg(unix)]
use makepad_script::makepad_micro_serde::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(unix, derive(SerJson, DeJson))]
pub enum Access {
    Read,
    ReadWrite,
    ReadExec,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathRule {
    pub path: PathBuf,
    pub access: Access,
    pub sockets: bool,
    pub why: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skipped {
    pub rule: PathRule,
    pub reason: SkipReason,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkipReason {
    Missing,
    LinkInWritable { root: PathBuf },
    LinkChanged,
}

impl Skipped {
    pub fn sentence(&self) -> String {
        let path = self.rule.path.display();
        match &self.reason {
            SkipReason::Missing => format!("{path} was not there at startup."),
            SkipReason::LinkInWritable { root } =>
                format!("{path} passes through a link in a writable folder ({}).", root.display()),
            SkipReason::LinkChanged => format!("A link in {path} changed while preparing the file lock."),
        }
    }
}

/// A pre-registered program, its argument template, and its own filesystem rules.
#[derive(Clone, Debug)]
pub struct ChildProfile {
    pub name: &'static str,
    pub program: PathBuf,
    pub argv: Vec<Arg>,
    pub rules: Vec<PathRule>,
    pub confirm: Option<&'static str>,
}

#[derive(Clone, Debug)]
pub enum Arg { Fixed(String), Token, SshTarget }

#[cfg(not(target_arch = "wasm32"))]
pub use makepad_hal::confine::valid_ssh_target;

#[derive(Clone, Debug, Default)]
pub struct ConfineRules {
    pub app: &'static str,
    /// A missing ReadWrite path requested by the app is created as a private folder before locking.
    pub paths: Vec<PathRule>,
    pub temp: Option<PathBuf>,
    pub microphone: bool,
    pub camera: bool,
    pub screen_capture: bool,
    pub children: Vec<ChildProfile>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockState {
    Locked { mechanism: &'static str, level: u32, runtime_roots: bool },
    NotLocked(NotLocked),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotLocked {
    NotAsked,
    TurnedOffAtLaunch,
    Unsupported(String),
    Refused(String),
    Incomplete(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub path: PathBuf,
    pub access: Access,
}

/// A chosen file or directory. Clones share the same open descriptor and offset.
#[derive(Clone, Debug)]
pub struct BrokeredFile {
    pub name: String,
    pub file: Arc<File>,
}

impl PartialEq for BrokeredFile {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && Arc::ptr_eq(&self.file, &other.file)
    }
}

impl Eq for BrokeredFile {}

/// Clones share one transfer of the run and its open pipe ends.
#[derive(Clone, Debug)]
pub struct ChildHandle(Arc<Mutex<Option<ChildRun>>>);

impl ChildHandle {
    #[cfg(any(unix, windows))]
    fn new(run: ChildRun) -> Self { Self(Arc::new(Mutex::new(Some(run)))) }

    pub fn take(&self) -> Option<ChildRun> { self.0.lock().unwrap().take() }
}

impl PartialEq for ChildHandle {
    fn eq(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
}
impl Eq for ChildHandle {}

/// The worker owns these pipes. Take and drop stdin to send EOF. Drain piped
/// output while the program runs. Dropping an unfinished run terminates it.
#[derive(Debug)]
pub struct ChildRun {
    pub stdin: Option<File>,
    pub stdout: Option<File>,
    pub stderr: Option<File>,
    completion: ChildCompletion,
}

#[derive(Debug)]
enum ChildCompletion {
    #[cfg(unix)]
    Broker { status: File, _lifeline: File },
    #[cfg(any(unix, windows))]
    Local(native::LocalChild),
}

impl ChildRun {
    /// Blocks until the program exits. Call only on a worker thread.
    /// A normal exit returns its code. A signal or setup failure returns a diagnostic.
    pub fn wait(mut self) -> Result<i32, String> {
        drop(self.stdin.take());
        match self.completion {
            #[cfg(unix)]
            ChildCompletion::Broker { mut status, _lifeline } => {
                use std::io::Read;
                let mut text = String::new();
                status.read_to_string(&mut text).map_err(|e| e.to_string())?;
                let line = text.strip_suffix('\n').ok_or("The child status line is incomplete.")?;
                if let Some(n) = line.strip_prefix("exit ") {
                    return n.parse::<u8>().map(i32::from).map_err(|_| "The child exit code is malformed.".into());
                }
                if let Some(n) = line.strip_prefix("signal ").and_then(|n| n.parse::<i32>().ok()) {
                    return Err(format!("The child was killed by signal {n}."));
                }
                Err(line.strip_prefix("failed ").filter(|s| !s.is_empty()).unwrap_or("The child status is malformed.").into())
            }
            #[cfg(any(unix, windows))]
            ChildCompletion::Local(child) => child.wait(),
        }
    }
}

#[derive(Debug)]
pub enum BrokerRequest {
    /// Ask once for the whole drop when the app is locked.
    OpenDropped { id: LiveId, paths: Vec<PathBuf> },
    GrantFolder { id: LiveId, access: Access },
    RevokeGrant { id: LiveId, path: PathBuf },
    RunChild { id: LiveId, profile: &'static str, tokens: Vec<String>, cwd: Option<PathBuf> },
    OpenPermissionSettings { id: LiveId, permission: crate::permission::Permission },
    RestartUnlocked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfineAction {
    Files { id: LiveId, files: Vec<BrokeredFile> },
    Grants { id: LiveId, changed: bool },
    Child { id: LiveId, run: ChildHandle },
    /// The broker acknowledged the restart. The app can now take its normal quit path.
    Restart,
    Failed { id: LiveId, why: String },
}

fn open_dropped(id: LiveId, paths: Vec<PathBuf>, mut post: impl FnMut(ConfineAction)) {
    let mut files = Vec::new();
    for path in paths {
        match File::open(&path) {
            Ok(file) => files.push(BrokeredFile {
                name: path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned(),
                file: Arc::new(file),
            }),
            Err(error) => post(ConfineAction::Failed { id, why: format!("{}: {error}", path.display()) }),
        }
    }
    post(ConfineAction::Files { id, files });
}

impl BrokerRequest {
    fn id(&self) -> LiveId {
        match self {
            Self::OpenDropped { id, .. } | Self::GrantFolder { id, .. } | Self::RevokeGrant { id, .. } | Self::RunChild { id, .. } | Self::OpenPermissionSettings { id, .. } => *id,
            Self::RestartUnlocked => LiveId(0),
        }
    }

    fn unlocked(self) -> Result<Self, ConfineAction> {
        match self {
            Self::OpenDropped { .. } | Self::RunChild { .. } => Ok(self),
            _ => Err(ConfineAction::Failed { id: self.id(), why: "The file lock is off, so grants do not apply.".into() }),
        }
    }
}

impl Cx {
    pub fn confine_request(&mut self, request: BrokerRequest) {
        if let BrokerRequest::OpenPermissionSettings { permission, .. } = &request {
            if !self.script_data.std.has_grant(permission.host_grant()) { return; }
        }
        #[cfg(unix)]
        if state().is_locked() {
            delivery::request(self, &request);
            return;
        }
        let request = match request.unlocked() {
            Ok(request) => request,
            Err(action) => return Cx::post_action(action),
        };
        let id = request.id();
        #[cfg(any(unix, windows))]
        let spawner = self.thread_spawner();
        // File opens and program launches can wait on disk or a mounted volume.
        match self.task_pool().submit_internal(crate::thread::Class::Background, move || match request {
            BrokerRequest::OpenDropped { paths, .. } => open_dropped(id, paths, Cx::post_action),
            #[cfg(any(unix, windows))]
            BrokerRequest::RunChild { profile, tokens, cwd, .. } => {
                let children = REPORT.get().map_or(&[][..], |(_, r)| r.children.as_slice());
                Cx::post_action(native::run_child(id, children, profile, &tokens, cwd.as_deref(), &spawner));
            }
            #[cfg(not(any(unix, windows)))]
            BrokerRequest::RunChild { .. } => Cx::post_action(ConfineAction::Failed {
                id, why: "This platform cannot run a child program.".into(),
            }),
            _ => unreachable!(),
        }) {
            Ok(task) => task.detach(),
            Err(error) => Cx::post_action(ConfineAction::Failed { id, why: error.to_string() }),
        }
    }
}

impl LockState {
    pub(crate) fn is_locked(&self) -> bool { matches!(self, Self::Locked { .. }) }
}

#[derive(Default)]
struct Prepared {
    paths: Vec<PathRule>,
    skipped: Vec<Skipped>,
    #[cfg(not(target_arch = "wasm32"))]
    runtime_roots: bool,
    #[cfg(not(target_arch = "wasm32"))]
    diagnostic: Option<String>,
    #[cfg(not(target_arch = "wasm32"))]
    temp: Option<PathBuf>,
    #[cfg(not(target_arch = "wasm32"))]
    protected: Vec<PathBuf>,
    #[cfg(not(target_arch = "wasm32"))]
    grants_file: PathBuf,
    #[cfg(not(target_arch = "wasm32"))]
    children: Vec<native::RegisteredChild>,
    #[cfg(not(target_arch = "wasm32"))]
    inherited_children: Vec<(String, Option<String>)>,
}

static REPORT: OnceLock<(LockState, Prepared)> = OnceLock::new();
static NOT_ASKED: LockState = LockState::NotLocked(NotLocked::NotAsked);

pub fn state() -> &'static LockState {
    REPORT.get().map_or(&NOT_ASKED, |(state, _)| state)
}

pub fn rules() -> &'static [PathRule] {
    REPORT.get().map_or(&[], |(_, report)| &report.paths)
}

pub fn skipped() -> &'static [Skipped] {
    REPORT.get().map_or(&[], |(_, report)| &report.skipped)
}

pub fn grants() -> Result<Vec<Grant>, String> {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some((_, report)) = REPORT.get() {
        return native::read_grants(&report.grants_file);
    }
    Ok(Vec::new())
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn diagnostic() -> Option<&'static str> {
    REPORT.get()?.1.diagnostic.as_deref()
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn child_profiles() -> impl Iterator<Item = (&'static str, Option<&'static str>)> {
    REPORT.get().into_iter().flat_map(|(_, r)| r.child_profiles())
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::enter;

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;
    use makepad_hal::confine as wire;
    use std::{env, fs, io, path::Path};
    #[cfg(any(unix, windows))]
    use crate::thread::{ThreadOptions, ThreadSpawner};

    pub(super) fn read_grants(file: &Path) -> Result<Vec<Grant>, String> {
        if file.as_os_str().is_empty() { return Ok(Vec::new()); }
        match fs::metadata(file) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("the grants file {}: {e}", file.display())),
            Ok(info) => {
                if !info.is_file() {
                    return Err(format!("the grants file {} must be a regular file", file.display()));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if info.nlink() != 1 {
                        return Err(format!("the grants file {} has another directory entry", file.display()));
                    }
                }
            }
        }
        let bytes = fs::read(file).map_err(|e| format!("the grants file {}: {e}", file.display()))?;
        let mut grants = Vec::new();
        for (index, row) in bytes.split_inclusive(|&b| b == b'\n').enumerate() {
            let bad = |why| format!("the grants file {}, line {}: {why}", file.display(), index + 1);
            let row = std::str::from_utf8(row).map_err(|_| bad("expected UTF-8"))?;
            let row = row.strip_suffix('\n').unwrap_or(row);
            let row = row.strip_suffix('\r').unwrap_or(row);
            let (access, path) = match row.split_once(':') {
                Some(("r", path)) => (Access::Read, path),
                Some(("w", path)) => (Access::ReadWrite, path),
                _ => return Err(bad("expected r:<path> or w:<path>")),
            };
            if path.contains('\0') || !Path::new(path).is_absolute() {
                return Err(bad("expected an absolute path without NUL"));
            }
            grants.push(Grant { path: path.into(), access });
        }
        Ok(grants)
    }

    fn absolute(path: &Path) -> Result<(), String> {
        if path.is_absolute() {
            Ok(())
        } else {
            Err(format!("expected an absolute path: {}", path.display()))
        }
    }

    fn path_error(path: &Path, error: io::Error) -> String {
        format!("{}: {error}", path.display())
    }

    // A missing grants file also needs protection. Resolve its existing ancestors so
    // that granting write access through a different spelling cannot enable its creation.
    fn destination(path: &Path) -> Result<PathBuf, String> {
        match fs::canonicalize(path) {
            Ok(path) => Ok(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if fs::symlink_metadata(path).is_ok() {
                    return Err(format!("{}: the grants location has a dangling link", path.display()));
                }
                let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                    return Err(path_error(path, e));
                };
                Ok(destination(parent)?.join(name))
            }
            Err(e) => Err(path_error(path, e)),
        }
    }

    // A writable link anywhere on the way to the file would let the process replace the
    // grants seen on its next launch. Protect the entry for each link as well as its target.
    fn protect_grants(path: &Path, protected: &mut Vec<PathBuf>) -> Result<PathBuf, String> {
        let file = destination(path)?;
        protected.push(file.clone());
        for component in path.ancestors() {
            match fs::symlink_metadata(component) {
                Ok(info) if info.is_symlink() => {
                    let parent = component.parent().ok_or("a grants location link needs a parent")?;
                    let parent = fs::canonicalize(parent).map_err(|e| path_error(parent, e))?;
                    let link = parent.join(component.file_name().ok_or("a grants location link needs a name")?);
                    if !protected.contains(&link) {
                        protected.push(link);
                        let target = fs::read_link(component).map_err(|e| path_error(component, e))?;
                        protect_grants(&parent.join(target), protected)?;
                    }
                }
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(path_error(component, e)),
                _ => {}
            }
        }
        Ok(file)
    }

    enum RuleError {
        Io(io::Error),
        WritableLink(PathBuf),
    }

    #[cfg(target_os = "macos")]
    use wire::macos::canonical_rule_path;
    #[cfg(not(target_os = "macos"))]
    use fs::canonicalize as canonical_rule_path;

    impl From<io::Error> for RuleError {
        fn from(error: io::Error) -> Self { Self::Io(error) }
    }

    // Inspect both the supplied components and the components of each link's
    // target. A trusted link may itself lead through an untrusted one.
    fn resolve_rule(
        path: &Path, writable: &[PathBuf], following: &mut Vec<PathBuf>,
    ) -> Result<PathBuf, RuleError> {
        use std::path::Component;
        let mut resolved = PathBuf::new();
        for component in path.components() {
            match component {
                Component::ParentDir => { resolved.pop(); }
                Component::Normal(name) => {
                    resolved.push(name);
                    if fs::symlink_metadata(&resolved)?.is_symlink() {
                        let parent = canonical_rule_path(resolved.parent().unwrap())?;
                        let link = parent.join(name);
                        if let Some(root) = writable.iter().find(|root| link.starts_with(root)) {
                            return Err(RuleError::WritableLink(root.clone()));
                        }
                        if following.contains(&link) {
                            return Err(io::Error::other("a path rule contains a link cycle").into());
                        }
                        let target = parent.join(fs::read_link(&link)?);
                        following.push(link);
                        resolved = resolve_rule(&target, writable, following)?;
                        following.pop();
                    }
                }
                _ => resolved.push(component),
            }
        }
        Ok(canonical_rule_path(&resolved)?)
    }

    fn create_private_dir(path: &Path) -> Result<(), String> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(path).map_err(|e| path_error(path, e))
    }

    fn create_grants_file(path: &Path) -> Result<(), String> {
        create_private_dir(path.parent().expect("grants file has a parent"))?;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(path) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(path_error(path, e)),
        }
    }

    fn private_temp(path: &Path) -> Result<(), String> {
        create_private_dir(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let info = fs::symlink_metadata(path).map_err(|e| path_error(path, e))?;
            if !info.is_dir() || info.permissions().mode() & 0o777 != 0o700 {
                return Err(format!("{}: expected a private directory with mode 0700", path.display()));
            }
        }
        Ok(())
    }

    /// The profile and any error are both captured at launch, even when the
    /// app's own lock is off. One invalid child cannot disable another lock.
    pub(super) struct RegisteredChild {
        profile: ChildProfile,
        error: Option<String>,
    }

    impl Prepared {
        pub(super) fn child_profiles(&self) -> impl Iterator<Item = (&str, Option<&str>)> {
            self.children.iter().map(|r| (r.profile.name, r.error.as_deref()))
                .chain(self.inherited_children.iter().map(|(name, error)| (name.as_str(), error.as_deref())))
        }
    }

    fn writable_paths(rules: &[PathRule]) -> impl Iterator<Item = PathBuf> + '_ {
        rules.iter().filter(|r| r.access == Access::ReadWrite).filter_map(|r| fs::canonicalize(&r.path).ok())
    }

    // On success the rule holds its canonical path; otherwise the reason it was left out.
    fn prepare_rule(rule: &mut PathRule, writable: &[PathBuf]) -> Result<Option<SkipReason>, String> {
        absolute(&rule.path)?;
        let reason = match resolve_rule(&rule.path, writable, &mut Vec::new()) {
            Ok(path) => { rule.path = path; return Ok(None) }
            Err(RuleError::WritableLink(root)) => SkipReason::LinkInWritable { root },
            #[cfg(target_os = "macos")]
            Err(RuleError::Io(e)) if e.raw_os_error() == Some(62) => SkipReason::LinkChanged,
            Err(RuleError::Io(e)) if e.kind() == io::ErrorKind::NotFound => SkipReason::Missing,
            Err(RuleError::Io(e)) => return Err(path_error(&rule.path, e)),
        };
        if reason != SkipReason::Missing {
            // A planted link means an earlier run was already compromised: never silent.
            crate::error!("[confine] {}", Skipped { rule: rule.clone(), reason: reason.clone() }.sentence());
        }
        Ok(Some(reason))
    }

    fn prepare_children(children: &[ChildProfile], writable: &[PathBuf], protected: &[PathBuf]) -> Vec<RegisteredChild> {
        children.iter().cloned().map(|mut profile| {
            let result = (|| {
                if profile.name.is_empty() || profile.name.contains('\0') ||
                    profile.confirm.is_some_and(|s| s.contains('\0')) ||
                    profile.argv.iter().any(|arg| matches!(arg, Arg::Fixed(s) if s.contains('\0'))) {
                    return Err("invalid child profile name, confirmation or fixed argument".into());
                }
                absolute(&profile.program)?;
                let writable: Vec<_> = writable.iter().cloned().chain(writable_paths(&profile.rules)).collect();
                profile.program = resolve_rule(&profile.program, &writable, &mut Vec::new()).map_err(|err| match err {
                    RuleError::Io(e) => path_error(&profile.program, e),
                    RuleError::WritableLink(root) => format!("the program is reached through a link inside {}", root.display()),
                })?;
                for mut rule in std::mem::take(&mut profile.rules) {
                    if prepare_rule(&mut rule, &writable)?.is_none() {
                        if rule.access == Access::ReadWrite && protected.iter().any(|p| p.starts_with(&rule.path)) {
                            return Err(format!("{} would allow writing the grants file", rule.path.display()));
                        }
                        profile.rules.push(rule);
                    }
                }
                Ok(())
            })();
            RegisteredChild { profile, error: result.err() }
        }).collect()
    }

    fn unlocked_report(request: &ConfineRules) -> Prepared {
        if request.children.is_empty() { return Prepared::default(); }
        let writable: Vec<_> = writable_paths(&request.paths).collect();
        Prepared { children: prepare_children(&request.children, &writable, &[]), ..Prepared::default() }
    }


    fn parse_runtime_roots(bytes: &[u8]) -> Result<Vec<PathRule>, String> {
        let mut rules = Vec::new();
        for row in bytes.split_inclusive(|&b| b == 0) {
            let row = row.strip_suffix(&[0]).ok_or("missing NUL terminator in developer run roots")?;
            let (access, path) = match row {
                [b'r', b':', path @ ..] => (Access::Read, path),
                [b'w', b':', path @ ..] => (Access::ReadWrite, path),
                [b'x', b':', path @ ..] => (Access::ReadExec, path),
                _ => return Err("expected r:, w:, or x: in developer run roots".into()),
            };
            #[cfg(unix)]
            let path = Path::new(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(path));
            #[cfg(not(unix))]
            let path = Path::new(std::str::from_utf8(path).map_err(|e| e.to_string())?);
            absolute(path)?;
            rules.push(PathRule { path: path.to_owned(), access, sockets: false, why: "developer run" });
        }
        Ok(rules)
    }

    fn runtime_roots() -> Result<Vec<PathRule>, String> {
        #[cfg(any(unix, windows))]
        {
            let hook = crate::cx::relax_host_symbol(c"relax_confine_roots");
            if !hook.is_null() {
                type Roots = unsafe extern "C" fn(*mut u8, usize) -> usize;
                // The loader writes complete rows only when the caller's buffer fits.
                let read = unsafe { std::mem::transmute::<*mut std::ffi::c_void, Roots>(hook) };
                let mut bytes = Vec::new();
                loop {
                    let needed = unsafe { read(bytes.as_mut_ptr(), bytes.len()) };
                    if needed <= bytes.len() {
                        return parse_runtime_roots(&bytes[..needed]);
                    }
                    bytes.resize(needed, 0);
                }
            }
        }
        Ok(Vec::new())
    }

    fn prepare<'a>(
        request: &ConfineRules, home: &Path, os_writable: &[PathBuf], runtime: Vec<PathRule>,
        manifest_dirs: impl IntoIterator<Item = &'a Path>,
    ) -> Result<Prepared, String> {
        absolute(home)?;
        if Path::new(request.app).file_name() != Some(request.app.as_ref()) {
            return Err("the grants file needs a single app name".into());
        }
        let file = home.join("confine").join(format!("{}.grants", request.app));
        let mut protected = Vec::new();
        let grants_file = protect_grants(&file, &mut protected)?;
        let mut replacement = grants_file.as_os_str().to_owned();
        replacement.push(".new");
        protected.push(replacement.into());
        let grants = read_grants(&file)?;
        let mut paths = request.paths.clone();
        let own_count = paths.len();
        paths.extend(grants.iter().map(|g| PathRule {
            path: g.path.clone(), access: g.access, sockets: false, why: "user grant",
        }));
        let grants_index = paths.len();
        paths.push(PathRule {
            path: file, access: Access::Read, sockets: false, why: "grants file",
        });
        let temp = &request.temp;
        if let Some(path) = temp {
            paths.push(PathRule {
                path: path.clone(), access: Access::ReadWrite, sockets: false, why: "temporary files",
            });
        }
        let temp_index = temp.as_ref().map(|_| paths.len() - 1);
        let dirs: std::collections::BTreeSet<_> = manifest_dirs.into_iter().collect();
        for dir in dirs {
            let path = dir.join("resources");
            if path.is_dir() {
                paths.push(PathRule { path, access: Access::Read, sockets: false, why: "app resources" });
            }
        }
        let first_runtime = paths.len();
        paths.extend(runtime);
        for rule in &paths { absolute(&rule.path)?; }
        let writable_roots = || writable_paths(&paths).chain(os_writable.iter().cloned()).collect::<Vec<_>>();
        let existing = writable_roots();
        for (index, rule) in paths.iter().enumerate().take(first_runtime) {
            let is_temp = Some(index) == temp_index;
            if !is_temp && index != grants_index && (index >= own_count || rule.access != Access::ReadWrite) { continue }
            let missing = match resolve_rule(&rule.path, &existing, &mut Vec::new()) {
                Ok(_) => false,
                Err(RuleError::Io(e)) if e.kind() == io::ErrorKind::NotFound => true,
                _ => continue, // The reporting pass handles unsafe links and other errors.
            };
            if is_temp { private_temp(&rule.path)?; }
            else if missing && index == grants_index { create_grants_file(&grants_file)?; }
            else if missing { create_private_dir(&rule.path)?; }
        }
        // Newly created folders count when checking links in every class of rule.
        let writable = writable_roots();
        let mut report = Prepared { grants_file, protected, ..Prepared::default() };
        for (index, mut rule) in paths.into_iter().enumerate() {
            if let Some(reason) = prepare_rule(&mut rule, &writable)? {
                report.skipped.push(Skipped { rule, reason });
                continue;
            }
            if Some(index) == temp_index { report.temp = Some(rule.path.clone()); }
            if rule.access == Access::ReadWrite && report.protected.iter().any(|p| p.starts_with(&rule.path)) {
                return Err(format!("{} would allow writing the grants file for {}", rule.path.display(), request.app));
            }
            if !report.paths.contains(&rule) {
                report.paths.push(rule);
                report.runtime_roots |= index >= first_runtime;
            }
        }
        let writable: Vec<_> = report.paths.iter().filter(|r| r.access == Access::ReadWrite)
            .map(|r| r.path.clone()).chain(os_writable.iter().cloned()).collect();
        report.children = prepare_children(&request.children, &writable, &report.protected);
        Ok(report)
    }

    // An action can lose its last owner on the UI thread. Kill immediately and
    // hand the Child back to one long-lived reaper. A notification covers the
    // entire pending batch; the worker holds the queue lock only to take it.
    #[cfg(any(unix, windows))]
    struct Reaper {
        pending: Mutex<Vec<std::process::Child>>,
        ready: std::sync::Condvar,
    }

    #[cfg(any(unix, windows))]
    static REAPER: Reaper = Reaper { pending: Mutex::new(Vec::new()), ready: std::sync::Condvar::new() };

    #[cfg(any(unix, windows))]
    impl Reaper {
        fn start(spawner: &ThreadSpawner) -> Result<(), String> {
            static STARTED: Mutex<bool> = Mutex::new(false);
            let mut started = STARTED.lock().unwrap();
            if !*started {
                let opts = ThreadOptions { name: Some("makepad-child-reaper".into()), ..Default::default() };
                spawner.spawn_worker(opts, || loop {
                    let children = {
                        let pending = REAPER.pending.lock().unwrap();
                        let mut pending = REAPER.ready.wait_while(pending, |q| q.is_empty()).unwrap();
                        std::mem::take(&mut *pending)
                    };
                    for mut child in children { let _ = child.wait(); }
                }).map_err(|e| e.to_string())?.detach();
                *started = true;
            }
            Ok(())
        }
    }

    #[cfg(any(unix, windows))]
    #[derive(Debug)]
    pub(super) struct LocalChild(Option<std::process::Child>);

    #[cfg(any(unix, windows))]
    impl Drop for LocalChild {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                REAPER.pending.lock().unwrap().push(child);
                REAPER.ready.notify_one();
            }
        }
    }

    #[cfg(any(unix, windows))]
    impl LocalChild {
        pub(super) fn wait(mut self) -> Result<i32, String> {
            let status = self.0.as_mut().unwrap().wait().map_err(|e| e.to_string())?;
            self.0.take(); // reaped, including a signal exit
            if let Some(code) = status.code() { return Ok(code); }
            #[cfg(unix)]
            if let Some(n) = std::os::unix::process::ExitStatusExt::signal(&status) {
                return Err(format!("The child was killed by signal {n}."));
            }
            Err(format!("The child exited without a code: {status}"))
        }
    }

    #[cfg(any(unix, windows))]
    fn start_child(registered: &RegisteredChild, tokens: &[String], cwd: Option<&Path>, spawner: &ThreadSpawner)
        -> Result<ChildRun, String> {
        use std::process::{Command, Stdio};
        #[cfg(unix)]
        use std::os::fd::OwnedFd as Pipe;
        #[cfg(windows)]
        use std::os::windows::io::OwnedHandle as Pipe;

        let child = &registered.profile;
        if let Some(why) = &registered.error { return Err(format!("{}: {why}", child.name)); }
        let mut cmd = Command::new(&child.program);
        let mut tokens = tokens.iter();
        for arg in &child.argv {
            cmd.arg(match arg {
                Arg::Fixed(word) => word,
                Arg::Token | Arg::SshTarget => {
                    let token = tokens.next().ok_or("The child request is missing a token.")?;
                    let valid = if matches!(arg, Arg::SshTarget) { valid_ssh_target(token.as_bytes()) }
                        else { wire::valid_child_token(token.as_bytes()) };
                    if !valid { return Err("The child request contains an invalid token.".into()); }
                    token
                }
            });
        }
        if tokens.next().is_some() { return Err("The child request has extra tokens.".into()); }
        if let Some(cwd) = cwd {
            let bytes = cwd.as_os_str().as_encoded_bytes();
            let dotted = bytes.split(|b| *b == b'/' || (cfg!(windows) && *b == b'\\')).any(|p| p == b"." || p == b"..");
            if !cwd.is_absolute() || dotted { return Err("The child needs an absolute working directory without dot components.".into()); }
            let actual = fs::canonicalize(cwd).map_err(|e| path_error(cwd, e))?;
            if !child.rules.iter().any(|r| actual.starts_with(&r.path)) {
                return Err("The requested working directory is outside the child profile.".into());
            }
            // Match the broker's no-follow directory walk, including links
            // which point back inside an otherwise permitted root.
            for part in cwd.ancestors() {
                if fs::symlink_metadata(part).map_err(|e| path_error(part, e))?.is_symlink() {
                    return Err("A link redirects the child working directory.".into());
                }
            }
            cmd.current_dir(actual);
        }
        Reaper::start(spawner)?;
        let mut process = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().map_err(|e| path_error(&child.program, e))?;
        let stdin = File::from(Pipe::from(process.stdin.take().unwrap()));
        let stdout = File::from(Pipe::from(process.stdout.take().unwrap()));
        let stderr = File::from(Pipe::from(process.stderr.take().unwrap()));
        Ok(ChildRun { stdin: Some(stdin), stdout: Some(stdout), stderr: Some(stderr),
            completion: ChildCompletion::Local(LocalChild(Some(process))) })
    }

    #[cfg(any(unix, windows))]
    pub(super) fn run_child(id: LiveId, children: &[RegisteredChild], name: &str, tokens: &[String],
        cwd: Option<&Path>, spawner: &ThreadSpawner) -> ConfineAction {
        let result = children.iter().find(|r| r.profile.name == name)
            .ok_or_else(|| format!("The requested child profile {name} is unknown."))
            .and_then(|r| start_child(r, tokens, cwd, spawner));
        match result {
            Ok(run) => ConfineAction::Child { id, run: ChildHandle::new(run) },
            Err(why) => ConfineAction::Failed { id, why },
        }
    }

    fn path_bytes(path: &Path) -> Vec<u8> {
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            path.as_os_str().encode_wide().flat_map(u16::to_le_bytes).collect()
        }
        #[cfg(not(windows))]
        path.as_os_str().as_encoded_bytes().to_vec()
    }

    fn wire_rules(report: &Prepared, request: &ConfineRules) -> wire::Rules {
        let path_rule = |rule: &PathRule| {
            let access = match rule.access {
                Access::Read => wire::Access::Read,
                Access::ReadWrite => wire::Access::ReadWrite,
                Access::ReadExec => wire::Access::ReadExec,
            };
            wire::PathRule { path: path_bytes(&rule.path), access, sockets: rule.sockets }
        };
        let children = report.children.iter().map(|registered| {
            let child = &registered.profile;
            wire::ChildProfile {
                name: child.name.into(), program: path_bytes(&child.program), rules: child.rules.iter().map(path_rule).collect(),
                argv: child.argv.iter().map(|a| match a {
                    Arg::Fixed(s) => wire::Arg::Fixed(s.clone()), Arg::Token => wire::Arg::Token, Arg::SshTarget => wire::Arg::SshTarget,
                }).collect(),
                confirm: child.confirm.map(String::from), error: registered.error.clone(),
            }
        }).collect();
        wire::Rules { app: request.app.into(), paths: report.paths.iter().map(path_rule).collect(), children,
            microphone: request.microphone, camera: request.camera, screen_capture: request.screen_capture, grants: path_bytes(&report.grants_file),
            protected: report.protected.iter().map(|p| path_bytes(p)).collect() }
    }

    // An exec discards the process's OnceLock. Carry its diagnostic list alongside the
    // marker so a changed grants file cannot claim the inherited lock has new permissions.
    // Nothing from this record participates in the probe or in applying an OS rule.
    #[cfg(unix)]
    mod inherited_report {
        use super::*;
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};

        const KEY: &str = "MAKEPAD_CONFINE_REPORT";
        type Row = (Vec<u8>, Access, bool, String);

        #[derive(SerJson, DeJson)]
        enum SavedReason { Missing, LinkInWritable(Vec<u8>), LinkChanged }

        #[derive(SerJson, DeJson)]
        struct Saved {
            paths: Vec<Row>,
            skipped: Vec<(Row, SavedReason)>,
            children: Vec<(String, Option<String>)>,
            grants_file: Vec<u8>,
            runtime_roots: bool,
        }

        fn row(r: &PathRule) -> Row {
            (path_bytes(&r.path), r.access, r.sockets, r.why.to_string())
        }

        pub(super) fn encode(report: &Prepared) -> String {
            let saved = Saved {
                children: report.child_profiles().map(|(name, why)| (name.to_owned(), why.map(str::to_owned))).collect(),
                paths: report.paths.iter().map(row).collect(),
                skipped: report.skipped.iter().map(|entry| (row(&entry.rule), match &entry.reason {
                    SkipReason::Missing => SavedReason::Missing,
                    SkipReason::LinkChanged => SavedReason::LinkChanged,
                    SkipReason::LinkInWritable { root } => SavedReason::LinkInWritable(path_bytes(root)),
                })).collect(),
                grants_file: path_bytes(&report.grants_file),
                runtime_roots: report.runtime_roots,
            };
            saved.serialize_json()
        }

        pub(super) fn decode(json: &str) -> Option<Prepared> {
            let saved = Saved::deserialize_json_strict(json).ok()?;
            let path_rule = |(path, access, sockets, why): Row| PathRule {
                path: OsString::from_vec(path).into(), access, sockets,
                // The owning report lives for the lifetime of this process.
                why: Box::leak(why.into_boxed_str()),
            };
            Some(Prepared {
                inherited_children: saved.children,
                paths: saved.paths.into_iter().map(path_rule).collect(),
                skipped: saved.skipped.into_iter().map(|(row, reason)| Skipped {
                    rule: path_rule(row),
                    reason: match reason {
                        SavedReason::Missing => SkipReason::Missing,
                        SavedReason::LinkChanged => SkipReason::LinkChanged,
                        SavedReason::LinkInWritable(root) => SkipReason::LinkInWritable { root: OsString::from_vec(root).into() },
                    },
                }).collect(),
                runtime_roots: saved.runtime_roots,
                grants_file: OsString::from_vec(saved.grants_file).into(),
                ..Prepared::default()
            })
        }

        pub(super) fn save(report: &Prepared) {
            env::set_var(KEY, encode(report));
        }

        pub(super) fn read() -> Prepared {
            env::var(KEY).ok().and_then(|s| decode(&s)).unwrap_or_else(|| Prepared {
                diagnostic: Some("the inherited lock has no readable record of its path rules".into()),
                ..Prepared::default()
            })
        }
    }

    fn lock_state(state: wire::State, runtime_roots: bool) -> LockState {
        use wire::State;
        LockState::NotLocked(match state {
            State::Locked { mechanism: wire::Mechanism::Seatbelt, level, .. } => {
                return LockState::Locked { mechanism: "Seatbelt", level, runtime_roots };
            }
            State::NotAsked => NotLocked::NotAsked,
            State::TurnedOffAtLaunch => NotLocked::TurnedOffAtLaunch,
            State::Unsupported(s) => NotLocked::Unsupported(s),
            State::Refused(s) => NotLocked::Refused(s),
            State::Incomplete(s) => NotLocked::Incomplete(s),
        })
    }

    #[doc(hidden)]
    pub fn enter(request: Option<ConfineRules>) {
        REPORT.get_or_init(|| {
            let Some(request) = request else { return (NOT_ASKED.clone(), Prepared::default()) };
            if let Some(state) = wire::launch_state() {
                #[cfg(unix)]
                if matches!(state, wire::State::Locked { .. }) {
                    let report = inherited_report::read();
                    return (lock_state(state, report.runtime_roots), report);
                }
                return (lock_state(state, false), unlocked_report(&request));
            }
            #[cfg(target_os = "macos")]
            let writable = match wire::macos::writable_roots() {
                Ok(roots) => roots,
                Err(why) => return (LockState::NotLocked(NotLocked::Refused(why)), unlocked_report(&request)),
            };
            #[cfg(not(target_os = "macos"))]
            let writable = [];
            #[cfg(not(relax))]
            let manifest_dirs = crate::app_meta::package_dir().is_none()
                .then(makepad_script::native_script_manifest_dirs)
                .into_iter().flatten().map(Path::new);
            #[cfg(relax)]
            let manifest_dirs = std::iter::empty();
            let report = match runtime_roots().and_then(|roots| prepare(&request, &crate::home::makepad_home(), &writable, roots, manifest_dirs)) {
                Ok(report) => report,
                Err(why) => return (LockState::NotLocked(NotLocked::Refused(why)), unlocked_report(&request)),
            };
            let answer = wire::confine_enter(&wire::encode(&wire_rules(&report, &request)));
            let state = lock_state(wire::decode(&answer).unwrap_or_else(wire::State::Refused), report.runtime_roots);
            if let LockState::Locked { .. } = state {
                #[cfg(unix)]
                inherited_report::save(&report);
                env::set_var("MAKEPAD_CONFINED", "1");
                if let Some(path) = &report.temp {
                    for key in ["TMPDIR", "TMP", "TEMP"] {
                        env::set_var(key, path);
                    }
                }
            }
            (state, report)
        });
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[cfg(all(not(relax), any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        #[test]
        fn confine_native_script_manifest_is_registered_before_ui() {
            // The platform crate links script modules; the test never evaluates one.
            assert!(makepad_script::native_script_manifest_dirs().any(|dir| dir == env!("CARGO_MANIFEST_DIR")),
                "the image initializer must register the platform manifest before UI registration");
        }

        struct Tree(PathBuf);
        impl Drop for Tree {
            fn drop(&mut self) {
                fs::remove_dir_all(&self.0).unwrap();
            }
        }

        #[test]
        fn confine_merges_paths_and_reads_grants() {
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let tree = Tree(env::temp_dir().join(format!("confine-{}-{stamp}", std::process::id())));
            fs::create_dir(&tree.0).unwrap();
            let root = fs::canonicalize(&tree.0).unwrap();
            let allowed = root.join("allowed");
            fs::create_dir_all(allowed.join("sub")).unwrap();
            #[cfg(unix)]
            let alias = {
                let alias = root.join("alias");
                std::os::unix::fs::symlink(&allowed, &alias).unwrap();
                alias
            };
            #[cfg(not(unix))]
            let alias = allowed.clone();
            let home = root.join("state");
            let file = home.join("confine/test.grants");
            assert!(read_grants(&file).unwrap().is_empty(), "an absent grants file has no grants");
            let first = prepare(&ConfineRules { app: "test", ..Default::default() }, &home, &[], Vec::new(), []).unwrap();
            assert!(fs::read(&file).unwrap().is_empty(), "first launch creates an empty grants file");
            assert!(first.paths.contains(&PathRule { path: file.clone(), access: Access::Read, sockets: false, why: "grants file" }));
            assert!(!first.skipped.iter().any(|s| s.rule.path == file), "the grants file is available under the first lock");
            assert_eq!(read_grants(&first.grants_file), Ok(Vec::new()));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(fs::metadata(home.join("confine")).unwrap().permissions().mode() & 0o777, 0o700);
                assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
            }
            let deleted_grant = root.join("deleted-grant");
            fs::write(&file, format!("r:{}\nw:{}\r\nw:{}\n", allowed.display(), allowed.join("sub").display(), deleted_grant.display())).unwrap();
            let mut actions = Vec::new();
            let missing_drop = root.join("missing-drop");
            open_dropped(LiveId(13), vec![missing_drop.clone(), file.clone()], |action| actions.push(action));
            assert!(matches!(&actions[..], [ConfineAction::Failed { id: LiveId(13), why }, ConfineAction::Files { id: LiveId(13), files }]
                if why.contains(&*missing_drop.to_string_lossy()) && files.len() == 1 && files[0].name == "test.grants"),
                "an unlocked drop names each failed path and delivers the files it opened");
            let rule = PathRule { path: alias.join("sub/.."), access: Access::ReadExec, sockets: true, why: "app files" };
            let missing = PathRule { path: root.join("missing"), access: Access::Read, ..rule.clone() };
            let fresh = PathRule { path: root.join("fresh/home"), access: Access::ReadWrite, sockets: false, why: "app home" };
            let temp = fresh.path.join("local/tmp");
            let request = ConfineRules {
                app: "test", paths: vec![rule.clone(), missing.clone(), fresh.clone()], temp: Some(temp.clone()), microphone: true, camera: false, screen_capture: false, children: vec![ChildProfile {
                    name: "test", program: env::current_exe().unwrap(), argv: vec![Arg::Token],
                    rules: vec![rule.clone(), missing.clone()], confirm: Some("Run with"),
                }, ChildProfile {
                    name: "invalid", program: root.join("missing-program"), argv: vec![], rules: vec![], confirm: None,
                }],
            };
            let mut rows = Vec::new();
            for prefix in [b'r', b'w', b'x'] {
                rows.extend_from_slice(&[prefix, b':']);
                rows.extend_from_slice(allowed.as_os_str().as_encoded_bytes());
                rows.push(0);
            }
            let roots = parse_runtime_roots(&rows).unwrap();
            assert_eq!(roots.iter().map(|r| r.access).collect::<Vec<_>>(), [Access::Read, Access::ReadWrite, Access::ReadExec]);
            assert!(roots.iter().all(|r| r.path == allowed && r.why == "developer run" && !r.sockets));
            assert!(parse_runtime_roots(&rows[..rows.len()-1]).unwrap_err().contains("terminator"));
            rows.extend_from_slice(b"z:/unexpected\0");
            assert!(parse_runtime_roots(&rows).unwrap_err().contains("expected r:, w:, or x:"));
            let skipped_root = PathRule { path: root.join("missing-runtime"), access: Access::ReadWrite, ..roots[0].clone() };
            let resource_dirs = [root.join("crate-a"), root.join("crate-b")];
            let resource_folders = resource_dirs.each_ref().map(|dir| dir.join("resources"));
            for folder in &resource_folders { fs::create_dir_all(folder).unwrap(); }
            let manifests = [resource_dirs[0].as_path(), &resource_dirs[1], &resource_dirs[0], &allowed];
            let report = prepare(&request, &home, &[], roots, manifests).unwrap();
            let resources: Vec<_> = report.paths.iter().filter(|r| r.why == "app resources").cloned().collect();
            assert_eq!(resources, resource_folders.map(|path| PathRule { path, access: Access::Read, sockets: false, why: "app resources" }),
                "only existing resources folders are granted, once each, read-only and without sockets");
            assert!(report.paths.contains(&fresh), "the app home is writable on the very first launch");
            assert!(fresh.path.is_dir() && !missing.path.exists() && !deleted_grant.exists(),
                "first launch creates the app's writable folder and leaves absent reads and grants alone");
            let skipped_only = prepare(&request, &home, &[], vec![skipped_root.clone()], []).unwrap();
            assert!(!skipped_only.runtime_roots && !skipped_root.path.exists(), "a missing runtime path grants no access");
            assert!(report.runtime_roots, "an existing runtime path contributes to the lock");
            assert_eq!(report.paths[0], PathRule { path: allowed.clone(), ..rule }, "canonicalisation resolves aliases and ..");
            assert_eq!(report.skipped, [
                Skipped { rule: missing, reason: SkipReason::Missing },
                Skipped { rule: PathRule { path: deleted_grant.clone(), access: Access::ReadWrite, sockets: false, why: "user grant" }, reason: SkipReason::Missing },
            ], "only the missing read and the deleted grant are skipped");
            use std::io::Write;
            writeln!(fs::OpenOptions::new().append(true).open(&file).unwrap(), "r:{}", fresh.path.display()).unwrap();
            assert_eq!(read_grants(&report.grants_file).unwrap(), [
                Grant { path: allowed.clone(), access: Access::Read },
                Grant { path: allowed.join("sub"), access: Access::ReadWrite },
                Grant { path: deleted_grant, access: Access::ReadWrite },
                Grant { path: fresh.path.clone(), access: Access::Read },
            ], "the current list includes grants written after preparation");
            assert!(!report.paths.iter().any(|r| r.why == "user grant" && r.path == fresh.path),
                "a later grant does not change the running rules");
            assert!(report.paths.iter().any(|r| r.path == allowed.join("sub") && r.access == Access::ReadWrite), "a grant becomes an effective rule");
            assert!(report.paths.iter().any(|r| r.path == file && r.access == Access::Read), "the grants file itself is readable");
            assert!(temp.is_dir() && report.paths.iter().any(|r| r.path == temp && r.access == Access::ReadWrite), "the created temp directory is writable");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(fs::metadata(&fresh.path).unwrap().permissions().mode() & 0o777, 0o700, "a new app home is private");
                assert_eq!(fs::metadata(temp).unwrap().permissions().mode() & 0o777, 0o700, "temporary files have a private directory");
            }
            let wire = wire_rules(&report, &request);
            assert_eq!(wire.children[0].rules, [wire::PathRule { path: path_bytes(&allowed), access: wire::Access::ReadExec, sockets: true }],
                "a child gets its own canonical rule and skips its missing path");
            assert!(wire.children[0].error.is_none() && wire.children[1].error.is_some(), "only the invalid child is disabled");
            assert_eq!(wire.grants, path_bytes(&file), "the broker gets the canonical grants destination");
            assert_eq!(wire::decode::<wire::Rules>(&wire::encode(&wire)).unwrap(), wire, "all rule fields survive the wire");
            #[cfg(unix)]
            {
                let snapshot = inherited_report::decode(&inherited_report::encode(&report)).unwrap();
                assert_eq!(snapshot.child_profiles().collect::<Vec<_>>(), report.child_profiles().collect::<Vec<_>>(),
                    "exec retains child profile names and preparation errors");
                assert!(snapshot.runtime_roots, "exec retains the applied runtime roots flag");
                assert_eq!((snapshot.paths, snapshot.skipped, &snapshot.grants_file), (report.paths, report.skipped, &report.grants_file),
                    "exec preserves the effective and skipped rules and the live grants file path");
                let rw = root.join("writable");
                fs::create_dir(&rw).unwrap();
                let link = rw.join("sub");
                std::os::unix::fs::symlink(&allowed, &link).unwrap();
                let indirect = root.join("trusted-link");
                std::os::unix::fs::symlink(&link, &indirect).unwrap();
                fs::write(&file, format!("r:{}\n", link.display())).unwrap();
                let mut mixed = request.clone();
                for (path, access) in [(rw.clone(), Access::ReadWrite), (link.clone(), Access::Read),
                    (indirect.clone(), Access::Read), (link.join("new-folder"), Access::ReadWrite)] {
                    mixed.paths.push(PathRule { path, access, sockets: false, why: "app files" });
                }
                let mixed = prepare(&mixed, &home, &[], Vec::new(), []).unwrap();
                let reason = SkipReason::LinkInWritable { root: rw.clone() };
                for why in ["app files", "user grant"] {
                    assert!(mixed.skipped.iter().any(|s| s.rule.path == link && s.rule.why == why && s.reason == reason),
                        "the redirected {why} keeps its original explanation and skip reason");
                }
                assert!(mixed.skipped.iter().any(|s| s.rule.path == indirect && s.reason == reason),
                    "a trusted link cannot hide a second link in a writable folder");
                assert!(mixed.skipped.iter().any(|s| s.rule.path == link.join("new-folder") && s.reason == reason)
                    && !allowed.join("new-folder").exists(), "creation respects the writable-link check");
                assert_eq!(inherited_report::decode(&inherited_report::encode(&mixed)).unwrap().skipped, mixed.skipped);
                assert!(mixed.paths.iter().any(|r| r.path == allowed && r.access == Access::ReadExec),
                    "an alias outside writable folders still resolves");
            }
            let mut invalid = request.clone();
            invalid.paths[0].path = "relative".into();
            assert!(prepare(&invalid, &home, &[], Vec::new(), []).err().unwrap().contains("absolute"), "relative rules are refused");
            let mut writable = request.clone();
            writable.paths[0].path = home.clone();
            writable.paths[0].access = Access::ReadWrite;
            assert!(prepare(&writable, &home, &[], Vec::new(), []).err().unwrap().contains("writing the grants file"), "an app cannot grant write access to its grants file");
            fs::write(&file, format!("r:{}\nw:relative\n", allowed.display())).unwrap();
            assert_eq!(read_grants(&report.grants_file).unwrap_err(),
                format!("the grants file {}, line 2: expected an absolute path without NUL", file.display()),
                "a malformed live edit reports the same offending row as startup");
            assert_eq!(prepare(&request, &home, &[], Vec::new(), []).err().unwrap(),
                format!("the grants file {}, line 2: expected an absolute path without NUL", file.display()),
                "a bad row refuses the entire request and identifies its line");
        }

        #[cfg(any(unix, windows))]
        #[test]
        fn confine_unlocked_child_checks_tokens_and_waits() {
            let request = ConfineRules { children: vec![ChildProfile {
                name: "test", program: env::current_exe().unwrap(), argv: vec![Arg::Fixed("--list".into()), Arg::Token],
                rules: vec![], confirm: None,
            }, ChildProfile {
                name: "target", program: env::current_exe().unwrap(), argv: vec![Arg::Fixed("--list".into()), Arg::Token, Arg::SshTarget],
                rules: vec![], confirm: None,
            }], ..Default::default() };
            let report = unlocked_report(&request);
            let id = LiveId(37);
            let spawner = ThreadSpawner::for_current_thread(1);
            let run = |tokens: &[String], cwd| run_child(id, &report.children, "test", tokens, cwd, &spawner);
            for (tokens, cwd, reason) in [
                (vec!["-flag".into()], None, "invalid token"),
                (vec![], None, "missing a token"),
                (vec!["help".into()], Some(request.children[0].program.parent().unwrap()), "outside"),
            ] {
                assert!(matches!(run(&tokens, cwd), ConfineAction::Failed { id: failed, why } if failed == id && why.contains(reason)),
                    "an unlocked child request must identify its {reason} error");
            }
            let listed = "confine_state_wire_round_trip";
            let with_target = |target: &str| run_child(id, &report.children, "target", &[listed.into(), target.into()], None, &spawner);
            for target in ["user@-alias", "alias:path", "-oProxyCommand=x", "a@b@c", "[:::]", "@alias"] {
                assert!(matches!(with_target(target), ConfineAction::Failed { id: failed, why } if failed == id && why.contains("invalid token")),
                    "invalid SSH destination {target} must be refused before launch");
            }
            for target in ["user@alias", "alias", "user@[::1]", "[::ffff:192.0.2.1]"] {
                let ConfineAction::Child { run, .. } = with_target(target) else { panic!("expected to launch for {target}") };
                let mut child = run.take().unwrap();
                use std::io::Read;
                let mut stdout = String::new();
                child.stdout.take().unwrap().read_to_string(&mut stdout).unwrap();
                assert_eq!(child.wait(), Ok(0), "{target}");
                assert!(stdout.contains(listed), "the plain token preceding the SSH destination reaches the program");
            }
            let action = run(&[listed.into()], None);
            let ConfineAction::Child { id: caller, run } = action else { panic!("expected an unlocked child: {action:?}") };
            assert_eq!(caller, id);
            let mut child = run.take().unwrap();
            drop(child.stdin.take());
            use std::io::Read;
            let mut stdout = String::new();
            let mut stderr = String::new();
            child.stdout.take().unwrap().read_to_string(&mut stdout).unwrap();
            child.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
            assert_eq!(child.wait(), Ok(0), "the unlocked run reports the program's exit code: {stderr}");
            assert!(stdout.contains(listed), "the program received the argument token: {stdout} {stderr}");
        }

        #[test]
        fn confine_wire_rules_round_trip_camera_screen() {
            for (camera, screen_capture) in [(false, false), (true, false), (false, true), (true, true)] {
                let request = ConfineRules { camera, screen_capture, ..Default::default() };
                let bytes = wire::encode(&wire_rules(&Prepared::default(), &request));
                let decoded: wire::Rules = wire::decode(&bytes).unwrap();
                assert_eq!((decoded.camera, decoded.screen_capture), (camera, screen_capture));
            }
        }

        #[test]
        fn confine_state_wire_round_trip() {
            use wire::State;
            for state in [
                State::Locked { mechanism: wire::Mechanism::Seatbelt, level: 1, runtime_roots: false },
                State::NotAsked, State::TurnedOffAtLaunch, State::Unsupported("unavailable".into()),
                State::Refused("invalid \"profile\"\n".into()), State::Incomplete("threads".into()),
            ] {
                let bytes = wire::encode(&state);
                assert_eq!(wire::decode::<State>(&bytes).unwrap(), state, "lock state and its diagnostic survive the wire");
                let mut trailing = bytes;
                trailing.extend_from_slice(b" null");
                assert!(wire::decode::<State>(&trailing).is_err(), "the wire rejects trailing JSON");
            }
        }
    }
}

#[cfg(unix)]
pub(crate) mod delivery {
    use super::*;
    use crate::{file_dialogs::{FileDialog, FileDialogAction}, os::DialogKind, thread::ThreadOptions};
    use makepad_hal::confine::{self as hal, wire};
    use std::{collections::{hash_map::Entry, HashMap}, os::{fd::FromRawFd, unix::ffi::OsStrExt}, sync::Mutex};

    const CLOSED: &str = "The file broker is no longer available.";

    // The opcode selects the broker operation. Its separate origin byte comes
    // back unchanged even when the opcode has been replaced by DONE or FAILED.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    #[repr(u8)]
    enum Origin {
        Open = wire::PICK_FILES,
        Folder = wire::PICK_FOLDER,
        Save = wire::PICK_SAVE,
        Drop = wire::OPEN_DROPPED,
        Grant = wire::GRANT_FOLDER,
        Revoke = wire::REVOKE_GRANT,
        Restart = wire::RESTART_UNLOCKED,
        Child = wire::RUN_CHILD,
        Settings = wire::OPEN_PERMISSION_SETTINGS,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    struct Caller { origin: Origin, id: LiveId }

    #[derive(Debug, PartialEq)]
    enum Reply {
        SettingsOpened,
        Dialog(FileDialogAction),
        Confine(ConfineAction),
    }

    impl Caller {
        fn header(self) -> Vec<u8> {
            let mut bytes = vec![self.origin as u8, self.origin as u8];
            bytes.extend_from_slice(&self.id.0.to_le_bytes());
            bytes
        }

        fn from_answer(bytes: &[u8]) -> Option<Self> {
            let origin = match *bytes.get(1)? {
                wire::PICK_FILES => Origin::Open,
                wire::PICK_FOLDER => Origin::Folder,
                wire::PICK_SAVE => Origin::Save,
                wire::OPEN_DROPPED => Origin::Drop,
                wire::GRANT_FOLDER => Origin::Grant,
                wire::REVOKE_GRANT => Origin::Revoke,
                wire::RESTART_UNLOCKED => Origin::Restart,
                wire::RUN_CHILD => Origin::Child,
                wire::OPEN_PERMISSION_SETTINGS => Origin::Settings,
                _ => return None,
            };
            let id = LiveId(u64::from_le_bytes(bytes.get(2..wire::HEADER)?.try_into().ok()?));
            Some(Self { origin, id })
        }

        fn decode(self, bytes: &[u8], files: Vec<File>) -> Result<Reply, String> {
            let body = bytes.get(wire::HEADER..).ok_or("The broker returned an incomplete answer.")?;
            let id = self.id;
            if bytes[0] == wire::FAILED {
                if body.is_empty() || body.contains(&0) || !files.is_empty() {
                    return Err("The broker returned a malformed failure.".into());
                }
                return Err(std::str::from_utf8(body).unwrap_or("The broker returned invalid failure text.").into());
            }
            let status = body.is_empty() && files.is_empty();
            match (self.origin, bytes[0]) {
                (Origin::Grant | Origin::Revoke, wire::DONE | wire::CHANGED) if status =>
                    Ok(Reply::Confine(ConfineAction::Grants { id, changed: bytes[0] == wire::CHANGED })),
                (Origin::Child, wire::DONE) if body.is_empty() => {
                    let [stdin, stdout, stderr, status, life]: [File; 5] = files.try_into()
                        .map_err(|_| "The child answer needs five pipe descriptors.")?;
                    let run = ChildRun { stdin: Some(stdin), stdout: Some(stdout), stderr: Some(stderr),
                        completion: ChildCompletion::Broker { status, _lifeline: life } };
                    Ok(Reply::Confine(ConfineAction::Child { id, run: ChildHandle::new(run) }))
                }
                (Origin::Settings, wire::DONE) if status => Ok(Reply::SettingsOpened),
                (Origin::Restart, wire::DONE) if status => Ok(Reply::Confine(ConfineAction::Restart)),
                (Origin::Drop, wire::DONE) => Ok(Reply::Confine(ConfineAction::Files { id, files: opened_files(body, files)? })),
                (Origin::Open | Origin::Save | Origin::Folder, wire::DONE) =>
                    Ok(Reply::Dialog(self.dialog_action(opened_files(body, files)?))),
                _ => Err("The broker returned an unexpected answer for this request.".into()),
            }
        }

        fn fail(self, why: String) {
            let id = self.id;
            match self.origin {
                Origin::Open | Origin::Save | Origin::Folder => {
                    crate::error!("File dialog {id:?}: {why}");
                    Cx::post_action(self.dialog_action(Vec::new()));
                }
                _ => Cx::post_action(ConfineAction::Failed { id, why }),
            }
        }

        fn dialog_action(self, files: Vec<BrokeredFile>) -> FileDialogAction {
            let id = self.id;
            if !files.is_empty() { return FileDialogAction::FileOpened { id, files }; }
            match self.origin {
                Origin::Folder => FileDialogAction::FolderCancelled,
                Origin::Save => FileDialogAction::SaveFileCancelled { id },
                _ => FileDialogAction::FileCancelled { id },
            }
        }
    }

    fn field(bytes: &mut Vec<u8>, value: &[u8]) -> Result<(), String> {
        if value.len() >= wire::CAPACITY - bytes.len() { return Err("The broker request is too long.".into()); }
        if value.contains(&0) { return Err("A broker request field contains NUL.".into()); }
        bytes.extend_from_slice(value);
        bytes.push(0);
        Ok(())
    }

    fn broker_caller(request: &BrokerRequest) -> Caller {
        let origin = match request {
            BrokerRequest::OpenDropped { .. } => Origin::Drop,
            BrokerRequest::GrantFolder { .. } => Origin::Grant,
            BrokerRequest::RevokeGrant { .. } => Origin::Revoke,
            BrokerRequest::RunChild { .. } => Origin::Child,
            BrokerRequest::OpenPermissionSettings { .. } => Origin::Settings,
            BrokerRequest::RestartUnlocked => Origin::Restart,
        };
        Caller { origin, id: request.id() }
    }

    fn broker_message(call: Caller, request: &BrokerRequest) -> Result<Vec<u8>, String> {
        let mut bytes = call.header();
        match request {
            BrokerRequest::OpenDropped { paths, .. } => {
                for path in paths { field(&mut bytes, path.as_os_str().as_bytes())?; }
            }
            BrokerRequest::GrantFolder { access, .. } => bytes.push(match access {
                Access::Read => b'r',
                Access::ReadWrite => b'w',
                Access::ReadExec => return Err("A folder grant allows reading or editing only.".into()),
            }),
            BrokerRequest::RevokeGrant { path, .. } => field(&mut bytes, path.as_os_str().as_bytes())?,
            BrokerRequest::RunChild { profile, tokens, cwd, .. } => {
                field(&mut bytes, profile.as_bytes())?;
                if cwd.as_ref().is_some_and(|p| p.as_os_str().is_empty()) {
                    return Err("The child working directory is empty.".into());
                }
                field(&mut bytes, cwd.as_deref().map_or(&[], |p| p.as_os_str().as_bytes()))?;
                for token in tokens { field(&mut bytes, token.as_bytes())?; }
            }
            BrokerRequest::OpenPermissionSettings { permission, .. } => {
                use crate::permission::Permission;
                match permission {
                    Permission::AudioInput | Permission::Camera | Permission::ScreenCapture => bytes.push(permission.hal_code() as u8),
                    _ => return Err("This permission has no settings pane.".into()),
                }
            }
            BrokerRequest::RestartUnlocked => {}
        }
        Ok(bytes)
    }

    pub(super) fn request(cx: &Cx, request: &BrokerRequest) {
        let call = broker_caller(request);
        submit(cx, call, broker_message(call, request));
    }

    fn dialog_caller(state: &LockState, kind: DialogKind, id: LiveId) -> Option<Caller> {
        if !state.is_locked() { return None; }
        let origin = match kind {
            DialogKind::SelectFile => Origin::Open,
            DialogKind::SaveFile => Origin::Save,
            DialogKind::SelectFolder | DialogKind::SaveFolder => Origin::Folder,
        };
        Some(Caller { origin, id })
    }

    fn dialog_message(call: Caller, settings: &FileDialog) -> Result<Vec<u8>, String> {
        let mut bytes = call.header();
        if call.origin == Origin::Open { bytes.push(settings.multiple as u8); }
        field(&mut bytes, settings.title.as_deref().unwrap_or_default().as_bytes())?;
        if call.origin == Origin::Save {
            field(&mut bytes, settings.filename.as_deref().unwrap_or_default().as_bytes())?;
        }
        Ok(bytes)
    }

    pub(crate) fn route_dialog(cx: &Cx, state: &LockState, kind: DialogKind, settings: &FileDialog) -> bool {
        let Some(call) = dialog_caller(state, kind, settings.id) else { return false };
        submit(cx, call, dialog_message(call, settings));
        true
    }

    fn opened_files(body: &[u8], files: Vec<File>) -> Result<Vec<BrokeredFile>, String> {
        if files.is_empty() && body.is_empty() { return Ok(Vec::new()); }
        let names = body.strip_suffix(&[0]).ok_or("The broker returned an incomplete file name.")?;
        let mut names = names.split(|b| *b == 0);
        let mut opened = Vec::with_capacity(files.len());
        for file in files {
            let name = names.next().filter(|s| !s.is_empty()).ok_or("The broker omitted a file name.")?;
            opened.push(BrokeredFile { name: String::from_utf8_lossy(name).into_owned(), file: Arc::new(file) });
        }
        if names.next().is_some() { return Err("The broker omitted a file descriptor.".into()); }
        Ok(opened)
    }

    #[derive(Default)]
    struct Pending {
        closed: bool,
        // LiveId(0) is a valid and commonly reused dialog id.
        calls: HashMap<Caller, usize>,
    }

    impl Pending {
        fn record(&mut self, call: Caller) -> bool {
            if self.closed { return false; }
            *self.calls.entry(call).or_default() += 1;
            true
        }

        fn finish(&mut self, call: Caller) -> bool {
            let Entry::Occupied(mut entry) = self.calls.entry(call) else { return false };
            *entry.get_mut() -= 1;
            if *entry.get() == 0 { entry.remove(); }
            true
        }

        fn close(&mut self) -> HashMap<Caller, usize> {
            self.closed = true;
            std::mem::take(&mut self.calls)
        }
    }

    fn pending() -> &'static Mutex<Pending> {
        static PENDING: OnceLock<Mutex<Pending>> = OnceLock::new();
        PENDING.get_or_init(|| Mutex::new(Pending::default()))
    }

    fn read_answers() {
        let (mut bytes, mut fds) = (Vec::new(), Vec::new());
        while hal::confine_recv(&mut bytes, &mut fds) {
            // Take ownership before decoding so every failure path closes the rights.
            let files = fds.drain(..).map(|fd| unsafe { File::from_raw_fd(fd) }).collect();
            let Some(call) = Caller::from_answer(&bytes) else { break };
            if pending().lock().unwrap().finish(call) {
                match call.decode(&bytes, files) {
                    Ok(Reply::SettingsOpened) => {}
                    Ok(Reply::Dialog(action)) => Cx::post_action(action),
                    Ok(Reply::Confine(action)) => Cx::post_action(action),
                    Err(why) => call.fail(why),
                }
            }
        }
        let outstanding = pending().lock().unwrap().close();
        for (call, count) in outstanding {
            for _ in 0..count { call.fail(CLOSED.into()); }
        }
    }

    fn submit(cx: &Cx, call: Caller, message: Result<Vec<u8>, String>) {
        let bytes = match message {
            Ok(bytes) => bytes,
            Err(why) => return call.fail(why),
        };
        static READER: OnceLock<Result<(), String>> = OnceLock::new();
        if let Err(why) = READER.get_or_init(|| {
            cx.thread_spawner().spawn_worker(
                ThreadOptions { name: Some("makepad-broker-reader".into()), ..Default::default() },
                read_answers,
            ).map(|worker| worker.detach()).map_err(|e| format!("Could not start the file broker reader: {e}"))
        }) {
            return call.fail(why.clone());
        }
        if !pending().lock().unwrap().record(call) {
            return call.fail(CLOSED.into());
        }
        // Registration precedes submission. If EOF races this send, exactly
        // one of the sender and reader takes responsibility for the failure.
        if !hal::confine_request(&bytes, &[]) && pending().lock().unwrap().finish(call) {
            call.fail(CLOSED.into());
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn file_dialog_routing_and_broker_wire_round_trip() {
            let state = LockState::Locked { mechanism: "Seatbelt", level: 1, runtime_roots: false };
            let id = LiveId(0x0102030405060708);
            let settings = FileDialog::new().set_id(id).set_title("Pick".into()).set_filename("draft".into()).set_multiple(true);
            for (kind, opcode, body, cancelled) in [
                (DialogKind::SelectFile, wire::PICK_FILES, &b"\x01Pick\0"[..], FileDialogAction::FileCancelled { id }),
                (DialogKind::SaveFile, wire::PICK_SAVE, &b"Pick\0draft\0"[..], FileDialogAction::SaveFileCancelled { id }),
                (DialogKind::SelectFolder, wire::PICK_FOLDER, &b"Pick\0"[..], FileDialogAction::FolderCancelled),
                (DialogKind::SaveFolder, wire::PICK_FOLDER, &b"Pick\0"[..], FileDialogAction::FolderCancelled),
            ] {
                assert!(dialog_caller(&LockState::NotLocked(NotLocked::NotAsked), kind, id).is_none(),
                    "an unlocked {kind:?} uses the existing panel");
                let call = dialog_caller(&state, kind, id).expect("locked dialog has a broker destination");
                let mut bytes = dialog_message(call, &settings).unwrap();
                assert_eq!(bytes[0], opcode);
                assert_eq!(&bytes[wire::HEADER..], body);
                bytes.truncate(wire::HEADER);
                bytes[0] = wire::DONE;
                let echoed = Caller::from_answer(&bytes).unwrap();
                assert_eq!(echoed, call);
                assert_eq!(echoed.decode(&bytes, vec![]).unwrap(), Reply::Dialog(cancelled));
                bytes.extend_from_slice(b"chosen\0");
                let Reply::Dialog(opened) = echoed.decode(&bytes, vec![File::open("/dev/null").unwrap()]).unwrap() else { panic!("expected dialog action") };
                assert_eq!(opened.id(), id);
                let FileDialogAction::FileOpened { files, .. } = opened else { panic!("expected opened file") };
                assert_eq!(files[0].name, "chosen");
                assert_eq!(files, files.clone(), "action clones share their open file");
            }

            let call = Caller { origin: Origin::Drop, id };
            let mut bytes = broker_message(call, &BrokerRequest::OpenDropped { id, paths: vec!["/one".into(), "/two".into()] }).unwrap();
            assert_eq!(bytes[0], wire::OPEN_DROPPED);
            assert_eq!(&bytes[wire::HEADER..], b"/one\0/two\0");
            bytes.truncate(wire::HEADER);
            bytes[0] = wire::FAILED;
            bytes.extend_from_slice(b"picker unavailable");
            assert_eq!(Caller::from_answer(&bytes), Some(call));
            assert_eq!(call.decode(&bytes, vec![]).unwrap_err(), "picker unavailable");
            bytes[0] = wire::DONE;
            bytes.truncate(wire::HEADER);
            bytes.extend_from_slice(b"one\0two\0");
            assert!(call.decode(&bytes, vec![]).is_err(), "names and descriptors must match");
            let Reply::Confine(ConfineAction::Files { files, .. }) = call.decode(&bytes,
                vec![File::open("/dev/null").unwrap(), File::open("/dev/null").unwrap()]).unwrap() else { panic!("expected drop files") };
            assert_eq!((&*files[0].name, &*files[1].name), ("one", "two"));
            let another = BrokeredFile { name: files[0].name.clone(), file: files[1].file.clone() };
            assert_ne!(files[0], another, "separate opens of the same item have distinct descriptor identities");
            assert!(broker_message(call, &BrokerRequest::OpenDropped { id, paths: vec![PathBuf::from("/bad\0path")] }).is_err(), "embedded NUL cannot introduce a second path");

            let request = BrokerRequest::RunChild { id, profile: "upload", tokens: vec!["a@b".into(), "file".into()], cwd: Some("/out".into()) };
            let call = broker_caller(&request);
            let mut bytes = broker_message(call, &request).unwrap();
            assert_eq!(&bytes[..2], &[wire::RUN_CHILD, wire::RUN_CHILD]);
            assert_eq!(&bytes[2..wire::HEADER], &id.0.to_le_bytes());
            assert_eq!(&bytes[wire::HEADER..], b"upload\0/out\0a@b\0file\0");
            bytes.truncate(wire::HEADER);
            bytes[0] = wire::DONE;
            assert_eq!(Caller::from_answer(&bytes), Some(call));
            assert!(call.decode(&bytes, vec![]).is_err(), "a child needs all five descriptors");
            {
                use std::{io::{Read, Write}, os::{fd::OwnedFd, unix::net::UnixStream}};
                let mut files = Vec::new();
                let mut peers = Vec::new();
                for _ in 0..wire::CHILD_PIPES.len() {
                    let (here, peer) = UnixStream::pair().unwrap();
                    files.push(File::from(OwnedFd::from(here)));
                    peers.push(peer);
                }
                let Reply::Confine(action) = call.decode(&bytes, files).unwrap() else { panic!("expected child action") };
                let ConfineAction::Child { id: caller, run } = action.clone() else { panic!("expected a run") };
                assert_eq!(caller, id);
                let mut child = run.take().unwrap();
                let ConfineAction::Child { run: original, .. } = &action else { unreachable!() };
                assert!(original.take().is_none(), "action clones transfer the run just once");
                child.stdin.take().unwrap().write_all(b"batch").unwrap();
                let mut sent = String::new();
                peers[0].read_to_string(&mut sent).unwrap();
                assert_eq!(sent, "batch", "taking and dropping stdin delivers EOF while the action lives");
                peers[3].write_all(b"exit 3\n").unwrap();
                peers[3].shutdown(std::net::Shutdown::Write).unwrap();
                assert_eq!(child.wait(), Ok(3));
                assert_eq!(peers[4].read(&mut [0]).unwrap(), 0, "consuming the run releases the lifeline");
            }

            use crate::permission::Permission;
            for (permission, code) in [(Permission::AudioInput, 0), (Permission::Camera, 1), (Permission::ScreenCapture, 5)] {
                let request = BrokerRequest::OpenPermissionSettings { id, permission };
                let call = broker_caller(&request);
                let mut bytes = broker_message(call, &request).unwrap();
                assert_eq!(&bytes[..2], &[wire::OPEN_PERMISSION_SETTINGS; 2]);
                assert_eq!(&bytes[wire::HEADER..], &[code]);
                bytes.truncate(wire::HEADER);
                bytes[0] = wire::DONE;
                assert_eq!(Caller::from_answer(&bytes), Some(call));
                assert_eq!(call.decode(&bytes, vec![]).unwrap(), Reply::SettingsOpened);
            }
            let unsupported = BrokerRequest::OpenPermissionSettings { id, permission: Permission::Location };
            assert!(broker_message(broker_caller(&unsupported), &unsupported).is_err());

            for (request, opcode, body) in [
                (BrokerRequest::GrantFolder { id, access: Access::Read }, 8, &b"r"[..]),
                (BrokerRequest::GrantFolder { id, access: Access::ReadWrite }, 8, &b"w"[..]),
                (BrokerRequest::RevokeGrant { id, path: "/folder".into() }, 9, &b"/folder\0"[..]),
                (BrokerRequest::RestartUnlocked, 11, &b""[..]),
            ] {
                let call = broker_caller(&request);
                let mut bytes = broker_message(call, &request).unwrap();
                let expected_id = if opcode == 11 { LiveId(0) } else { id };
                assert_eq!(&bytes[..2], &[opcode, opcode]);
                assert_eq!(&bytes[2..wire::HEADER], &expected_id.0.to_le_bytes());
                assert_eq!(&bytes[wire::HEADER..], body);
                bytes.truncate(wire::HEADER);
                bytes[0] = wire::DONE;
                assert_eq!(Caller::from_answer(&bytes), Some(call));
                let expected = if opcode == 11 { ConfineAction::Restart } else { ConfineAction::Grants { id, changed: false } };
                assert_eq!(call.decode(&bytes, vec![]).unwrap(), Reply::Confine(expected));
                bytes[0] = wire::CHANGED;
                if opcode == 11 {
                    assert!(call.decode(&bytes, vec![]).is_err(), "a restart cannot change a grant");
                } else {
                    assert_eq!(call.decode(&bytes, vec![]).unwrap(), Reply::Confine(ConfineAction::Grants { id, changed: true }));
                }
                bytes.push(0);
                assert!(call.decode(&bytes, vec![]).is_err(), "a status answer must be empty");
                bytes.truncate(wire::HEADER);
                bytes[0] = wire::DONE;
                assert!(call.decode(&bytes, vec![File::open("/dev/null").unwrap()]).is_err(), "status answers carry no descriptors");
                assert_eq!(request.unlocked().unwrap_err(), ConfineAction::Failed {
                    id: expected_id, why: "The file lock is off, so grants do not apply.".into(),
                });
            }
            let request = BrokerRequest::GrantFolder { id, access: Access::ReadExec };
            assert!(broker_message(broker_caller(&request), &request).is_err(), "grants never confer execution");
        }

        #[test]
        fn confine_broker_death_finishes_each_outstanding_request() {
            let drop = Caller { origin: Origin::Drop, id: LiveId(0) };
            let dialog = Caller { origin: Origin::Save, id: LiveId(0) };
            let mut pending = Pending::default();
            for call in [drop, dialog, drop] { assert!(pending.record(call)); }
            assert!(pending.finish(drop), "the first answer completes one of the duplicate ids");
            let remaining = pending.close();
            assert_eq!(remaining.get(&drop), Some(&1));
            assert_eq!(remaining.get(&dialog), Some(&1));
            assert!(!pending.finish(dialog), "a send racing EOF cannot fail the same call twice");
            assert!(!pending.record(drop), "requests after EOF fail immediately");
        }
    }
}
