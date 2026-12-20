//! Devhub commands run on MAVM PTYs. Each guest has one event consumer,
//! independent of the number of leases and runs it serves.

#![cfg_attr(not(all(not(test), target_arch = "aarch64", feature = "gpu-apple-agx")), forbid(unsafe_code))]

use super::console_tail::ConsoleTail;
use super::crash_reports::{self, CrashDir};
use makepad_agent_vm::makepados_vm::{BuildGuest, MakepadOsVmBackend, MakepadOsVmTemplate};
use makepad_agent_vm::proxy::EgressProxy;
use makepad_agent_vm::vmm::src_pack_fs::SourceMount;
use makepad_agent_vm::supervisor::{HostEvent, HostSession, HostTransport, SendError, SessionEvent, SpawnRequest};
use makepad_agent_vm::vmm::machine::{DeviceBus, LinuxDevices};
use makepad_agent_vm_proto::{SIGKILL, SIGTERM, STREAM_SURFACE};
use makepad_devhub::lease::runner::{RunId, RunLane, RunPoll, RunSpec, Runner};
use makepad_devhub::node::CrashReport;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(all(not(test), target_arch = "aarch64", feature = "gpu-apple-agx"))]
#[path = "makepados_vm.rs"]
pub mod makepados_vm;

// Only a provisioned backend can vouch for the guest transport. The host
// display's device name says nothing about Stage-2 or the guest driver.
pub fn vm_vulkan_name(vm: &VmRunner) -> &'static str {
    if vm.leases.try_lock().is_ok_and(|leases| leases.is_empty() && vm.backend.venus_ready()) {
        "venus"
    } else { "" }
}

/// Published only after the provisioned guest or its template is ready.
pub static NODE_VM: OnceLock<Arc<VmRunner>> = OnceLock::new();

type Wake = Arc<dyn Fn() + Send + Sync>;
type VmGuard = Box<dyn Send>;
type CloneVm = dyn Fn(&str, SourceMount, Wake) -> io::Result<CloneSession> + Send + Sync;

// Dropping the lease guard stops the machine immediately. Its owner
// stays on the session worker for the potentially slow vCPU and I/O joins.
struct StopVm(Arc<DeviceBus>);

impl Drop for StopVm {
    fn drop(&mut self) { self.0.stop(); }
}

struct CloneSession {
    guard: VmGuard,
    host: HostSession,
    owner: Box<dyn GuestOwner>,
    console: Option<ConsoleTail>,
}

/// A guest's owner, kept on its session worker. Once the guest died it stops and joins it and
/// says how it died, if the VMM saw it.
trait GuestOwner: Send {
    fn stop(&mut self) -> Option<String>;
}

impl GuestOwner for MakepadOsVmBackend {
    fn stop(&mut self) -> Option<String> {
        self.stop_force();
        self.last_crash_report().map(|r| r.to_string())
    }
}

type CrashSink = Arc<dyn Fn(CrashReport) + Send + Sync>;

/// Where a dead guest's report goes: kept in `dir` until the fleet acks it, and handed to the
/// node once one runs ([`VmRunner::on_crash`]); the node uploads one kept before at its start.
#[derive(Clone)]
struct Crashes {
    dir: Arc<CrashDir>,
    sink: Arc<OnceLock<CrashSink>>,
}

impl Crashes {
    fn new(dir: CrashDir) -> Self {
        Self { dir: Arc::new(dir), sink: Arc::default() }
    }
}

/// What a guest's death leaves to report: who it served, its owner and its console.
struct Postmortem {
    guest: String,
    owner: Option<Box<dyn GuestOwner>>,
    console: Option<ConsoleTail>,
    crashes: Crashes,
}

impl Postmortem {
    /// Stops the dead guest, keeps its report (`/cache/crash/vm-<run>.txt`) and hands it to the
    /// node. Returns the report.
    fn file(mut self, runs: &[u32], why: &str) -> String {
        // the console closes once the VM's threads are joined: its tail is whole then
        let vmm = self.owner.as_mut().and_then(|owner| owner.stop());
        let console = self.console.map_or_else(Vec::new, ConsoleTail::finish);
        let text = crash_reports::vm_report(&self.guest, runs, why, vmm.as_deref(), &console);
        static FILED: AtomicU32 = AtomicU32::new(0);
        let run = format!("{}-{}", makepad_devhub::proto::wall_ms(), FILED.fetch_add(1, Ordering::Relaxed));
        let id = self.crashes.dir.save_vm(&run, &text).unwrap_or_else(|e| {
            eprintln!("[devhub] VM crash report not kept: {e}");
            format!("vm-{run}")
        });
        eprintln!("[devhub] {} ({id})", text.lines().next().unwrap_or_default());
        if let Some(sink) = self.crashes.sink.get() {
            sink(CrashReport { id, app: crash_reports::VM_APP.into(), text: text.clone() });
        }
        text
    }
}

trait VmLeaseBackend: Send + Sync {
    fn idle(&self) {}
    fn healthy(&self) -> bool { true }
    fn exclusive(&self) -> bool { false }
    fn ram_bytes(&self) -> u64 { 0 }
    fn venus_ready(&self) -> bool { false }
    fn acquire_gpu(&self, _lease: &str) -> Result<Arc<Guest>, String> { Err("VM GPU unavailable".into()) }
    fn retire(self: Box<Self>) -> io::Result<()> { Ok(()) }
    fn acquire(&self, lease: &str) -> Result<Arc<Guest>, String>;
}

const BOOT: Duration = Duration::from_secs(60);
const GIB: u64 = 1 << 30;
const RESERVE: u64 = 2 * GIB;
const RECLAIM: u64 = 3 * GIB;

#[derive(Clone, Copy)]
struct Budget {
    total: u64,
    free: u64,
    compiling: bool,
}

impl Budget {
    fn size(self) -> u64 {
        // Preserve room for the desktop and a native domain on smaller hosts.
        let share = if self.compiling { self.total / 4 } else { self.total / 8 * 3 };
        share.min(if self.compiling { 4 * GIB } else { 6 * GIB }) & !((2 << 20) - 1)
    }

    fn admit(self, additional: u64) -> Result<(), String> {
        if self.size() < makepad_agent_vm::vmm::guest_mem::RAM_MIN || self.free.min(self.total) < additional.saturating_add(RESERVE) {
            return Err("busy: VM would leave less than 2 GiB available".into());
        }
        Ok(())
    }
}

struct GpuBoot {
    healthy: Box<dyn Fn() -> bool + Send + Sync>,
    open: Arc<CloneVm>,
    crashes: Crashes,
}

struct Prepared {
    backend: Box<dyn VmLeaseBackend>,
    bytes: u64,
    template: bool,
}

/// Only one filesystem may own the persistent target disk. A warm guest is
/// consumed by its first lease so the next lease never inherits Linux caches.
struct Pool {
    budget: Arc<dyn Fn() -> Budget + Send + Sync>,
    prepare: Arc<dyn Fn(u64) -> io::Result<Prepared> + Send + Sync>,
    ready: Arc<Mutex<Option<Prepared>>>,
    warming: Arc<AtomicBool>,
    gpu: Option<GpuBoot>,
}

impl Pool {
    fn gpu_ready(&self, vm: &Prepared) -> bool {
        let Some(gpu) = &self.gpu else { return false };
        let budget = (self.budget)();
        !self.warming.load(Ordering::Acquire) && !vm.template && budget.free >= RECLAIM
            && vm.bytes <= budget.size() && vm.backend.healthy() && (gpu.healthy)()
    }

    fn replenish(&self, budget: Budget) {
        let bytes = budget.size();
        if budget.admit(bytes).is_err() || self.warming.swap(true, Ordering::AcqRel) { return; }
        let (ready, prepare, warming) = (self.ready.clone(), self.prepare.clone(), self.warming.clone());
        if let Err(e) = std::thread::Builder::new().name("devhub-boot".into()).spawn(move || {
            match prepare(bytes) {
                Ok(vm) => *ready.lock().unwrap() = Some(vm),
                Err(e) => eprintln!("[devhub] VM boot: {e}"),
            }
            warming.store(false, Ordering::Release);
        }) {
            self.warming.store(false, Ordering::Release);
            eprintln!("[devhub] VM worker: {e}");
        }
    }
}

impl VmLeaseBackend for Pool {
    fn exclusive(&self) -> bool { true }
    fn ram_bytes(&self) -> u64 { (self.budget)().size() }

    fn venus_ready(&self) -> bool {
        self.ready.try_lock().is_ok_and(|ready| ready.as_ref().is_some_and(|vm| self.gpu_ready(vm)))
    }

    fn acquire_gpu(&self, lease: &str) -> Result<Arc<Guest>, String> {
        let mut ready = self.ready.try_lock().map_err(|_| "busy: VM pool")?;
        if !ready.as_ref().is_some_and(|vm| self.gpu_ready(vm)) {
            return Err("busy: VM GPU unavailable".into());
        }
        let gpu = self.gpu.as_ref().ok_or("VM GPU unavailable")?;
        let warm = ready.take().ok_or("missing warm guest")?;
        let open = gpu.open.clone();
        Disposable::spawn(lease, BOOT, gpu.crashes.clone(), true, move |id, mount, wake| {
            warm.backend.retire()?;
            open(id, mount, wake)
        })
    }

    fn idle(&self) {
        let budget = (self.budget)();
        let mut ready = self.ready.lock().unwrap();
        if budget.free < RECLAIM || ready.as_ref().is_some_and(|v| v.bytes > budget.size() || !v.backend.healthy()) {
            ready.take();
        }
        if ready.is_none() && budget.free >= budget.size() + RECLAIM { self.replenish(budget); }
    }

