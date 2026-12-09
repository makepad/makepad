//! The VM's controller: one long-lived worker thread that starts, stops and
//! resets the guest and runs the workspace gate. The UI feeds it commands
//! through a bounded channel and reads what it publishes under a lock that
//! is only ever held for a few field updates.
//!
//! Nothing here waits on the UI thread: a start (copying the workspace,
//! booting the guest, waiting for its init to connect), a diff of a large
//! tree and an apply all run on the worker.

use makepad_agent_vm::backend::{preview_allows, Isolation, MakepadOsVmBackend, ProcessFallbackBackend, VmImages, IMAGE_DIR, KERNEL_ENV};
use makepad_agent_vm::makepados_vm::{self, BridgeHosts};
use makepad_agent_vm::cow_workspace::{DiffKind, DiffSummary, Workspace, WorkspaceMode};
use makepad_agent_vm::init::GuestConfig;
use makepad_agent_vm::proto::STREAM_PTY;
use makepad_agent_vm::proxy::{EgressProxy, InjectRule, InjectUpstream, ProxyPolicy};
use makepad_agent_vm::supervisor::{HostSession, HostTransport, SpawnRequest};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// What the agent selector offers. `sh` is the one the preview driver runs.
pub const AGENTS: [&str; 4] = ["sh", "agy", "codex", "claude"];

/// Directory entries a copy-on-write sandbox leaves out: build output, and
/// the repository's own metadata, so nothing an agent writes there (a hook,
/// a config) can come back to the host through the gate.
const SANDBOX_EXCLUDES: [&str; 3] = ["target", "node_modules", ".git"];
/// Commands the UI may have queued toward the worker.
const COMMAND_QUEUE: usize = 64;
/// Guest console bytes kept for a UI that is not drawing.
const CONSOLE_KEEP: usize = 1 << 20;
/// How long a booted guest has to connect to the host before the start is
/// reported as failed.
const GUEST_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// Host variables whose keys the egress proxy adds to requests itself, so
/// they never enter the guest: `(variable, host, header, value prefix)`.
const HOST_KEYS: [(&str, &str, &str, &str); 3] = [
    ("ANTHROPIC_API_KEY", "api.anthropic.com", "x-api-key", ""),
    ("OPENAI_API_KEY", "api.openai.com", "authorization", "Bearer "),
    ("GEMINI_API_KEY", "generativelanguage.googleapis.com", "x-goog-api-key", ""),
];

/// Called from worker threads when there is something new for the UI.
pub type Wake = Arc<dyn Fn() + Send + Sync>;
/// Looks for the guest's boot images, at each start.
pub type ImageFinder = Box<dyn Fn() -> Option<VmImages> + Send>;

pub struct StartRequest {
    pub agent: String,
    pub workspace: PathBuf,
    pub copy_on_write: bool,
    pub cols: u16,
    pub rows: u16,
}

pub enum Command {
    Start(StartRequest),
    /// Stops the VM; the text says why, for the status line.
    Stop(String),
    /// Stops the VM and discards the sandbox.
    Reset,
    RefreshDiff,
    /// Applies the diff the last refresh showed.
    ApplyDiff,
    Discard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Ready,
    Starting,
    Running,
    Stopping,
    Stopped,
    Error,
}

/// What the worker publishes for the UI.
pub struct Shared {
    pub phase: Phase,
    /// How the running guest is isolated; `None` while nothing runs.
    pub isolation: Option<Isolation>,
    pub status: String,
    /// The link to the running guest.
    pub session: Option<Arc<HostSession>>,
    /// Guest console output (the kernel's boot log) not shown yet.
    pub console: Vec<u8>,
    /// The last diff of the sandbox against the host workspace.
    pub diff: Option<DiffSummary>,
    /// What the VM was given, for the indicator.
    pub resources: String,
    /// Counts up with every change, so the UI redraws only then.
    pub generation: u64,
}

