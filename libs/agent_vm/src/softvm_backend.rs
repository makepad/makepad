#![forbid(unsafe_code)]
//! One worker owns the emulated board, including its workspace and accelerator.
//! Boot, restore, snapshots and workspace operations are synchronous. Call
//! them off the UI thread. The UI can consume console output with `try_recv`.
#[path = "softvm_accel.rs"]
mod accel;
#[path = "softvm_pipe.rs"]
mod pipe;

use crate::backend::{Isolation, VmState};
use crate::cow_workspace::{
    apply_mounted_diff, home_dir, review_overlay_entries, validate_workspace_root, ApplyReport,
    OverlayApplyEntry, OverlayDiffSummary, WorkspaceRoot,
};
use crate::proxy::EgressProxy;
use crate::supervisor::{AccelHandler, HostSession, HostTransport};
use makepad_os_arm64_softvm::{
    cpu::insn::{CacheSlot, DecodedInsn, INSNS_PER_PAGE},
    dev::timer::IDLE_QUANTUM_TICKS, CowOverlayFs, OverlayDiffEntry, OverlayLimits,
    SessionCheckpoint, SoftVm, SoftVmConfig, SoftVmError, StepOutcome, TemplateSnapshot, PAGE_SIZE,
    SLICE_QUANTUM,
};
use makepad_os_arm64_softvm_host::{HostBaseFs, OsEntropySource};
use pipe::Pipe;
use std::io;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn vm_error(error: SoftVmError) -> io::Error {
    io::Error::other(format!("soft VM: {error:?}"))
}

#[derive(Debug)]
pub struct HostMemoryBudget {
    limit: u64,
    used: AtomicU64,
}

impl HostMemoryBudget {
    pub fn new(max_bytes: u64) -> Self {
        Self { limit: max_bytes, used: AtomicU64::new(0) }
    }

    /// Full guest RAM, decoded instruction slots and their page-to-slot index.
    pub fn required_bytes(config: &SoftVmConfig) -> io::Result<u64> {
        config.validate().map_err(vm_error)?;
        let slot_bytes = size_of::<CacheSlot>() + size_of::<[DecodedInsn; INSNS_PER_PAGE]>();
        let index_bytes = (config.ram_bytes / PAGE_SIZE) * size_of::<u32>() as u64;
        (config.code_cache_pages as u64).checked_mul(slot_bytes as u64)
            .and_then(|n| n.checked_add(index_bytes))
            .and_then(|n| n.checked_add(config.ram_bytes))
            .ok_or_else(|| io::Error::other("soft VM memory charge overflow"))
    }

    pub fn used_bytes(&self) -> u64 {
        self.used.load(Ordering::Acquire)
    }

    fn reserve(self: &Arc<Self>, config: &SoftVmConfig) -> io::Result<BudgetLease> {
        // Relax provides its own catch_unwind boundary. A native binary
        // compiled with panic=abort cannot contain a fault on this thread.
        if cfg!(all(panic = "abort", not(relax))) {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "soft VM workers require panic unwinding"));
        }
        let bytes = Self::required_bytes(config)?;
        self.used.try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
            used.checked_add(bytes).filter(|total| *total <= self.limit)
        }).map_err(|_| io::Error::other("soft VM exceeds the host memory budget"))?;
        Ok(BudgetLease { budget: self.clone(), bytes })
    }
}

struct BudgetLease {
    budget: Arc<HostMemoryBudget>,
    bytes: u64,
}

impl Drop for BudgetLease {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

#[derive(Clone, Debug)]
pub struct SoftVmLaunchConfig {
    pub vm: SoftVmConfig,
    pub kernel: PathBuf,
    pub initrd: Option<PathBuf>,
    pub workspace: PathBuf,
}

/// A latched wakeup also covers arrivals between draining work and entering WFI.
#[derive(Default)]
struct Wake {
    pending: Mutex<bool>,
    changed: Condvar,
}

impl Wake {
    fn notify(&self) {
        *lock(&self.pending) = true;
        self.changed.notify_one();
    }

