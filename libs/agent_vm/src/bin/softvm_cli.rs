#![forbid(unsafe_code)]
//! Boot a template or open a project in a private ARM64 guest shell.

use makepad_agent_vm::{
    backend::{HostMemoryBudget, SoftVmBackend, SoftVmLaunchConfig, VmState},
    cow_workspace::{home_dir, open_regular_nofollow, validate_workspace_root, OverlayApplyEntry},
    proto::STREAM_PTY,
    proxy::{EgressProxy, ProxyPolicy},
    supervisor::{HostEvent, HostSession, SendError, SessionEvent, SpawnRequest},
};
use makepad_os_arm64_softvm::{CowOverlayFs, OverlayLimits, SessionCheckpoint, SoftVmConfig, TemplateSnapshot};
use makepad_os_arm64_softvm_host::{HostBaseFs, OsEntropySource};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    process::ExitCode,
    sync::{mpsc, Arc},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const HELP: &str = "\
softvm-cli --kernel Image [--initrd FILE] [--ram-mb N] [--cmdline TEXT]
           [--save-template FILE] [--workspace DIR] [--key-file FILE]
softvm-cli --template FILE --workspace DIR [--checkpoint FILE]
           [--save-checkpoint FILE] [--diff] [--apply]
           [--approve-exec RELPATH]... [--key-file FILE]

--save-template saves guest init at TemplateReady and exits.
Other launches start /bin/sh in /workspace after the guest acknowledges reseeding.
Exit the guest shell (or finish piped input) to save, review, or apply changes.
--diff prints the reviewed entries. --apply applies ordinary entries and reports skips.
Each host-execution-sensitive file requires its own --approve-exec path.
--checkpoint restores against the selected template and matching workspace overlay.
--save-checkpoint requires an overlay reproducible from the host project, including its
FUSE inode references. Store templates and checkpoints outside that project.
--key-file defaults to ~/.makepad/softvm.key. Keep the key outside all guest projects.
-h, --help prints this help.";

#[derive(Default, Debug)]
struct Args {
    kernel: Option<PathBuf>,
    initrd: Option<PathBuf>,
    ram_mb: Option<u64>,
    cmdline: Option<String>,
    template: Option<PathBuf>,
    checkpoint: Option<PathBuf>,
    workspace: Option<PathBuf>,
    save_template: Option<PathBuf>,
    save_checkpoint: Option<PathBuf>,
    key_file: Option<PathBuf>,
    diff: bool,
    apply: bool,
    approve_exec: BTreeSet<PathBuf>,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> io::Result<Option<Args>> {
    let mut args = args.into_iter();
    let mut opts = Args::default();
    let mut seen = BTreeSet::new();
    while let Some(flag) = args.next() {
        let flag = flag.to_str().ok_or_else(|| invalid("invalid option name"))?;
        if flag == "-h" || flag == "--help" {
            return Ok(None);
        }
        if flag != "--approve-exec" && !seen.insert(flag.to_owned()) {
            return Err(invalid(format!("duplicate option {flag}")));
        }
        let mut value = || {
            args.next()
                .filter(|s| !s.is_empty() && !s.to_string_lossy().starts_with("--"))
                .ok_or_else(|| invalid(format!("missing value for {flag}")))
        };
        match flag {
            "--kernel" => opts.kernel = Some(value()?.into()),
            "--initrd" => opts.initrd = Some(value()?.into()),
            "--template" => opts.template = Some(value()?.into()),
            "--checkpoint" => opts.checkpoint = Some(value()?.into()),
            "--workspace" => opts.workspace = Some(value()?.into()),
            "--save-template" => opts.save_template = Some(value()?.into()),
            "--save-checkpoint" => opts.save_checkpoint = Some(value()?.into()),
            "--key-file" => opts.key_file = Some(value()?.into()),
            "--ram-mb" => {
                opts.ram_mb = Some(
                    value()?.to_str().and_then(|v| v.parse().ok()).ok_or_else(|| invalid("invalid RAM size in MiB"))?,
                );
            }
            "--cmdline" => opts.cmdline = Some(value()?.into_string().map_err(|_| invalid("cmdline must be UTF-8"))?),
            "--diff" => opts.diff = true,
            "--apply" => opts.apply = true,
            "--approve-exec" => {
                let p = PathBuf::from(value()?);
                if !p.components().all(|c| matches!(c, Component::Normal(_)))
                    || p.to_string_lossy().chars().any(|c| c == '\\' || c.is_control())
                {
                    return Err(invalid("--approve-exec requires a relative file path"));
                }
                opts.approve_exec.insert(p);
            }
            _ => return Err(invalid(format!("unknown option {flag}"))),
        }
    }
    opts.validate()?;
    Ok(Some(opts))
}

impl Args {
    fn mark_exec_approvals(&self, entries: &mut [OverlayApplyEntry]) {
        for entry in entries {
            entry.exec_approved = self.approve_exec.contains(entry.path());
        }
    }