impl Shared {
    /// The badge beside everything the guest does.
    pub fn badge(&self) -> &'static str {
        match (self.phase, self.isolation) {
            (Phase::Running, Some(isolation)) => isolation.badge(),
            (Phase::Running, None) | (Phase::Starting, _) => "[STARTING]",
            (Phase::Ready, _) => "[READY]",
            (Phase::Stopping, _) => "[STOPPING]",
            (Phase::Stopped, _) => "[STOPPED]",
            (Phase::Error, _) => "[ERROR]",
        }
    }
}

/// The UI's handle on the worker.
pub struct Controller {
    commands: SyncSender<Command>,
    /// Commands the queue had no room for; sent on a later frame.
    pending: VecDeque<Command>,
    shared: Arc<Mutex<Shared>>,
    proxy: Arc<EgressProxy>,
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Controller {
    /// Starts the worker. `get_env` reads a host variable (the process
    /// environment in the app).
    pub fn new(wake: Wake, find_images: ImageFinder, get_env: &dyn Fn(&str) -> Option<String>) -> Self {
        let mut policy = ProxyPolicy::default();
        for (variable, host, header, prefix) in HOST_KEYS {
            let Some(key) = get_env(variable).filter(|key| !key.trim().is_empty()) else { continue };
            let headers = vec![(header.to_string(), format!("{prefix}{}", key.trim()))];
            if let Ok(rule) = InjectRule::new(host, headers, InjectUpstream::Tls) {
                policy.add_inject_rule(rule);
            }
        }
        let proxy = Arc::new(EgressProxy::new(policy));
        let shared = Arc::new(Mutex::new(Shared {
            phase: Phase::Ready,
            isolation: None,
            status: "Pick an agent and a workspace, then start the VM".to_string(),
            session: None,
            console: Vec::new(),
            diff: None,
            resources: String::new(),
            generation: 0,
        }));
        let (commands, receiver) = sync_channel(COMMAND_QUEUE);
        let worker = Worker {
            shared: shared.clone(),
            proxy: proxy.clone(),
            wake,
            find_images,
            commands: receiver,
            deferred: VecDeque::new(),
            workspace: None,
            backend: None,
        };
        // The worker lives as long as the controller: it ends when the
        // command channel closes.
        let spawned = std::thread::Builder::new().name("agent-vm".to_string()).spawn(move || worker.run());
        if let Err(err) = spawned {
            let mut shared = lock(&shared);
            shared.phase = Phase::Error;
            shared.status = format!("The VM worker could not be started: {err}");
        }
        Self { commands, pending: VecDeque::new(), shared, proxy }
    }

    /// Queues a command. One the queue has no room for is kept and sent by
    /// a later [`flush`](Self::flush).
    pub fn send(&mut self, command: Command) {
        self.pending.push_back(command);
        self.flush();
    }

    /// Sends what is still pending; `true` when nothing is left.
    pub fn flush(&mut self) -> bool {
        while let Some(command) = self.pending.pop_front() {
            match self.commands.try_send(command) {
                Ok(()) => {}
                Err(TrySendError::Full(command)) => {
                    self.pending.push_front(command);
                    return false;
                }
                Err(TrySendError::Disconnected(_)) => self.pending.clear(),
            }
        }
        true
    }

    /// Reads the published state. The lock is held for the closure only:
    /// copy out what is needed and return.
    pub fn read<R>(&self, read: impl FnOnce(&Shared) -> R) -> R {
        read(&lock(&self.shared))
    }

    /// Takes the guest console output that arrived since the last call.
    pub fn take_console(&self) -> Vec<u8> {
        std::mem::take(&mut lock(&self.shared).console)
    }

    pub fn proxy(&self) -> &Arc<EgressProxy> {
        &self.proxy
    }
}

enum Backend {
    #[cfg(target_os = "macos")]
    Hardware {
        vm: makepad_agent_vm::vz_macos::VzVm,
        listener: makepad_agent_vm::vz_macos::VsockListener,
        /// Held open: a guest shell on the console would read end-of-file
        /// and exit if the host closed its end.
        _console_input: Option<std::fs::File>,
    },
    /// MakepadOS's own hypervisor, through the userspace VMM.
    MakepadOs(MakepadOsVmBackend),
    Preview(ProcessFallbackBackend),
}

/// Where the guest runs.
enum Plan {
    /// On MakepadOS: its hypervisor is registered.
    MakepadOs(VmImages),
    #[cfg(target_os = "macos")]
    Hardware(VmImages),
    /// No VM, and why.
    Preview(String),
}

struct Worker {
    shared: Arc<Mutex<Shared>>,
    proxy: Arc<EgressProxy>,
    wake: Wake,
    find_images: ImageFinder,
    commands: Receiver<Command>,
    /// Commands that arrived while a start was waiting for the guest.
    deferred: VecDeque<Command>,
    workspace: Option<Workspace>,
    backend: Option<Backend>,
}

/// The text with its first letter in upper case.
fn sentence(text: impl ToString) -> String {
    let text = text.to_string();
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => text,
    }
}