    fn wait(&self, timeout: Option<Duration>) -> Duration {
        let pending = lock(&self.pending);
        let start = Instant::now();
        let mut pending = match timeout {
            Some(timeout) => self.changed.wait_timeout_while(pending, timeout, |ready| !*ready)
                .unwrap_or_else(|e| e.into_inner()).0,
            None => self.changed.wait_while(pending, |ready| !*ready).unwrap_or_else(|e| e.into_inner()),
        };
        *pending = false;
        start.elapsed()
    }
}

// None returns an unstarted operation to its caller at clean shutdown.
type VmTask = Box<dyn FnOnce(Option<&mut SoftVm>) + Send>;

struct RetainedVm {
    vm: Mutex<SoftVm>,
    _lease: BudgetLease,
}

enum Lifecycle {
    Running(Sender<VmTask>),
    Stopped(Arc<RetainedVm>),
    Failed(String),
}

pub struct SoftVmBackend {
    lifecycle: Arc<Mutex<Lifecycle>>,
    worker: Option<JoinHandle<()>>,
    stop_flag: Arc<AtomicBool>,
    wake: Arc<Wake>,
    pipe: Arc<Pipe>,
    transport: Option<HostTransport>,
    console: Option<Receiver<Vec<u8>>>,
    accel: Arc<dyn AccelHandler>,
    workspace: Option<WorkspaceRoot>,
}

fn scan_workspace(path: &Path) -> io::Result<(WorkspaceRoot, CowOverlayFs)> {
    let path = validate_workspace_root(path, home_dir().as_deref()).map_err(io::Error::other)?;
    let root = WorkspaceRoot::pin(&path)?;
    let (tree, provider) = HostBaseFs::scan(&path)?.into_parts();
    root.verify_location(&path)?;
    Ok((root, CowOverlayFs::new(tree, Box::new(provider), OverlayLimits::default())))
}

impl SoftVmBackend {
    pub fn start(config: SoftVmLaunchConfig, budget: Arc<HostMemoryBudget>) -> io::Result<Self> {
        let lease = budget.reserve(&config.vm)?;
        let mut vm = SoftVm::new_with_entropy(config.vm, Box::new(OsEntropySource::new())).map_err(vm_error)?;
        let kernel = std::fs::read(config.kernel)?;
        let initrd = config.initrd.map(std::fs::read).transpose()?;
        vm.load_linux_image(&kernel, initrd.as_deref()).map_err(vm_error)?;
        let (root, fs) = scan_workspace(&config.workspace)?;
        vm.set_workspace(fs).map_err(vm_error)?;
        Self::spawn(vm, lease, Some(root))
    }

    pub fn from_template(template: &TemplateSnapshot, workspace: &Path, budget: Arc<HostMemoryBudget>) -> io::Result<Self> {
        let lease = budget.reserve(&template.config)?;
        let (root, fs) = scan_workspace(workspace)?;
        let vm = SoftVm::from_template(template, fs, Box::new(OsEntropySource::new())).map_err(vm_error)?;
        Self::spawn(vm, lease, Some(root))
    }

    /// The checkpoint binds the overlay by digest. A fresh scan must match.
    pub fn from_checkpoint(checkpoint: &SessionCheckpoint, workspace: &Path, budget: Arc<HostMemoryBudget>) -> io::Result<Self> {
        let lease = budget.reserve(checkpoint.config())?;
        let (root, fs) = scan_workspace(workspace)?;
        let vm = SoftVm::from_checkpoint(checkpoint, fs, Box::new(OsEntropySource::new())).map_err(vm_error)?;
        Self::spawn(vm, lease, Some(root))
    }

    /// Starts an already prepared board, e.g. a bare-metal guest with its own VFS.
    pub fn start_with_vm(vm: SoftVm, budget: Arc<HostMemoryBudget>) -> io::Result<Self> {
        let lease = budget.reserve(&vm.config)?;
        Self::spawn(vm, lease, None)
    }

