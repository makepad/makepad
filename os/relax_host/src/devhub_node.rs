//! Optional fleet node on a resident MakepadOS JIT. The host has no subprocesses.
//! Each lease pins its own Git tree plus an immutable snapshot of the shipped edits.
//! Its crash reports (the kernel's and its guests') are served as `crashlog` and uploaded to
//! the master until acked.

#![cfg_attr(not(all(not(test), feature = "gpu-apple-agx", target_arch = "aarch64")), forbid(unsafe_code))]

#[cfg(feature = "vm-host")]
#[path = "devhub_vm.rs"]
pub mod devhub_vm;
#[path = "crash_reports.rs"]
pub mod crash_reports;
#[path = "devhub_stacks.rs"]
mod devhub_stacks;
#[path = "console_tail.rs"]
pub mod console_tail;
#[path = "ota_net.rs"]
pub mod ota_net;

use crash_reports::CrashDir;
#[cfg(feature = "vm-host")]
use devhub_vm::VmRunner;
use makepad_devhub::lease::domain::Harness;
use makepad_devhub::lease::runner::{RunId, RunLane, RunSpec};
#[cfg(feature = "vm-host")]
use makepad_devhub::lease::runner::{RunPoll, Runner};
use makepad_devhub::node::{CrashLog, CrashReport};
use makepad_devhub::lease::{runner::LeaseSourceSink, ship, Pin};
use makepad_os_vmm::src_pack_fs::{RepoTree, SourceBlob, SourceEntry, SourceOverlay, SourceTree};
use makepad_git::{Object, ObjectId, ObjectKind, Tree, pack::{PackIndex, PackLookup}};
use relax_compiler::vfs::{self, ScopedVfs};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

/// The programs a test run without a selector runs, as `cargo test` picks them, or why a domain
/// cannot give them all: a part of a package's tests never passes for the whole.
fn package_harnesses(targets: &relax_compiler::resolve::TestTargets) -> Result<Vec<Harness>, String> {
    let lib = targets.lib.as_ref().is_some_and(|l| l.test).then_some(Harness::Lib);
    let named = |all: &[(String, String, bool)], harness: fn(String) -> Harness, flag: &str| all.iter().map(|(name, _, with)| {
        if *with { Ok(harness(name.clone())) } else { Err(format!("--{flag} {name} is `harness = false`")) }
    }).collect::<Result<Vec<_>, _>>();
    let bins = named(&targets.bins, Harness::Bin, "bin")?;
    let tests = named(&targets.tests, Harness::Integration, "test")?;
    if let Some((name, ..)) = targets.examples.first() { return Err(format!("a domain runs no example, and --example {name} is a test")); }
    if let (Some((bin, ..)), Some((test, ..))) = (targets.all_bins.first(), targets.tests.first()) {
        return Err(format!("cargo gives --test {test} the package's programs to start ({bin})"));
    }
    let all: Vec<_> = lib.into_iter().chain(bins).chain(tests).collect();
    if all.is_empty() { return Err("it has no test target".into()); }
    Ok(all)
}

/// Waits until `ready` says so. Err: its last refusal, once `patience` is over or the run is
/// cancelled.
fn wait_ready(ready: impl Fn() -> Result<(), String>, cancelled: impl Fn() -> bool, patience: Duration) -> Result<(), String> {
    let since = Instant::now();
    loop {
        let Err(why) = ready() else { return Ok(()) };
        if cancelled() || since.elapsed() >= patience { return Err(why); }
        std::thread::sleep(Duration::from_millis(200).min(patience));
    }
}

/// The first lease holds background O3 and the last one to end releases it.
/// A duplicate start (including an adopted lease) changes nothing.
#[derive(Default)]
struct ActiveLeases {
    ids: BTreeSet<String>,
    /// An OS update drains the node ([`ota_net`]): no new lease starts until it reopens.
    restarting: bool,
}

/// Why a lease cannot start while an OS update drains the node: the master takes
/// `restarting: …` as the hub away for a moment.
const RESTARTING: &str = "restarting: an OS update is being applied";

impl ActiveLeases {
    /// Whether the lease runs: while an OS update drains the node, only one it already runs.
    fn start(&mut self, id: &str, hold: impl FnOnce()) -> bool {
        if self.restarting && !self.ids.contains(id) { return false; }
        if self.ids.is_empty() { hold(); }
        self.ids.insert(id.into());
        true
    }

    fn end(&mut self, id: &str, release: impl FnOnce()) {
        if self.ids.remove(id) && self.ids.is_empty() { release(); }
    }

    // Close admission and signal every worker under the same locks as
    // register. Leave callbacks and the final Arc drops outside both locks.
    fn end_runs(&mut self, runs: &mut BTreeMap<RunId, Arc<Run>>, id: &str, release: impl FnOnce()) -> Vec<(Arc<Run>, Option<u32>)> {
        let closing = runs.extract_if(.., |_, run| run.lease == id).map(|(_, run)| {
            let stop = run.request_stop();
            (run, stop)
        }).collect();
        self.end(id, release);
        closing
    }
}

impl ota_net::LeaseGate for Mutex<ActiveLeases> {
    fn close(&self) -> usize {
        let mut leases = self.lock().unwrap();
        leases.restarting = true;
        leases.ids.len()
    }

    fn active(&self) -> usize { self.lock().unwrap().ids.len() }

    fn restarting(&self) -> bool { self.lock().unwrap().restarting }

    fn reopen(&self) { self.lock().unwrap().restarting = false; }
}

// Devhub selects a lane before calling lease_start(id). Keep one view per
// registration so a domain grant never acquires a guest. DomainRunner owns
// the shared source pin and prewarm pause for both kinds of grant.
#[cfg(feature = "vm-host")]
#[derive(Clone)]
struct CompositeRunner {
    domain: Arc<dyn Runner>,
    vm: Option<Arc<VmRunner>>,
    lease_lane: RunLane,
}

#[cfg(feature = "vm-host")]
impl CompositeRunner {
    // Both backends use wall milliseconds. Keep the sign bit free for the ledger.
    const VM: u64 = 1 << 62;

    fn owner(&self, mut run: RunId) -> Option<(&dyn Runner, RunId)> {
        if run.start & Self::VM == 0 { return Some((self.domain.as_ref(), run)); }
        run.start &= !Self::VM;
        Some((self.vm.as_deref()?, run))
    }
}

#[cfg(feature = "vm-host")]
impl Runner for CompositeRunner {
    fn lanes(&self) -> &[RunLane] {
        if self.vm.is_some() { &[RunLane::Domain, RunLane::Vm] } else { &[RunLane::Domain] }
    }

    fn lease_start(&self, id: &str) -> Result<(), String> {
        self.domain.lease_start(id)?;
        if self.lease_lane == RunLane::Vm {
            let result = self.vm.as_ref().ok_or_else(|| "no VM runner".to_string()).and_then(|vm| vm.lease_start(id));
            if result.is_err() { self.domain.lease_end(id); }
            return result;
        }
        Ok(())
    }

    fn lease_end(&self, id: &str) {
        if self.lease_lane == RunLane::Vm {
            if let Some(vm) = &self.vm { vm.lease_end(id); }
        }
        self.domain.lease_end(id);
    }

    fn pending(&self, lease: &str) -> Option<&'static str> {
        match self.lease_lane {
            RunLane::Vm => self.vm.as_ref()?.pending(lease),
            _ => self.domain.pending(lease),
        }
    }

    fn start(&self, spec: &RunSpec) -> Result<RunId, String> {
        let backend: &dyn Runner = match spec.lane {
            RunLane::Domain => self.domain.as_ref(),
            RunLane::Vm => self.vm.as_deref().ok_or("no VM runner")?,
            RunLane::Process => return Err("this host has no subprocesses".into()),
        };
        let mut run = backend.start(spec)?;
        if run.start >= Self::VM {
            backend.end(run, true);
            return Err("run timestamp outside ledger range".into());
        }
        if spec.lane == RunLane::Vm { run.start |= Self::VM; }
        Ok(run)
    }

    fn poll(&self, run: RunId) -> RunPoll {
        self.owner(run).map_or(RunPoll::Exited(-1), |(r, id)| r.poll(id))
    }

    fn end(&self, run: RunId, hard: bool) {
        if let Some((r, id)) = self.owner(run) { r.end(id, hard); }
    }

    fn memory_bytes(&self, run: RunId) -> Option<u64> {
        let (r, id) = self.owner(run)?;
        r.memory_bytes(id)
    }

    fn tell(&self, run: RunId, line: &str) -> Result<(), String> {
        let (r, id) = self.owner(run).ok_or("unknown run")?;
        r.tell(id, line)
    }

    fn request_stop(&self, run: RunId) -> bool {
        self.owner(run).is_some_and(|(r, id)| r.request_stop(id))
    }

    fn activity(&self, run: RunId) -> Option<makepad_devhub::os::Activity> {
        let (r, id) = self.owner(run)?;
        r.activity(id)
    }

    fn alive(&self, run: RunId) -> bool {
        self.owner(run).is_some_and(|(r, id)| r.alive(id))
    }
}

struct Run {
    lease: String,
    domain: Option<u32>,
    exit: OnceLock<i32>,
    stopping: AtomicBool,
    #[cfg(not(test))]
    worker_tid: AtomicU64,
    #[cfg(not(test))]
    control: Mutex<resident::Control>,
    #[cfg(not(test))]
    wake: std::sync::Condvar,
}

// A loader, live-test worker or inspect request can outlive lease_end.
impl Drop for Run {
    fn drop(&mut self) {
        if let Some(id) = self.domain { relax_compiler::domain::release_lease(id); }
    }
}

impl Run {
    fn acquire(active: &ActiveLeases, lease: &str, domain: Option<u32>) -> Result<Arc<Self>, String> {
        if !active.ids.contains(lease) { return Err("domain lease has ended".into()); }
        Ok(Arc::new(Self { lease: lease.into(), domain, exit: OnceLock::new(), stopping: AtomicBool::new(false),
            #[cfg(not(test))] worker_tid: AtomicU64::new(0),
            #[cfg(not(test))] control: Mutex::default(),
            #[cfg(not(test))] wake: std::sync::Condvar::new(),
        }))
    }

    fn cancelled(&self) -> bool { self.stopping.load(Ordering::Acquire) }

    // Retire one private unit before loading the next, streaming diagnostics in request order.
    fn check_packages(&self, packages: &[String], mut check: impl FnMut(&str) -> Result<Vec<String>, String>,
        mut report: impl FnMut(&str) -> io::Result<()>) -> i32 {
        let mut seen = BTreeSet::new();
        let mut code = 0;
        for package in packages {
            if self.cancelled() { return 143; }
            if !seen.insert(package) { continue; }
            let errors = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(package))) {
                Ok(Ok(errors)) => errors,
                Ok(Err(e)) => vec![e],
                Err(_) => vec!["domain check panicked".into()],
            };
            for error in errors {
                if self.cancelled() { return 143; }
                if report(&error).is_err() { return 1; }
                code = 1;
                // (the node has no room for this one: the next would only wait as long)
                if error.starts_with(makepad_devhub::os::NEVER_STARTED) { return code; }
            }
        }
        if self.cancelled() { 143 } else { code }
    }

    fn request_stop(&self) -> Option<u32> {
        if self.exit.get().is_some() || self.stopping.swap(true, Ordering::AcqRel) { return None; }
        self.domain
    }
}

impl CrashLog for CrashDir {
    fn pending(&self) -> Vec<String> {
        CrashDir::pending(self)
    }

    fn report(&self, id: &str) -> Option<CrashReport> {
        CrashDir::report(self, id).map(|r| CrashReport { id: r.id, app: r.app.into(), text: r.text })
    }

    fn ack(&self, id: &str) -> Result<(), String> {
        CrashDir::ack(self, id)
    }
}

#[cfg(test)]
fn valid_rev(rev: &str) -> bool {
    rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

fn oid_hex(oid: [u8; 20]) -> String {
    use std::fmt::Write;
    let mut sha = String::with_capacity(40);
    for b in oid { let _ = write!(sha, "{b:02x}"); }
    sha
}

#[cfg(not(test))]
fn mounted_deploy_key() -> String {
    use crate::std_shim::set_domain_fs_cap::base_git;
    let head = |repo| base_git(repo).map(|m| m.head_commit);
    boot_deploy_key(head("makepad"), head("commercial"), head("apps"))
}

fn boot_deploy_key(main: Option<[u8; 20]>, commercial: Option<[u8; 20]>, apps: Option<[u8; 20]>) -> String {
    let Some(main) = main else { return String::new() };
    let mut pin = makepad_devhub::lease::Pin::at(&oid_hex(main));
    if let Some(extra) = commercial { pin = pin.with("commercial", &oid_hex(extra)); }
    if let Some(extra) = apps { pin = pin.with("apps", &oid_hex(extra)); }
    pin.key()
}

/// One writer per sample interval. Concurrent readers can reuse the previous
/// rates without waiting for the sampler or disturbing its baselines.
#[derive(Default)]
struct Load {
    updating: AtomicBool,
    at: AtomicU64,
    busy: AtomicU64,
    gpu: AtomicU64,
    cores: AtomicU64,
    gpu_pct: AtomicU64,
}

impl Load {
    fn sample(&self, now: u64, cpus: u32, gpu: u64, read_busy: impl FnOnce() -> u64) -> (f64, Option<f64>) {
        if self.updating.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            let at = self.at.load(Ordering::Relaxed);
            if now > 0 && (at == 0 || now.saturating_sub(at) >= 100_000_000) {
                let elapsed = (now - at) as f64;
                let busy = read_busy();
                let delta = busy.saturating_sub(self.busy.swap(busy, Ordering::Relaxed));
                let load = (delta as f64 / elapsed).min(cpus as f64);
                self.cores.store(load.to_bits(), Ordering::Relaxed);
                let last = self.gpu.swap(gpu, Ordering::Relaxed);
                if gpu > 0 {
                    let pct = (100.0 * gpu.saturating_sub(last) as f64 / elapsed).min(100.0);
                    self.gpu_pct.store(pct.to_bits(), Ordering::Relaxed);
                }
                self.at.store(now, Ordering::Relaxed);
            }
            self.updating.store(false, Ordering::Release);
        }
        let gpu = (self.gpu.load(Ordering::Relaxed) != 0).then(|| f64::from_bits(self.gpu_pct.load(Ordering::Relaxed)));
        (f64::from_bits(self.cores.load(Ordering::Relaxed)), gpu)
    }
}

fn memory(sys: &makepad_os_core::abi::PalSysTelemetry) -> makepad_devhub::embed::Memory {
    const GB: f64 = (1u64 << 30) as f64;
    makepad_devhub::embed::Memory {
        ram_gb: sys.total_ram_bytes as f64 / GB, ram_avail_gb: sys.free_ram_bytes.min(sys.total_ram_bytes) as f64 / GB,
    }
}

fn telemetry(sys: &makepad_os_core::abi::PalSysTelemetry, load: f64, gpu_estimate: Option<f64>) -> makepad_devhub::embed::Hardware {
    let memory = memory(sys);
    makepad_devhub::embed::Hardware {
        os: "makepados".into(), arch: std::env::consts::ARCH.into(), cores: sys.cpu_count,
        uptime_s: sys.uptime_ns / 1_000_000_000, load1: load,
        ram_gb: memory.ram_gb, ram_avail_gb: memory.ram_avail_gb,
        ram_resident_gb: memory.ram_gb - memory.ram_avail_gb,
        cpu_temp_c: (sys.pkg_temp_mc != i32::MIN).then(|| sys.pkg_temp_mc as f64 / 1000.0),
        gpu_busy_pct: match sys.gpu_busy_pct_x10 {
            0..=1000 => Some(sys.gpu_busy_pct_x10 as f64 / 10.0),
            _ => gpu_estimate,
        },
        hub_rev: env!("MAKEPAD_OS_GIT_REV").into(),
        ..Default::default()
    }
}