fn sandbox_root() -> PathBuf {
    std::env::temp_dir().join("makepad-agent-vm-sandboxes")
}

fn diff_line(diff: &DiffSummary) -> String {
    if diff.is_empty() {
        return "No changes in the sandbox".to_string();
    }
    format!(
        "{} added, {} modified, {} deleted",
        diff.count(DiffKind::Added),
        diff.count(DiffKind::Modified),
        diff.count(DiffKind::Deleted)
    )
}

impl Worker {
    fn run(mut self) {
        loop {
            let command = match self.deferred.pop_front() {
                Some(command) => command,
                None => match self.commands.recv() {
                    Ok(command) => command,
                    Err(_) => break,
                },
            };
            match command {
                Command::Start(request) => self.start(request),
                Command::Stop(why) => self.stop(why),
                Command::Reset => self.reset(),
                Command::RefreshDiff => self.refresh_diff(None),
                Command::ApplyDiff => self.apply_diff(),
                Command::Discard => self.discard(),
            }
        }
        // The app is closing: the guest goes with it. A sandbox with work in
        // it stays on disk rather than being thrown away unseen.
        self.stop_backend();
    }

    fn update(&self, change: impl FnOnce(&mut Shared)) {
        {
            let mut shared = lock(&self.shared);
            change(&mut shared);
            shared.generation += 1;
        }
        (self.wake)();
    }

    fn status(&self, text: impl Into<String>) {
        let text = text.into();
        self.update(|shared| shared.status = text);
    }