    fn acquire(&self, lease: &str) -> Result<Arc<Guest>, String> {
        let budget = (self.budget)();
        let mut ready = self.ready.lock().unwrap();
        if ready.as_ref().is_some_and(|v| v.bytes > budget.size() || budget.free < RESERVE) {
            ready.take();
        }
        let Some(vm) = ready.as_ref() else {
            budget.admit(budget.size())?;
            self.replenish(budget);
            return Err("busy: preparing a VM".into());
        };
        // A warm VM is already charged to free_frames. A clone can dirty every page.
        budget.admit(if vm.template { vm.bytes } else { 0 })?;
        let guest = vm.backend.acquire(lease);
        if !vm.template || guest.is_err() { ready.take(); }
        guest
    }
}

impl VmRunner {
    pub(super) fn ram_gb(&self) -> f64 { self.backend.ram_bytes() as f64 / GIB as f64 }

    pub(super) fn idle(&self) {
        if let Ok(leases) = self.leases.try_lock() {
            if leases.is_empty() { self.backend.idle(); }
        }
    }
}

fn probe<T>(create: impl FnOnce() -> Result<T, makepad_agent_vm::vmm::VmmError>, images: impl FnOnce() -> bool) -> io::Result<bool> {
    match create() {
        Ok(vm) => drop(vm),
        Err(makepad_agent_vm::vmm::VmmError::Hv(-38)) => return Ok(false),
        Err(e) => return Err(io::Error::other(format!("vm_create: {e:?}"))),
    }
    Ok(images())
}

#[cfg(not(test))]
pub use provision::Factory;

#[cfg(not(test))]
pub(super) use provision::provision;

#[cfg(not(test))]
mod provision {
    use super::*;
    use makepad_agent_vm::vmm::{HypervisorBackend, VmmError, virtio_blk::{StoreExtentIo, StoreExtentBackend}};
    use makepad_os_core::abi::KernelPalTable;

    type Machine = (Box<dyn HypervisorBackend + Send>, Box<dyn Fn() + Send>);
    pub type Factory = Box<dyn Fn() -> Result<Machine, VmmError> + Send + Sync>;
    const ROOT: u64 = u64::from_be_bytes(*b"MKPVMRT1");
    const TARGET: u64 = u64::from_be_bytes(*b"MKPVMTG1");

    struct Store {
        pal: &'static KernelPalTable,
        // All disk I/O, including the last flush on the I/O worker, owns this token.
        writer: Option<Arc<AtomicBool>>,
    }

    impl Drop for Store {
        fn drop(&mut self) {
            if let Some(writer) = &self.writer { writer.store(false, Ordering::Release); }
        }
    }

    impl StoreExtentIo for Store {
        fn read_blocks(&mut self, lba: u64, dst: &mut [u8]) -> bool {
            (self.pal.store_read_ext)(lba, dst.as_mut_ptr(), dst.len()) == 0
        }

        fn write_blocks(&mut self, lba: u64, src: &[u8], flush: bool) -> bool {
            if self.writer.is_none() { return src.is_empty(); }
            (self.pal.store_write_ext)(lba, src.as_ptr(), src.len(), u32::from(flush)) == 0
        }
    }

    struct Images {
        pal: &'static KernelPalTable,
        writer: Arc<AtomicBool>,
        create: Factory,
        crashes: Crashes,
    }

    impl Images {
        fn disk(&self, id: u64) -> io::Result<StoreExtentBackend<Store>> {
            let (mut lba, mut blocks, mut len) = (0, 0, 0);
            if (self.pal.store_find_extent)(id, &mut lba, &mut blocks, &mut len) != 0 || len < 512 {
                return Err(io::Error::new(io::ErrorKind::NotFound, "missing VM disk"));
            }
            let writer = if id == TARGET {
                if self.writer.swap(true, Ordering::AcqRel) {
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "VM target still in use"));
                }
                Some(self.writer.clone())
            } else { None };
            StoreExtentBackend::new(Store { pal: self.pal, writer }, lba, blocks, len)
                .ok_or_else(|| io::Error::other("invalid VM extent"))
        }

        fn guest(&self, bytes: u64, mount: &SourceMount) -> io::Result<BuildGuest> {
            Ok(BuildGuest::new(bytes, Box::new(self.disk(ROOT)?), Box::new(self.disk(TARGET)?), mount))
        }

        fn images() -> io::Result<(Vec<u8>, Option<Vec<u8>>)> {
            let kernel = std::fs::read(BuildGuest::KERNEL)?;
            let initrd = match std::fs::read("/vm/initrd") {
                Ok(data) => Some(data),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            Ok((kernel, initrd))
        }

        #[cfg(all(target_arch = "aarch64", feature = "gpu-apple-agx"))]
        fn gpu_boot(self: &Arc<Self>, budget: Arc<dyn Fn() -> Budget + Send + Sync>) -> Option<GpuBoot> {
            if !arm::supports_frames(self.pal) { return None }
            let images = self.clone();
            Some(GpuBoot {
                healthy: Box::new(makepados_vm::healthy),
                crashes: self.crashes.clone(),
                open: Arc::new(move |_, mount, wake| {
                    let (kernel, initrd) = Self::images()?;
                    let budget = budget();
                    let bytes = budget.size();
                    budget.admit(bytes).map_err(io::Error::other)?;
                    // Keep the entire GPU working set inside the existing VM
                    // allowance, even while a domain is compiling.
                    let ram = (bytes * 3 / 4) & !((2 << 20) - 1);
                    let guest = images.guest(ram, &mount)?;
                    let vm = makepados_vm::boot_venus(images.pal, guest, &kernel, initrd.as_deref(), bytes - ram)?;
                    let host = HostSession::start(vm.accept_agent(BOOT)?, BuildGuest::proxy(), wake)?;
                    BuildGuest::seed(&host, 1)?;
                    Ok(CloneSession { guard: Box::new(()), owner: Box::new(vm), host, console: None })
                }),
            })
        }

        fn prepare(self: &Arc<Self>, bytes: u64) -> io::Result<Prepared> {
            let (kernel, initrd) = Self::images()?;
            let mount = SourceMount::default();
            let boot = || {
                let guest = self.guest(bytes, &mount)?;
                let (hv, kick) = (self.create)().map_err(|e| io::Error::other(format!("vm_create: {e:?}")))?;
                #[cfg(target_arch = "aarch64")]
                { guest.boot(hv, &kernel, initrd.as_deref(), kick) }
                #[cfg(not(target_arch = "aarch64"))]
                { drop(kick); guest.boot(hv, &kernel, initrd.as_deref()) }
            };
            let vm = boot()?;
            // Only the SMP device bus currently supports saving all interrupt and
            // device state. Never restore an ARM guest from an x86 MachineState.
            #[cfg(not(target_arch = "aarch64"))]
            let vm = if self.pal.version >= 15 {
                match vm.freeze(BOOT).and_then(|template| { template.check_clone()?; Ok(template) }) {
                    Ok(template) => {
                        let images = self.clone();
                        let runner = VmRunner::from_template(Arc::new(template), move |_, mount| {
                            Ok(images.guest(bytes, &mount)?.devices)
                        }, BOOT);
                        let crashes = self.crashes.clone();
                        runner.on_crash(move |report| { if let Some(sink) = crashes.sink.get() { sink(report); } });
                        return Ok(Prepared { backend: runner.backend, bytes, template: true });
                    }
                    Err(e) => {
                        eprintln!("[devhub] template unavailable, booting warm: {e}");
                        boot()?
                    }
                }
            } else { vm };
            #[cfg(not(target_arch = "aarch64"))]
            let transport = vm.accept_agent(BOOT)?.ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "guest agent"))?;
            #[cfg(target_arch = "aarch64")]
            let transport = vm.accept_agent(BOOT)?;
            let runner = VmRunner::warm_with(self.crashes.clone(), Some(mount), vm, transport, BuildGuest::proxy())?;
            Ok(Prepared { backend: runner.backend, bytes, template: false })
        }
    }

    pub(in super::super) fn provision(pal: &'static KernelPalTable, create: Factory, sources: Arc<super::super::LeaseSources>,
        compiling: impl Fn() -> bool + Send + Sync + 'static) -> io::Result<Option<VmRunner>> {
        let crashes = Crashes::new(CrashDir::system());
        let images = Arc::new(Images { pal, create, writer: Arc::default(), crashes: crashes.clone() });
        if !probe(&images.create, || std::path::Path::new(BuildGuest::KERNEL).is_file()
            && images.disk(ROOT).is_ok() && images.disk(TARGET).is_ok())? { return Ok(None); }
        let budget = move || Budget {
            total: pal.total_ram_bytes,
            free: (pal.free_frames)().saturating_mul(pal.page_size),
            compiling: compiling(),
        };
        let initial = budget();
        let bytes = initial.size();
        initial.admit(bytes).map_err(io::Error::other)?;
        let ready = Arc::new(Mutex::new(Some(images.prepare(bytes)?)));
        let budget: Arc<dyn Fn() -> Budget + Send + Sync> = Arc::new(budget);
        #[cfg(all(target_arch = "aarch64", feature = "gpu-apple-agx"))]
        let gpu = images.gpu_boot(budget.clone());
        #[cfg(not(all(target_arch = "aarch64", feature = "gpu-apple-agx")))]
        let gpu = None;
        let pool = Pool { ready, gpu, budget, warming: Arc::default(),
            prepare: Arc::new(move |bytes| images.prepare(bytes)) };
        let mut runner = VmRunner::new(pool, crashes);
        runner.sources = Some(sources);
        Ok(Some(runner))
    }
}

struct Warm(Arc<Guest>, std::thread::JoinHandle<()>);