    fn vm_config(&self) -> io::Result<SoftVmConfig> {
        let mut config = SoftVmConfig::default();
        if let Some(size) = self.ram_mb {
            config.ram_bytes = size.checked_mul(1 << 20).ok_or_else(|| invalid("RAM size overflow"))?;
        }
        config.cmdline = self.cmdline.clone().unwrap_or_default();
        config.validate().map_err(|e| invalid(format!("{e:?}")))?;
        Ok(config)
    }

    fn validate(&self) -> io::Result<()> {
        if self.kernel.is_some() == self.template.is_some() {
            return Err(invalid("choose exactly one of --kernel and --template"));
        }
        if self.template.is_some() && self.workspace.is_none() {
            return Err(invalid("--template requires --workspace"));
        }
        if self.kernel.is_none()
            && (self.ram_mb.is_some()
                || self.cmdline.is_some()
                || self.initrd.is_some()
                || self.save_template.is_some())
        {
            return Err(invalid("--initrd, --ram-mb, --cmdline and --save-template require --kernel"));
        }
        if self.checkpoint.is_some() && self.template.is_none() {
            return Err(invalid("--checkpoint requires the corresponding --template"));
        }
        if self.save_template.is_some() && (self.diff || self.apply || self.save_checkpoint.is_some()) {
            return Err(invalid("--save-template finishes before the workspace session starts"));
        }
        if (self.apply || self.save_checkpoint.is_some()) && self.workspace.is_none() {
            return Err(invalid("--apply and --save-checkpoint require --workspace"));
        }
        if !self.approve_exec.is_empty() && !self.apply {
            return Err(invalid("--approve-exec requires --apply"));
        }
        self.vm_config()?;
        Ok(())
    }