    fn spawn(mut vm: SoftVm, lease: BudgetLease, workspace: Option<WorkspaceRoot>) -> io::Result<Self> {
        let wake = Arc::new(Wake::default());
        let (pipe, transport) = Pipe::pair(wake.clone());
        let vm_wake = wake.clone();
        let (accel, runner) = accel::channel(Arc::new(move || vm_wake.notify()));
        let (tx, rx) = mpsc::channel::<VmTask>();
        let (out, console) = mpsc::sync_channel(1);
        let lifecycle = Arc::new(Mutex::new(Lifecycle::Running(tx)));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let mut worker = Worker {
            wake: wake.clone(), pipe: pipe.clone(), stop: stop_flag.clone(), tasks: rx,
            accel: runner, console: out, pending_console: None,
        };
        let state = lifecycle.clone();
        let handle = thread::Builder::new().name("agent-arm64-softvm".into()).spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker.run(&mut vm)));
            match result {
                Ok(Ok(())) => {
                    *lock(&state) = Lifecycle::Stopped(Arc::new(RetainedVm { vm: Mutex::new(vm), _lease: lease }));
                }
                Ok(Err(message)) => *lock(&state) = Lifecycle::Failed(message),
                Err(_) => *lock(&state) = Lifecycle::Failed("soft VM worker panicked".into()),
            }
            // Return every unstarted RPC, including on panic. Its caller
            // observes the final state without waiting for a console reader.
            for task in worker.tasks.try_iter() {
                task(None);
            }
            worker.pipe.close();
            // A halted guest may have produced its last chunk while the reader
            // was full. Its state and RPCs are already available to the caller.
            while let Some(bytes) = worker.pending_console.take() {
                if let Err(TrySendError::Full(bytes)) = worker.console.try_send(bytes) {
                    if worker.stop.load(Ordering::Acquire) {
                        break;
                    }
                    worker.pending_console = Some(bytes);
                    worker.wake.wait(Some(Duration::from_millis(1)));
                }
            }
        })?;
        Ok(Self {
            lifecycle, worker: Some(handle), stop_flag, wake, pipe, transport: Some(transport),
            console: Some(console), accel, workspace,
        })
    }

    pub fn isolation(&self) -> Isolation {
        Isolation::SoftVm
    }

    pub fn state(&self) -> VmState {
        match &*lock(&self.lifecycle) {
            Lifecycle::Running(_) if self.stop_flag.load(Ordering::Acquire) => VmState::Stopping,
            Lifecycle::Running(_) => VmState::Running,
            Lifecycle::Stopped(_) => VmState::Stopped,
            Lifecycle::Failed(why) => VmState::Error(why.clone()),
        }
    }

    /// Drain (or drop) the receiver to release console backpressure.
    pub fn take_console(&mut self) -> Option<Receiver<Vec<u8>>> {
        self.console.take()
    }

    pub fn take_transport(&mut self) -> Option<HostTransport> {
        self.transport.take()
    }

    pub fn accel_handler(&self) -> Arc<dyn AccelHandler> {
        self.accel.clone()
    }

    pub fn start_session(&mut self, proxy: Arc<EgressProxy>, wake: Arc<dyn Fn() + Send + Sync>) -> io::Result<HostSession> {
        let transport = self.take_transport().ok_or_else(|| io::Error::other("port 1 transport already taken"))?;
        HostSession::start_with_resume_gate(transport, proxy, wake, Some(self.accel_handler()))
    }

    fn with_vm<T: Send + 'static>(
        &self, mut f: impl FnOnce(&mut SoftVm) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        loop {
            let lifecycle = lock(&self.lifecycle);
            match &*lifecycle {
                Lifecycle::Running(tasks) => {
                    let (tx, rx) = mpsc::channel();
                    tasks.send(Box::new(move |vm| {
                        let reply = match vm { Some(vm) => Ok(f(vm)), None => Err(f) };
                        let _ = tx.send(reply);
                    })).map_err(|_| "soft VM worker stopped".to_string())?;
                    drop(lifecycle);
                    self.wake.notify();
                    match rx.recv().map_err(|_| "soft VM worker stopped before answering".to_string())? {
                        Ok(result) => return result,
                        Err(unstarted) => f = unstarted,
                    }
                }
                Lifecycle::Stopped(board) => {
                    let board = board.clone();
                    drop(lifecycle);
                    return self.with_stopped_vm(&board, f);
                }
                Lifecycle::Failed(why) => return Err(why.clone()),
            }
        }
    }

    fn with_stopped_vm<T>(
        &self, board: &RetainedVm, f: impl FnOnce(&mut SoftVm) -> Result<T, String>,
    ) -> Result<T, String> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut vm = board.vm.lock().map_err(|_| "soft VM faulted".to_string())?;
            f(&mut vm)
        })).unwrap_or_else(|_| {
            let why = "retained soft VM panicked".to_string();
            *lock(&self.lifecycle) = Lifecycle::Failed(why.clone());
            Err(why)
        })
    }

    pub fn diff(&self) -> Result<Vec<OverlayDiffEntry>, String> {
        self.with_vm(|vm| vm.workspace_vfs().diff().map_err(|errno| format!("workspace diff: errno {errno}")))
    }

    pub fn review_diff(&self) -> Result<OverlayDiffSummary, String> {
        self.diff().map(review_overlay_entries)
    }

    pub fn apply_reviewed(&mut self, host_root: &Path, approved: &[OverlayApplyEntry]) -> Result<ApplyReport, String> {
        let board = match &*lock(&self.lifecycle) {
            Lifecycle::Stopped(board) => board.clone(),
            _ => return Err("stop the guest before applying its diff".into()),
        };
        let root = self.workspace.as_ref().ok_or("apply requires the workspace scanned for this VM")?;
        let path = validate_workspace_root(host_root, home_dir().as_deref()).map_err(|e| e.to_string())?;
        root.verify_location(&path).map_err(|e| e.to_string())?;
        self.with_stopped_vm(&board, |vm| {
            apply_mounted_diff(root, &mut vm.workspace_vfs(), approved).map_err(|e| e.to_string())
        })
    }

    pub fn rollback(&self) -> Result<(), String> {
        self.with_vm(|vm| vm.rollback_workspace().map_err(|e| format!("{e:?}")))
    }

    pub fn snapshot_template(&self) -> Result<TemplateSnapshot, String> {
        self.with_vm(|vm| vm.snapshot_template().map_err(|e| format!("{e:?}")))
    }

    pub fn snapshot_checkpoint(&self) -> Result<SessionCheckpoint, String> {
        self.with_vm(|vm| vm.snapshot_checkpoint().map_err(|e| format!("{e:?}")))
    }

    pub fn stop_force(&mut self) -> Duration {
        let start = Instant::now();
        self.stop_flag.store(true, Ordering::Release);
        self.pipe.close();
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                *lock(&self.lifecycle) = Lifecycle::Failed("soft VM worker panicked during shutdown".into());
            }
        }
        start.elapsed()
    }
}