impl VmLeaseBackend for Warm {
    fn healthy(&self) -> bool { self.0.session().is_ok() }

    fn retire(self: Box<Self>) -> io::Result<()> {
        // Only a boot worker joins. The old guest's vCPU and final disk
        // flush must finish before the next owner opens the target.
        drop(self.0);
        self.1.join().map_err(|_| io::Error::other("warm guest failed"))
    }

    fn acquire(&self, _: &str) -> Result<Arc<Guest>, String> {
        // Only the backend and its current lease hold the guest. The
        // permanent event worker holds the session separately.
        if Arc::strong_count(&self.0) != 1 { return Err("warm VM already leased".into()); }
        self.0.session()?;
        Ok(self.0.clone())
    }
}

struct Disposable {
    open: Arc<CloneVm>,
    timeout: Duration,
    mount_source: bool,
    crashes: Crashes,
}

impl VmLeaseBackend for Disposable {
    fn acquire(&self, lease: &str) -> Result<Arc<Guest>, String> {
        let open = self.open.clone();
        Self::spawn(lease, self.timeout, self.crashes.clone(), self.mount_source,
            move |id, mount, wake| open(id, mount, wake))
    }
}

impl Disposable {
    fn spawn(lease: &str, timeout: Duration, crashes: Crashes, mount_source: bool,
        open: impl FnOnce(&str, SourceMount, Wake) -> io::Result<CloneSession> + Send + 'static,
    ) -> Result<Arc<Guest>, String> {
        let lease = lease.to_string();
        let (guest, events) = Guest::new(SourceMount::default());
        let (state, wake, mount) = (guest.state.clone(), guest.wake.clone(), guest.mount.clone());
        std::thread::Builder::new().name("devhub-clone".into()).spawn(move || {
            // Restore, resume and eventual vCPU joins all belong to this
            // worker. A slow guest cannot stall the lease dispatcher.
            if state.stop.load(Ordering::Acquire) { return; }
            let CloneSession { guard, host, owner, console } = match open(&lease, mount, wake.clone()) {
                Ok(clone) => clone,
                Err(e) => {
                    let _ = state.ready.set(Err(format!("VM restore: {e}")));
                    return;
                }
            };
            *state.guard.lock().unwrap() = Some(guard);
            let session = Arc::new(Session::new(host, wake));
            let postmortem = Postmortem { guest: format!("lease {lease}"), owner: Some(owner), console, crashes };
            let resumed = session.resume(&state, &events, timeout).and_then(|()| {
                if mount_source { session.mount_source(&state, &events, timeout) } else { Ok(()) }
            });
            match resumed {
                Ok(()) => {
                    let _ = state.ready.set(Ok(session.clone()));
                    session.serve(&state, events, postmortem);
                }
                Err(e) => {
                    // A guest that never came up is reported too, unless its lease ended first.
                    let why = format!("VM resume: {e}");
                    if !state.stop.load(Ordering::Acquire) { postmortem.file(&[], &why); }
                    let _ = state.ready.set(Err(why));
                }
            }
            state.release();
        }).map_err(|e| e.to_string())?;
        Ok(guest)
    }
}

#[derive(Default)]
struct State {
    ready: OnceLock<Result<Arc<Session>, String>>,
    guard: Mutex<Option<VmGuard>>,
    stop: AtomicBool,
}

impl State {
    fn release(&self) {
        let guard = self.guard.lock().unwrap().take();
        drop(guard);
    }
}

struct Guest {
    mount: SourceMount,
    state: Arc<State>,
    wake: Wake,
}

impl Guest {
    fn new(mount: SourceMount) -> (Arc<Self>, Receiver<()>) {
        // Coalescing notifications is safe: the actual events stay in
        // HostSession's bounded queues until the worker takes them.
        let (tx, events) = sync_channel(1);
        let wake = Arc::new(move || { let _ = tx.try_send(()); });
        (Arc::new(Self { mount, state: Arc::default(), wake }), events)
    }

    fn session(&self) -> Result<&Arc<Session>, String> {
        let session = self.state.ready.get().ok_or("VM waiting for ResumeAck")?.as_ref().map_err(Clone::clone)?;
        if session.host.is_closed() { return Err("VM session closed".into()); }
        Ok(session)
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Release);
        let _ = self.state.ready.set(Err("VM lease ended".into()));
        self.state.release();
        (self.wake)();
    }
}

struct Job {
    key: RunId,
    exit: OnceLock<i32>,
}

struct Stream {
    job: Arc<Job>,
    log: Arc<File>,
    signal: Option<i32>,
}

impl Stream {
    fn finish(self, code: i32) {
        let flushed = self.log.as_ref().flush();
        drop(self.log);
        let _ = self.job.exit.set(if flushed.is_ok() { code } else { -1 });
    }
}

#[derive(Default)]
struct Streams {
    live: HashMap<u32, Stream>,
    retry: HashMap<u32, i32>,
}

struct Session {
    host: HostSession,
    streams: Mutex<Streams>,
    wake: Wake,
}

impl Session {
    fn new(host: HostSession, wake: Wake) -> Self {
        Self { host, streams: Mutex::default(), wake }
    }

    fn resume(&self, state: &State, events: &Receiver<()>, timeout: Duration) -> io::Result<()> {
        self.wait_ack(state, events, timeout, "ResumeAck", |event| match event {
            SessionEvent::ResumeAck { rng_ok: true, .. } if !self.host.awaiting_resume() => Some(Ok(())),
            SessionEvent::ResumeAck { .. } => Some(Err(io::Error::other("ResumeAck rejected"))),
            _ => None,
        })
    }

    fn mount_source(&self, state: &State, events: &Receiver<()>, timeout: Duration) -> io::Result<()> {
        self.host.mount_workspace(makepad_agent_vm::vmm::virtio_fs::FS_TAG, "/src", true)
            .map_err(|e| io::Error::other(format!("mount /src: {e:?}")))?;
        self.wait_ack(state, events, timeout, "MountAck", |event| match event {
            SessionEvent::MountAck { ok: true, .. } => Some(Ok(())),
            SessionEvent::MountAck { reason, .. } => Some(Err(io::Error::other(format!("mount /src: {reason}")))),
            _ => None,
        })
    }

    fn wait_ack(&self, state: &State, events: &Receiver<()>, timeout: Duration, name: &str,
        accept: impl Fn(SessionEvent) -> Option<io::Result<()>>) -> io::Result<()> {
        let started = Instant::now();
        loop {
            let left = timeout.saturating_sub(started.elapsed());
            if left.is_zero() { return Err(io::Error::other(format!("{name} timed out"))); }
            if state.stop.load(Ordering::Acquire) || self.host.is_closed() {
                return Err(io::Error::other(format!("closed before {name}")));
            }
            if let Some(event) = self.host.try_session_event() {
                if let Some(result) = accept(event) { return result; }
                continue;
            }
            // The same transport reader feeds both bounded queues.
            if self.host.try_event().is_none() {
                let _ = events.recv_timeout(left);
            }
        }
    }

    /// Serves the guest's events until its lease ends or it closes. A close the lease did not
    /// ask for is the guest's death: its report goes to each live run's log before they end.
    fn serve(&self, state: &State, events: Receiver<()>, postmortem: Postmortem) {
        let mut closed = false;
        while !state.stop.load(Ordering::Acquire) {
            let retry = self.retry_signals();
            match self.host.try_event() {
                Some(HostEvent::PtyOut { stream_id, data }) => {
                    let log = self.streams.lock().unwrap().live.get(&stream_id).map(|s| s.log.clone());
                    let Some(log) = log else { continue };
                    if let Err(e) = log.as_ref().write_all(&data) {
                        eprintln!("[devhub] VM log: {e}");
                        self.signal(stream_id, true);
                        self.finish(stream_id, -1);
                    }
                }
                Some(HostEvent::Exit { stream_id, code, .. }) => self.finish(stream_id, code),
                Some(HostEvent::Closed { .. }) => {
                    closed = true;
                    break;
                }
                Some(HostEvent::Surface | HostEvent::Pong { .. }) => {}
                None if retry => { let _ = events.recv_timeout(Duration::from_millis(10)); }
                None => { if events.recv().is_err() { break; } }
            }
        }
        self.host.close();
        let streams = std::mem::take(&mut *self.streams.lock().unwrap());
        if closed && !state.stop.load(Ordering::Acquire) {
            let mut runs: Vec<u32> = streams.live.keys().copied().collect();
            runs.sort_unstable();
            let report = postmortem.file(&runs, "its agent stream closed while its lease held it");
            for stream in streams.live.values() {
                if let Err(e) = stream.log.as_ref().write_all(report.as_bytes()) { eprintln!("[devhub] VM log: {e}"); }
            }
        }
        for (_, stream) in streams.live { stream.finish(-1); }
    }

    fn spawn(&self, job: Arc<Job>, log: File, request: &SpawnRequest) -> Result<(), String> {
        let mut streams = self.streams.lock().unwrap();
        self.host.spawn_agent(job.key.id, request).map_err(|e| format!("VM spawn: {e:?}"))?;
        streams.live.insert(job.key.id, Stream { job, log: Arc::new(log), signal: None });
        Ok(())
    }

    fn signal(&self, id: u32, hard: bool) -> bool {
        let mut streams = self.streams.lock().unwrap();
        let Some(stream) = streams.live.get_mut(&id) else { return false };
        let signal = if hard { SIGKILL } else { SIGTERM };
        if stream.signal == Some(SIGKILL) || stream.signal == Some(signal) { return true; }
        stream.signal = Some(signal);
        match self.host.signal(id, signal) {
            Ok(()) => { streams.retry.remove(&id); }
            Err(SendError::Full) => {
                streams.retry.insert(id, signal);
                (self.wake)();
            }
            Err(_) => return false,
        }
        true
    }