    fn needs_key(&self) -> bool {
        self.template.is_some() || self.save_template.is_some() || self.save_checkpoint.is_some()
    }
}

// Use an empty, private base for a boot without a selected project.
struct EmptyWorkspace(PathBuf);

fn random_name() -> io::Result<String> {
    let mut nonce = [0; 16];
    OsEntropySource::new().try_fill(&mut nonce)?;
    Ok(format!("makepad-softvm-{:032x}", u128::from_le_bytes(nonce)))
}

impl EmptyWorkspace {
    fn create() -> io::Result<Self> {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        let path = std::env::temp_dir().join(random_name()?);
        builder.create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for EmptyWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

fn parent_dir(path: &Path) -> &Path {
    path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

// Resolve an existing file or the parent of a file about to be created.
// A dangling link is an error, never a prospective output path.
fn resolved(path: &Path) -> io::Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(_) => fs::canonicalize(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Ok(fs::canonicalize(parent_dir(path))?.join(path.file_name().ok_or_else(|| invalid("expected file name"))?))
        }
        Err(e) => Err(e),
    }
}

fn same_file(a: &Path, b: &Path) -> io::Result<bool> {
    if resolved(a)? == resolved(b)? {
        return Ok(true);
    }
    #[cfg(unix)]
    if let (Ok(x), Ok(y)) = (fs::metadata(a), fs::metadata(b)) {
        use std::os::unix::fs::MetadataExt;
        return Ok(x.dev() == y.dev() && x.ino() == y.ino());
    }
    Ok(false)
}

fn in_workspace(path: &Path, workspace: &Path) -> io::Result<bool> {
    let path = resolved(path)?;
    if path.starts_with(workspace) {
        return Ok(true);
    }
    // A case-insensitive filesystem may preserve the spelling the caller
    // used for a parent directory. Compare directory identities as well.
    for dir in path.ancestors() {
        if same_file(dir, workspace)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn private_new(path: &Path) -> io::Result<File> {
    let mut open = OpenOptions::new();
    open.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let file = open.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

// The temp file lives beside its destination. Readers see a complete key
// or snapshot even if another CLI is starting, or this CLI exits mid-write.
struct StagedFile(PathBuf);

impl StagedFile {
    fn write(dest: &Path, data: &[u8]) -> io::Result<Self> {
        let path = parent_dir(dest).join(random_name()?);
        let mut file = private_new(&path)?;
        let staged = Self(path);
        file.write_all(data)?;
        file.sync_all()?;
        Ok(staged)
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn save_snapshot(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let staged = StagedFile::write(path, bytes)?;
    fs::rename(&staged.0, path)
}

fn load_key(path: &Path, create: bool) -> io::Result<[u8; 32]> {
    let mut file = match open_regular_nofollow(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound && create => {
            let mut key = [0; 32];
            OsEntropySource::new().try_fill(&mut key)?;
            let staged = StagedFile::write(path, &key)?;
            // Publish only if the destination does not exist. A concurrent
            // creator wins with its own fully written key.
            match fs::hard_link(&staged.0, path) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e),
            }
            drop(staged);
            open_regular_nofollow(path)?
        }
        result => result?,
    };
    let stat = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if stat.mode() & 0o7777 != 0o600 || stat.nlink() != 1 {
            return Err(invalid("key file requires mode 0600 and a single hard link"));
        }
    }
    if stat.len() != 32 {
        return Err(invalid("key file must contain exactly 32 bytes"));
    }
    let mut key = [0; 32];
    file.read_exact(&mut key)?;
    Ok(key)
}

fn snapshot_key(opts: &Args, workspace: &Path) -> io::Result<Option<[u8; 32]>> {
    let default;
    let key_path = if let Some(path) = opts.key_file.as_deref() {
        path
    } else {
        let Some(home) = home_dir() else {
            if !opts.needs_key() {
                return Ok(None);
            }
            return Err(invalid("no home directory; use --key-file"));
        };
        let dir = home.join(".makepad");
        if !dir.exists() && !opts.needs_key() {
            return Ok(None);
        }
        if opts.template.is_none() && !dir.exists() {
            // Validate the parent before making any change inside it.
            if in_workspace(&dir, workspace)? {
                return Err(invalid("snapshot key must be outside the workspace"));
            }
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&dir) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                result => result?,
            }
        }
        default = dir.join("softvm.key");
        &default
    };
    if in_workspace(key_path, workspace)? {
        return Err(invalid("snapshot key must be outside the workspace"));
    }
    let paths = [
        opts.kernel.as_deref(),
        opts.initrd.as_deref(),
        opts.template.as_deref(),
        opts.checkpoint.as_deref(),
        opts.save_template.as_deref(),
        opts.save_checkpoint.as_deref(),
    ];
    for path in paths.into_iter().flatten() {
        if same_file(key_path, path)? {
            return Err(invalid("key file must be separate from boot images and snapshots"));
        }
    }
    for output in [opts.save_template.as_deref(), opts.save_checkpoint.as_deref()].into_iter().flatten() {
        for input in [opts.kernel.as_deref(), opts.initrd.as_deref(), opts.template.as_deref()].into_iter().flatten() {
            if same_file(input, output)? {
                return Err(invalid("snapshot output would overwrite the kernel, initrd or template input"));
            }
        }
        // Snapshot installation renames into the parent even if the existing
        // leaf is a symlink whose target is outside the project.
        if in_workspace(output, workspace)? || in_workspace(parent_dir(output), workspace)? {
            return Err(invalid("store the snapshot outside the workspace"));
        }
    }
    if !opts.needs_key() {
        // A boot without snapshots still must not share a hard-linked key.
        if key_path.try_exists()? {
            load_key(key_path, false)?;
        }
        return Ok(None);
    }
    let key = load_key(key_path, opts.template.is_none())?;
    // The chosen key may have just been created. Check identities again
    // now that aliases of its previously nonexistent name are resolvable.
    for path in paths.into_iter().flatten() {
        if same_file(key_path, path)? {
            return Err(invalid("key file aliases a boot image or snapshot"));
        }
    }
    Ok(Some(key))
}

// MKPSVM02 bytes 64..96 are the template's image binding. The selected
// template is the authority for a subsequent checkpoint; the snapshot API
// verifies its entire HMAC (including this field) before decoding state.
fn load_template(path: &Path, key: &[u8; 32]) -> io::Result<TemplateSnapshot> {
    let bytes = fs::read(path)?;
    let image_hash: &[u8; 32] =
        bytes.get(64..96).and_then(|s| s.try_into().ok()).ok_or_else(|| invalid("truncated MKPSVM02 header"))?;
    TemplateSnapshot::from_bytes_authenticated(&bytes, key, image_hash).map_err(|e| invalid(format!("template: {e:?}")))
}

fn budget(config: &SoftVmConfig) -> io::Result<Arc<HostMemoryBudget>> {
    Ok(Arc::new(HostMemoryBudget::new(HostMemoryBudget::required_bytes(config)?)))
}

fn open_backend(opts: &Args, workspace: &Path, key: Option<&[u8; 32]>) -> io::Result<(SoftVmBackend, bool)> {
    if let Some(kernel) = &opts.kernel {
        let vm = opts.vm_config()?;
        let budget = budget(&vm)?;
        let config =
            SoftVmLaunchConfig { vm, kernel: kernel.clone(), initrd: opts.initrd.clone(), workspace: workspace.into() };
        return Ok((SoftVmBackend::start(config, budget)?, false));
    }
    let key = key.ok_or_else(|| invalid("snapshot key missing"))?;
    let template = load_template(opts.template.as_deref().ok_or_else(|| invalid("template missing"))?, key)?;
    if let Some(path) = &opts.checkpoint {
        let cp = SessionCheckpoint::from_bytes_authenticated(&fs::read(path)?, key, &template.image_binding_hash)
            .map_err(|e| invalid(format!("checkpoint: {e:?}")))?;
        return Ok((SoftVmBackend::from_checkpoint(&cp, workspace, budget(cp.config())?)?, cp.fuse_state.mounted));
    }
    Ok((SoftVmBackend::from_template(&template, workspace, budget(&template.config)?)?, false))
}

fn send(mut f: impl FnMut() -> Result<(), SendError>) -> io::Result<()> {
    loop {
        match f() {
            Ok(()) => return Ok(()),
            Err(SendError::Full) => thread::sleep(Duration::from_millis(1)),
            Err(e) => return Err(io::Error::other(format!("guest transport: {e:?}"))),
        }
    }
}

fn next_control(session: &HostSession, backend: &SoftVmBackend) -> io::Result<SessionEvent> {
    loop {
        if let Some(event) = session.try_session_event() {
            return Ok(event);
        }
        // Drain unrelated guest traffic so a full event queue cannot hold
        // the reader in front of the handshake frame.
        while session.try_event().is_some() {}
        if session.is_closed() {
            return Err(io::Error::other(format!("guest session closed ({:?})", backend.state())));
        }
        thread::park();
    }
}

fn resume(session: &HostSession, backend: &SoftVmBackend, mounted: bool) -> io::Result<()> {
    let mut entropy = [0u8; 64];
    OsEntropySource::new().try_fill(&mut entropy)?;
    let ns = SystemTime::now().duration_since(UNIX_EPOCH).map_err(io::Error::other)?.as_nanos();
    let epoch = u64::try_from(ns).map_err(io::Error::other)?;
    send(|| session.send_resume_seed(entropy, epoch, 1))?;
    match next_control(session, backend)? {
        SessionEvent::ResumeAck { generation: 1, rng_ok: true, .. } => (),
        other => return Err(io::Error::other(format!("guest failed to resume: {other:?}"))),
    }
    if !mounted {
        send(|| session.mount_workspace("workspace", "/workspace", false))?;
        match next_control(session, backend)? {
            SessionEvent::MountAck { ok: true, .. } => (),
            other => return Err(io::Error::other(format!("guest failed to mount workspace: {other:?}"))),
        }
    }
    Ok(())
}

fn guest_shell(session: &HostSession) -> io::Result<u8> {
    let request =
        SpawnRequest { bin: "/bin/sh".into(), cwd: "/workspace".into(), cols: 80, rows: 24, ..Default::default() };
    send(|| session.spawn_agent(STREAM_PTY, &request))?;
    // stdin can block even after the guest exits. This CLI's input reader
    // owns only the channel; it cannot keep the session or VM alive.
    let main_thread = thread::current();
    let (tx, rx) = mpsc::sync_channel(1);
    thread::Builder::new().name("softvm-cli-input".into()).spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut buf = [0; 4096];
        loop {
            let result = match stdin.read(&mut buf) {
                Ok(n) => Ok(buf[..n].to_vec()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => Err(e),
            };
            let finished = !matches!(&result, Ok(data) if !data.is_empty());
            if tx.send(result).is_err() {
                break;
            }
            main_thread.unpark();
            if finished {
                break;
            }
        }
    })?;
    let mut stdout = io::stdout().lock();
    let mut pending = None;
    loop {
        while let Some(event) = session.try_event() {
            match event {
                HostEvent::PtyOut { stream_id: STREAM_PTY, data } => {
                    stdout.write_all(&data)?;
                    stdout.flush()?;
                }
                HostEvent::Exit { stream_id: STREAM_PTY, code, signal } => {
                    return Ok(u8::try_from(if signal == 0 { code } else { 128 + signal }).unwrap_or(1))
                }
                HostEvent::Closed { error } => {
                    return Err(io::Error::other(error.unwrap_or_else(|| "guest session closed".into())))
                }
                _ => (),
            }
        }
        if pending.is_none() {
            pending = rx.try_recv().ok().transpose()?;
        }
        if let Some(data) = &pending {
            // The first VEOF flushes a final unterminated line from a PTY;
            // the next ends the read on the empty line.
            match session.pty_input(STREAM_PTY, if data.is_empty() { b"\x04\x04" } else { data }) {
                Ok(()) => pending = None,
                Err(SendError::Full) => thread::park_timeout(Duration::from_millis(1)),
                Err(e) => return Err(io::Error::other(format!("guest transport: {e:?}"))),
            }
        } else {
            thread::park();
        }
    }
}

fn run(opts: Args) -> io::Result<u8> {
    let empty;
    let workspace = match &opts.workspace {
        Some(dir) => validate_workspace_root(dir, home_dir().as_deref()).map_err(io::Error::other)?,
        None => {
            empty = EmptyWorkspace::create()?;
            fs::canonicalize(&empty.0)?
        }
    };
    let key = snapshot_key(&opts, &workspace)?;
    let (mut backend, mounted) = open_backend(&opts, &workspace, key.as_ref())?;
    if let Some(console) = backend.take_console() {
        thread::Builder::new().name("softvm-cli-console".into()).spawn(move || {
            for bytes in console {
                if io::stderr().write_all(&bytes).is_err() {
                    break;
                }
            }
        })?;
    }
    let host = thread::current();
    let session =
        backend.start_session(Arc::new(EgressProxy::new(ProxyPolicy::deny_all())), Arc::new(move || host.unpark()))?;
    if opts.kernel.is_some() {
        let event = next_control(&session, &backend)?;
        if event != SessionEvent::TemplateReady {
            return Err(io::Error::other(format!("expected TemplateReady, received {event:?}")));
        }
    }
    if let Some(path) = &opts.save_template {
        let snapshot = backend.snapshot_template().map_err(io::Error::other)?;
        let bytes = snapshot
            .try_to_bytes_authenticated(key.as_ref().unwrap())
            .map_err(|e| invalid(format!("template: {e:?}")))?;
        save_snapshot(path, &bytes)?;
        return Ok(0);
    }

    resume(&session, &backend, mounted)?;
    let code = guest_shell(&session)?;
    backend.stop_force();
    if let VmState::Error(e) = backend.state() {
        return Err(io::Error::other(e));
    }
    if let Some(path) = &opts.save_checkpoint {
        let cp = backend.snapshot_checkpoint().map_err(io::Error::other)?;
        // MKPSVM02 binds but does not embed the overlay. Refuse to replace a
        // previous checkpoint if this CLI could not reopen the captured one.
        let (tree, provider) = HostBaseFs::scan(&workspace)?.into_parts();
        let mut base = CowOverlayFs::new(tree, Box::new(provider), OverlayLimits::default());
        cp.check_workspace(&mut base).map_err(|e| invalid(format!(
            "checkpoint requires the original in-memory overlay; a fresh scan of the workspace cannot restore it ({e:?})"
        )))?;
        let bytes =
            cp.to_bytes_authenticated(key.as_ref().unwrap()).map_err(|e| invalid(format!("checkpoint: {e:?}")))?;
        save_snapshot(path, &bytes)?;
    }
    if opts.diff || opts.apply {
        let mut diff = backend.review_diff().map_err(io::Error::other)?;
        opts.mark_exec_approvals(&mut diff.entries);
        for entry in &diff.entries {
            println!("{:?} {:?}", entry.risk, entry.entry);
        }
        if opts.apply {
            let report = backend.apply_reviewed(&workspace, &diff.entries).map_err(io::Error::other)?;
            for path in &report.applied {
                println!("applied {path:?}");
            }
            for (path, reason) in &report.skipped {
                eprintln!("skipped {path:?}: {reason}");
            }
            for path in &report.mode_skipped {
                eprintln!("mode skipped: {path:?}");
            }
            if !report.skipped.is_empty() {
                return Ok(1);
            }
        }
    }
    Ok(code)
}

fn main() -> ExitCode {
    let result = parse_args(std::env::args_os().skip(1)).and_then(|opts| match opts {
        Some(opts) => run(opts),
        None => {
            println!("{HELP}");
            Ok(0)
        }
    });
    match result {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("softvm-cli: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> io::Result<Option<Args>> {
        parse_args(args.iter().map(OsString::from))
    }

    #[test]
    fn softvm_cli_boot_clone_flags_and_help() {
        for help in ["--help", "-h"] {
            assert!(parse(&[help]).unwrap().is_none());
        }
        let boot = parse(&[
            "--kernel",
            "Image",
            "--initrd",
            "init.cpio",
            "--ram-mb",
            "64",
            "--cmdline",
            "a b",
            "--save-template",
            "t",
            "--key-file",
            "key",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(boot.vm_config().unwrap().ram_bytes, 64 << 20);
        assert_eq!(boot.vm_config().unwrap().cmdline, "a b");
        assert_eq!(boot.save_template.as_deref(), Some(Path::new("t")));
        let clone = parse(&[
            "--template",
            "t",
            "--workspace",
            "ws",
            "--checkpoint",
            "c",
            "--save-checkpoint",
            "d",
            "--diff",
            "--apply",
            "--approve-exec",
            "src/build.rs",
            "--approve-exec",
            "script.sh",
        ])
        .unwrap()
        .unwrap();
        assert!(clone.apply && clone.diff);
        assert_eq!(clone.approve_exec.len(), 2);
        assert!(clone.approve_exec.contains(Path::new("src/build.rs")));
        let mut entries = ["script.sh", "build.rs", "src/build.rs", "src/other/build.rs"].map(|path| OverlayApplyEntry {
            entry: makepad_os_arm64_softvm::OverlayDiffEntry::AddedSymlink { path: path.into(), target: "tool".into() },
            risk: makepad_agent_vm::cow_workspace::ApplyRisk::ExecutesOnHost,
            exec_approved: false,
        });
        clone.mark_exec_approvals(&mut entries);
        assert_eq!(entries.map(|entry| entry.exec_approved), [true, false, true, false]);
    }

    #[test]
    fn softvm_cli_rejects_invalid_combinations_and_paths() {
        for args in [
            &[][..],
            &["--kernel"],
            &["--other"],
            &["--template", "t"],
            &["--kernel", "k", "--template", "t"],
            &["--kernel", "--ram-mb"],
            &["--kernel", "k", "--ram-mb", "no"],
            &["--kernel", "k", "--ram-mb", "1"],
            &["--kernel", "k", "--ram-mb", "18446744073709551615"],
            &["--kernel", "k", "--checkpoint", "c"],
            &["--template", "t", "--workspace", "w", "--cmdline", "a"],
            &["--kernel", "k", "--kernel", "k"],
            &["--kernel", "k", "--approve-exec", "script.sh"],
            &["--kernel", "k", "--workspace", "w", "--apply", "--approve-exec", "../run.sh"],
            &["--kernel", "k", "--workspace", "w", "--apply", "--approve-exec", "/run.sh"],
            &["--kernel", "k", "--workspace", "w", "--apply", "--approve-exec", "a\\run.sh"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }

    #[test]
    #[cfg(all(unix, not(makepad_os)))]
    fn softvm_cli_key_generation_loading_and_confinement() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = EmptyWorkspace::create().unwrap();
        let workspace = tmp.0.join("project");
        fs::create_dir(&workspace).unwrap();
        let workspace = fs::canonicalize(workspace).unwrap();
        let path = tmp.0.join("key");
        assert_eq!(load_key(&path, false).unwrap_err().kind(), io::ErrorKind::NotFound);
        let key = load_key(&path, true).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o600);
        assert_eq!(load_key(&path, false).unwrap(), key);
        let other = tmp.0.join("other-key");
        let other_key = load_key(&other, true).unwrap();
        assert_ne!(other_key, key);

        // A template selected by path establishes its own authenticated
        // image identity, which a later checkpoint must match.
        let mut vm =
            makepad_os_arm64_softvm::SoftVm::new(SoftVmConfig::for_tests(makepad_os_arm64_softvm::RAM_MIN)).unwrap();
        vm.image_binding_hash = [0x73; 32];
        let saved = tmp.0.join("template.mkpsvm");
        let template = vm.snapshot_template().unwrap();
        save_snapshot(&saved, &template.to_bytes_authenticated(&key)).unwrap();
        assert_eq!(load_template(&saved, &key).unwrap().image_binding_hash, vm.image_binding_hash);
        assert!(load_template(&saved, &other_key).is_err());
        let mut tampered = fs::read(&saved).unwrap();
        tampered[64] ^= 1;
        save_snapshot(&saved, &tampered).unwrap();
        assert!(load_template(&saved, &key).is_err(), "modified header binding must fail HMAC");
        fs::remove_file(saved).unwrap();
        fs::remove_file(other).unwrap();
        let link = tmp.0.join("key-alias");
        symlink(&path, &link).unwrap();
        assert!(load_key(&link, false).is_err());
        fs::remove_file(link).unwrap();
        let mut opts = Args { save_template: Some(path.clone()), key_file: Some(path.clone()), ..Default::default() };
        assert!(snapshot_key(&opts, &workspace).is_err(), "save must preserve the key");
        let output = workspace.join("guest-visible-template");
        opts.save_template = Some(output.clone());
        assert!(snapshot_key(&opts, &workspace).unwrap_err().to_string().contains("outside the workspace"));
        let external = tmp.0.join("external");
        fs::write(&external, b"outside").unwrap();
        symlink(&external, &output).unwrap();
        assert!(snapshot_key(&opts, &workspace).unwrap_err().to_string().contains("outside the workspace"));
        fs::remove_file(output).unwrap();
        fs::remove_file(external).unwrap();
        opts.save_template = Some(path.clone());
        opts.key_file = Some(workspace.join("guest-visible"));
        assert!(snapshot_key(&opts, &workspace).is_err());
        assert!(!workspace.join("guest-visible").exists());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_key(&path, false).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, [0; 31]).unwrap();
        assert!(load_key(&path, true).is_err());
        fs::remove_file(path).unwrap();
        fs::remove_dir(workspace).unwrap();
    }
}