    fn plan(&self) -> Plan {
        let Some(images) = (self.find_images)() else {
            return Plan::Preview(format!("No guest kernel in {IMAGE_DIR}/ (or {KERNEL_ENV})"));
        };
        if makepados_vm::hypervisor_available() {
            return Plan::MakepadOs(images);
        }
        #[cfg(target_os = "macos")]
        {
            match makepad_agent_vm::vz_macos::availability() {
                Ok(()) => Plan::Hardware(images),
                Err(err) => Plan::Preview(sentence(err)),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = images;
            Plan::Preview("No hypervisor driver for this platform yet".to_string())
        }
    }

    fn start(&mut self, request: StartRequest) {
        if self.backend.is_some() {
            self.status("The VM is already running");
            return;
        }
        self.update(|shared| {
            shared.phase = Phase::Starting;
            shared.isolation = None;
            shared.status = "Preparing the workspace".to_string();
        });
        if let Err(why) = self.try_start(&request) {
            self.stop_backend();
            self.update(|shared| {
                shared.phase = Phase::Error;
                shared.isolation = None;
                shared.status = why;
            });
        }
    }

    /// Prepares the workspace for `request`, keeping a sandbox the same
    /// workspace already has. The path the guest is given.
    fn prepare_workspace(&mut self, request: &StartRequest) -> Result<(PathBuf, bool), String> {
        let mode = if request.copy_on_write { WorkspaceMode::CopyOnWrite } else { WorkspaceMode::DirectReadWrite };
        let same = |workspace: &Workspace| {
            workspace.mode() == mode && std::fs::canonicalize(&request.workspace).ok().as_deref() == Some(workspace.original())
        };
        match &self.workspace {
            Some(workspace) if same(workspace) => {}
            Some(workspace) if workspace.mode() == WorkspaceMode::CopyOnWrite => {
                return Err(format!(
                    "The sandbox of {} is still there. Apply or discard it before starting on something else.",
                    workspace.original().display()
                ));
            }
            _ => {
                let workspace = Workspace::prepare(&request.workspace, &sandbox_root(), mode, &SANDBOX_EXCLUDES)
                    .map_err(sentence)?;
                self.workspace = Some(workspace);
                self.update(|shared| shared.diff = None);
            }
        }
        let workspace = self.workspace.as_ref().ok_or("No workspace")?;
        Ok((workspace.share_path(), workspace.read_only()))
    }

    fn try_start(&mut self, request: &StartRequest) -> Result<(), String> {
        let (share, read_only) = self.prepare_workspace(request)?;
        let gate = if request.copy_on_write {
            "changes wait in the sandbox for the diff gate"
        } else {
            "DIRECT: the guest writes to the workspace itself"
        };
        match self.plan() {
            Plan::Preview(reason) => {
                if !preview_allows(&request.agent) {
                    return Err(format!(
                        "{reason}. {} runs only inside the VM; pick sh to look at the preview.",
                        request.agent
                    ));
                }
                let mut config = GuestConfig::local();
                config.default_cwd = share.clone();
                let (backend, transport) = ProcessFallbackBackend::start(config).map_err(sentence)?;
                self.backend = Some(Backend::Preview(backend));
                let cwd = share.to_string_lossy().into_owned();
                let status = format!("PREVIEW, not isolated: sh runs as a host process; {gate}. {reason}.");
                self.update(|shared| shared.resources = "no VM".to_string());
                self.attach(transport, Isolation::PreviewNoIsolation, cwd, request, status)
            }
            Plan::MakepadOs(images) => {
                let transport = self.boot_makepados(images, share, read_only)?;
                let status = format!("{} runs in the VM; {gate}", request.agent);
                self.attach(transport, Isolation::HardwareVm, "/workspace".to_string(), request, status)
            }
            #[cfg(target_os = "macos")]
            Plan::Hardware(images) => {
                let transport = self.boot(images, share, read_only)?;
                let status = format!("{} runs in the VM; {gate}", request.agent);
                self.attach(transport, Isolation::HardwareVm, "/workspace".to_string(), request, status)
            }
        }
    }

    /// Boots the guest on MakepadOS's hypervisor and waits for its init to connect. The
    /// guest's vsock ports are the closed table; the app gives no browser or clipboard host
    /// yet, so ports 5001 and 5002 stay shut.
    fn boot_makepados(&mut self, images: VmImages, share: PathBuf, read_only: bool) -> Result<HostTransport, String> {
        use makepad_agent_vm::backend::{VmConfig, VmState};
        use makepad_agent_vm::vmm::vsock_bridge::VsockCapabilities;
        use std::time::Instant;

        let mut config = VmConfig::new(images, share);
        config.workspace_read_only = read_only;
        self.status("Booting the guest");
        let mut vm = MakepadOsVmBackend::start(&config, VsockCapabilities::default(), BridgeHosts::default()).map_err(sentence)?;
        let resources = vm.resources().to_string();
        self.update(|shared| shared.resources = resources);
        if let Some(console) = vm.take_console() {
            // Ends when the VM goes and its sender with it.
            let (shared, wake) = (self.shared.clone(), self.wake.clone());
            let reader = std::thread::Builder::new().name("agent-vm-console".to_string()).spawn(move || {
                while let Ok(bytes) = console.recv() {
                    {
                        let mut shared = lock(&shared);
                        if shared.console.len() + bytes.len() > CONSOLE_KEEP {
                            let cut = shared.console.len() / 2;
                            shared.console.drain(..cut);
                        }
                        shared.console.extend_from_slice(&bytes);
                    }
                    wake();
                }
            });
            if let Err(err) = reader {
                self.status(format!("The guest console is not shown: {err}"));
            }
        }
        self.backend = Some(Backend::MakepadOs(vm));

        let deadline = Instant::now() + GUEST_CONNECT_TIMEOUT;
        loop {
            let Some(Backend::MakepadOs(vm)) = &self.backend else {
                return Err("The VM is gone".to_string());
            };
            match vm.accept_agent(Duration::from_millis(200)) {
                Ok(Some(transport)) => return Ok(transport),
                Ok(None) => {}
                Err(err) => return Err(sentence(err)),
            }
            match vm.state() {
                VmState::Running => {}
                VmState::Error(why) => return Err(sentence(why)),
                _ => return Err("The guest stopped while booting; its console is in the terminal.".to_string()),
            }
            while let Ok(command) = self.commands.try_recv() {
                let cancel = matches!(command, Command::Stop(_) | Command::Reset);
                self.deferred.push_back(command);
                if cancel {
                    return Err("The start was cancelled".to_string());
                }
            }
            if Instant::now() >= deadline {
                return Err("The guest booted but its init did not connect to the host within 20 s. \
                            Is agent-init in the root image at /usr/sbin/agent-init? The guest console is in the terminal."
                    .to_string());
            }
        }
    }

    /// Boots the guest and waits for its init to connect.
    #[cfg(target_os = "macos")]
    fn boot(&mut self, images: VmImages, share: PathBuf, read_only: bool) -> Result<HostTransport, String> {
        use makepad_agent_vm::backend::{VmConfig, VmState};
        use makepad_agent_vm::proto::VSOCK_PORT;
        use makepad_agent_vm::vz_macos::VzVm;
        use std::io::Read;
        use std::time::Instant;

        let mut config = VmConfig::new(images, share);
        config.workspace_read_only = read_only;
        let resources = format!("{} vCPU, {} MiB", config.cpu_count(), config.memory_size() >> 20);
        self.update(|shared| {
            shared.status = "Booting the guest".to_string();
            shared.resources = resources;
        });
        let mut vm = VzVm::start(&config).map_err(sentence)?;
        let listener = vm.vsock_listen(VSOCK_PORT).map_err(sentence)?;
        let mut console_input = None;
        if let Some(console) = vm.take_console() {
            console_input = Some(console.input);
            // The reader lives as long as the VM: the guest's end of the
            // pipe closes when the VM goes, and the read returns.
            let (shared, wake, mut output) = (self.shared.clone(), self.wake.clone(), console.output);
            let reader = std::thread::Builder::new().name("agent-vm-console".to_string()).spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = output.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    {
                        let mut shared = lock(&shared);
                        if shared.console.len() + n > CONSOLE_KEEP {
                            // Nobody is drawing: keep the newest half.
                            let cut = shared.console.len() / 2;
                            shared.console.drain(..cut);
                        }
                        shared.console.extend_from_slice(&buf[..n]);
                    }
                    wake();
                }
            });
            if let Err(err) = reader {
                self.status(format!("The guest console is not shown: {err}"));
            }
        }
        self.backend = Some(Backend::Hardware { vm, listener, _console_input: console_input });

        let deadline = Instant::now() + GUEST_CONNECT_TIMEOUT;
        loop {
            let Some(Backend::Hardware { vm, listener, .. }) = &self.backend else {
                return Err("The VM is gone".to_string());
            };
            match listener.accept(Duration::from_millis(200)) {
                Ok(Some(transport)) => return Ok(transport),
                Ok(None) => {}
                Err(err) => return Err(sentence(err)),
            }
            if vm.state() != VmState::Running {
                return Err("The guest stopped while booting; its console is in the terminal.".to_string());
            }
            // A stop pressed while the guest boots ends the wait.
            while let Ok(command) = self.commands.try_recv() {
                let cancel = matches!(command, Command::Stop(_) | Command::Reset);
                self.deferred.push_back(command);
                if cancel {
                    return Err("The start was cancelled".to_string());
                }
            }
            if Instant::now() >= deadline {
                return Err("The guest booted but its init did not connect to the host within 20 s. \
                            Is agent-init in the root image at /usr/sbin/agent-init? The guest console is in the terminal."
                    .to_string());
            }
        }
    }

    /// Starts the session over `transport` and the agent in it.
    fn attach(
        &mut self,
        transport: HostTransport,
        isolation: Isolation,
        cwd: String,
        request: &StartRequest,
        status: String,
    ) -> Result<(), String> {
        let session = HostSession::start(transport, self.proxy.clone(), self.wake.clone()).map_err(sentence)?;
        let spawn = SpawnRequest {
            bin: request.agent.clone(),
            args: Vec::new(),
            env: Vec::new(),
            cwd,
            cols: request.cols,
            rows: request.rows,
        };
        session
            .spawn_agent(STREAM_PTY, &spawn)
            .map_err(|err| format!("{} could not be started: {err:?}", request.agent))?;
        let session = Arc::new(session);
        self.update(|shared| {
            shared.phase = Phase::Running;
            shared.isolation = Some(isolation);
            shared.session = Some(session);
            shared.status = status;
        });
        Ok(())
    }

    /// Ends the session and the guest; the time the guest took to stop.
    fn stop_backend(&mut self) -> Option<Duration> {
        let session = lock(&self.shared).session.take();
        if let Some(session) = session {
            session.close();
        }
        match self.backend.take()? {
            #[cfg(target_os = "macos")]
            Backend::Hardware { mut vm, listener, .. } => {
                let took = vm.stop_force();
                drop(listener);
                Some(took)
            }
            Backend::MakepadOs(mut vm) => Some(vm.stop_force()),
            Backend::Preview(mut backend) => Some(backend.stop_force()),
        }
    }

    fn stop(&mut self, why: String) {
        if self.backend.is_none() {
            return;
        }
        self.update(|shared| shared.phase = Phase::Stopping);
        let took = self.stop_backend().unwrap_or_default();
        self.update(|shared| {
            shared.phase = Phase::Stopped;
            shared.isolation = None;
            shared.status = format!("{why}; the guest stopped in {:.1} ms", took.as_secs_f64() * 1000.0);
        });
    }

    fn reset(&mut self) {
        self.stop_backend();
        let discarded = match self.workspace.take() {
            Some(workspace) => workspace.discard_sandbox().map_err(sentence),
            None => Ok(()),
        };
        self.update(|shared| {
            shared.phase = Phase::Ready;
            shared.isolation = None;
            shared.diff = None;
            shared.console.clear();
            shared.resources.clear();
            shared.status = match discarded {
                Ok(()) => "Reset: the VM is stopped and its sandbox is gone".to_string(),
                Err(why) => format!("Reset, but the sandbox could not be removed: {why}"),
            };
        });
    }

    /// The copy-on-write workspace the gate works on, or why there is none.
    fn gated(&self) -> Result<&Workspace, &'static str> {
        match &self.workspace {
            None => Err("Start the VM on a workspace first"),
            Some(workspace) if workspace.mode() != WorkspaceMode::CopyOnWrite => {
                Err("Direct mode has no gate: the guest writes to the workspace itself")
            }
            Some(workspace) => Ok(workspace),
        }
    }

    /// Diffs the sandbox; `prefix` is put before the result in the status.
    fn refresh_diff(&mut self, prefix: Option<String>) {
        let diff = match self.gated() {
            Ok(workspace) => workspace.diff().map_err(sentence),
            Err(why) => Err(why.to_string()),
        };
        self.update(|shared| match diff {
            Ok(diff) => {
                let line = diff_line(&diff);
                shared.status = prefix.map_or(line.clone(), |prefix| format!("{prefix}. Now: {line}"));
                shared.diff = Some(diff);
            }
            Err(why) => {
                shared.status = prefix.map_or(why.clone(), |prefix| format!("{prefix}. {why}"));
                shared.diff = None;
            }
        });
    }

    fn apply_diff(&mut self) {
        // What is applied is what the last refresh showed, entry by entry:
        // a path that changed on either side since is skipped, not applied.
        let reviewed = lock(&self.shared).diff.clone();
        let Some(reviewed) = reviewed.filter(|diff| !diff.is_empty()) else {
            self.status("Nothing to apply: refresh the diff first");
            return;
        };
        let report = match self.gated() {
            Ok(workspace) => workspace.apply_approved_diff(&reviewed.entries).map_err(sentence),
            Err(why) => Err(why.to_string()),
        };
        match report {
            Ok(report) => {
                let mut line = format!("Applied {} path(s) to the host", report.applied.len());
                if let Some((path, why)) = report.skipped.first() {
                    line.push_str(&format!("; skipped {} ({}: {why})", report.skipped.len(), path.display()));
                }
                self.refresh_diff(Some(line));
            }
            Err(why) => self.status(why),
        }
    }

    fn discard(&mut self) {
        if self.backend.is_some() {
            self.status("Stop the VM before discarding its workspace");
            return;
        }
        let Some(workspace) = self.workspace.take() else {
            self.status("There is no sandbox to discard");
            return;
        };
        let result = workspace.discard_sandbox().map_err(sentence);
        self.update(|shared| {
            shared.diff = None;
            shared.phase = Phase::Ready;
            shared.status = match result {
                Ok(()) => "The sandbox is discarded; the host workspace is untouched".to_string(),
                Err(why) => why,
            };
        });
    }
}