    // Only while the supervisor's control queue is saturated. A hard
    // stop supersedes a pending TERM, even if the lease has since ended.
    fn retry_signals(&self) -> bool {
        let mut streams = self.streams.lock().unwrap();
        streams.retry.retain(|&id, signal| self.host.signal(id, *signal) == Err(SendError::Full));
        !streams.retry.is_empty()
    }

    fn finish(&self, id: u32, code: i32) {
        let stream = self.streams.lock().unwrap().live.remove(&id);
        if let Some(stream) = stream { stream.finish(code); }
    }
}

struct Lease {
    gpu: bool,
    guest: Arc<Guest>,
    ids: Vec<u32>,
}

pub struct VmRunner {
    sources: Option<Arc<super::LeaseSources>>,
    backend: Box<dyn VmLeaseBackend>,
    leases: Mutex<HashMap<String, Lease>>,
    jobs: Mutex<HashMap<u32, (Arc<Job>, Arc<Session>)>>,
    crashes: Crashes,
}

impl VmRunner {
    fn new(backend: impl VmLeaseBackend + 'static, crashes: Crashes) -> Self {
        Self { sources: None, backend: Box::new(backend), leases: Mutex::default(), jobs: Mutex::default(), crashes }
    }

    /// Keep a provisioned build guest and its transport until node shutdown.
    pub fn warm(guard: impl Send + 'static, transport: HostTransport, proxy: Arc<EgressProxy>) -> io::Result<Self> {
        Self::warm_with(Crashes::new(CrashDir::system()), None, guard, transport, proxy)
    }

    fn warm_with(crashes: Crashes, mount: Option<SourceMount>, guard: impl Send + 'static, transport: HostTransport, proxy: Arc<EgressProxy>) -> io::Result<Self> {
        let mount_source = mount.is_some();
        let (guest, events) = Guest::new(mount.unwrap_or_default());
        let host = HostSession::start(transport, proxy, guest.wake.clone())?;
        let session = Arc::new(Session::new(host, guest.wake.clone()));
        let state = guest.state.clone();
        if mount_source {
            BuildGuest::seed(&session.host, 1)?;
            session.resume(&state, &events, BOOT)?;
            session.mount_source(&state, &events, BOOT)?;
        }
        let _ = state.ready.set(Ok(session.clone()));
        let postmortem = Postmortem { guest: "the warm guest".into(), owner: None, console: None, crashes: crashes.clone() };
        let worker = std::thread::Builder::new().name("devhub-warm".into()).spawn(move || {
            let _guard = guard;
            session.serve(&state, events, postmortem);
        })?;
        Ok(Self::new(Warm(guest, worker), crashes))
    }

    /// The provider supplies a fresh disk overlay and workspace per lease.
    pub fn from_template(
        template: Arc<MakepadOsVmTemplate>,
        devices: impl Fn(&str, SourceMount) -> io::Result<LinuxDevices> + Send + Sync + 'static,
        timeout: Duration,
    ) -> Self {
        let open = move |lease: &str, mount: SourceMount, wake: Wake| {
            let proxy = BuildGuest::proxy();
            let (mut vm, host) = MakepadOsVmBackend::start_from_template(&template, devices(lease, mount)?, proxy, wake)?;
            // its console's last 64 KiB, for its report should it die
            let console = vm.take_console().map(ConsoleTail::follow).transpose()?;
            Ok(CloneSession { guard: Box::new(StopVm(vm.machine().clone())), host, owner: Box::new(vm), console })
        };
        let crashes = Crashes::new(CrashDir::system());
        Self::new(Disposable { open: Arc::new(open), timeout, mount_source: true, crashes: crashes.clone() }, crashes)
    }

    /// Hands each dead guest's report to `sink` (the node's record of it) from now on.
    pub fn on_crash(&self, sink: impl Fn(CrashReport) + Send + Sync + 'static) {
        let _ = self.crashes.sink.set(Arc::new(sink));
    }

    fn grant(&self, id: &str, gpu: bool) -> Result<(), String> {
        let mut leases = self.leases.lock().unwrap();
        if let Some(lease) = leases.get(id) {
            return if lease.gpu == gpu { Ok(()) } else { Err("VM lease GPU requirement changed".into()) };
        }
        if self.backend.exclusive() && !leases.is_empty() { return Err("busy: VM target disk already leased".into()); }
        let guest = if gpu { self.backend.acquire_gpu(id)? } else { self.backend.acquire(id)? };
        leases.insert(id.into(), Lease { guest, gpu, ids: Vec::new() });
        Ok(())
    }

    fn lookup(&self, key: RunId) -> Option<(Arc<Job>, Arc<Session>)> {
        self.jobs.lock().unwrap().get(&key.id).filter(|(job, _)| job.key == key).cloned()
    }
}

impl Runner for VmRunner {
    fn lanes(&self) -> &[RunLane] { &[RunLane::Vm] }

    fn lease_start(&self, id: &str) -> Result<(), String> {
        self.grant(id, makepad_devhub::lease::runner::lease_gpu())
    }

    fn start(&self, spec: &RunSpec) -> Result<RunId, String> {
        if spec.lane != RunLane::Vm { return Err("expected a VM run".into()); }
        let (bin, args) = spec.argv.split_first().ok_or("empty command")?;
        if bin.is_empty() { return Err("empty program".into()); }
        let mut request = SpawnRequest {
            bin: bin.clone(), args: args.to_vec(), env: spec.env.clone(),
            cwd: spec.cwd.to_str().ok_or("VM cwd must be UTF-8")?.into(), cols: 120, rows: 40,
        };
        // Source shipping can finish before a cold GPU boot. Only the run
        // worker waits for the handshake, outside all runner locks.
        let boot = self.leases.lock().unwrap().get(&spec.lease)
            .filter(|l| l.gpu).map(|l| l.guest.state.clone());
        if let Some(state) = &boot { state.ready.wait().as_ref().map_err(Clone::clone)?; }
        let state = {
            let leases = self.leases.lock().unwrap();
            let lease = leases.get(&spec.lease).ok_or("inactive VM lease")?;
            if boot.as_ref().is_some_and(|s| !Arc::ptr_eq(s, &lease.guest.state)) { return Err("VM lease ended".into()); }
            lease.guest.session()?;
            if let Some(sources) = &self.sources {
                let source = sources.source(spec)?;
                // Pin the checked generation, even if a later live ship publishes a new one.
                let view = source.current();
                if view.id != spec.source_id() { return Err("stale VM source".into()); }
                lease.guest.mount.bind(&view.id, view.clone(), makepad_devhub::proto::wall_ms() / 1000)?;
                request.cwd = source.cwd;
                request.env.retain(|(k, _)| k != "PWD" && k != "CARGO_TARGET_DIR");
                request.env.push(("PWD".into(), request.cwd.clone()));
                request.env.push(("CARGO_TARGET_DIR".into(), "/target".into()));
            }
            lease.guest.state.clone()
        };
        let log = File::options().create(true).append(true).open(&spec.log).map_err(|e| e.to_string())?;
        let mut leases = self.leases.lock().unwrap();
        let lease = leases.get_mut(&spec.lease).filter(|l| Arc::ptr_eq(&l.guest.state, &state)).ok_or("VM lease ended")?;
        let session = lease.guest.session()?;
        // Never reuse a PTY id: descendants may write even after ExitStatus.
        static NEXT: AtomicU32 = AtomicU32::new(STREAM_SURFACE + 1);
        let id = NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| "VM stream ids exhausted")?;
        let key = RunId { id, start: makepad_devhub::proto::wall_ms().max(1) };
        let job = Arc::new(Job { key, exit: OnceLock::new() });
        session.spawn(job.clone(), log, &request)?;
        lease.ids.push(id);
        self.jobs.lock().unwrap().insert(id, (job, session.clone()));
        Ok(key)
    }

    fn poll(&self, key: RunId) -> RunPoll {
        let Some((job, _)) = self.lookup(key) else { return RunPoll::Exited(-1) };
        job.exit.get().map_or(RunPoll::Running, |&code| RunPoll::Exited(code))
    }

    fn alive(&self, key: RunId) -> bool { self.poll(key) == RunPoll::Running }

    fn activity(&self, _: RunId) -> Option<makepad_devhub::os::Activity> { None }

    fn request_stop(&self, key: RunId) -> bool {
        self.lookup(key).is_some_and(|(_, session)| session.signal(key.id, false))
    }

    fn end(&self, key: RunId, hard: bool) {
        if let Some((_, session)) = self.lookup(key) { session.signal(key.id, hard); }
    }

    fn lease_end(&self, id: &str) {
        let Some(lease) = self.leases.lock().unwrap().remove(id) else { return };
        for stream in lease.ids {
            let run = self.jobs.lock().unwrap().remove(&stream);
            if let Some((_, session)) = run {
                session.signal(stream, true);
                session.finish(stream, -1);
            }
        }
        // Last owner for a clone; wake its worker even during resume.
        drop(lease.guest);
    }
}