impl Drop for SoftVmBackend {
    fn drop(&mut self) {
        self.stop_force();
    }
}

struct Worker {
    wake: Arc<Wake>,
    pipe: Arc<Pipe>,
    stop: Arc<AtomicBool>,
    tasks: Receiver<VmTask>,
    accel: accel::Runner,
    console: SyncSender<Vec<u8>>,
    pending_console: Option<Vec<u8>>,
}

impl Worker {
    /// Retain the chunk if the reader is slow. Leaving guest TX buffered
    /// applies device backpressure without an unbounded host output queue.
    fn drain_console(&mut self, vm: &mut SoftVm) -> bool {
        let chunk = self.pending_console.take().unwrap_or_else(|| {
            let mut chunk = vm.bus.uart.drain_tx();
            if vm.bus.virtio_console.device().tx_len(0) != 0 {
                chunk.extend(vm.bus.virtio_console.drain_tx(0));
            }
            chunk
        });
        if !chunk.is_empty() {
            if let Err(TrySendError::Full(chunk)) = self.console.try_send(chunk) {
                self.pending_console = Some(chunk);
                return false;
            }
        }
        true
    }

    fn run(&mut self, vm: &mut SoftVm) -> Result<(), String> {
        if !vm.bus.virtio_console.device().host_open(1) {
            vm.bus.virtio_console.open_port(1);
        }
        let mut idle_remainder = Duration::ZERO;
        while !self.stop.load(Ordering::Acquire) {
            let rpc = self.tasks.try_recv().ok();
            let handled_rpc = rpc.is_some();
            if let Some(task) = rpc {
                task(Some(vm));
            }
            self.pipe.pump(vm, false);
            let mut remaining = SLICE_QUANTUM;
            let accel_ready = self.accel.step(vm, &mut remaining);
            if !self.drain_console(vm) {
                // std Receiver has no capacity notification. Remain interruptible
                // for RPCs and shutdown while the console reader catches up.
                self.wake.wait(Some(Duration::from_millis(1)));
                continue;
            }
            match vm.run(remaining, &self.stop) {
                StepOutcome::Stopped | StepOutcome::Shutdown | StepOutcome::Halted | StepOutcome::Reset => {
                    self.pipe.pump(vm, true);
                    self.drain_console(vm);
                    break;
                }
                StepOutcome::Trapped { ec, iss, pc } => {
                    self.drain_console(vm);
                    return Err(format!("guest trap at {pc:#x}, EC {ec:#x}, ISS {iss:#x}"));
                }
                StepOutcome::WaitingForInterrupt { wake_in_ns } => {
                    // The last instructions before WFI may have emitted a request.
                    self.pipe.pump(vm, false);
                    let delivered = self.drain_console(vm);
                    if accel_ready || handled_rpc || !delivered || vm.has_pending_virtio() {
                        continue;
                    }
                    let mut deadline = wake_in_ns.map(|ns| Duration::from_millis(ns.div_ceil(1_000_000)));
                    if self.accel.retry_pending() {
                        // The supervisor wakes on new requests and credit, but has
                        // no room-available callback for its bounded output queue.
                        deadline = Some(Duration::from_millis(1));
                    }
                    let idle = idle_remainder.saturating_add(self.wake.wait(deadline));
                    let millis = u64::try_from(idle.as_millis()).unwrap_or(u64::MAX);
                    idle_remainder = idle.saturating_sub(Duration::from_millis(millis));
                    vm.advance_idle_clock(millis.saturating_mul(IDLE_QUANTUM_TICKS));
                }
                StepOutcome::BudgetExhausted { .. } => {}
            }
        }
        Ok(())
    }
}