/// Names the workspace the app opens on, for a launcher.
pub const WORKSPACE_ENV: &str = "MAKEPAD_AGENT_VM_WORKSPACE";

/// The workspace the app opens on: the one the environment names, else the
/// current directory, when it may be shared; else nothing (the user names
/// one).
pub fn default_workspace() -> Option<PathBuf> {
    let home = makepad_agent_vm::cow_workspace::home_dir();
    let named = std::env::var_os(WORKSPACE_ENV).map(PathBuf::from);
    let cwd = std::env::current_dir().ok();
    named
        .into_iter()
        .chain(cwd)
        .find_map(|path| makepad_agent_vm::cow_workspace::validate_workspace_root(&path, home.as_deref()).ok())
}

/// A path as the UI shows it: under the home directory as `~/...`.
pub fn display_path(path: &Path) -> String {
    let home = makepad_agent_vm::cow_workspace::home_dir();
    match home.as_deref().and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// The reverse of [`display_path`], for what the user typed.
pub fn parse_path(text: &str) -> PathBuf {
    let text = text.trim();
    let home = makepad_agent_vm::cow_workspace::home_dir();
    match (text.strip_prefix('~'), home) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => home.join(rest.trim_start_matches('/')),
        _ => PathBuf::from(text),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use makepad_agent_vm::supervisor::HostEvent;
    use std::fs;
    use std::sync::mpsc::{channel, Receiver as Woken};

    struct Rig {
        controller: Controller,
        woken: Woken<()>,
        root: PathBuf,
    }

    impl Rig {
        /// A controller that finds no guest kernel, on a scratch workspace
        /// with one file.
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("makepad-agent-vm-app-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("project")).unwrap();
            fs::write(root.join("project/notes.txt"), "one\n").unwrap();
            let (wake, woken) = channel();
            let wake: Wake = Arc::new(move || {
                let _ = wake.send(());
            });
            let controller = Controller::new(wake, Box::new(|| None), &|_| None);
            Rig { controller, woken, root }
        }

        fn start(&mut self, agent: &str) {
            self.controller.send(Command::Start(StartRequest {
                agent: agent.to_string(),
                workspace: self.root.join("project"),
                copy_on_write: true,
                cols: 80,
                rows: 24,
            }));
        }

        /// Waits until the published state satisfies `done`.
        fn wait(&self, what: &str, done: impl Fn(&Shared) -> bool) {
            loop {
                if self.controller.read(&done) {
                    return;
                }
                if self.woken.recv_timeout(Duration::from_secs(20)).is_err() {
                    panic!("timed out waiting for {what}: {}", self.controller.read(|s| s.status.clone()));
                }
            }
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn preview_runs_sh_through_the_gate_and_refuses_agents() {
        let mut rig = Rig::new("gate");
        assert_eq!(rig.controller.read(|s| s.badge()), "[READY]");

        // With no VM an agent is refused, with the reason and the way out.
        rig.start("codex");
        rig.wait("the refusal", |s| s.phase == Phase::Error);
        let status = rig.controller.read(|s| s.status.clone());
        assert!(status.contains("codex runs only inside the VM") && status.contains(IMAGE_DIR), "{status}");
        assert_eq!(rig.controller.read(|s| s.badge()), "[ERROR]");

        // `sh` runs in the preview, and the badge never claims a VM.
        rig.start("sh");
        rig.wait("the preview", |s| s.phase == Phase::Running);
        assert_eq!(rig.controller.read(|s| s.badge()), "[PREVIEW: NO VM KERNEL]");
        let session = rig.controller.read(|s| s.session.clone()).expect("the session");
        session.pty_input(STREAM_PTY, b"echo two >> notes.txt; echo new > added.txt; exit\n").unwrap();
        loop {
            match session.try_event() {
                Some(HostEvent::Exit { .. }) | Some(HostEvent::Closed { .. }) => break,
                Some(_) => {}
                None => rig.woken.recv_timeout(Duration::from_secs(20)).expect("the shell's exit"),
            }
        }
        let original = rig.root.join("project");
        assert_eq!(fs::read_to_string(original.join("notes.txt")).unwrap(), "one\n", "the host workspace is untouched");
        assert!(!original.join("added.txt").exists());

        // The gate shows what the shell did; a stop keeps the sandbox.
        rig.controller.send(Command::Stop("The agent ended".to_string()));
        rig.wait("the stop", |s| s.phase == Phase::Stopped);
        assert_eq!(rig.controller.read(|s| s.badge()), "[STOPPED]");
        rig.controller.send(Command::RefreshDiff);
        rig.wait("the diff", |s| s.diff.is_some());
        let diff = rig.controller.read(|s| s.diff.clone()).unwrap();
        let changed: Vec<_> = diff.entries.iter().map(|e| (e.path.to_string_lossy().into_owned(), e.kind)).collect();
        assert_eq!(changed, [("added.txt".to_string(), DiffKind::Added), ("notes.txt".to_string(), DiffKind::Modified)]);
        assert!(diff.entries[1].preview.contains("+two"), "{}", diff.entries[1].preview);

        // Apply puts exactly that on the host, and leaves nothing to apply.
        rig.controller.send(Command::ApplyDiff);
        rig.wait("the apply", |s| s.status.starts_with("Applied 2 path(s)"));
        assert_eq!(fs::read_to_string(original.join("notes.txt")).unwrap(), "one\ntwo\n");
        assert_eq!(fs::read_to_string(original.join("added.txt")).unwrap(), "new\n");
        assert!(rig.controller.read(|s| s.diff.as_ref().is_some_and(|d| d.is_empty())));

        // Reset removes the sandbox and goes back to ready.
        rig.controller.send(Command::Reset);
        rig.wait("the reset", |s| s.phase == Phase::Ready && s.status.starts_with("Reset"));
        rig.controller.send(Command::RefreshDiff);
        rig.wait("no workspace", |s| s.status.starts_with("Start the VM"));
    }

    #[test]
    fn paths_show_and_parse_under_home() {
        let Some(home) = makepad_agent_vm::cow_workspace::home_dir() else { return };
        assert_eq!(display_path(&home.join("code/project")), "~/code/project");
        assert_eq!(display_path(&home), "~");
        assert_eq!(display_path(Path::new("/opt/project")), "/opt/project");
        assert_eq!(parse_path(" ~/code/project "), home.join("code/project"));
        assert_eq!(parse_path("~"), home);
        assert_eq!(parse_path("/opt/project"), PathBuf::from("/opt/project"));
        assert_eq!(parse_path("~other/x"), PathBuf::from("~other/x"));
        assert_eq!(sentence("this binary"), "This binary");
    }
}