// Host harness: rustc --test --edition=2021 -Dwarnings os/jit_host/src/devhub_node.rs
// with --extern for the three workspace libraries and -L for Cargo's dependency directories.
// This bypasses the resident binary's freestanding linker and PAL entry point.
#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{ActiveLeases, CompositeRunner};
    use makepad_agent_vm::supervisor::NOT_RESUMED;
    use makepad_agent_vm_proto::io::{read_frame, write_frame};
    use makepad_agent_vm_proto::{Frame, FrameDecoder, Message, STREAM_CONTROL, STREAM_PROXY_BASE};
    use makepad_devhub::os::Activity;
    use std::fs;
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::mpsc::{channel, Sender};

    const STEP: Duration = Duration::from_secs(3);

    fn until<T>(mut f: impl FnMut() -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(value) = f() { return value; }
            assert!(start.elapsed() < STEP, "timed out waiting for VM worker");
            std::thread::yield_now();
        }
    }

    struct Logs(PathBuf);

    impl Logs {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("devhub-vm-{name}-{}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        /// A crash store of its own: `var` the kernel's, `cache` the guests'.
        fn crashes(&self) -> Crashes {
            Crashes::new(CrashDir::new(self.0.join("var"), self.0.join("cache")))
        }

        /// The guest reports kept so far.
        fn kept(&self) -> Vec<String> {
            let dir = CrashDir::new(self.0.join("var"), self.0.join("cache"));
            dir.pending().iter().map(|id| dir.report(id).unwrap().text).collect()
        }

        fn spec(&self, lease: &str, run: u32) -> RunSpec {
            RunSpec {
                lease: lease.into(), run, argv: vec!["cargo".into(), "test".into(), "--lib".into()],
                env: vec![("MODE".into(), "one two".into())], cwd: "/workspace/src".into(),
                log: self.0.join(format!("{lease}-{run}.log")), lane: RunLane::Vm,
            }
        }
    }

    impl Drop for Logs {
        fn drop(&mut self) { fs::remove_dir_all(&self.0).unwrap(); }
    }

    struct Script {
        socket: TcpStream,
        decoder: FrameDecoder,
    }

    impl Script {
        fn pair() -> (HostTransport, Self) {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            socket.set_nodelay(true).unwrap();
            socket.set_read_timeout(Some(STEP)).unwrap();
            socket.set_write_timeout(Some(STEP)).unwrap();
            let host = HostTransport::from_tcp(listener.accept().unwrap().0).unwrap();
            (host, Self { socket, decoder: FrameDecoder::new() })
        }

        fn next(&mut self) -> Frame {
            read_frame(&mut self.socket, &mut self.decoder).unwrap().expect("guest transport closed")
        }

        fn send(&mut self, stream: u32, message: Message) {
            write_frame(&mut self.socket, stream, &message).unwrap();
        }

        fn spawn(&mut self, spec: &RunSpec) -> u32 {
            let frame = self.next();
            let Message::SpawnAgent { bin, args, env, cwd, .. } = frame.message else { panic!("{frame:?}") };
            assert_eq!(bin, spec.argv[0]);
            assert_eq!(args, spec.argv[1..]);
            assert_eq!(env, spec.env);
            assert_eq!(PathBuf::from(cwd), spec.cwd);
            frame.stream_id
        }

        fn output(&mut self, stream: u32, data: &[u8]) {
            self.send(stream, Message::PtyOut { data: data.to_vec() });
        }

        fn exit(&mut self, stream: u32, code: i32) {
            self.send(stream, Message::ExitStatus { code, signal: 0 });
        }

        fn signal(&mut self, stream_id: u32, signum: i32) {
            assert_eq!(self.next(), Frame { stream_id, message: Message::Signal { signum } });
        }

        fn ack(&mut self, generation: u64, rng_ok: bool) {
            self.send(STREAM_CONTROL, Message::ResumeAck { generation, clock_ok: true, rng_ok });
        }
    }

    fn proxy() -> Arc<EgressProxy> { BuildGuest::proxy() }

    fn warm(logs: &Logs) -> (VmRunner, Script) {
        let (transport, guest) = Script::pair();
        (VmRunner::warm_with(logs.crashes(), None, (), transport, proxy()).unwrap(), guest)
    }

    fn exited(runner: &dyn Runner, run: RunId, expected: i32) {
        until(|| match runner.poll(run) {
            RunPoll::Running => None,
            RunPoll::Exited(code) => { assert_eq!(code, expected); Some(()) }
        });
        assert!(!runner.alive(run));
        assert_eq!(runner.poll(run), RunPoll::Exited(expected));
    }

    #[test]
    fn unavailable_hypervisor_and_missing_images_leave_the_domain_lane_alone() {
        use makepad_agent_vm::vmm::VmmError;
        assert!(!probe::<()>(|| Err(VmmError::Hv(-38)), || panic!("no filesystem probe")).unwrap());
        assert!(probe::<()>(|| Err(VmmError::Hv(-12)), || true).is_err());
        let (dropped, drops) = channel();
        assert!(!probe(|| Ok(Guard("probe".into(), dropped)), || {
            assert_eq!(drops.try_recv().unwrap(), "probe");
            false
        }).unwrap());
        assert!(probe(|| Ok(()), || true).unwrap());
        assert!(NODE_VM.get().is_none());
    }

    #[test]
    fn memory_budget_counts_only_additional_pages_and_reclaims_idle_guests() {
        let compiling = Budget { total: 16 * GIB, free: 6 * GIB, compiling: true };
        let quiet = Budget { compiling: false, ..compiling };
        assert_eq!((compiling.size(), quiet.size()), (4 * GIB, 6 * GIB));
        assert_eq!(Budget { total: 8 * GIB, ..compiling }.size(), 2 * GIB);
        assert!(compiling.admit(4 * GIB).is_ok());
        assert!(compiling.admit(4 * GIB + 1).unwrap_err().starts_with("busy:"));
        assert!(quiet.admit(6 * GIB).is_err());
        assert!(quiet.admit(0).is_ok());
        let logs = Logs::new("governor");
        let (vm, _script) = warm(&logs);
        let ready = Arc::new(Mutex::new(Some(Prepared { backend: vm.backend, bytes: 4 * GIB, template: false })));
        let budget = Arc::new(Mutex::new(compiling));
        let current = budget.clone();
        let healthy = Arc::new(AtomicBool::new(false));
        let probe = healthy.clone();
        let pool = Pool {
            budget: Arc::new(move || *current.lock().unwrap()),
            prepare: Arc::new(|_| panic!("must not rewarm under pressure")),
            ready: ready.clone(), warming: Arc::default(),
            gpu: Some(GpuBoot { healthy: Box::new(move || probe.load(Ordering::Acquire)),
                open: Arc::new(|_, _, _| panic!("capability check acquired a VM")), crashes: logs.crashes() }),
        };
        let runner = VmRunner::new(pool, logs.crashes());
        assert_eq!(runner.ram_gb(), 4.);
        assert_eq!(vm_vulkan_name(&runner), "");
        assert!(runner.grant("unhealthy", true).is_err());
        healthy.store(true, Ordering::Release);
        {
            let _slot = ready.lock().unwrap();
            assert_eq!(vm_vulkan_name(&runner), "");
        }
        assert_eq!(vm_vulkan_name(&runner), "venus");
        healthy.store(false, Ordering::Release);
        assert_eq!(vm_vulkan_name(&runner), "");
        healthy.store(true, Ordering::Release);
        budget.lock().unwrap().free = RECLAIM;
        runner.idle();
        assert!(ready.lock().unwrap().is_some());
        budget.lock().unwrap().free -= 1;
        runner.idle();
        assert!(ready.lock().unwrap().is_none());
        assert_eq!(vm_vulkan_name(&runner), "");
        assert!(runner.lease_start("pressure").unwrap_err().starts_with("busy:"));
        assert!(runner.leases.lock().unwrap().is_empty());
    }

    #[test]
    fn only_gpu_grants_replace_the_cpu_guest_and_wait_for_its_disk() {
        let logs = Logs::new("venus");
        let (warm, _cpu) = warm(&logs);
        let ready = Arc::new(Mutex::new(Some(Prepared { backend: warm.backend, bytes: 4 * GIB, template: false })));
        let (started, opened) = channel();
        let (retired, released) = channel();
        let released = Mutex::new(released);
        let pool = Pool {
            budget: Arc::new(|| Budget { total: 16 * GIB, free: 6 * GIB, compiling: true }),
            prepare: Arc::new(|_| panic!("unexpected rewarm")),
            ready: ready.clone(), warming: Arc::default(),
            gpu: Some(GpuBoot {
                healthy: Box::new(|| true), crashes: logs.crashes(),
                open: Arc::new(move |id, _, wake| {
                    assert_eq!(released.lock().unwrap().try_recv().unwrap(), "disk");
                    assert_eq!(id, "render");
                    let (transport, script) = Script::pair();
                    let host = HostSession::start_with_resume_gate(transport, proxy(), wake, None)?;
                    host.send_resume_seed([42; 64], 1234, 17).unwrap();
                    started.send(script).unwrap();
                    Ok(CloneSession { guard: Box::new(()), owner: Box::new(()), host, console: None })
                }),
            }),
        };
        let runner = VmRunner::new(pool, logs.crashes());
        runner.grant("cpu", false).unwrap();
        assert!(runner.grant("cpu", true).is_err());
        assert!(runner.grant("render", true).is_err());
        assert!(opened.try_recv().is_err());
        assert_eq!(vm_vulkan_name(&runner), "");
        runner.lease_end("cpu");
        let (transport, _second) = Script::pair();
        let cpu = VmRunner::warm_with(logs.crashes(), None, Guard("disk".into(), retired), transport, proxy()).unwrap();
        *ready.lock().unwrap() = Some(Prepared { backend: cpu.backend, bytes: 4 * GIB, template: false });
        assert_eq!(vm_vulkan_name(&runner), "venus");
        runner.grant("render", true).unwrap();
        runner.grant("render", true).unwrap();
        assert_eq!(vm_vulkan_name(&runner), "");
        let mut guest = opened.recv_timeout(STEP).unwrap();
        assert!(matches!(guest.next().message, Message::ResumeSeed { generation: 17, .. }));
        guest.ack(17, true);
        assert!(matches!(guest.next().message, Message::MountWorkspace { read_only: true, .. }));
        guest.send(STREAM_CONTROL, Message::MountAck { ok: true, reason: String::new() });
        let spec = logs.spec("render", 1);
        let run = runner.start(&spec).unwrap();
        let stream = guest.spawn(&spec);
        guest.exit(stream, 0);
        exited(&runner, run, 0);
        runner.lease_end("render");
        assert_eq!(vm_vulkan_name(&runner), "");
    }

    #[test]
    fn vm_pins_the_sealed_domain_view_and_denies_egress() {
        use super::super::{GitCache, LeaseSourceSink, LeaseSources, Pin};
        use makepad_agent_vm::vmm::virtio_fs::{FsBackend, ENOENT, FS_ROOT_INO};
        let logs = Logs::new("source");
        let (transport, mut agent) = Script::pair();
        let mount = SourceMount::default();
        let mut fs = mount.fs();
        let mounted = std::thread::spawn(move || {
            assert!(matches!(agent.next().message, Message::ResumeSeed { generation: 1, .. }));
            agent.ack(1, true);
            assert!(matches!(agent.next().message, Message::MountWorkspace { tag, target, read_only: true }
                if tag == "workspace" && target == "/src"));
            agent.send(STREAM_CONTROL, Message::MountAck { ok: true, reason: String::new() });
            agent
        });
        let mut runner = VmRunner::warm_with(logs.crashes(), Some(mount), (), transport, BuildGuest::proxy()).unwrap();
        let mut agent = mounted.join().unwrap();
        let sources = Arc::new(LeaseSources {
            cache: Mutex::new(GitCache::new(logs.0.join("git"), u64::MAX)),
            leases: Mutex::default(), notify: Box::new(|_, _| {}),
        });
        runner.sources = Some(sources.clone());
        let (tip, pack) = super::super::tests::commit_pack(b"base");
        let pin = Pin::at(&tip.to_string());
        sources.lease_start("build").unwrap();
        runner.lease_start("build").unwrap();
        let mut spec = logs.spec("build", 1);
        spec.cwd = "new".into();
        assert!(runner.start(&spec).is_err());
        sources.git_put_pack("build", "makepad", &pack).unwrap();
        sources.ship_blob("build", "new/x", 0, b"edit", 4, false).unwrap();
        let id = sources.ship_commit("build", &pin, &["new/x".into()], &["lib.rs".into()], false).unwrap();
        spec.env.push(("DEVHUB_SOURCE_ID".into(), id));
        let original = sources.source(&spec).unwrap().current();
        let before = Arc::strong_count(&original);
        let run = runner.start(&spec).unwrap();
        assert_eq!(Arc::strong_count(&original), before + 1);
        spec.cwd = "/src/new".into();
        spec.env.extend([("PWD".into(), "/src/new".into()), ("CARGO_TARGET_DIR".into(), "/target".into())]);
        let stream = agent.spawn(&spec);
        let dir = fs.lookup(FS_ROOT_INO, b"new").unwrap();
        let file = fs.lookup(dir.ino, b"x").unwrap();
        assert_eq!(fs.read(file.ino, 0, 4).unwrap(), b"edit");
        assert_eq!(fs.lookup(FS_ROOT_INO, b"lib.rs"), Err(ENOENT));
        let new_id = sources.ship_commit("build", &pin, &[], &[], true).unwrap();
        spec.cwd = ".".into();
        assert!(runner.start(&spec).unwrap_err().contains("stale"));
        spec.env.iter_mut().find(|(k, _)| k == "DEVHUB_SOURCE_ID").unwrap().1 = new_id;
        assert!(runner.start(&spec).unwrap_err().contains("/src shows"));
        assert_eq!(fs.lookup(FS_ROOT_INO, b"lib.rs"), Err(ENOENT));
        agent.send(STREAM_PROXY_BASE, Message::ProxyConnect { host: "example.com".into(), port: 443 });
        assert!(matches!(agent.next().message, Message::ProxyConnectAck { ok: false, .. }));
        agent.exit(stream, 0);
        exited(&runner, run, 0);
        runner.lease_end("build");
        sources.lease_end("build");
    }

    #[test]
    fn warm_reuse_preserves_status_and_separates_late_output() {
        let logs = Logs::new("warm");
        let (runner, mut guest) = warm(&logs);
        let a = logs.spec("first", 1);
        assert!(runner.start(&a).is_err());
        assert!(!a.log.exists());
        runner.lease_start(&a.lease).unwrap();
        runner.lease_start(&a.lease).unwrap();
        assert!(runner.lease_start("other").is_err());
        let mut bad = logs.spec("first", 2);
        bad.lane = RunLane::Domain;
        assert!(runner.start(&bad).is_err());
        bad.lane = RunLane::Vm;
        bad.argv.clear();
        assert!(runner.start(&bad).is_err());
        assert!(!bad.log.exists());
        let first = runner.start(&a).unwrap();
        let stream = guest.spawn(&a);
        assert_eq!(runner.poll(first), RunPoll::Running);
        // The PTY merges both file descriptors and may carry non-UTF8 bytes.
        guest.output(stream, b"stdout\n");
        until(|| (fs::read(&a.log).unwrap() == b"stdout\n").then_some(()));
        guest.output(stream, b"stderr\xff\n");
        guest.exit(stream, 0);
        exited(&runner, first, 0);
        assert!(!runner.request_stop(first));
        runner.end(first, true);
        runner.lease_end(&a.lease);
        assert!(runner.start(&a).is_err());

        let b = logs.spec("second", 1);
        runner.lease_start(&b.lease).unwrap();
        let second = runner.start(&b).unwrap();
        let next = guest.spawn(&b);
        assert_ne!(first, second);
        assert_ne!(stream, next);
        guest.output(stream, b"late");
        guest.exit(stream, 7);
        guest.output(next, b"failed");
        guest.exit(next, 101);
        exited(&runner, second, 101);
        runner.lease_end(&b.lease);
        assert_eq!(fs::read(a.log).unwrap(), b"stdout\nstderr\xff\n");
        assert_eq!(fs::read(b.log).unwrap(), b"failed");
        assert!(logs.kept().is_empty(), "runs that end and leases that end leave no report");
        // the warm guest dies between leases: its report says so
        drop(guest);
        let kept = until(|| Some(logs.kept()).filter(|k| !k.is_empty()));
        assert!(kept[0].starts_with("MakepadOS VM crash: its agent stream closed while its lease held it (the warm guest, no run)\n"), "{}", kept[0]);
    }

    #[test]
    fn signals_escalate_once_and_lease_end_kills_only_live_streams() {
        let logs = Logs::new("signals");
        let (runner, mut guest) = warm(&logs);
        let (a, b) = (logs.spec("build", 1), logs.spec("build", 2));
        runner.lease_start("build").unwrap();
        let first = runner.start(&a).unwrap();
        let second = runner.start(&b).unwrap();
        let (one, two) = (guest.spawn(&a), guest.spawn(&b));
        let unknown = RunId { start: first.start + 1, ..first };
        assert!(!runner.request_stop(unknown));
        runner.end(unknown, true);
        assert_eq!(runner.poll(unknown), RunPoll::Exited(-1));
        assert!(runner.request_stop(first));
        runner.end(first, false);
        runner.end(first, true);
        runner.end(first, true);
        guest.signal(one, SIGTERM);
        guest.signal(one, SIGKILL);
        guest.send(one, Message::ExitStatus { code: 137, signal: SIGKILL });
        exited(&runner, first, 137);
        assert!(runner.alive(second));
        runner.lease_end("build");
        runner.lease_end("build");
        guest.signal(two, SIGKILL);
        assert!(!runner.alive(second));
        runner.lease_start("next").unwrap();
        let spec = logs.spec("next", 1);
        let run = runner.start(&spec).unwrap();
        let stream = guest.spawn(&spec);
        drop(guest);
        exited(&runner, run, -1);
        let kept = logs.kept();
        assert_eq!(kept.len(), 1);
        assert!(kept[0].starts_with(&format!("MakepadOS VM crash: its agent stream closed while its lease held it (the warm guest, run {stream})\n")), "{}", kept[0]);
        assert_eq!(fs::read_to_string(&spec.log).unwrap(), kept[0], "the run's log ends with it");
        runner.lease_end("next");
        assert!(runner.lease_start("closed").is_err());
    }

    struct Guard(String, Sender<String>);

    impl Drop for Guard {
        fn drop(&mut self) { let _ = self.1.send(self.0.clone()); }
    }

    impl GuestOwner for () {
        fn stop(&mut self) -> Option<String> { None }
    }

    fn clones(logs: &Logs, timeout: Duration) -> (VmRunner, Receiver<Script>, Receiver<String>) {
        let (scripts, incoming) = channel();
        let (dropped, drops) = channel();
        let open = move |id: &str, _: SourceMount, wake: Wake| {
            let (transport, script) = Script::pair();
            let host = HostSession::start_with_resume_gate(transport, proxy(), wake, None)?;
            host.send_resume_seed([42; 64], 1234, 17).unwrap();
            scripts.send(script).unwrap();
            Ok(CloneSession { guard: Box::new(Guard(id.into(), dropped.clone())), host, owner: Box::new(()), console: None })
        };
        let crashes = logs.crashes();
        (VmRunner::new(Disposable { open: Arc::new(open), timeout, mount_source: false, crashes: crashes.clone() }, crashes), incoming, drops)
    }

    #[test]
    fn clone_requires_matching_resume_ack_and_is_destroyed_at_lease_end() {
        let logs = Logs::new("clone");
        let (runner, incoming, drops) = clones(&logs, STEP);
        for id in ["one", "two"] {
            let spec = logs.spec(id, 1);
            runner.lease_start(id).unwrap();
            runner.lease_start(id).unwrap();
            let mut guest = incoming.recv_timeout(STEP).unwrap();
            assert!(matches!(guest.next(), Frame { stream_id: STREAM_CONTROL, message: Message::ResumeSeed { generation: 17, .. } }));
            assert!(runner.start(&spec).unwrap_err().contains("waiting"));
            guest.ack(16, true);
            // The reply proves that the supervisor consumed the stale ack.
            guest.send(STREAM_PROXY_BASE, Message::ProxyConnect { host: "invalid".into(), port: 1 });
            assert_eq!(guest.next().message, Message::ProxyConnectAck { ok: false, reason: NOT_RESUMED.into() });
            assert!(runner.start(&spec).unwrap_err().contains("waiting"));
            assert!(!spec.log.exists());
            guest.ack(17, true);
            let run = until(|| match runner.start(&spec) {
                Err(e) if e.contains("waiting") => None,
                result => Some(result.unwrap()),
            });
            let stream = guest.spawn(&spec);
            guest.exit(stream, 0);
            exited(&runner, run, 0);
            assert!(drops.try_recv().is_err());
            runner.lease_end(id);
            assert_eq!(drops.try_recv().unwrap(), id);
            assert!(read_frame(&mut guest.socket, &mut guest.decoder).unwrap().is_none());
        }
        assert!(logs.kept().is_empty(), "a lease's own end is no crash");
    }

    #[test]
    fn clone_rejection_timeout_and_early_release_never_start_commands() {
        let logs = Logs::new("gate");
        for (id, timeout) in [("rejected", STEP), ("timeout", Duration::from_millis(40)), ("release", STEP)] {
            let (runner, incoming, drops) = clones(&logs, timeout);
            let spec = logs.spec(id, 1);
            runner.lease_start(id).unwrap();
            let mut guest = incoming.recv_timeout(STEP).unwrap();
            assert!(matches!(guest.next().message, Message::ResumeSeed { generation: 17, .. }));
            if id == "rejected" { guest.ack(17, false); }
            if id == "release" { runner.lease_end(id); }
            assert_eq!(drops.recv_timeout(STEP).unwrap(), id);
            if id != "release" {
                let err = until(|| {
                    let err = runner.start(&spec).unwrap_err();
                    (!err.contains("waiting")).then_some(err)
                });
                assert!(err.contains(if id == "rejected" { "rejected" } else { "timed out" }), "{err}");
            }
            assert!(!spec.log.exists());
            assert!(read_frame(&mut guest.socket, &mut guest.decoder).unwrap().is_none());
            runner.lease_end(id);
        }
        // a guest that never came up is reported; one whose lease ended first is not
        let kept = logs.kept();
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert!(kept[0].starts_with("MakepadOS VM crash: VM resume: ResumeAck rejected (lease rejected, no run)\n"), "{}", kept[0]);
        assert!(kept[1].starts_with("MakepadOS VM crash: VM resume: ResumeAck timed out (lease timeout, no run)\n"), "{}", kept[1]);
    }

    /// A clone's owner that says, once stopped, how its guest died; its console closes then.
    struct Dying(Option<std::sync::mpsc::Sender<Vec<u8>>>);

    impl GuestOwner for Dying {
        fn stop(&mut self) -> Option<String> {
            self.0.take();
            Some("vCPU 0: guest shutdown (power-off or triple fault), rip unknown".into())
        }
    }

    /// A guest that dies mid-run (its agent stream closes while its lease holds it) leaves its
    /// report, with the VMM's exit and its console's last words, in each live run's log, in the
    /// crash store until the fleet acks it, and with the node; its runs end -1.
    #[test]
    fn a_guest_that_dies_mid_run_leaves_its_report_with_its_runs_and_the_node() {
        let logs = Logs::new("crash");
        let (scripts, incoming) = channel();
        let open = move |_: &str, _: SourceMount, wake: Wake| {
            let (transport, script) = Script::pair();
            let host = HostSession::start_with_resume_gate(transport, proxy(), wake, None)?;
            host.send_resume_seed([42; 64], 1234, 17).unwrap();
            let (console, output) = channel();
            console.send(b"[    0.100000] booting\n".to_vec()).unwrap();
            console.send(b"Kernel panic - not syncing: Attempted to kill init!\n".to_vec()).unwrap();
            scripts.send(script).unwrap();
            Ok(CloneSession { guard: Box::new(()), host, owner: Box::new(Dying(Some(console))), console: Some(ConsoleTail::follow(output)?) })
        };
        let crashes = logs.crashes();
        let runner = VmRunner::new(Disposable { open: Arc::new(open), timeout: STEP, mount_source: false, crashes: crashes.clone() }, crashes);
        let told = Arc::new(Mutex::new(Vec::new()));
        let t = told.clone();
        runner.on_crash(move |report| t.lock().unwrap().push(report));
        runner.lease_start("doomed").unwrap();
        let mut guest = incoming.recv_timeout(STEP).unwrap();
        assert!(matches!(guest.next().message, Message::ResumeSeed { generation: 17, .. }));
        guest.ack(17, true);
        let (a, b) = (logs.spec("doomed", 1), logs.spec("doomed", 2));
        let first = until(|| match runner.start(&a) {
            Err(e) if e.contains("waiting") => None,
            result => Some(result.unwrap()),
        });
        let second = runner.start(&b).unwrap();
        let (one, two) = (guest.spawn(&a), guest.spawn(&b));
        guest.output(one, b"compiling\n");
        until(|| (fs::read(&a.log).unwrap() == b"compiling\n").then_some(()));
        drop(guest);
        exited(&runner, first, -1);
        exited(&runner, second, -1);
        let kept = logs.kept();
        assert_eq!(kept.len(), 1);
        let report = &kept[0];
        let console = "[    0.100000] booting\nKernel panic - not syncing: Attempted to kill init!\n";
        assert_eq!(*report, format!(
            "MakepadOS VM crash: vCPU 0: guest shutdown (power-off or triple fault), rip unknown (lease doomed, run {one}, {two})\n\
             its agent stream closed while its lease held it\n\
             VMM: vCPU 0: guest shutdown (power-off or triple fault), rip unknown\n\
             console: its last {} bytes\n{console}", console.len()));
        assert_eq!(fs::read_to_string(&a.log).unwrap(), format!("compiling\n{report}"), "each live run's log ends with it");
        assert_eq!(fs::read_to_string(&b.log).unwrap(), *report);
        let told = told.lock().unwrap();
        assert_eq!(told.len(), 1, "the node is told once");
        assert_eq!((told[0].app.as_str(), &told[0].text), (crash_reports::VM_APP, report));
        assert!(told[0].id.starts_with("vm-") && CrashDir::new(logs.0.join("var"), logs.0.join("cache")).pending() == [told[0].id.clone()]);
        runner.lease_end("doomed");
    }

    #[derive(Default)]
    struct Domain {
        active: Mutex<ActiveLeases>,
        changes: Mutex<Vec<&'static str>>,
        key: OnceLock<RunId>,
        stopped: AtomicBool,
    }

    impl Runner for Domain {
        fn lanes(&self) -> &[RunLane] { &[RunLane::Domain] }

        fn lease_start(&self, id: &str) -> Result<(), String> {
            self.active.lock().unwrap().start(id, || self.changes.lock().unwrap().push("pause"));
            Ok(())
        }

        fn lease_end(&self, id: &str) {
            self.active.lock().unwrap().end(id, || self.changes.lock().unwrap().push("resume"));
        }

        fn start(&self, spec: &RunSpec) -> Result<RunId, String> {
            assert_eq!(spec.lane, RunLane::Domain);
            assert!(self.active.lock().unwrap().ids.contains(&spec.lease));
            Ok(*self.key.get().unwrap())
        }

        fn poll(&self, id: RunId) -> RunPoll {
            if self.alive(id) { RunPoll::Running } else { RunPoll::Exited(23) }
        }

        fn end(&self, id: RunId, _: bool) {
            assert_eq!(self.key.get(), Some(&id));
            self.stopped.store(true, Ordering::Release);
        }

        fn activity(&self, id: RunId) -> Option<Activity> {
            assert_eq!(self.key.get(), Some(&id));
            Some(Activity { io_bytes: 17, ..Activity::default() })
        }

        fn alive(&self, id: RunId) -> bool {
            assert_eq!(self.key.get(), Some(&id));
            !self.stopped.load(Ordering::Acquire)
        }
    }

    #[test]
    fn composite_routes_colliding_ids_and_shares_one_prewarm_pause() {
        let logs = Logs::new("composite");
        let (vm, mut guest) = warm(&logs);
        let domain = Arc::new(Domain::default());
        let mut runner = CompositeRunner { domain: domain.clone(), vm: None, lease_lane: RunLane::Domain };
        let build = logs.spec("build", 1);
        assert_eq!(runner.lanes(), [RunLane::Domain]);
        assert!(runner.start(&build).is_err());
        let mut command = std::process::Command::new("unsupported");
        for backend in [&vm as &dyn Runner, &runner] {
            assert!(matches!(backend.spawn(&mut command, None), Err(e) if e.kind() == io::ErrorKind::Unsupported));
        }
        let vm = Arc::new(vm);
        runner.vm = Some(vm.clone());
        let vm_lane = CompositeRunner { lease_lane: RunLane::Vm, ..runner.clone() };
        assert_eq!(runner.lanes(), [RunLane::Domain, RunLane::Vm]);
        runner.lease_start("jit").unwrap();
        vm_lane.lease_start("build").unwrap();
        vm_lane.lease_start("build").unwrap();
        assert!(vm_lane.lease_start("overlap").is_err());
        let guest_run = runner.start(&build).unwrap();
        let stream = guest.spawn(&build);
        // Force identical backend-local identities, including the timestamp.
        let raw = vm.jobs.lock().unwrap()[&stream].0.key;
        domain.key.set(raw).unwrap();
        let mut jit = logs.spec("jit", 1);
        jit.lane = RunLane::Process;
        assert!(runner.start(&jit).is_err());
        jit.lane = RunLane::Domain;
        let local = runner.start(&jit).unwrap();
        assert_ne!(local, guest_run);
        assert_eq!(runner.activity(local).unwrap().io_bytes, 17);
        assert!(runner.activity(guest_run).is_none());
        assert!(runner.alive(local) && runner.alive(guest_run));
        assert!(runner.request_stop(guest_run));
        guest.signal(stream, SIGTERM);
        runner.end(local, true);
        exited(&runner, local, 23);
        assert_eq!(runner.poll(guest_run), RunPoll::Running);
        runner.lease_end("jit");
        assert_eq!(*domain.changes.lock().unwrap(), ["pause"]);
        runner.end(guest_run, true);
        guest.signal(stream, SIGKILL);
        guest.exit(stream, 137);
        exited(&runner, guest_run, 137);
        vm_lane.lease_end("build");
        assert_eq!(*domain.changes.lock().unwrap(), ["pause", "resume"]);
        vm_lane.lease_start("only-vm").unwrap();
        vm_lane.lease_end("only-vm");
        assert_eq!(*domain.changes.lock().unwrap(), ["pause", "resume", "pause", "resume"]);
        drop(guest);
        until(|| (logs.kept().len() == 1).then_some(()));
    }
}