/// The free RAM a lease's domain compile or live reload needs before it starts: a quarter of
/// the board's RAM, from 512 MiB to 2 GiB. A 16 GB board keeps 2 GiB; a 4 GB scope, whose
/// resident app leaves about 2.4 GiB free, keeps 1 GiB.
fn admission_floor(total_ram: u64) -> u64 {
    (total_ram / 4).clamp(512 << 20, 2 << 30)
}

/// The store's free space under which its Git cache evicts every pack no lease holds.
const STORE_LOW_BYTES: u64 = 1536 << 20;

/// Where a node keeps its leases' Git packs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CacheSite {
    /// In the store, where they survive a restart.
    Store,
    /// In RAM: the node's leases write nothing to its store.
    Ram,
}

impl CacheSite {
    const STORE_DIR: &'static str = "/cache/devhub/git";
    const RAM_DIR: &'static str = "/tmp/devhub/git";

    fn dir(self) -> &'static Path {
        Path::new(match self { Self::Store => Self::STORE_DIR, Self::Ram => Self::RAM_DIR })
    }

    /// The store's free space under which the node takes no lease: a domain writes only its
    /// sources, so a node that keeps them in RAM leaves its store to the system.
    fn disk_floor_gb(self) -> f64 {
        match self { Self::Store => 1.0, Self::Ram => 0.0 }
    }

    /// The store keeps the cache when it holds the cache's whole bound above the free space the
    /// cache's trim keeps, counting the `held` bytes of packs it keeps there already. A smaller
    /// store (a scope's 2 GiB beside its boot packs) leaves the cache in RAM, within a
    /// sixteenth of the board's RAM. A store that cannot say its free space is not trusted.
    fn choose(store_free: Option<u64>, held: u64, total_ram: u64, limit: u64) -> (Self, u64) {
        match store_free {
            Some(free) if free.saturating_add(held) >= STORE_LOW_BYTES.saturating_add(limit) => (Self::Store, limit),
            _ => (Self::Ram, limit.min(total_ram / 16)),
        }
    }
}

fn record_gpu(h: &mut makepad_devhub::embed::Hardware, info: &makepad_hal::HalInfo, chip: Option<u32>) {
    use makepad_hal::device_kind;
    let name = info.device_name();
    match info.device_kind {
        device_kind::DISCRETE => h.gpus.push((name, info.working_set as f64 / (1u64 << 30) as f64)),
        device_kind::INTEGRATED if info.vendor_id == 0x106b && chip == Some(0x8132) && name.starts_with("Apple AGX") => {
            h.shared_gpu = "Apple AGX M4".into();
        }
        device_kind::INTEGRATED if h.shared_gpu.is_empty() => h.shared_gpu = name,
        _ => {}
    }
}

fn cpu_activity(tids: &[u64], stats: &[makepad_os_core::abi::PalThreadStat]) -> Option<makepad_devhub::os::Activity> {
    let owned: BTreeSet<_> = tids.iter().copied().filter(|&tid| tid != 0).collect();
    let cpu_ns = stats.iter().filter(|t| owned.contains(&t.tid)).map(|t| t.cpu_ns).reduce(u64::saturating_add)?;
    Some(makepad_devhub::os::Activity { cpu_us: cpu_ns / 1000, ..Default::default() })
}

fn frame_png(window: u32, pixels: makepad_hal::Pixels, scale: f64, frame: u64, patch: u64) -> Result<makepad_devhub::embed::EmbeddedFrame, String> {
    let makepad_hal::Pixels { w, h, rgba } = pixels;
    if w == 0 || h == 0 || (w as usize).checked_mul(h as usize).and_then(|n| n.checked_mul(4)) != Some(rgba.len()) {
        return Err("invalid window readback".into());
    }
    if !(scale > 0.0 && scale <= 1.0) { return Err("invalid frame scale".into()); }
    let width = ((w as f64 * scale).round() as u32).max(1);
    let height = ((h as f64 * scale).round() as u32).max(1);
    let rgba = if (width, height) == (w, h) { rgba } else {
        let mut smaller = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height as usize {
            let row = y * h as usize / height as usize * w as usize;
            for x in 0..width as usize {
                let i = (row + x * w as usize / width as usize) * 4;
                smaller.extend_from_slice(&rgba[i..i+4]);
            }
        }
        smaller
    };
    let png = makepad_hal::automation::png_rgba(width, height, &rgba);
    Ok(makepad_devhub::embed::EmbeddedFrame { window, width, height, png, frame, patch })
}

/// The session of domain `id` (0: the boot app's), as the HAL's board shows it.
fn domain_session(sessions: &[makepad_hal::SessionView], id: u32) -> Option<&makepad_hal::SessionView> {
    let mut open = sessions.iter().filter(|s| s.live.state() != makepad_hal::session_state::ENDED);
    if id != 0 { return open.find(|s| s.id == id && s.domain); }
    // A direct boot app need not be privileged. Prefer live windows over a
    // retired splash session, then the window manager among equal candidates.
    open.filter(|s| s.id != makepad_hal::session::HOST && !s.domain).max_by_key(|s| (!s.windows.is_empty(), s.privileged))
}

fn select_window(sid: u32, windows: impl IntoIterator<Item = makepad_hal::Id>, wanted: Option<&str>) -> Result<makepad_hal::Id, String> {
    let index = wanted.map(|w| {
        let window = if let Some((session, window)) = w.split_once(':') {
            if session.parse::<u32>().ok() != Some(sid) { return Err("window belongs to another session"); }
            window
        } else { w };
        window.parse::<u32>().map_err(|_| "invalid window index")
    }).transpose()?;
    windows.into_iter().find(|w| index.is_none_or(|i| w.index == i)).ok_or_else(|| "no such window in this domain".into())
}

#[derive(Default)]
struct ThreadLoad {
    at: u64,
    threads: std::collections::BTreeMap<u64, (String, u64)>,
}

impl ThreadLoad {
    fn sample(&mut self, now: u64, owners: &std::collections::BTreeMap<u64, String>, stats: &[makepad_os_core::abi::PalThreadStat]) -> Vec<(String, f64)> {
        if now <= self.at { return Vec::new(); }
        let mut totals = std::collections::BTreeMap::new();
        let mut next = std::collections::BTreeMap::new();
        for t in stats {
            let Some(lease) = owners.get(&t.tid) else { continue };
            let sum = totals.entry(lease.clone()).or_insert(0.0);
            if let Some((old, cpu)) = self.threads.get(&t.tid) {
                if old == lease { *sum += t.cpu_ns.saturating_sub(*cpu) as f64 / (now - self.at) as f64; }
            }
            next.insert(t.tid, (lease.clone(), t.cpu_ns));
        }
        self.at = now;
        self.threads = next;
        totals.into_iter().collect()
    }
}

#[cfg(not(test))]
pub use resident::{start, DomainRunner, OsSourceStore};

#[cfg(all(not(test), feature = "gpu-apple-agx", target_arch = "aarch64"))]
mod agx {
    use makepad_os_apple_core::apple_handoff::{AppleHandoff, APPLE_HANDOFF_KEY, APPLE_FB_FORMAT_BGRA8, APPLE_FB_FORMAT_RGBA8};
    use std::sync::OnceLock;

    static BOOT: OnceLock<(AppleHandoff, u64)> = OnceLock::new();

    pub(super) fn install(pal: &crate::KernelPalTable) -> Option<u32> {
        let bytes = std::fs::read(APPLE_HANDOFF_KEY).ok()?;
        let handoff = AppleHandoff::from_bytes(&bytes).ok()?;
        if pal.fb.present != 0 && pal.fb_va != 0 {
            if let Some(offset) = pal.fb_va.checked_sub(pal.fb.phys_base) {
                let _ = BOOT.set((handoff, offset));
            }
        }
        Some(handoff.chip_id)
    }

    /// The AGX backend presents the desktop directly. Copy only a completed
    /// boot scanout that shows `window` of session `sid`, releasing its read
    /// guard before conversion or PNG encoding.
    pub(super) fn presented_pixels(sid: u32, window: makepad_hal::Id) -> Option<makepad_hal::Pixels> {
        let (handoff, offset) = BOOT.get()?;
        let guard = crate::hal_agx::try_read_presented_surface()?;
        let s = guard.surface;
        if s.owner != Some((sid, window)) { return None; }
        // Derive the address from the PAL mapping and the guarded physical
        // surface. Reject a stale handoff or a separately mapped buffer.
        let va = s.phys_addr.checked_add(*offset)?;
        let fb = handoff.fbs_slice().iter().find(|f| f.pa == s.phys_addr && f.va == va && f.width == s.width
            && f.height == s.height && f.stride == s.stride_bytes)?;
        let row = fb.width.checked_mul(4)? as usize;
        let len = (fb.stride as usize).checked_mul(fb.height as usize)?;
        if fb.va == 0 || row == 0 || row > fb.stride as usize || len > isize::MAX as usize
            || !matches!(fb.format, APPLE_FB_FORMAT_BGRA8 | APPLE_FB_FORMAT_RGBA8)
            || !handoff.windows_slice().iter().any(|w| w.pa == fb.pa && w.va == fb.va && w.len >= len as u64) {
            return None;
        }
        va.checked_add(len as u64)?;
        let mut rgba = vec![0; row * fb.height as usize];
        for (y, dst) in rgba.chunks_exact_mut(row).enumerate() {
            // SAFETY: the kernel boot handoff maps the checked scanout range in
            // coherent RAM for the image lifetime. The AGX read guard excludes
            // reuse, and each unpadded row goes into a separate owned allocation.
            unsafe { std::ptr::copy_nonoverlapping((va as *const u8).add(y * fb.stride as usize), dst.as_mut_ptr(), row); }
        }
        drop(guard);
        for px in rgba.chunks_exact_mut(4) {
            if fb.format == APPLE_FB_FORMAT_BGRA8 { px.swap(0, 2); }
            px[3] = 255;
        }
        Some(makepad_hal::Pixels { w: fb.width, h: fb.height, rgba })
    }
}

#[cfg(not(test))]
#[forbid(unsafe_code)]
mod resident {
    #[cfg(feature = "vm-host")]
    use super::CompositeRunner;
    use super::{ActiveLeases, CrashDir, Harness, Run, GitCache, LeaseSources, RunSource, ScopedVfs, SourceTree, vfs};
    use crate::{host_net, o3_prewarm, std_shim, KernelPalTable};
    use makepad_devhub::embed::{self, EmbeddedApp, EmbeddedFrame, EmbeddedInspectHost};
    use makepad_os_core::abi::{PalCoreStat, PalSysTelemetry, PalThreadStat};
    use relax_compiler::inspect::{self, json_str, Out, Req};
    use makepad_devhub::lease::domain::{parse, Invocation, Verb};
    use makepad_devhub::lease::runner::{set_runner, BUSY, RunId, RunLane, RunPoll, RunSpec, Runner};
    use makepad_devhub::os::NEVER_STARTED;
    use makepad_devhub::sync::{self, files::Change, SourceStore};
    use makepad_devhub::trust::FleetTrust;
    use makepad_hal::{with_caps, with_launch, Caps, Hal};
    use relax_compiler::{diag, domain::{self, AppSpec, DomainState, TestTarget}, jit::HydrateGate};
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs::{self, File};
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    // The timing callback runs on the render thread. Its sum includes retirement
    // latency and is only an estimate for PALs without a hardware busy counter.
    static GPU_NS: super::AtomicU64 = super::AtomicU64::new(0);

    /// How long a run waits for the RAM of a domain compile, which another lease's domain or a
    /// guest gives back as it ends.
    const RAM_WAIT: super::Duration = super::Duration::from_secs(120);
    /// How long a test program's leftover threads may hold its domain before the next one starts.
    const DOMAIN_WAIT: super::Duration = super::Duration::from_secs(10);
    /// How long a stopped run's main has to return once its lease is gone.
    const STOP_WAIT: super::Duration = super::Duration::from_secs(5);
    /// How long its threads may take to leave after that before the console names them.
    const LEAVE_WAIT: super::Duration = super::Duration::from_secs(10);

    fn test_target(harness: Harness) -> TestTarget {
        match harness {
            Harness::Lib => TestTarget::Lib,
            Harness::Bin(name) => TestTarget::Bin(name),
            Harness::Integration(name) => TestTarget::Integration(name),
        }
    }

    fn install_hardware(pal: &'static KernelPalTable, site: super::CacheSite) {
        use makepad_hal::user_input;
        let load = super::Load::default();
        #[cfg(all(feature = "gpu-apple-agx", target_arch = "aarch64"))]
        let chip = {
            crate::hal_agx::on_frame_timing(|f| { GPU_NS.fetch_add(f.gpu_ns, Ordering::Relaxed); });
            super::agx::install(pal)
        };
        #[cfg(not(all(feature = "gpu-apple-agx", target_arch = "aarch64")))]
        let chip = None::<u32>;
        let read_sys = move || {
            let mut sys = PalSysTelemetry::default();
            if pal.version < 16 || (pal.sys_telemetry)(&mut sys) != 0 {
                sys = PalSysTelemetry {
                    cpu_count: pal.cpu_count, uptime_ns: (pal.monotonic_ns)(),
                    total_ram_bytes: pal.total_ram_bytes, free_ram_bytes: (pal.free_frames)().saturating_mul(pal.page_size),
                    pkg_temp_mc: i32::MIN, gpu_busy_pct_x10: -1, ..Default::default()
                };
            }
            sys
        };
        let read_disk = move || {
            let gb = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
            let (free, total) = std_shim::store_free_bytes().unwrap_or((0, 0));
            embed::Disk { free_gb: gb(free), total_gb: gb(total), floor_gb: site.disk_floor_gb() }
        };
        let hardware = move || {
            let sys = read_sys();
            let (busy, gpu) = load.sample(sys.uptime_ns, sys.cpu_count, GPU_NS.load(Ordering::Relaxed), || {
                if pal.version < 16 { return 0; }
                thread_local! { static CORES: std::cell::RefCell<Vec<PalCoreStat>> = const { std::cell::RefCell::new(Vec::new()) }; }
                CORES.with(|buf| {
                    let mut cores = buf.borrow_mut();
                    let mut n = sys.cpu_count as usize;
                    loop {
                        cores.resize(n, PalCoreStat::default());
                        n = (pal.cpu_core_stats)(cores.as_mut_ptr(), cores.len());
                        if n <= cores.len() { return cores[..n].iter().map(|c| c.busy_ns).sum(); }
                    }
                })
            });
            let mut h = super::telemetry(&sys, busy, gpu);
            h.cpu = match chip {
                Some(0x8132) => "Apple M4".into(),
                Some(id) => format!("Apple {id:#x}"),
                None => h.arch.clone(),
            };
            for (index, info) in Hal::global().adapter_infos().iter().enumerate() {
                super::record_gpu(&mut h, info, chip);
                let [w, height] = info.max_window;
                if index == 0 && info.flags & makepad_hal::info_flags::DIRECT_DISPLAY != 0 && w != 0 && height != 0 {
                    h.display = Some(format!("{w}x{height} @{}x", info.dpi));
                }
            }
            if let Some(input) = user_input::last() {
                let idle = makepad_hal::clock_ns().saturating_sub(input.at_ns) / 1_000_000;
                h.input_idle_ms = Some(idle);
                h.watched = idle < makepad_devhub::lease::user::VIEWER_HOLDS_MIN * 60_000
                    && (input.origin == user_input::Origin::Device || user_input::viewers() != 0);
            }
            let d = read_disk();
            (h.disk_free_gb, h.disk_total_gb, h.disk_floor_gb) = (d.free_gb, d.total_gb, d.floor_gb);
            h.deploy_rev = super::mounted_deploy_key();
            #[cfg(feature = "vm-host")]
            if let Some(vm) = super::devhub_vm::NODE_VM.get() {
                vm.idle();
                if let Some((ram, pool)) = vm.capacity() {
                    h.vm.push(format!("linux-{}", h.arch));
                    h.vm_cores = vm.cores();
                    h.vm_ram_gb = ram;
                    h.vm_swap_gb = vm.swap_gb();
                    h.rustc = vm.rustc().into();
                    h.rust_targets = vm.rust_targets().to_vec();
                    h.vm_pool = Some(pool);
                    if pool.ready(makepad_devhub::lease::runner::VmGpu::Venus) { h.vulkan = "venus".into(); }
                } else { h.no_vm = "its pool holds no guest now".into(); }
            } else {
                h.no_vm = super::devhub_vm::NO_VM.get().cloned().unwrap_or_else(|| "not looked for yet".into());
            }
            #[cfg(not(feature = "vm-host"))]
            { h.no_vm = "this image hosts none".into(); }
            h
        };
        embed::set_hardware_source(embed::HardwareSource {
            hardware: Box::new(hardware),
            memory: Box::new(move || super::memory(&read_sys())),
            disk: Box::new(read_disk),
        });
    }