/// The ARM PAL uses a single run loop and whole register sets. All RAM
/// transfers go through the PAL so clone writes follow the Stage-2 mapping.
#[cfg(all(not(test), target_arch = "aarch64"))]
pub mod arm {
    use super::*;
    use makepad_agent_vm::vmm::{HypervisorBackend, RamBacking, VcpuHandle, VmTemplate, VmmError};
    use makepad_os_core::{abi::KernelPalTable, hv::*};
    use std::sync::atomic::AtomicI32;

    fn check(rc: i32) -> Result<(), VmmError> {
        if rc < 0 { Err(VmmError::Hv(rc)) } else { Ok(()) }
    }

    pub(super) struct Handle {
        pal: &'static KernelPalTable,
        id: u32,
        pub(super) fault: AtomicI32,
    }

    impl Handle {
        pub(super) fn ctl<T>(&self, cpu: u32, op: u32, value: &mut T) -> Result<(), VmmError> {
            check((self.pal.vm_vcpu_ctl)(self.id, cpu, op, (value as *mut T).cast(), std::mem::size_of::<T>()))
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) { (self.pal.vm_destroy)(self.id); }
    }

    struct Ram {
        vm: Arc<Handle>,
        base: u64,
        len: usize,
    }

    impl Ram {
        fn at(&self, offset: usize, n: usize) -> u64 {
            assert!(offset.checked_add(n).is_some_and(|end| end <= self.len));
            self.base + offset as u64
        }
        fn record(&self, rc: i32) {
            if rc < 0 { let _ = self.vm.fault.compare_exchange(0, rc, Ordering::AcqRel, Ordering::Acquire); }
        }
    }

    impl RamBacking for Ram {
        fn len(&self) -> usize { self.len }
        fn read(&self, offset: usize, dst: &mut [u8]) {
            let rc = (self.vm.pal.vm_mem_read)(self.vm.id, self.at(offset, dst.len()), dst.as_mut_ptr(), dst.len());
            if rc < 0 { dst.fill(0); self.record(rc); }
        }
        fn write(&self, offset: usize, src: &[u8]) {
            self.record((self.vm.pal.vm_mem_write)(self.vm.id, self.at(offset, src.len()), src.as_ptr(), src.len()));
        }
        fn fill(&self, offset: usize, len: usize, byte: u8) {
            let page = [byte; 4096];
            for i in (0..len).step_by(page.len()) { self.write(offset + i, &page[..page.len().min(len - i)]); }
        }
    }

    pub(super) struct Arm(pub(super) Arc<Handle>);

    #[cfg(feature = "gpu-apple-agx")]
    pub(super) fn supports_frames(pal: &'static KernelPalTable) -> bool {
        let mut caps = HvCaps::default();
        pal.page_size == makepad_agent_vm::vmm::arm64::pci::GRANULE
            && (pal.vm_vcpu_ctl)(0, 0, VCPU_CTL_QUERY_CAPS, (&mut caps as *mut HvCaps).cast(), size_of::<HvCaps>()) == 0
            && caps.backend == HvBackendKind::Arm64El2 as u32 && caps.features & HV_FEAT_SHARED_FRAME != 0
    }