    static NODE: OnceLock<makepad_devhub::node::Node> = OnceLock::new();

    struct Inspect {
        runner: Arc<DomainRunner>,
        pal: &'static KernelPalTable,
        cpu: Mutex<super::ThreadLoad>,
    }

    fn active(d: &domain::DomainInfo) -> bool {
        matches!(d.state, DomainState::Compiling(_) | DomainState::Running)
    }

    fn state(d: &domain::DomainInfo) -> String {
        match &d.state {
            DomainState::Compiling(phase) => format!("compiling {phase}"),
            DomainState::Running => "running".into(),
            _ => "ended".into(),
        }
    }

    fn session(id: u32) -> Option<makepad_hal::SessionView> {
        super::domain_session(&Hal::global().session_views(), id).cloned()
    }

    impl Inspect {
        fn run(&self, id: u32) -> Option<Arc<Run>> {
            self.runner.runs.lock().unwrap().values()
                .find(|r| r.domain == Some(id) && r.exit.get().is_none()).cloned()
        }

        fn leases(&self) -> BTreeMap<u32, String> {
            self.runner.runs.lock().unwrap().values().filter(|r| r.exit.get().is_none())
                .filter_map(|r| Some((r.domain?, r.lease.clone()))).collect()
        }
    }

    fn threads(pal: &KernelPalTable) -> Vec<PalThreadStat> {
        if pal.version < 16 { return Vec::new(); }
        let mut rows = Vec::new();
        loop {
            let n = (pal.thread_list_stats)(rows.as_mut_ptr(), rows.len());
            if n <= rows.len() { rows.truncate(n); return rows; }
            rows.resize(n, PalThreadStat::default());
        }
    }

    impl EmbeddedInspectHost for Inspect {
        fn service(&self, id: u32, name: &str) -> Option<embed::EmbeddedService> {
            if !matches!(name, "app" | "frames") { return None; }
            let run = self.run(id)?;
            let factory = inspect::domain_service(id, name)?;
            Some(Arc::new(move |conn, open| {
                let Some(source) = run.control.lock().unwrap().source.upgrade() else {
                    return Err((embed::CLOSE_REFUSED, "lease has ended".into()));
                };
                let _binding = source.enter();
                with_caps(Caps { privileged: false }, || factory(conn, open))
            }))
        }

        fn list_apps(&self) -> Vec<EmbeddedApp> {
            let leases = self.leases();
            domain::list().into_iter().filter(|d| active(d) || leases.contains_key(&d.id)).map(|d| EmbeddedApp {
                id: d.id, state: state(&d), uptime_ms: d.started_elapsed_ms,
                app: d.package, threads: d.threads as u32, lease: leases.get(&d.id).cloned(),
                resident_bytes: (d.arena_committed as u64).saturating_add(d.static_committed),
                windows: session(d.id).map_or(0, |s| s.windows.len()),
            }).collect()
        }