    pub(super) fn create(pal: &'static KernelPalTable) -> Result<(Arm, Box<dyn Fn() + Send>), VmmError> {
        let mut id = 0;
        check((pal.vm_create)(0, &mut id))?;
        let vm = Arc::new(Handle { pal, id, fault: AtomicI32::new(0) });
        let kick = vm.clone();
        Ok((Arm(vm), Box::new(move || { let _ = kick.ctl(0, VCPU_CTL_KICK, &mut ()); })))
    }

    pub fn factory(pal: &'static KernelPalTable) -> Factory {
        Box::new(move || {
            let (hv, kick) = create(pal)?;
            Ok((Box::new(hv), kick))
        })
    }

    impl HypervisorBackend for Arm {
        fn caps(&mut self) -> Result<HvCaps, VmmError> {
            let mut caps = HvCaps::default();
            self.0.ctl(0, VCPU_CTL_QUERY_CAPS, &mut caps)?;
            Ok(caps)
        }
        fn map_ram(&mut self, gpa: u64, len: u64, flags: u32) -> Result<Box<dyn RamBacking>, VmmError> {
            if len == 0 || gpa.checked_add(len).is_none() || (gpa | len) % self.0.pal.page_size != 0 {
                return Err(VmmError::Hv(-22));
            }
            let mut va = 0;
            // The PAL allocates one buddy block per slot. The VMM sees
            // adjacent slots as one span via vm_mem_read / vm_mem_write.
            let mut offset = 0;
            while offset < len {
                let left = len - offset;
                let mut bytes = (1u64 << left.ilog2()).min(GIB);
                loop {
                    let rc = (self.0.pal.vm_map_mem)(self.0.id, gpa + offset, bytes, flags, &mut va);
                    if rc != -12 || bytes <= self.0.pal.page_size { check(rc)?; break; }
                    bytes /= 2;
                }
                offset += bytes;
            }
            Ok(Box::new(Ram { vm: self.0.clone(), base: gpa, len: len as usize }))
        }
        fn create_vcpu(&mut self, id: u32) -> Result<(), VmmError> {
            check(self.0.fault.load(Ordering::Acquire))?;
            self.0.ctl(id, VCPU_CTL_CREATE, &mut ())
        }
        fn get_regs_arm64(&mut self, id: u32) -> Result<VcpuRegsArm64, VmmError> {
            let mut regs = VcpuRegsArm64::default();
            self.0.ctl(id, VCPU_CTL_GET_REGS_ARM64, &mut regs)?;
            Ok(regs)
        }
        fn set_regs_arm64(&mut self, id: u32, regs: &VcpuRegsArm64) -> Result<(), VmmError> {
            let mut regs = *regs;
            self.0.ctl(id, VCPU_CTL_SET_REGS_ARM64, &mut regs)
        }
        fn run(&mut self, id: u32, run: &mut VcpuRunState) -> Result<(), VmmError> {
            check(self.0.fault.load(Ordering::Acquire))?;
            check((self.0.pal.vm_vcpu_run)(self.0.id, id, run))
        }
        fn kick(&mut self, id: u32) -> Result<(), VmmError> { self.0.ctl(id, VCPU_CTL_KICK, &mut ()) }
        fn inject_irq(&mut self, id: u32, irq: &IrqInject) -> Result<(), VmmError> {
            check((self.0.pal.vm_inject_irq)(self.0.id, id, irq))
        }
        fn attach_ram(&mut self, _: u64, _: u64) -> Result<Box<dyn RamBacking>, VmmError> { Err(VmmError::Hv(-38)) }
        fn freeze(self: Box<Self>) -> Result<Arc<dyn VmTemplate>, VmmError> { Err(VmmError::Hv(-38)) }
        fn take_vcpu(&mut self, _: u32) -> Result<Box<dyn VcpuHandle>, VmmError> { Err(VmmError::Hv(-38)) }
        fn get_regs(&mut self, _: u32) -> Result<VcpuRegs, VmmError> { Err(VmmError::Hv(-38)) }
        fn set_regs(&mut self, _: u32, _: &VcpuRegs) -> Result<(), VmmError> { Err(VmmError::Hv(-38)) }
        fn get_sregs(&mut self, _: u32) -> Result<VcpuSregs, VmmError> { Err(VmmError::Hv(-38)) }
        fn set_sregs(&mut self, _: u32, _: &VcpuSregs) -> Result<(), VmmError> { Err(VmmError::Hv(-38)) }
        fn get_xstate(&mut self, _: u32) -> Result<VcpuXstate, VmmError> { Err(VmmError::Hv(-38)) }
        fn set_xstate(&mut self, _: u32, _: &VcpuXstate) -> Result<(), VmmError> { Err(VmmError::Hv(-38)) }
    }
}