        fn call(&self, id: u32, service: &str, line: &str) -> Result<Vec<String>, String> {
            if service != "cmd" { return Err(format!("unknown inspect service {service}")); }
            let run = self.run(id);
            let d = domain::info(id).filter(|d| active(d) || run.is_some()).ok_or("domain has ended")?;
            let mut req = Req::parse(line);
            let mut bytes = Vec::new();
            let mut out = Out::new(&mut bytes);
            match req.cmd.as_str() {
                "ping" => out.line(&format!(r#"{{"pid":{id},"app":{},"ms":{}}}"#, json_str(&d.package), inspect::now_ms())),
                "live" => {
                    let run = run.as_ref().ok_or("no lease for this domain")?;
                    let frame = session(id).map_or(0, |s| s.presented_frame());
                    let c = run.control.lock().unwrap();
                    let painted = c.painted(frame);
                    out.line(&format!(r#"{{"now_ms":{},"frames":{frame},"patches":{},"frame_patch":{painted},"restart_pending":{},"editing":{},"held":{}}}"#,
                        inspect::now_ms(), c.patches, u8::from(c.restart), u8::from(c.editing), u8::from(c.live_test && !active(&d))));
                }
                "inputs" => {
                    let paths = req.get("of").unwrap_or("").lines().map(str::to_string).collect::<Vec<_>>();
                    let inputs = domain::lease_inputs(id, &paths);
                    for path in &inputs { out.line(&format!(r#"{{"path":{}}}"#, json_str(path))); }
                    out.line(&format!(r#"{{"count":{}}}"#, inputs.len()));
                }
                "status" if run.as_ref().is_some_and(|r| r.command(id, &req, &mut out)) => {}
                "jit" => {
                    let (compiling, _, total) = domain::compile_state(id);
                    let editing = run.as_ref().is_some_and(|r| r.control.lock().unwrap().editing);
                    let busy = compiling != 0 || editing || matches!(d.state, DomainState::Compiling(_));
                    out.line(&format!("{}; foreground compiles: {compiling}, total: {total}, editing: {editing}",
                        if busy { "busy" } else { "idle" }));
                }
                "status" | "session" | "windows" => {
                    let (ids, drawn, frame) = session(id).map(|s| {
                        let ids = s.windows.iter().map(|w| w.id.index.to_string()).collect::<Vec<_>>().join(",");
                        let drawn = s.windows.iter().map(|w| {
                            let frame = w.presented_frame();
                            let dpi = if frame == 0 { 0.0 } else { w.dpi.unwrap_or(s.dpi) };
                            format!(r#"{{"i":{},"pass_dpi":{dpi},"frame":{frame}}}"#, w.id.index)
                        }).collect::<Vec<_>>().join(",");
                        (ids, drawn, s.presented_frame())
                    }).unwrap_or_default();
                    let pending = u8::from(run.as_ref().is_some_and(|r| r.control.lock().unwrap().restart));
                    out.line(&format!(r#"{{"domain":{id},"app":{},"state":{},"uptime_ms":{},"threads":{},"arena_committed":{},"windows":[{ids}],"w":[{drawn}],"frame":{frame},"restart_pending":{pending}}}"#,
                        json_str(&d.package), json_str(&state(&d)), d.started_elapsed_ms, d.threads, d.arena_committed));
                }
                "stacks" => super::devhub_stacks::report(self.pal, &d, run.is_some(), &threads(self.pal), &req, &mut out),
                "why-hung" | "threads" => {
                    out.line(&crate::sys_snapshot::format_domain_threads_json(&d, (self.pal.monotonic_ns)(), &threads(self.pal)));
                }
                "panics" => {
                    for event in inspect::events::parked_events(id).ok_or("panic snapshot busy")? { out.line(&event); }
                }
                "events" | "watch" => {
                    if req.get("follow") == Some("1") { return Err("use events since=SEQ for a domain snapshot".into()); }
                    let events = || -> Result<Vec<String>, String> {
                        let mut bytes = Vec::new();
                        inspect::events::cmd_events(&req, &mut Out::new(&mut bytes));
                        let text = String::from_utf8(bytes).map_err(|e| e.to_string())?;
                        Ok(text.lines().filter(|l| embed::domain_event(id, l)).map(str::to_string).collect())
                    };
                    let seq = inspect::events::last_seq();
                    let lines = events()?;
                    if req.cmd == "events" || lines.iter().any(|l| l.contains("\"event\"")) { return Ok(lines); }
                    let run = run.as_ref().ok_or("no lease for this domain")?;
                    let secs = req.get("timeout_s").unwrap_or("1").parse().map_err(|_| "invalid timeout")?;
                    let timeout = std::time::Duration::from_secs(secs);
                    let guard = run.control.lock().unwrap();
                    drop(run.wake.wait_timeout_while(guard, timeout, |_| {
                        inspect::events::last_seq() == seq && run.exit.get().is_none() && !run.cancelled()
                    }).unwrap());
                    let lines = events()?;
                    return if lines.iter().any(|l| l.contains("\"event\"")) { Ok(lines) }
                        else { Ok(vec![r#"{"event":"none"}"#.into()]) };
                }
                "ui" => {
                    let s = session(id).ok_or("no HAL session for this domain")?;
                    let sid = s.id;
                    let target = super::select_window(sid, s.windows.iter().map(|w| w.id), req.get("w"))?;
                    req.kv.retain(|(k, _)| k != "w");
                    req.kv.push(("w".into(), format!("{sid}:{}", target.index)));
                    if !makepad_hal::a11y::dispatch_local(&req, &mut out) { return Err("UI inspection unavailable".into()); }
                }
                _ if run.as_ref().is_some_and(|r| r.command(id, &req, &mut out)) => {}
                _ => return Err(format!("unsupported domain command {}", req.cmd)),
            }
            let text = String::from_utf8(bytes).map_err(|e| e.to_string())?;
            Ok(text.lines().map(str::to_string).collect())
        }

        fn grab(&self, id: u32, window: Option<u32>, scale: f64) -> Result<EmbeddedFrame, String> {
            if !domain::info(id).is_some_and(|d| active(&d)) { return Err("domain has ended".into()); }
            let start = std::time::Instant::now();
            let remaining = || std::time::Duration::from_secs(3).saturating_sub(start.elapsed());
            let s = session(id).ok_or("no HAL session for this domain")?;
            let sid = s.id;
            let target = super::select_window(sid, s.windows.iter().map(|w| w.id), window.map(|n| n.to_string()).as_deref())?;
            let frame = s.window(target).ok_or("window closed")?.presented_frame();
            let run = self.run(id);
            // The stamp is a lower bound. Never attribute a patch installed during
            // readback to pixels we may already have copied from the old front.
            let patch = run.map_or(0, |r| r.control.lock().unwrap().painted(frame));
            let pixels = Hal::global().window_pixels_timeout(sid, Some(target), remaining());
            #[cfg(all(feature = "gpu-apple-agx", target_arch = "aarch64"))]
            let pixels = pixels.or_else(|| {
                if remaining().is_zero() { return None; }
                // (the supervised app has the screen, as the boot domain has)
                if id != 0 && relax_compiler::run::app_domain() != Some(id) { return crate::hal_agx::window_pixels(Hal::global(), sid, target, remaining()); }
                super::agx::presented_pixels(sid, target)
            });
            super::frame_png(target.index, pixels.ok_or("window has no readable frame")?, scale, frame, patch)
        }

        fn busy_leases(&self) -> Vec<(String, f64)> {
            let mut owners = BTreeMap::new();
            for (id, lease) in self.leases() {
                if let Some(d) = domain::info(id).filter(active) {
                    for tid in d.thread_tids { owners.insert(tid, lease.clone()); }
                }
            }
            let stats = if owners.is_empty() { Vec::new() } else { threads(self.pal) };
            self.cpu.lock().unwrap().sample((self.pal.monotonic_ns)(), &owners, &stats)
        }
    }

    static ACTIVE: Mutex<ActiveLeases> = Mutex::new(ActiveLeases { ids: super::BTreeSet::new(), restarting: false });

    /// The leases an OS update drains before it restarts the machine.
    pub(super) fn lease_gate() -> &'static Mutex<ActiveLeases> { &ACTIVE }

    struct ConsoleSink;

    impl ConsoleSink {
        fn install(file: &File) -> Self {
            std_shim::set_console_sink(Some(file.as_raw_fd()));
            Self
        }
    }

    impl Drop for ConsoleSink {
        fn drop(&mut self) { std_shim::set_console_sink(None); }
    }

    #[derive(Default)]
    pub(super) struct Control {
        source: std::sync::Weak<RunSource>,
        live_test: bool,
        pending: BTreeSet<String>,
        patches: u64,
        editing: bool,
        restart: bool,
        frame: u64,
    }

    impl Control {
        fn painted(&self, frame: u64) -> u64 {
            // Multiple edits may precede the next paint. A previous frame
            // cannot be assigned even the penultimate patch in that case.
            if frame > self.frame { self.patches } else { 0 }
        }
    }

    impl std_shim::set_domain_fs_cap::SourceOverlay for RunSource {
        fn read(&self, rel: &str) -> Result<Option<Arc<[u8]>>, i32> {
            match self.current().tree.read(rel) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::IsADirectory) => Ok(None),
                Err(e) => Err(e.raw_os_error().unwrap_or(5)),
            }
        }

        fn list(&self, rel: &str) -> Option<Vec<(String, bool)>> { self.current().tree.children(rel).ok() }

        fn enter(&self, main: &mut dyn FnMut()) {
            let _scope = vfs::bind_source(Arc::new(self.clone()));
            main();
        }
    }

    struct Binding {
        _scope: vfs::SourceScope,
        previous: Option<Arc<std_shim::set_domain_fs_cap::DomainEnv>>,
    }

    impl Drop for Binding {
        fn drop(&mut self) { std_shim::set_domain_fs_cap::set_domain_env(self.previous.take()); }
    }

    impl RunSource {
        fn enter(self: &Arc<Self>) -> Binding {
            use std_shim::set_domain_fs_cap::{DomainEnv, set_domain_env};
            let previous = set_domain_env(Some(Arc::new(DomainEnv {
                source: self.clone(), vars: self.environment().collect(), cwd: self.cwd.clone(),
            })));
            Binding { _scope: vfs::bind_source(self.clone()), previous }
        }
    }

    struct Retire(u32);

    impl Drop for Retire {
        fn drop(&mut self) {
            let id = self.0;
            let _ = domain::retire(id);
            Hal::global().post(makepad_hal::HostMsg::Close(id));
        }
    }

    fn admit(pal: &KernelPalTable) -> Result<(), String> {
        let floor = super::admission_floor(pal.total_ram_bytes);
        if (pal.free_frames)().saturating_mul(pal.page_size) < floor {
            return Err(format!("{BUSY}less than {} MiB available for a domain compile", floor >> 20));
        }
        Ok(())
    }

    impl Run {
        /// Before each of its compiles. One the node has no RAM for in time never ran: the client
        /// reads that as no verdict on the code.
        fn admitted(&self, pal: &KernelPalTable) -> Result<(), String> {
            super::wait_ready(|| admit(pal), || self.cancelled(), RAM_WAIT)
                .map_err(|why| format!("{NEVER_STARTED}{why}"))
        }

        fn stop_domain(&self, id: u32) {
            { let _control = self.control.lock().unwrap(); self.wake.notify_all(); }
            domain::begin_stop(id);
            inspect::stop_domain(id);
            inspect::events::release_domain(id);
            // (without a wait: a callback that does not return ends in `force_end`)
            crate::retired_apps::close_session(id);
            if let Err(e) = domain::retire(id) { eprintln!("[devhub] retire domain {id}: {e}"); }
        }

        /// Ends the code under every thread the domain still has once its main has returned, or
        /// after `wait`: a loop that never looks for a stop gives its core and its memory back.
        fn force_end(&self, wait: std::time::Duration) {
            let Some(id) = self.domain.filter(|_| self.exit.get().is_none()) else { return };
            let _kept = relax_compiler::zone_alloc::kept();
            let spawned = std::thread::Builder::new().name(format!("devhub-end-{id}")).spawn(move || {
                let Some(end) = domain::end_app(id, wait, LEAVE_WAIT) else { return };
                if end.threads != 0 { eprintln!("[devhub] domain {id}: {}", end.line()); }
            });
            if let Err(e) = spawned { eprintln!("[devhub] domain {id} ends on its own time: {e}"); }
        }

        fn command(&self, id: u32, req: &Req, out: &mut Out) -> bool {
            let Some(source) = self.control.lock().unwrap().source.upgrade() else { return false };
            let _binding = source.frozen().enter();
            with_caps(Caps { privileged: false }, || {
                relax_inspect::lease_command(id, req, out) || inspect::domain_command(id, req, out)
            })
        }

        fn finish(&self, task: impl FnOnce() -> i32) {
            let code = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task)).unwrap_or(1);
            {
                let _guard = self.control.lock().unwrap_or_else(|e| e.into_inner());
                let _ = self.exit.set(code);
                self.wake.notify_all();
            }
            eprintln!("[devhub] {}: domain task exited {code}", self.lease);
        }

        fn apply_pending(&self, pal: &KernelPalTable) {
            let Some(id) = self.domain else { return };
            let (source, paths) = {
                let mut control = self.control.lock().unwrap();
                let Some(source) = control.source.upgrade() else { return };
                if control.pending.is_empty() || self.cancelled() { return; }
                control.editing = true;
                (source, std::mem::take(&mut control.pending).into_iter().collect::<Vec<_>>())
            };
            let snapshot = source.frozen();
            let _binding = snapshot.enter();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                admit(pal).and_then(|_| domain::reload_lease(id, &paths))
            })).unwrap_or_else(|_| Err("lease reload panicked".into()));
            // Frames submitted before installation can still be in the GPU queue.
            let frame = Hal::global().session_view(id).map_or(0, |s| s.live.frame());
            let mut control = self.control.lock().unwrap();
            control.editing = false;
            control.restart = result.is_err();
            let key = format!("{id}-{}", snapshot.current().generation);
            if let Err(why) = result {
                inspect::events::emit("patchrefused", &key, &format!(r#""domain":{id},"outcome":"restart","reasons":[{}]"#, json_str(&why)));
            } else {
                control.patches += 1;
                control.frame = frame;
                inspect::events::emit("patchverified", &key, &format!(r#""domain":{id},"group":{}"#, control.patches));
                drop(control);
                domain::with_lease(id, || inspect::engine_req::code_update("patched", &paths.join(" "), paths.len() as u64));
            }
            self.wake.notify_all();
        }

        fn check(&self, pal: &KernelPalTable, hydrate: &HydrateGate, invocation: Invocation, source: &RunSource, mut out: &File) -> i32 {
            // Only returned diagnostics go to this stream, including when a loader fails.
            let snapshot = source.frozen();
            let identity = snapshot.identity();
            self.check_packages(&invocation.packages, |package| {
                hydrate.wait_ready_for_compile(false, || self.cancelled())?;
                self.admitted(pal)?;
                if self.cancelled() { return Ok(Vec::new()); }
                let _scope = snapshot.enter();
                domain::check_lease(package, &invocation.cargo_flags, &identity)
            }, |error| {
                if invocation.json {
                    writeln!(out, "{}", diag::from_legacy(error, "typeck").to_json())
                } else { writeln!(out, "{error}") }
            })
        }

        /// A test run without a selector: every program its package enables in the lease's source.
        /// A live one keeps the lib warm, else the only program.
        fn enabled_harnesses(&self, app: &AppSpec, source: &RunSource, live: bool) -> Result<Vec<Harness>, String> {
            let snapshot = source.frozen();
            let _scope = snapshot.enter();
            let mut flags = app.cargo_flags.clone();
            if let Some(at) = flags.iter().position(|f| f == "--profile") { flags.drain(at..at + 2); }
            let workspace = snapshot.env("RELAX_WORKSPACE").ok_or("the lease has no workspace")?;
            let (_, targets) = relax_compiler::resolve::test_targets_with_dir(&Default::default(), &workspace, &app.package, &flags, &[], &[], &[])?;
            let mut all = super::package_harnesses(&targets)?;
            if live && all.len() > 1 {
                if all[0] != Harness::Lib { return Err("a live test keeps one target warm: select --bin B or --test T".into()); }
                all.truncate(1);
            }
            Ok(all)
        }

        fn launch(&self, pal: &KernelPalTable, hydrate: &HydrateGate, mut app: AppSpec, harnesses: Vec<Harness>, id: u32, source: &RunSource, live: bool, mut out: &File) -> i32 {
            let _retire = Retire(id);
            let _sink = ConsoleSink::install(out);
            if app.test.is_some() {
                let _ = writeln!(out, "makepad test {} (domain {id}). A fatal Relax error ends this test domain.", app.package);
            } else {
                let _ = writeln!(out, "makepad run {} (domain {id})", app.package);
            }
            let _ = writeln!(out, "[makepad-remote] pid={id} app={} socket=domain://{id}", app.package);
            let mut left = std::collections::VecDeque::from(harnesses);
            if app.test.is_some() && left.is_empty() {
                match self.enabled_harnesses(&app, source, live) {
                    Ok(all) => left = all.into(),
                    Err(e) => {
                        let _ = writeln!(out, "{NEVER_STARTED}makepad test {} needs another node: {e}", app.package);
                        domain::loading_failed(id, &e);
                        return 1;
                    }
                }
            }
            let mut worst = 0;
            if let Some(first) = left.pop_front() { app.test = Some(test_target(first)); }
            loop {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if let Err(e) = hydrate.wait_ready_for_compile(false, || self.cancelled()).and_then(|_| self.admitted(pal)) {
                        domain::loading_failed(id, &e);
                        return Err(vec![e]);
                    }
                    let snapshot = source.frozen();
                    let _scope = snapshot.enter();
                    domain::start_prepared_lease(app.clone(), id, &snapshot.identity())
                })).unwrap_or_else(|_| {
                    domain::loading_failed(id, "domain loader panicked");
                    Err(vec!["domain loader panicked".into()])
                });
                if result.is_ok() && app.test.is_none() && !self.cancelled() {
                    let pass = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        domain::settle_lease(id, &self.stopping, || admit(pal).is_err())
                    }));
                    if pass.is_err() { let _ = writeln!(out, "domain {id} background compilation interrupted"); }
                }
                domain::wait_thread_done(id);
                let code = match result {
                    Ok(_) => match domain::state(id) {
                        Some(DomainState::Exited(code)) => code,
                        Some(DomainState::Crashed(msg)) => {
                            let _ = writeln!(out, "{msg}");
                            if let Some(node) = NODE.get() {
                                let report = super::CrashReport {
                                    id: format!("domain-{id}-{}", makepad_devhub::proto::wall_ms()),
                                    app: app.package.clone(),
                                    text: format!("{msg}\nlease={} domain={id} source={}", self.lease, source.identity()),
                                };
                                node.emit_record(makepad_devhub::node::crash_record(&node.conf.name, &report));
                            }
                            1
                        }
                        _ => 143,
                    },
                    Err(errors) => {
                        let _ = writeln!(out, "{}", errors.join("\n"));
                        if live && app.test.is_some() {
                            let key = format!("{id}-{}", app.test_edit.as_ref().map_or(0, |e| e.0));
                            let reasons = errors.iter().map(|e| json_str(e)).collect::<Vec<_>>().join(",");
                            inspect::events::emit("patchrefused", &key, &format!(r#""domain":{id},"edit":"the tests did not compile","reasons":[{reasons}]"#));
                        }
                        1
                    }
                };
                let _ = writeln!(out, "domain {id} exited {code}");
                if app.test.is_none() || self.cancelled() { return code; }
                if code != 0 { worst = code; }
                if !live {
                    // Its other programs run too, a red one before them or not. Each has the same
                    // id, once the last one's memory is back.
                    let Some(next) = left.pop_front() else { return worst };
                    let _ = domain::retire(id);
                    app.test = Some(test_target(next));
                    let prepare = || domain::prepare_lease(&app).map(drop).map_err(|e| e.join("\n"));
                    if let Err(e) = super::wait_ready(prepare, || self.cancelled(), DOMAIN_WAIT) {
                        let _ = writeln!(out, "{e}");
                        return 1;
                    }
                    continue;
                }
                // A finished harness holds no compiler or application arena.
                // Keep its control endpoint until a new snapshot or a stop.
                let _ = domain::retire(id);
                let mut control = self.control.lock().unwrap();
                self.wake.notify_all();
                while control.pending.is_empty() && !self.cancelled() {
                    control = self.wake.wait(control).unwrap();
                }
                if self.cancelled() { return 143; }
                control.patches += 1;
                app.test_edit = Some((control.patches, std::mem::take(&mut control.pending).into_iter().collect()));
                drop(control);
                if let Err(errors) = domain::prepare_lease(&app) {
                    let _ = writeln!(out, "{}", errors.join("\n"));
                    return 1;
                }
            }
        }
    }

    pub struct DomainRunner {
        pal: &'static KernelPalTable,
        sources: Arc<LeaseSources>,
        reload: std::sync::mpsc::Sender<std::sync::Weak<Run>>,
        /// The running app's front, asked for at each launch.
        hydrate: fn() -> Arc<HydrateGate>,
        runs: Mutex<BTreeMap<RunId, Arc<Run>>>,
    }

    impl DomainRunner {
        fn changed(&self, run: &Arc<Run>, paths: &[String]) -> Result<(), String> {
            if run.domain.is_none() || run.exit.get().is_some() || run.cancelled() { return Err("no live domain".into()); }
            let mut control = run.control.lock().unwrap();
            let empty = control.pending.is_empty();
            control.pending.extend(paths.iter().cloned());
            if control.live_test {
                run.wake.notify_all();
            } else if empty {
                self.reload.send(Arc::downgrade(run)).map_err(|_| "reload worker ended")?;
            }
            Ok(())
        }

        fn register(&self, spec: &RunSpec, key: RunId, domain: Option<u32>) -> Result<Arc<Run>, String> {
            let mut runs = self.runs.lock().unwrap();
            let active = ACTIVE.lock().unwrap();
            let run = Run::acquire(&active, &spec.lease, domain)?;
            runs.insert(key, run.clone());
            Ok(run)
        }
    }

    impl Runner for DomainRunner {
        fn lanes(&self) -> &[RunLane] { &[RunLane::Domain] }

        fn lease_start(&self, id: &str) -> Result<(), String> {
            let mut active = ACTIVE.lock().unwrap();
            // (a lease it already runs is adopted whatever RAM is left)
            if !active.ids.contains(id) { admit(self.pal)?; }
            let admitted = active.start(id, || o3_prewarm::hold_for_lease(true));
            if admitted { Ok(()) } else { Err(super::RESTARTING.into()) }
        }

        fn lease_end(&self, id: &str) {
            let closing = {
                let mut runs = self.runs.lock().unwrap();
                ACTIVE.lock().unwrap().end_runs(&mut runs, id, || o3_prewarm::hold_for_lease(false))
            };
            for (run, stop) in closing {
                if let Some(id) = stop { run.stop_domain(id); }
                // Nobody asks about the run again: what ignores the stop ends here.
                run.force_end(STOP_WAIT);
            }
        }

        fn start(&self, spec: &RunSpec) -> Result<RunId, String> {
            if spec.lane != RunLane::Domain { return Err("this host needs Lane B for native runs".into()); }
            let invocation = parse(&spec.argv)?;
            let pal = self.pal;
            let source = Arc::new(self.sources.source(spec)?);
            let out = Arc::new(File::options().create(true).append(true).open(&spec.log).map_err(|e| e.to_string())?);
            // A lease and its inspect target use the same domain id. Checks
            // have no session and consume ids from the opposite end.
            let start = makepad_devhub::proto::wall_ms().max(1);
            let key;
            let hydrate = (self.hydrate)();
            let worker = std::thread::Builder::new().stack_size(64 << 20);
            let (run, spawned) = if invocation.verb == Verb::Check {
                static NEXT_CHECK: AtomicU32 = AtomicU32::new(u32::MAX);
                key = RunId { id: NEXT_CHECK.fetch_sub(1, Ordering::Relaxed), start };
                let run = self.register(spec, key, None)?;
                let task = run.clone();
                let worker = worker.name(format!("devhub-check-{}", key.id)).spawn(move || {
                    task.worker_tid.store((pal.thread_current)(), Ordering::Release);
                    task.finish(|| task.check(pal, &hydrate, invocation, &source, &out));
                });
                (run, worker)
            } else {
                let Invocation { verb, packages, args, cargo_flags, harnesses, live, .. } = invocation;
                let [package] = <[String; 1]>::try_from(packages).expect("one run or test package");
                let hidden = source.env("MAKEPAD_HIDE_WINDOWS").filter(|v| v == "1")
                    .map(|_| makepad_hal::session::HiddenSession::new(Hal::global()));
                let parent = hidden.as_ref().map_or(makepad_hal::session::HOST, |h| h.id());
                let launch = Hal::global().with_world(|world| world.start_domain(parent, spec.run, package.clone(), args.join("\0")));
                let id = launch.domain;
                key = RunId { id, start };
                let log = out.clone();
                let runtime = source.clone();
                let app = AppSpec {
                    package, args, cargo_flags, id: Some(id),
                    // (a package's own set is read from the lease's source, on the run's thread)
                    test: (verb == Verb::Test).then(|| harnesses.first().cloned().map_or(TestTarget::Lib, test_target)),
                    around: Some(Arc::new(move |main| {
                        let _binding = runtime.enter();
                        let _sink = ConsoleSink::install(&log);
                        let _decoders = crate::hwdec_bridge::Owner::current();
                        with_caps(Caps { privileged: false }, || with_launch(&launch, main));
                        // Close producer channels before waiting for their threads.
                        inspect::stop_domain(id);
                        inspect::events::release_domain(id);
                    })),
                    ..Default::default()
                };
                if let Err(e) = domain::prepare_lease(&app) {
                    Hal::global().post(makepad_hal::HostMsg::Close(id));
                    return Err(e.join(" | "));
                }
                let run = self.register(spec, key, Some(id)).inspect_err(|e| {
                    domain::loading_failed(id, e);
                    drop(Retire(id));
                    domain::release_lease(id);
                })?;
                {
                    let mut control = run.control.lock().unwrap();
                    control.source = Arc::downgrade(&source);
                    control.live_test = app.test.is_some() && live;
                }
                let task = run.clone();
                let worker = worker.name(format!("devhub-domain-{id}")).spawn(move || {
                    let _hidden = hidden;
                    task.worker_tid.store((pal.thread_current)(), Ordering::Release);
                    task.finish(|| task.launch(pal, &hydrate, app, harnesses, id, &source, live, &out));
                });
                (run, worker)
            };
            if let Err(e) = spawned {
                self.runs.lock().unwrap().remove(&key);
                if let Some(id) = run.domain {
                    domain::loading_failed(id, &e.to_string());
                    drop(Retire(id));
                }
                return Err(e.to_string());
            }
            Ok(key)
        }

        fn poll(&self, key: RunId) -> RunPoll {
            let runs = self.runs.lock().unwrap();
            let Some(run) = runs.get(&key) else { return RunPoll::Exited(-1) };
            run.exit.get().map_or(RunPoll::Running, |code| RunPoll::Exited(*code))
        }

        fn alive(&self, key: RunId) -> bool { self.poll(key) == RunPoll::Running }

        fn activity(&self, key: RunId) -> Option<makepad_devhub::os::Activity> {
            let run = self.runs.lock().unwrap().get(&key).cloned()?;
            if run.exit.get().is_some() { return None; }
            let mut tids = run.domain.and_then(domain::info).map(|d| d.thread_tids).unwrap_or_default();
            tids.push(run.worker_tid.load(Ordering::Acquire));
            super::cpu_activity(&tids, &threads(self.pal))
        }

        fn memory_bytes(&self, key: RunId) -> Option<u64> {
            let id = self.runs.lock().unwrap().get(&key)?.domain?;
            let d = domain::info(id)?;
            Some((d.arena_committed as u64).saturating_add(d.static_committed))
        }

        fn tell(&self, key: RunId, line: &str) -> Result<(), String> {
            let run = self.runs.lock().unwrap().get(&key).cloned().ok_or("unknown run")?;
            if let Some(paths) = line.strip_prefix("reload ") {
                let paths: Vec<_> = paths.split_whitespace().map(str::to_owned).collect();
                if paths.is_empty() || paths.iter().any(|p| !sync::files::valid_path(p)) { return Err("invalid reload path".into()); }
                return self.changed(&run, &paths);
            }
            let source = run.control.lock().unwrap().source.upgrade().ok_or("domain has ended")?;
            let path = source.env("DEVHUB_TOLD").ok_or("no control file")?;
            File::options().create(true).append(true).open(path)
                .and_then(|mut f| f.write_all(format!("{line}\n").as_bytes())).map_err(|e| e.to_string())
        }

        fn end(&self, key: RunId, hard: bool) {
            let Some(run) = self.runs.lock().unwrap().get(&key).cloned() else { return };
            if let Some(id) = run.request_stop() { run.stop_domain(id); }
            if hard { run.force_end(std::time::Duration::ZERO); }
        }
    }

    pub struct OsSourceStore;

    impl SourceStore for OsSourceStore {
        fn rev(&self, repo: &str) -> Option<String> {
            std_shim::set_domain_fs_cap::base_git(repo).map(|m| super::oid_hex(m.head_commit))
        }

        fn prefixes(&self, _: &str) -> Vec<String> { Vec::new() }

        fn write(&self, _: &str, _: &str, _: &[Change]) -> Result<(), String> {
            Err("the boot source is read-only. Use a git-blobs lease or update the system image".into())
        }

        fn patch(&self, _: &str, _: &[String]) -> Result<String, String> {
            Err("live changes require a lease".into())
        }
    }

    /// The booted app's unit has been published, whichever app it is. Only explicitly
    /// provisioned images join the fleet, and only they ask for `hydrate`.
    pub fn start(pal: &'static KernelPalTable, hydrate: fn() -> Arc<HydrateGate>,
        #[cfg(feature = "vm-host")] create: super::devhub_vm::Factory) -> Result<(), String> {
        let path = std::env::var_os(makepad_devhub_conf::NODE_CONF_ENV).unwrap_or_else(|| "/etc/devhub.conf".into());
        let text = fs::read_to_string(path).unwrap_or_default();
        let mut conf = makepad_devhub_conf::NodeConf::provisioned(&text);
        let master = makepad_devhub_conf::MASTER_ENV;
        if std::env::var_os(master).is_none() {
            if let Some(addr) = &conf.master {
                if addr.contains('\0') { return Err("invalid devhub master address".into()); }
                std::env::set_var(master, addr);
            }
        }
        let client = std::env::var_os(master).is_some_and(|s| !s.is_empty());
        let node = !conf.name.is_empty() && conf.enabled;
        if !node && !client { return Ok(()); }
        crate::desktop::require_fleet()?;
        if !host_net::start(pal)? || !node { return Ok(()); }
        let trust = FleetTrust::load(&conf.name)?;
        let cache_bytes = text.lines().filter_map(|line| line.split_once('='))
            .find(|(k, _)| k.trim() == "git_cache_mib").and_then(|(_, v)| v.trim().parse::<u64>().ok())
            .unwrap_or(512).saturating_mul(1 << 20);
        let store = super::CacheSite::Store.dir();
        let held = fs::read_dir(store).into_iter().flatten().flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum();
        let (site, cache_bytes) = super::CacheSite::choose(std_shim::store_free_bytes().map(|(free, _)| free), held, pal.total_ram_bytes, cache_bytes);
        if site == super::CacheSite::Ram && held > 0 {
            // a cache this node no longer reads gives its store back
            if let Err(e) = fs::remove_dir_all(store) { eprintln!("[devhub] dropping the stored Git cache: {e}"); }
        }
        eprintln!("[devhub] lease sources in {} (at most {} MiB)", site.dir().display(), cache_bytes >> 20);
        conf.embedded = true;
        conf.launch.clear();
        std::thread::Builder::new().name("devhub".into()).spawn(move || {
            install_hardware(pal, site);
            let (reload, pending) = std::sync::mpsc::channel::<std::sync::Weak<Run>>();
            if let Err(e) = std::thread::Builder::new().name("devhub-reload".into()).stack_size(64 << 20).spawn(move || {
                for run in pending {
                    if let Some(run) = run.upgrade() { run.apply_pending(pal); }
                }
            }) { eprintln!("[devhub] reload worker: {e}"); return; }
            let domain = Arc::new_cyclic(|weak: &std::sync::Weak<DomainRunner>| {
                let runner = weak.clone();
                let sources = Arc::new(LeaseSources {
                    cache: Mutex::new(GitCache::new(site, site.dir().into(), cache_bytes)),
                    leases: Mutex::default(),
                    notify: Box::new(move |id, paths| {
                        let Some(runner) = runner.upgrade() else { return };
                        let runs: Vec<_> = runner.runs.lock().unwrap().values().filter(|r| r.lease == id).cloned().collect();
                        for run in runs { let _ = runner.changed(&run, paths); }
                    }),
                });
                DomainRunner { pal, hydrate, sources, reload, runs: Mutex::default() }
            });
            makepad_devhub::lease::runner::set_source_sink(domain.sources.clone());
            embed::register_inspect_host(Arc::new(Inspect { pal, runner: domain.clone(), cpu: Mutex::default() }));
            #[cfg(not(feature = "vm-host"))]
            set_runner(RunLane::Domain, domain);
            #[cfg(feature = "vm-host")]
            set_runner(RunLane::Domain, Arc::new(CompositeRunner { domain: domain.clone(), vm: None, lease_lane: RunLane::Domain }));
            sync::set_source_store(Arc::new(OsSourceStore));
            let log = Arc::new(|line: &str| eprintln!("[devhub] {line}"));
            match makepad_devhub::node::Node::start(conf, Some(Arc::new(trust)), log) {
                Ok(node) => {
                    let node = NODE.get_or_init(|| node);
                    // the kernel's harvest and the guests' reports, to the master until acked
                    node.serve_crashlog(Arc::new(CrashDir::system()));
                    // The node is serving domains already. Neither the WM nor the dispatcher
                    // waits for the optional guest's kernel or its agent handshake.
                    #[cfg(feature = "vm-host")]
                    if let Err(e) = std::thread::Builder::new().name("devhub-vm".into()).spawn(move || {
                        use super::devhub_vm::{provision, NODE_VM, NO_VM};
                        // The dev switch reads on until the master's first caps answer, asked
                        // every 10 s, pushes its state: a guest booted before that may not be wanted.
                        std::thread::sleep(std::time::Duration::from_secs(30));
                        let runs = Arc::downgrade(&domain);
                        let compiling = move || runs.upgrade().is_some_and(|r| {
                            r.runs.lock().unwrap().values().any(|run| run.exit.get().is_none())
                        });
                        let vm = match provision(pal, create, domain.sources.clone(), compiling) {
                            Ok(Ok(vm)) => Arc::new(vm),
                            Ok(Err(why)) => { eprintln!("[devhub] no VM: {why}"); let _ = NO_VM.set(why); return; }
                            Err(e) => { eprintln!("[devhub] VM skipped: {e}"); let _ = NO_VM.set(e.to_string()); return; }
                        };
                        vm.on_crash(move |report| node.emit_record(makepad_devhub::node::crash_record(&node.conf.name, &report)));
                        set_runner(RunLane::Vm, Arc::new(CompositeRunner { domain, vm: Some(vm.clone()), lease_lane: RunLane::Vm }));
                        let _ = NODE_VM.set(vm);
                        let caps = makepad_devhub::lease::caps::measure(&node.conf.name, &makepad_devhub::lease::caps::LeaseConf::load(), "store");
                        if !caps.vm.is_empty() { eprintln!("[devhub] VM ready: {:?}, offline", caps.vm); }
                        if !makepad_devhub::lease::exec::writes_allowed() {
                            eprintln!("[devhub] dev off: this node's VM boots when its dev switch turns on");
                        }
                    }) { eprintln!("[devhub] VM worker: {e}"); }
                }
                Err(e) => eprintln!("[devhub] skipped: {e}"),
            }
        }).map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn commit_pack(data: &[u8]) -> (ObjectId, Vec<u8>) {
        let mut objects = Vec::new();
        let mut add = |kind: ObjectKind, data: Vec<u8>| {
            let oid = makepad_git::oid::hash_object(kind.as_str(), &data);
            objects.push(makepad_git::PackInputObject { kind, data, path_hint: None });
            oid
        };
        let blob = add(ObjectKind::Blob, data.into());
        let tree = add(ObjectKind::Tree, [b"100644 lib.rs\0".as_slice(), blob.as_bytes()].concat());
        let who = "Test <test@example.com> 0 +0000";
        let tip = add(ObjectKind::Commit, format!("tree {tree}\nauthor {who}\ncommitter {who}\n\nsource\n").into_bytes());
        (tip, makepad_git::build_pack_and_index(&objects, Default::default()).unwrap().pack)
    }

    #[test]
    fn executable_only_ship_invalidates_the_mounted_source() {
        use makepad_os_vmm::{src_pack_fs::SourceMount, virtio_fs::{FsBackend, ENOENT, FS_ROOT_INO, S_IFREG}};
        let dir = std::env::temp_dir().join(format!("lease-exec-{}-{}", std::process::id(), makepad_devhub::proto::wall_ms()));
        let sink = LeaseSources {
            cache: Mutex::new(GitCache::new(CacheSite::Store, dir.clone(), u64::MAX)),
            leases: Mutex::default(),
            notify: Box::new(|_, _| {}),
        };
        let (tip, pack) = commit_pack(b"base");
        let pin = Pin::at(&tip.to_string());
        sink.lease_start("build").unwrap();
        sink.git_put_pack("build", "makepad", &pack).unwrap();
        let publish = |exec| {
            sink.ship_blob("build", "run", 0, b"same", 4, exec).unwrap();
            sink.ship_commit("build", &pin, &["run".into()], &[], true).unwrap()
        };
        let source = |id: &str| sink.source(&RunSpec {
            lease: "build".into(), run: 1, argv: vec![], cwd: ".".into(), log: "run.log".into(), lane: RunLane::Vm, owner: "lane".into(), unattended: false,
            env: vec![("DEVHUB_SOURCE_ID".into(), id.into())],
        });
        let mount = SourceMount::default();
        let mut guest = mount.fs();
        let plain = publish(false);
        assert_eq!(plain, ship::source_id(&pin.key(), &[("run".into(), ship::blob_hash(b"same"))], &[]));
        mount.bind(&plain, source(&plain).unwrap().current(), 1).unwrap();
        let old = guest.lookup(FS_ROOT_INO, b"run").unwrap();
        assert_eq!(old.mode, S_IFREG | 0o444);
        let executable = publish(true);
        assert_ne!(plain, executable);
        assert!(source(&plain).is_err());
        let next = source(&executable).unwrap().current();
        assert!(mount.bind(&executable, next.clone(), 2).is_err());
        assert_eq!(guest.getattr(old.ino).unwrap().mode, old.mode);
        mount.release();
        mount.bind(&executable, next, 2).unwrap();
        assert_eq!(guest.getattr(old.ino), Err(ENOENT));
        assert_eq!(guest.lookup(FS_ROOT_INO, b"run").unwrap().mode, S_IFREG | 0o555);
        assert_eq!(publish(false), plain);
        mount.release();
        sink.lease_end("build");
        drop(guest);
        drop(sink);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_git_views_whiteouts_live_reverts_and_eviction() {
        let dir = std::env::temp_dir().join(format!("lease-git-{}-{}", std::process::id(), makepad_devhub::proto::wall_ms()));
        let changes = Arc::new(Mutex::new(Vec::new()));
        let sent = changes.clone();
        let sink = LeaseSources {
            cache: Mutex::new(GitCache::new(CacheSite::Store, dir.clone(), u64::MAX)),
            leases: Mutex::default(),
            notify: Box::new(move |id, paths| sent.lock().unwrap().push((id.to_string(), paths.to_vec()))),
        };
        let (a, first) = commit_pack(b"first");
        let (b, second) = commit_pack(b"second");
        let pin = Pin::at(&a.to_string()).with("apps", &b.to_string());
        sink.lease_start("a").unwrap();
        sink.lease_start("b").unwrap();
        let ids = [*a.as_bytes(), *b.as_bytes()];
        assert_eq!(sink.git_have("a", "makepad", &ids).unwrap(), ids);
        assert!(sink.git_put_pack("a", "makepad", &first[..first.len() - 1]).is_err());
        // A REF_DELTA copies "first" from the first tree and adds '!'.
        let base = makepad_git::oid::hash_object("blob", b"first");
        let changed = makepad_git::oid::hash_object("blob", b"first!");
        let delta = makepad_git::PackInputObject {
            kind: ObjectKind::Blob, data: vec![5, 6, 0x90, 5, 1, b'!'], path_hint: None,
        };
        let mut thin = makepad_git::build_pack_and_index(&[delta], Default::default()).unwrap().pack;
        thin.truncate(thin.len() - 20);
        thin[12] = 0x76;
        thin.splice(13..13, base.as_bytes().iter().copied());
        let mut hash = makepad_git::Sha1::new();
        hash.update(&thin);
        thin.extend_from_slice(&hash.finalize());
        assert!(sink.git_put_pack("a", "makepad", &thin).is_err());
        sink.git_put_pack("a", "makepad", &first).unwrap();
        sink.git_put_pack("a", "makepad", &thin).unwrap();
        assert_eq!(sink.cache.lock().unwrap().base_object(&changed).unwrap().data, b"first!");
        assert!(sink.ship_commit("a", &pin, &[], &[], false).is_err());
        sink.git_put_pack("a", "apps", &second).unwrap();
        assert!(sink.git_have("b", "makepad", &ids).unwrap().is_empty());
        let dirty = ["dirty.rs".into()];
        let whiteouts = ["lib.rs".into()];
        sink.ship_blob("a", "dirty.rs", 0, b"ed", 4, false).unwrap();
        assert!(sink.ship_commit("a", &pin, &dirty, &whiteouts, false).is_err());
        sink.ship_blob("a", "dirty.rs", 2, b"it", 4, false).unwrap();
        let aid = sink.ship_commit("a", &pin, &dirty, &whiteouts, false).unwrap();
        let bid = sink.ship_commit("b", &Pin::at(&b.to_string()), &[], &[], false).unwrap();
        let spec = |lease: &str, id: &str| RunSpec {
            lease: lease.into(), run: 1, argv: vec![], cwd: ".".into(), log: "run.log".into(), lane: RunLane::Domain, owner: "lane".into(), unattended: false,
            env: vec![("DEVHUB_SOURCE_ID".into(), id.into()), ("WHICH".into(), lease.into())],
        };
        assert!(sink.source(&spec("b", &aid)).is_err());
        let mut nested = spec("a", &aid);
        nested.cwd = "./apps//apps/./".into();
        assert_eq!(sink.source(&nested).unwrap().cwd, "/src/apps/apps");
        nested.cwd = "generated".into();
        assert!(sink.source(&nested).err().unwrap().contains("missing working directory"));
        nested.lane = RunLane::Vm;
        assert_eq!(sink.source(&nested).unwrap().cwd, "/src/generated");
        for bad in ["/apps/apps", "./../etc", "apps/../apps", "apps\\apps", "bad:name"] {
            nested.cwd = bad.into();
            assert!(sink.source(&nested).is_err(), "{bad}");
        }
        let left = sink.source(&spec("a", &aid)).unwrap();
        let right = sink.source(&spec("b", &bid)).unwrap();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _guard = vfs::bind_source(left.snapshot().unwrap());
                barrier.wait();
                assert_eq!(vfs::domain_env("WHICH").as_deref(), Some("a"));
                assert_eq!(vfs::read("dirty.rs").unwrap(), b"edit");
                assert_eq!(vfs::read("/src/apps/apps/lib.rs").unwrap(), b"second");
                assert!(!vfs::exists("lib.rs"));
                assert!(vfs::prepare_edit("/src/lib.rs", false).is_err());
                barrier.wait();
                assert!(!vfs::exists("/src/lib.rs"));
            });
            let _guard = vfs::bind_source(Arc::new(right.clone()));
            barrier.wait();
            assert_eq!(vfs::domain_env("WHICH").as_deref(), Some("b"));
            assert_eq!(vfs::read("lib.rs").unwrap(), b"second");
            assert_eq!(vfs::metadata("/src/lib.rs").unwrap().len, 6);
            assert!(!vfs::exists("dirty.rs"));
            let before = left.snapshot().unwrap();
            let new_id = sink.ship_commit("a", &pin, &dirty, &[], true).unwrap();
            assert_ne!(aid, new_id);
            assert_eq!(left.identity(), new_id);
            assert_eq!(&*left.read("lib.rs").unwrap(), b"first");
            assert_eq!(vfs::read("lib.rs").unwrap(), b"second");
            barrier.wait();
            assert_eq!(left.env("DEVHUB_SOURCE_ID").as_ref(), Some(&new_id));
            for (view, id) in [(before, &aid), (left.snapshot().unwrap(), &new_id)] {
                assert_eq!(&view.identity(), id);
                let ids: Vec<_> = view.vars().into_iter().filter_map(|(k, v)| (k == "DEVHUB_SOURCE_ID").then_some(v)).collect();
                assert_eq!(ids, [id.as_str()]);
                let _scope = vfs::bind_source(view);
                assert_eq!(vfs::domain_env("DEVHUB_SOURCE_ID").as_ref(), Some(id));
            }
        });
        assert!(vfs::source().is_none());
        sink.ship_commit("a", &pin, &dirty, &[], true).unwrap();
        assert_eq!(*changes.lock().unwrap(), [("a".to_string(), whiteouts.to_vec())]);
        let old = Arc::downgrade(&left.current());
        drop(left);
        sink.lease_end("a");
        assert!(old.upgrade().is_none());
        assert!(sink.source(&spec("a", &aid)).is_err());
        sink.lease_end("b");
        drop(right);
        drop(sink);
        let mut reopened = GitCache::new(CacheSite::Store, dir.clone(), u64::MAX);
        let mut pinned = BTreeMap::new();
        assert_eq!(reopened.base_object(&changed).unwrap().data, b"first!");
        assert!(reopened.retain_tree(a, &mut pinned));
        reopened.limit = 0;
        reopened.trim();
        assert_eq!(reopened.packs.len(), 1);
        pinned.clear();
        reopened.trim();
        assert!(reopened.packs.is_empty());
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn a_scope_compiles_with_a_quarter_of_its_ram_free() {
        const MIB: u64 = 1 << 20;
        assert_eq!(admission_floor(4 << 30), 1024 * MIB, "a 4 GB scope admits a domain at 1 GiB free");
        assert_eq!(admission_floor(16 << 30), 2048 * MIB);
        assert_eq!(admission_floor(64 << 30), 2048 * MIB);
        assert_eq!(admission_floor(1 << 30), 512 * MIB);
    }

    #[test]
    fn a_small_store_keeps_lease_sources_in_ram() {
        const MIB: u64 = 1 << 20;
        let bound = 4096 * MIB;
        // A scope: 4 GiB of RAM, a 2 GiB store mostly holding its boot packs.
        assert_eq!(CacheSite::choose(Some(600 * MIB), 0, 4 << 30, bound), (CacheSite::Ram, 256 * MIB));
        assert_eq!(CacheSite::choose(Some(600 * MIB), 0, 4 << 30, 128 * MIB), (CacheSite::Ram, 128 * MIB));
        assert_eq!(CacheSite::choose(None, 0, 16 << 30, bound), (CacheSite::Ram, 1024 * MIB));
        // A store with room for the whole bound above the trim's reserve keeps the packs, and
        // the packs it already holds count as room.
        assert_eq!(CacheSite::choose(Some(1536 * MIB + bound), 0, 16 << 30, bound), (CacheSite::Store, bound));
        assert_eq!(CacheSite::choose(Some(1536 * MIB), bound, 16 << 30, bound), (CacheSite::Store, bound));
        assert_eq!(CacheSite::choose(Some(1536 * MIB), bound - 1, 16 << 30, bound).0, CacheSite::Ram);
        assert_eq!(CacheSite::choose(Some(u64::MAX), 1, 16 << 30, u64::MAX).0, CacheSite::Store);
        // Only a store-backed cache holds the store to a free-space floor.
        assert_eq!((CacheSite::Store.disk_floor_gb(), CacheSite::Ram.disk_floor_gb()), (1.0, 0.0));
        assert!(CacheSite::Store.dir().starts_with("/cache") && CacheSite::Ram.dir().starts_with("/tmp"));
    }

    #[test]
    fn boot_revision_includes_all_mounted_repositories() {
        let (a, b) = ("ab".repeat(20), "cd".repeat(20));
        assert_eq!(boot_deploy_key(None, Some([0xcd;20]), None), "");
        assert_eq!(boot_deploy_key(Some([0xab;20]), None, None), a);
        assert_eq!(boot_deploy_key(Some([0xab;20]), Some([0xcd;20]), None), format!("{a},commercial={b}"));
        let c = "ef".repeat(20);
        assert_eq!(boot_deploy_key(Some([0xab;20]), None, Some([0xef;20])), format!("{a},apps={c}"));
        assert_eq!(boot_deploy_key(Some([0xab;20]), Some([0xcd;20]), Some([0xef;20])), format!("{a},apps={c},commercial={b}"));
        let rev = env!("MAKEPAD_OS_GIT_REV");
        assert!(rev.is_empty() || valid_rev(rev));
    }

    #[test]
    fn pal_units_and_unavailable_sensors() {
        let mut sys = makepad_os_core::abi::PalSysTelemetry {
            cpu_count: 4, uptime_ns: 7_500_000_000, total_ram_bytes: 8 << 30,
            free_ram_bytes: 5 << 30, pkg_temp_mc: 43250, gpu_busy_pct_x10: 57, ..Default::default()
        };
        let h = telemetry(&sys, 1.5, Some(99.0));
        assert_eq!((h.uptime_s, h.cores, h.load1), (7, 4, 1.5));
        assert_eq!((h.ram_gb, h.ram_avail_gb, h.ram_resident_gb), (8.0, 5.0, 3.0));
        assert_eq!((h.cpu_temp_c, h.gpu_busy_pct), (Some(43.25), Some(5.7)));
        sys.pkg_temp_mc = i32::MIN;
        sys.gpu_busy_pct_x10 = -1;
        sys.free_ram_bytes = u64::MAX;
        let h = telemetry(&sys, 0.0, None);
        assert_eq!((h.ram_resident_gb, h.cpu_temp_c, h.gpu_busy_pct), (0.0, None, None));
        assert_eq!(telemetry(&sys, 0.0, Some(0.125)).gpu_busy_pct, Some(0.125));
    }

    #[test]
    fn gpu_slots_exclude_software_and_keep_unified_memory_separate() {
        use makepad_hal::device_kind;
        let mut h = makepad_devhub::embed::Hardware::default();
        for (name, kind) in [("renderer", device_kind::SOFTWARE), ("integrated", device_kind::INTEGRATED),
            ("discrete", device_kind::DISCRETE)] {
            let mut info = makepad_hal::HalInfo { device_kind: kind, working_set: 3 << 30, ..Default::default() };
            info.set_device_name(name);
            record_gpu(&mut h, &info, None);
        }
        assert_eq!(h.gpus, [("discrete".into(), 3.0)]);
        assert_eq!(h.shared_gpu, "integrated");
    }

    #[test]
    fn activity_counts_worker_once_and_never_treats_missing_stats_as_idle() {
        use makepad_os_core::abi::PalThreadStat;
        let stats = [0, 1, 2, 3].map(|tid| PalThreadStat { tid, cpu_ns: 1500, ..Default::default() });
        assert_eq!(cpu_activity(&[0, 1, 1, 2], &stats).unwrap().cpu_us, 3);
        assert_eq!(cpu_activity(&[0, 4], &stats), None);
        assert_eq!(cpu_activity(&[1], &[]), None);
    }

    #[test]
    fn load_uses_elapsed_time_and_reuses_bursts() {
        let load = Load::default();
        const T: u64 = 1_000_000_000;
        assert_eq!(load.sample(T, 4, 0, || T), (1.0, None));
        assert_eq!(load.sample(2*T, 4, T/4, || 3*T), (2.0, Some(25.0)));
        assert_eq!(load.sample(2*T+1, 4, T/4, || panic!()), (2.0, Some(25.0)));
        assert_eq!(load.sample(3*T, 4, T/4, || 0), (0.0, Some(0.0)));
        assert_eq!(load.sample(4*T, 4, 2*T, || 9*T), (4.0, Some(100.0)));
    }

    #[test]
    fn cpu_time_follows_live_threads_only_within_their_lease() {
        use makepad_os_core::abi::PalThreadStat;
        let mut load = ThreadLoad::default();
        let stats = |cpu_ns| [1,2,3].map(|tid| PalThreadStat { tid, cpu_ns, ..Default::default() });
        let mut owners = std::collections::BTreeMap::from([(1,"a".to_string()), (2,"a".into())]);
        assert_eq!(load.sample(100, &owners, &stats(50)), [("a".into(), 0.0)]);
        assert_eq!(load.sample(200, &owners, &stats(125)), [("a".into(), 1.5)]);
        owners.insert(1, "b".into());
        owners.remove(&2);
        assert_eq!(load.sample(300, &owners, &stats(200)), [("b".into(), 0.0)]);
    }

    #[test]
    fn root_inspection_prefers_a_live_unprivileged_app_over_a_retired_splash() {
        fn domain_windows(world: &makepad_hal::World, id: u32) -> Option<(u32, Vec<makepad_hal::Id>, u64)> {
            domain_session(&world.views(), id).map(|s| (s.id, s.windows.iter().map(|w| w.id).collect(), s.presented_frame()))
        }
        let mut world = makepad_hal::World::new();
        let window = makepad_hal::Id::new(1, 1);
        assert_eq!(domain_windows(&world, 0), None);
        let splash = world.open_session(1, 0, true, 1.0);
        let app = world.open_session(2, 0, false, 1.0);
        let child = world.start_domain(splash, 1, "child".into(), String::new()).domain;
        world.session_mut(child).unwrap().windows.insert(child, window, child, Default::default()).unwrap();
        assert_eq!(domain_windows(&world, child), Some((child, vec![window], 0)));
        assert_eq!(domain_windows(&world, 0), Some((splash, vec![], 0)));
        for sid in [splash, app] {
            world.session_mut(sid).unwrap().windows.insert(sid, window, sid, Default::default()).unwrap();
        }
        assert_eq!(domain_windows(&world, 0), Some((splash, vec![window], 0)));
        world.session_mut(splash).unwrap().windows.remove(splash, window).unwrap();
        world.frame_done(app, window, makepad_hal::target::WINDOW, 7, 0, 0, [0.0; 2]);
        assert_eq!(domain_windows(&world, 0), Some((app, vec![window], 7)));
        world.frame_done(app, window, makepad_hal::target::TEXTURE, 8, 0, 0, [0.0; 2]);
        assert_eq!(domain_windows(&world, 0), Some((app, vec![window], 7)));
        let second = makepad_hal::Id::new(2, 1);
        world.session_mut(app).unwrap().windows.insert(app, second, app, Default::default()).unwrap();
        world.frame_done(app, second, makepad_hal::target::WINDOW | makepad_hal::target::CAPTURE, 9, 0, 0, [0.0; 2]);
        assert_eq!(domain_windows(&world, 0).unwrap().2, 9);
        assert_eq!(world.session(app).unwrap().windows.get(app, window).unwrap().val.presented_frame.load(std::sync::atomic::Ordering::Relaxed), 7);
    }

    #[test]
    fn captures_keep_session_and_window_identity() {
        let w = [makepad_hal::Id::new(1, 3), makepad_hal::Id::new(2, 4)];
        let select_window = |sid, w: &[makepad_hal::Id], wanted| select_window(sid, w.iter().copied(), wanted);
        assert_eq!(select_window(5, &w, None), Ok(w[0]));
        assert_eq!(select_window(5, &w, Some("5:2")), Ok(w[1]));
        assert!(select_window(5, &w, Some("4:2")).is_err());
        assert!(select_window(5, &w, Some("3")).is_err());
        let px = |n| makepad_hal::Pixels { w: 4, h: 2, rgba: vec![255; n] };
        let f = frame_png(2, px(32), 0.5, 11, 3).unwrap();
        assert_eq!((f.frame, f.patch), (11, 3));
        assert_eq!((f.window, f.width, f.height), (2,2,1));
        assert_eq!(&f.png[..8], b"\x89PNG\r\n\x1a\n");
        assert!(frame_png(2, px(31), 0.5, 0, 0).is_err());
        assert!(frame_png(2, px(32), f64::NAN, 0, 0).is_err());
    }

    #[test]
    fn a_package_runs_every_harness_or_says_why_not() {
        use relax_compiler::resolve::{LibTarget, TestTargets};
        let target = |name: &str, harness| (name.to_string(), format!("{name}.rs"), harness);
        let lib = |test| Some(LibTarget { path: "lib.rs".into(), test, doctest: true });
        let none = TestTargets { lib: None, bins: vec![], tests: vec![], examples: vec![], all_bins: vec![], all_examples: vec![] };
        let libs = TestTargets { lib: lib(true), tests: vec![target("a", true), target("b", true)], ..none.clone() };
        assert_eq!(package_harnesses(&libs).unwrap(), [Harness::Lib, Harness::Integration("a".into()), Harness::Integration("b".into())]);
        let app = TestTargets { lib: lib(false), bins: vec![target("app", true)], all_bins: vec![target("app", true)], ..none.clone() };
        assert_eq!(package_harnesses(&app).unwrap(), [Harness::Bin("app".into())]);
        for (targets, why) in [
            (TestTargets { tests: vec![target("a", true), target("plain", false)], ..libs.clone() }, "--test plain is `harness = false`"),
            (TestTargets { tests: vec![target("a", true)], ..app.clone() }, "programs to start (app)"),
            (TestTargets { examples: vec![target("demo", true)], ..libs }, "--example demo"),
            (TestTargets { lib: lib(false), ..none }, "no test target"),
        ] { assert!(package_harnesses(&targets).unwrap_err().contains(why), "{why}"); }
    }

    #[test]
    fn a_compile_waits_for_ram_until_it_is_back_cancelled_or_out_of_patience() {
        let looks = std::cell::Cell::new(0);
        let short = |until| { let looks = &looks; move || { looks.set(looks.get() + 1); if looks.get() > until { Ok(()) } else { Err("busy: low".to_string()) } } };
        assert_eq!(wait_ready(short(1), || false, Duration::from_secs(60)), Ok(()));
        assert_eq!(looks.replace(0), 2);
        assert_eq!(wait_ready(short(9), || true, Duration::from_secs(60)), Err("busy: low".into()));
        assert_eq!(looks.replace(0), 1);
        assert_eq!(wait_ready(short(9), || false, Duration::ZERO), Err("busy: low".into()));
    }

    #[test]
    fn check_reports_every_package_once_even_after_load_errors() {
        let mut leases = ActiveLeases::default();
        leases.start("lease", || {});
        let run = Run::acquire(&leases, "lease", None).unwrap();
        let packages = ["b", "a", "b", "c", "d"].map(String::from);
        let mut checked = Vec::new();
        let mut errors = Vec::new();
        let code = run.check_packages(&packages, |package| {
            checked.push(package.to_string());
            match package {
                "b" => Ok(vec!["first".into(), "second".into()]),
                "a" => Err("load failure".into()),
                "c" => Ok(vec!["last".into()]),
                _ => Ok(Vec::new()),
            }
        }, |e| { errors.push(e.to_string()); Ok(()) });
        assert_eq!(checked, ["b", "a", "c", "d"]);
        assert_eq!(errors, ["first", "second", "load failure", "last"]);
        assert_eq!(code, 1);
        assert_eq!(run.check_packages(&packages, |_| Ok(Vec::new()), |_| unreachable!()), 0);
        checked.clear();
        let full = format!("{}busy: low", makepad_devhub::os::NEVER_STARTED);
        assert_eq!(run.check_packages(&packages, |package| { checked.push(package.to_string()); Err(full.clone()) }, |_| Ok(())), 1);
        assert_eq!(checked, ["b"], "a node without room is asked once");
    }

    #[test]
    fn cancelled_workers_cannot_reenter_an_ended_lease() {
        let mut leases = ActiveLeases::default();
        for domain in [None, Some(17)] {
            leases.start("lease", || {});
            let run = Run::acquire(&leases, "lease", domain).unwrap();
            let worker = run.clone();
            assert!(!worker.cancelled());
            assert_eq!(run.request_stop(), domain);
            assert_eq!(run.request_stop(), None);
            leases.end(&run.lease, || {});
            drop(run);
            assert!(Run::acquire(&leases, "lease", domain).is_err());
            assert!(worker.cancelled());
            assert_eq!(Arc::strong_count(&worker), 1);
        }
    }

    #[test]
    fn lease_result_survives_the_last_worker_and_inspect_request() {
        use relax_compiler::domain::{self, AppSpec, DomainState};
        let mut leases = ActiveLeases::default();
        let mut runs = BTreeMap::new();
        leases.start("other", || {});
        let other = Run::acquire(&leases, "other", None).unwrap();
        runs.insert(RunId { id: 1, start: 1 }, other.clone());
        for id in [21, 22] {
            let spec = AppSpec { package: "fixture".into(), id: Some(id), ..Default::default() };
            assert_eq!(domain::prepare_lease(&spec).unwrap(), id);
            leases.start("live", || unreachable!());
            let worker = Run::acquire(&leases, "live", Some(id)).unwrap();
            let inspect = worker.clone();
            runs.insert(RunId { id, start: 1 }, worker.clone());
            let closing = leases.end_runs(&mut runs, "live", || unreachable!());
            assert_eq!(closing.len(), 1);
            assert_eq!(closing[0].1, Some(id));
            assert!(worker.cancelled());
            assert!(Run::acquire(&leases, "live", Some(id)).is_err());
            drop(closing);
            domain::loading_failed(id, "load failed");
            let (last, first) = if id == 21 { (worker, inspect) } else { (inspect, worker) };
            drop(first);
            assert_eq!(domain::state(id), Some(DomainState::Crashed("load failed".into())));
            drop(last);
            assert_eq!(domain::state(id), None);
            assert_eq!(runs.len(), 1);
            assert!(!other.cancelled());
        }
    }

    #[test]
    fn prewarm_follows_leases_including_adoption() {
        let mut leases = ActiveLeases::default();
        let mut changes = vec![];
        leases.start("a", || changes.push("hold"));
        leases.start("a", || unreachable!());
        leases.start("b", || unreachable!());
        leases.end("a", || unreachable!());
        leases.end("a", || unreachable!());
        leases.end("b", || changes.push("release"));
        leases.end("b", || unreachable!());
        leases.start("c", || changes.push("hold"));
        assert_eq!(changes, ["hold", "release", "hold"]);
    }

    #[test]
    fn an_os_update_admits_no_new_lease_until_it_reopens() {
        use ota_net::LeaseGate;
        let gate = Mutex::new(ActiveLeases::default());
        assert!(gate.lock().unwrap().start("running", || {}));
        assert_eq!((gate.close(), gate.restarting()), (1, true));
        assert!(!gate.lock().unwrap().start("new", || unreachable!()));
        assert!(RESTARTING.starts_with("restarting: "), "the master takes it as the hub away for a moment");
        assert!(gate.lock().unwrap().start("running", || unreachable!()), "an adopted lease is no new one");
        gate.lock().unwrap().end("running", || {});
        assert_eq!(gate.active(), 0);
        gate.reopen();
        assert!(gate.lock().unwrap().start("new", || {}));
        assert_eq!((gate.active(), gate.restarting()), (1, false));
    }
}

/// Metadata is small and shared. Blob bytes stay in MKPGIT01 or a verified
/// cache pack until read. A snapshot pins only the packs it actually uses.
enum GitEntry {
    Commit(ObjectId),
    Tree(Tree),
    Blob(u64),
}

struct Pack {
    objects: BTreeMap<ObjectId, GitEntry>,
    index: Option<Mutex<PackIndex>>,
    #[cfg(not(test))]
    base: Option<Arc<crate::std_shim::set_domain_fs_cap::GitTreeMount>>,
    bytes: u64,
    last_used: AtomicU64,
}

impl Pack {
    fn size(&self, oid: ObjectId) -> io::Result<u64> {
        let Some(GitEntry::Blob(off)) = self.objects.get(&oid) else { return Err(io::ErrorKind::NotFound.into()) };
        #[cfg(not(test))]
        if let Some(mount) = &self.base {
            return mount.blob_size(*off as usize).map_err(io::Error::from_raw_os_error);
        }
        let index = self.index.as_ref().ok_or(io::ErrorKind::InvalidData)?.lock().unwrap();
        index.object_size(*off).map_err(io::Error::other)
    }

    fn blob(&self, oid: ObjectId) -> io::Result<Arc<[u8]>> {
        let Some(GitEntry::Blob(off)) = self.objects.get(&oid) else { return Err(io::ErrorKind::NotFound.into()) };
        #[cfg(not(test))]
        if let Some(mount) = &self.base {
            return mount.read_blob(*off as usize).map_err(io::Error::from_raw_os_error);
        }
        let index = self.index.as_ref().ok_or(io::ErrorKind::InvalidData)?.lock().unwrap();
        let blob = index.read_object(*off).map_err(io::Error::other)?;
        if blob.kind != ObjectKind::Blob || makepad_git::oid::hash_object("blob", &blob.data) != oid {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(blob.data.into())
    }

    /// The boot pack can be sparse. Only claim a tree if its immediate
    /// entries reproduce its OID. Traversal also checks every descendant.
    #[cfg(not(test))]
    fn mounted(mount: Arc<crate::std_shim::set_domain_fs_cap::GitTreeMount>) -> Self {
        let mut objects = BTreeMap::new();
        let mut dirs = BTreeMap::<&str, Vec<makepad_git::TreeEntry>>::new();
        for (i, entry) in mount.entries.iter().enumerate() {
            let (dir, name) = entry.path.rsplit_once('/').unwrap_or(("", &entry.path));
            let oid = ObjectId::from_bytes(entry.oid);
            if entry.mode != 0o040000 { objects.insert(oid, GitEntry::Blob(i as u64)); }
            dirs.entry(dir).or_default().push(makepad_git::TreeEntry { mode: entry.mode, name: name.into(), oid });
        }
        for (dir, entries) in dirs {
            let oid = if dir.is_empty() { mount.root_tree } else {
                let Some(i) = mount.find_entry(dir) else { continue };
                mount.entries[i].oid
            };
            let tree = Tree { entries };
            let id = ObjectId::from_bytes(oid);
            if makepad_git::oid::hash_object("tree", &makepad_git::tree::serialize_tree(&tree)) == id {
                objects.insert(id, GitEntry::Tree(tree));
            }
        }
        objects.insert(ObjectId::from_bytes(mount.head_commit), GitEntry::Commit(ObjectId::from_bytes(mount.root_tree)));
        Self { objects, base: Some(mount), index: None, bytes: 0, last_used: AtomicU64::new(0) }
    }
}

struct GitCache {
    site: CacheSite,
    dir: PathBuf,
    limit: u64,
    clock: u64,
    packs: BTreeMap<String, Arc<Pack>>,
    by_oid: BTreeMap<ObjectId, std::sync::Weak<Pack>>,
}

impl GitCache {
    fn new(site: CacheSite, dir: PathBuf, limit: u64) -> Self {
        let mut cache = Self { site, dir, limit, clock: 0, packs: BTreeMap::new(), by_oid: BTreeMap::new() };
        #[cfg(not(test))]
        for name in ["makepad", "commercial", "apps"] {
            if let Some(mount) = crate::std_shim::set_domain_fs_cap::base_git(name) {
                cache.add(name.into(), Pack::mounted(mount));
            }
        }
        // Recreate indexes from verified content after a restart. Incomplete
        // writes and stale indexes never become affirmative git-have answers.
        if let Ok(files) = fs::read_dir(&cache.dir) {
            for file in files.flatten() {
                let path = file.path();
                if path.extension().is_none_or(|x| x != "pack") { continue; }
                let loaded = fs::read(&path).map_err(|e| e.to_string()).and_then(|bytes| {
                    if path.file_stem().and_then(|s| s.to_str()) != Some(&ship::blob_hash(&bytes)) {
                        return Err("wrong pack digest".into());
                    }
                    cache.ingest(&bytes, false).map(|_| ())
                });
                if let Err(e) = loaded {
                    eprintln!("[devhub] dropping unreadable cached Git pack: {e}");
                    let _ = fs::remove_file(&path);
                    let _ = fs::remove_file(path.with_extension("idx"));
                }
            }
        }
        cache.trim();
        cache
    }

    fn add(&mut self, name: String, pack: Pack) -> Arc<Pack> {
        let pack = Arc::new(pack);
        for id in pack.objects.keys() {
            if self.by_oid.get(id).and_then(|p| p.upgrade()).is_none() {
                self.by_oid.insert(*id, Arc::downgrade(&pack));
            }
        }
        self.packs.insert(name, pack.clone());
        pack
    }

    fn base_object(&self, id: &ObjectId) -> Option<Object> {
        let p = self.by_oid.get(id)?.upgrade()?;
        match p.objects.get(id)? {
            GitEntry::Blob(_) => Some(Object { kind: ObjectKind::Blob, data: p.blob(*id).ok()?.to_vec() }),
            GitEntry::Tree(t) => Some(Object { kind: ObjectKind::Tree, data: makepad_git::tree::serialize_tree(t) }),
            GitEntry::Commit(_) => {
                let index = p.index.as_ref()?.lock().unwrap();
                index.read_object(index.find_offset(id)?).ok()
            }
        }
    }

    fn ingest(&mut self, bytes: &[u8], write: bool) -> Result<Arc<Pack>, String> {
        let mut verified = makepad_git::verify_and_index_thin_pack(bytes, |id| self.base_object(id).map(|o| (o.kind, o.data)))
            .map_err(|e| e.to_string())?;
        if verified.is_thin {
            // Make external deltas self-contained so their bases can be evicted independently.
            let resolved = makepad_git::http_sync::unpack_pack(bytes, &mut |id| self.base_object(id)).map_err(|e| e.to_string())?;
            let inputs: Vec<_> = resolved.into_iter().map(|(_, o)| makepad_git::PackInputObject {
                kind: o.kind, data: o.data, path_hint: None,
            }).collect();
            let built = makepad_git::build_pack_and_index(&inputs, Default::default()).map_err(|e| e.to_string())?;
            verified = makepad_git::verify_and_index_thin_pack(&built.pack, |_| None).map_err(|e| e.to_string())?;
        }
        let key = ship::blob_hash(&verified.pack);
        self.clock += 1;
        if let Some(pack) = self.packs.get(&key) {
            pack.last_used.store(self.clock, Ordering::Relaxed);
            return Ok(pack.clone());
        }
        fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let path = self.dir.join(format!("{key}.pack"));
        let idx = path.with_extension("idx");
        #[cfg(not(test))]
        let durable = self.site == CacheSite::Store;
        let save = |path: &Path, data: &[u8]| -> Result<(), String> {
            let tmp = path.with_extension("tmp");
            fs::write(&tmp, data).and_then(|_| fs::rename(&tmp, path)).map_err(|e| {
                let _ = fs::remove_file(tmp);
                e.to_string()
            })?;
            // The store is durable after rename. Release the writable RAM
            // copy before opening the pack for positional reads. In RAM
            // that copy is the pack.
            #[cfg(not(test))]
            if durable {
                if let Some(path) = path.to_str() { crate::std_shim::invalidate_ram_path(path); }
            }
            Ok(())
        };
        if write { save(&path, &verified.pack)?; }
        if write || fs::read(&idx).ok().as_ref() != Some(&verified.idx) { save(&idx, &verified.idx)?; }
        let index = makepad_git::pack::read_pack_index(&idx).map_err(|e| e.to_string())?;
        let mut objects = BTreeMap::new();
        for (oid, kind) in verified.objects {
            let off = index.find_offset(&oid).ok_or("missing pack index entry")?;
            let read = || index.read_object(off).map_err(|e| e.to_string());
            let entry = match kind {
                ObjectKind::Tree => GitEntry::Tree(makepad_git::tree::parse_tree(&read()?.data).map_err(|e| e.to_string())?),
                ObjectKind::Commit => GitEntry::Commit(makepad_git::commit::parse_commit(&read()?.data).map_err(|e| e.to_string())?.tree),
                ObjectKind::Blob => GitEntry::Blob(off),
                ObjectKind::Tag => continue,
            };
            objects.insert(oid, entry);
        }
        Ok(self.add(key, Pack {
            objects, index: Some(Mutex::new(index)), #[cfg(not(test))] base: None,
            bytes: (verified.pack.len() + verified.idx.len()) as u64, last_used: AtomicU64::new(self.clock),
        }))
    }

    fn trim(&mut self) {
        let mut bytes: u64 = self.packs.values().map(|p| p.bytes).sum();
        loop {
            #[cfg(not(test))]
            let store_low = || crate::std_shim::store_free_bytes().is_some_and(|(free, _)| free < STORE_LOW_BYTES);
            #[cfg(test)]
            let store_low = || false;
            // (a cache in RAM leaves the store alone and keeps to its bound)
            let low = self.site == CacheSite::Store && store_low();
            if bytes <= self.limit && !low { break; }
            let Some(name) = self.packs.iter().filter(|(_, p)| p.bytes > 0 && Arc::strong_count(p) == 1)
                .min_by_key(|(_, p)| p.last_used.load(Ordering::Relaxed)).map(|(name, _)| name.clone()) else { break };
            let pack = self.packs.remove(&name).unwrap();
            bytes -= pack.bytes;
            for id in pack.objects.keys() {
                if self.by_oid.get(id).is_some_and(|weak| weak.as_ptr() == Arc::as_ptr(&pack)) {
                    self.by_oid.remove(id);
                }
            }
            drop(pack);
            for ext in ["pack", "idx"] {
                if let Err(e) = fs::remove_file(self.dir.join(format!("{name}.{ext}"))) {
                    eprintln!("[devhub] git cache eviction: {e}");
                }
            }
        }
    }

    /// An OID is a hit only when its whole closure (excluding history and
    /// gitlinks) is pinned. Eviction can never invalidate a git-have reply.
    fn retain_tree(&mut self, oid: ObjectId, held: &mut BTreeMap<ObjectId, Arc<Pack>>) -> bool {
        let mut todo = vec![oid];
        let mut seen = BTreeMap::new();
        self.clock += 1;
        while let Some(id) = todo.pop() {
            if held.contains_key(&id) || seen.contains_key(&id) { continue; }
            let Some(pack) = self.by_oid.get(&id).and_then(|p| p.upgrade()) else { return false };
            pack.last_used.store(self.clock, Ordering::Relaxed);
            match &pack.objects[&id] {
                GitEntry::Blob(_) => {}
                GitEntry::Commit(tree) => todo.push(*tree),
                GitEntry::Tree(tree) => todo.extend(tree.entries.iter().filter(|e| !e.is_gitlink()).map(|e| e.oid)),
            }
            seen.insert(id, pack);
        }
        held.extend(seen);
        true
    }
}

/// A file of a pinned Git tree, in the pack that holds it.
struct GitBlob {
    oid: ObjectId,
    pack: Arc<Pack>,
    executable: bool,
}

impl SourceBlob for GitBlob {
    fn len(&self) -> io::Result<u64> { self.pack.size(self.oid) }
    fn bytes(&self) -> io::Result<Arc<[u8]>> { self.pack.blob(self.oid) }
    fn executable(&self) -> bool { self.executable }
}

/// Each repository's files with the prefix its paths take in the lease's source.
type Mounts = Vec<(String, Arc<RepoTree<GitBlob>>)>;

fn materialize_tree(pin: &Pin, held: &BTreeMap<ObjectId, Arc<Pack>>) -> Result<Mounts, String> {
    let get = |id: &ObjectId| held.get(id).and_then(|p| p.objects.get(id)).ok_or_else(|| format!("unavailable source object {id}"));
    let mut mounts = Mounts::new();
    for (_, sha, prefix) in pin.repos() {
        let tip = ObjectId::from_hex(sha).map_err(|e| e.to_string())?;
        let GitEntry::Commit(tree) = get(&tip)? else { return Err("pin does not name a commit".into()) };
        let mut files = RepoTree::new();
        let mut todo = vec![(String::new(), *tree)];
        while let Some((dir, tree)) = todo.pop() {
            let GitEntry::Tree(tree) = get(&tree)? else { return Err("invalid Git directory".into()) };
            for e in &tree.entries {
                if e.is_gitlink() { continue; }
                makepad_git::tree::validate_entry_name(&e.name).map_err(|e| e.to_string())?;
                let path = format!("{dir}{}", e.name);
                if e.is_tree() { todo.push((format!("{path}/"), e.oid)); }
                else if (e.is_blob() || e.is_symlink()) && matches!(get(&e.oid)?, GitEntry::Blob(_)) {
                    files.insert(path, GitBlob { oid: e.oid, pack: held[&e.oid].clone(), executable: e.mode == 0o100755 });
                } else { return Err(format!("invalid Git file {prefix}{path}")); }
            }
        }
        mounts.push((prefix, Arc::new(files)));
    }
    Ok(mounts)
}

#[derive(Clone)]
struct Edit {
    bytes: Arc<[u8]>,
    hash: String,
    exec: bool,
}

impl SourceBlob for Edit {
    fn len(&self) -> io::Result<u64> { Ok(self.bytes.len() as u64) }
    fn bytes(&self) -> io::Result<Arc<[u8]>> { Ok(self.bytes.clone()) }
    fn executable(&self) -> bool { self.exec }
}

/// One published snapshot of a lease's source: what its domain runs read by path and its VM
/// runs read as `/src` (`SrcPackFs`), the same object for both.
struct LeaseVfs {
    id: String,
    generation: u64,
    tree: SourceOverlay<GitBlob, Edit>,
}

impl LeaseVfs {
    fn is_dir(&self, dir: &str) -> bool { matches!(self.tree.entry(dir), Ok(SourceEntry::Dir)) }

    fn delta(&self, old: &Self) -> Vec<String> {
        fn key(edit: &Option<Edit>) -> Option<(&str, bool)> { edit.as_ref().map(|e| (e.hash.as_str(), e.exec)) }
        let (new, old) = (self.tree.edits(), old.tree.edits());
        new.keys().chain(old.keys()).filter(|p| new.get(*p).map(key) != old.get(*p).map(key))
            .cloned().collect::<BTreeSet<_>>().into_iter().collect()
    }
}

impl SourceTree for LeaseVfs {
    fn entry(&self, path: &str) -> io::Result<SourceEntry> { self.tree.entry(path) }
    fn read(&self, path: &str) -> io::Result<Arc<[u8]>> { self.tree.read(path) }
    fn children(&self, dir: &str) -> io::Result<Vec<(String, bool)>> { self.tree.children(dir) }
}

type Published = Arc<RwLock<Arc<LeaseVfs>>>;
const SOURCE_ID_ENV: &str = "DEVHUB_SOURCE_ID";

#[derive(Clone)]
struct RunSource {
    view: Published,
    cwd: String,
    env: Arc<BTreeMap<String, String>>,
}

impl RunSource {
    fn current(&self) -> Arc<LeaseVfs> { self.view.read().unwrap().clone() }

    fn frozen(&self) -> Arc<Self> {
        Arc::new(Self { view: Arc::new(RwLock::new(self.current())), ..self.clone() })
    }

    // The reserved id follows this view, including when a live test takes a new snapshot.
    fn environment(&self) -> impl Iterator<Item = (String, String)> + '_ {
        self.env.iter().map(|(k, v)| (k.clone(), v.clone()))
            .chain(std::iter::once((SOURCE_ID_ENV.into(), self.identity())))
    }
}

impl ScopedVfs for RunSource {
    fn root(&self) -> &str { "/src" }
    fn cwd(&self) -> &str { &self.cwd }
    fn env(&self, name: &str) -> Option<String> {
        if name == SOURCE_ID_ENV { Some(self.identity()) } else { self.env.get(name).cloned() }
    }
    fn vars(&self) -> Vec<(String, String)> { self.environment().collect() }
    fn identity(&self) -> String { self.current().id.clone() }
    fn read(&self, rel: &str) -> io::Result<Arc<[u8]>> {
        self.current().tree.read(rel)
    }
    fn list(&self, rel: &str) -> io::Result<Vec<(String, bool)>> {
        self.current().tree.children(rel)
    }
    fn metadata(&self, rel: &str) -> io::Result<vfs::Metadata> {
        let v = self.current();
        let (is_dir, len) = match v.tree.entry(rel)? {
            SourceEntry::Dir => (true, 0),
            SourceEntry::File { len, .. } => (false, len),
        };
        let modified = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(u64::from_str_radix(&v.id, 16).unwrap_or(v.generation));
        Ok(vfs::Metadata { len, modified, is_file: !is_dir, is_dir, is_symlink: false })
    }
    fn snapshot(&self) -> Option<Arc<dyn ScopedVfs>> {
        Some(self.frozen())
    }
}

#[derive(Default)]
struct Staging {
    held: BTreeMap<ObjectId, Arc<Pack>>,
    incoming: Vec<Arc<Pack>>,
    edits: BTreeMap<String, (u64, bool, Vec<u8>)>,
    published: Option<(Pin, Published)>,
}

struct LeaseSources {
    cache: Mutex<GitCache>,
    leases: Mutex<BTreeMap<String, Arc<Mutex<Staging>>>>,
    notify: Box<dyn Fn(&str, &[String]) + Send + Sync>,
}

impl LeaseSources {
    fn stage(&self, id: &str) -> Result<Arc<Mutex<Staging>>, String> {
        self.leases.lock().unwrap().get(id).cloned().ok_or_else(|| format!("unknown source lease {id}"))
    }

    fn source(&self, spec: &RunSpec) -> Result<RunSource, String> {
        let stage = self.stage(&spec.lease)?;
        let stage = stage.lock().unwrap();
        let (_, view) = stage.published.as_ref().ok_or("missing ship-done")?;
        if view.read().unwrap().id != spec.source_id() { return Err("stale lease source".into()); }
        let rel = spec.repo_rel();
        if rel.starts_with('/') { return Err("invalid working directory".into()); }
        let rel = rel.split('/').filter(|part| !matches!(*part, "" | ".")).collect::<Vec<_>>().join("/");
        let cwd = if rel.is_empty() { "/src".into() } else {
            if !makepad_devhub::sync::files::valid_path(&rel) { return Err("invalid working directory".into()); }
            // Only the guest sees directories a previous run created in its private upper.
            if spec.lane != RunLane::Vm && !view.read().unwrap().is_dir(&rel) {
                return Err(format!("missing working directory {rel}"));
            }
            format!("/src/{rel}")
        };
        let mut env: BTreeMap<_, _> = spec.env.iter().filter(|(k, _)| k != SOURCE_ID_ENV).cloned().collect();
        env.insert("RELAX_WORKSPACE".into(), "/src".into());
        env.insert("PWD".into(), cwd.clone());
        env.insert("MAKEPAD_DEVHUB_LEASE".into(), spec.lease.clone());
        Ok(RunSource { view: view.clone(), cwd, env: Arc::new(env) })
    }
}

impl LeaseSourceSink for LeaseSources {
    fn lease_start(&self, id: &str) -> Result<(), String> {
        self.leases.lock().unwrap().entry(id.into()).or_default();
        Ok(())
    }

    fn lease_end(&self, id: &str) {
        self.leases.lock().unwrap().remove(id);
        self.cache.lock().unwrap().trim();
    }

    fn git_have(&self, id: &str, _: &str, ids: &[[u8; 20]]) -> Result<Vec<[u8; 20]>, String> {
        let stage = self.stage(id)?;
        let mut stage = stage.lock().unwrap();
        let mut cache = self.cache.lock().unwrap();
        Ok(ids.iter().copied().filter(|oid| !cache.retain_tree(ObjectId::from_bytes(*oid), &mut stage.held)).collect())
    }

    fn git_put_pack(&self, id: &str, _: &str, bytes: &[u8]) -> Result<(), String> {
        let stage = self.stage(id)?;
        let mut stage = stage.lock().unwrap();
        let mut cache = self.cache.lock().unwrap();
        stage.incoming.push(cache.ingest(bytes, true)?);
        cache.trim();
        Ok(())
    }

    fn ship_blob(&self, id: &str, path: &str, off: u64, data: &[u8], total: u64, exec: bool) -> Result<(), String> {
        if !makepad_devhub::sync::files::valid_path(path) || off > total || data.len() as u64 > total - off {
            return Err("invalid source chunk".into());
        }
        let stage = self.stage(id)?;
        let mut stage = stage.lock().unwrap();
        if off == 0 { stage.edits.insert(path.into(), (total, exec, Vec::new())); }
        let (size, mode, bytes) = stage.edits.get_mut(path).ok_or("missing source chunk")?;
        if (*size, *mode, bytes.len() as u64) != (total, exec, off) { return Err("discontinuous source chunk".into()); }
        bytes.try_reserve(data.len()).map_err(|e| e.to_string())?;
        bytes.extend_from_slice(data);
        Ok(())
    }

    fn ship_commit(&self, id: &str, pin: &Pin, shipped: &[String], deleted: &[String], live: bool) -> Result<String, String> {
        let stage = self.stage(id)?;
        let mut stage = stage.lock().unwrap();
        let old = match &stage.published {
            Some((base, view)) if base == pin => Some(view.read().unwrap().clone()),
            Some(_) => return Err("lease pin changed".into()),
            None => None,
        };
        let mounts = if let Some(old) = &old { old.tree.mounts().to_vec() } else {
            let mut cache = self.cache.lock().unwrap();
            for (_, sha, _) in pin.repos() {
                let oid = ObjectId::from_hex(sha).map_err(|e| e.to_string())?;
                if !cache.retain_tree(oid, &mut stage.held) { return Err(format!("incomplete Git tree {sha}")); }
            }
            drop(cache);
            materialize_tree(pin, &stage.held)?
        };
        let mut edits = BTreeMap::new();
        let mut hashes = Vec::new();
        for path in shipped {
            let edit = match stage.edits.get(path) {
                Some((len, exec, data)) if *len == data.len() as u64 =>
                    Edit { bytes: data.as_slice().into(), hash: ship::blob_hash(data), exec: *exec },
                Some(_) => return Err(format!("incomplete edit {path}")),
                None => old.as_ref().and_then(|v| v.tree.edits().get(path)).and_then(Clone::clone)
                    .ok_or_else(|| format!("missing edit {path}"))?,
            };
            hashes.push((path.clone(), ship::source_hash(edit.hash.clone(), edit.exec)));
            edits.insert(path.clone(), Some(edit));
        }
        for path in deleted {
            if edits.insert(path.clone(), None).is_some() { return Err(format!("conflicting edit {path}")); }
        }
        let source = ship::source_id(&pin.key(), &hashes, deleted);
        let view = Arc::new(LeaseVfs {
            tree: SourceOverlay::new(mounts, edits)?, id: source.clone(), generation: old.as_ref().map_or(0, |v| v.generation + 1),
        });
        let delta = old.as_ref().filter(|_| live).map(|v| view.delta(v)).unwrap_or_default();
        if let Some((_, current)) = &stage.published {
            *current.write().unwrap() = view;
        } else {
            stage.published = Some((pin.clone(), Arc::new(RwLock::new(view))));
        }
        stage.edits.clear();
        stage.held.clear();
        stage.incoming.clear();
        drop(stage);
        if !delta.is_empty() { (self.notify)(id, &delta); }
        Ok(source)
    }
}
