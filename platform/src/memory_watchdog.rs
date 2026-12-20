//! Process memory watchdog — catches runaway leaks before they take the
//! machine into swap death (map apps have a history: 157 GB observed
//! 2026-07-30 on the tile/mesh path).
//!
//! `start_memory_watchdog(None)` samples the process physical footprint
//! every 2s on a background thread. Crossing the soft limit logs an
//! escalating warning with the growth rate; crossing the hard limit logs
//! a fatal report and aborts the process — a deliberate crash beats an
//! unusable machine and leaves a clean signal in the log.
//!
//! Limits default to 24 GB soft / 48 GB hard, overridable with
//! `MAKEPAD_MEM_LIMIT_GB` (hard; soft = half) or explicit arguments.

#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(not(target_arch = "wasm32"))]
static WATCHDOG_STARTED: AtomicBool = AtomicBool::new(false);
#[cfg(not(target_arch = "wasm32"))]
static ORPHAN_WATCHDOG_STARTED: AtomicBool = AtomicBool::new(false);

/// How often the orphan guard looks at its parent. A hosted child must not
/// outlive its host by more than about a second.
#[cfg(not(target_arch = "wasm32"))]
const ORPHAN_POLL_MS: u64 = 250;

/// Unix seconds of the last message received from the studio host in
/// `--stdin-loop` mode (0 = never / not in that mode).
#[cfg(not(target_arch = "wasm32"))]
static STDIN_LAST_HOST_MSG_UNIX: AtomicU64 = AtomicU64::new(0);
/// A stdin-loop app that hears nothing from studio for this long is an
/// abandoned build (ClearBuild leaves the websocket half-open — the
/// historic zombie-instance leak) and exits itself.
#[cfg(not(target_arch = "wasm32"))]
const STDIN_HOST_SILENCE_LIMIT_S: u64 = 300;

#[cfg(not(target_arch = "wasm32"))]
fn now_unix() -> u64 {
    crate::Cx::time_now().max(0.0) as u64
}

/// Called by the stdin event loop on every received host message.
#[cfg(not(target_arch = "wasm32"))]
pub fn note_stdin_host_message() {
    STDIN_LAST_HOST_MSG_UNIX.store(now_unix(), Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug)]
pub struct MemoryLimits {
    pub soft_bytes: u64,
    pub hard_bytes: u64,
}

impl Default for MemoryLimits {
    fn default() -> Self {
        let hard_gb = std::env::var("MAKEPAD_MEM_LIMIT_GB")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .unwrap_or(48.0)
            .max(1.0);
        Self {
            soft_bytes: (hard_gb * 0.5 * 1e9) as u64,
            hard_bytes: (hard_gb * 1e9) as u64,
        }
    }
}

/// Start the watchdog thread (idempotent). `limits: None` = defaults/env.
// Browser workers have no process footprint to guard.
#[cfg(not(target_arch = "wasm32"))]
pub fn start_memory_watchdog(limits: Option<MemoryLimits>) {
    if WATCHDOG_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let limits = limits.unwrap_or_default();
    if process_footprint_bytes().is_none() {
        crate::log!("memory watchdog: footprint sampling unsupported on this platform");
        return;
    }
    std::thread::Builder::new()
        .name("memory-watchdog".into())
        .spawn(move || watchdog_main(limits))
        .ok();
}

#[cfg(target_arch = "wasm32")]
pub fn start_memory_watchdog(_limits: Option<MemoryLimits>) {}

#[cfg(not(target_arch = "wasm32"))]
fn gb(bytes: u64) -> f64 {
    bytes as f64 / 1e9
}

/// A `--stdin-loop` app renders into studio through its cargo parent; when
/// that parent dies without taking us along (studio's process-group kill
/// has a flaky fallback), we are a zombie holding gigabytes and rendering
/// into a void — the historic "157 GB map process". Detect the orphaning
/// (reparented to init/launchd) and exit.
#[cfg(not(target_arch = "wasm32"))]
fn orphaned_stdin_app() -> bool {
    #[cfg(unix)]
    {
        if !crate::app_main::launched_by_host() {
            return false;
        }
        extern "C" {
            fn getppid() -> i32;
        }
        // The host this child started under: any other parent means it is gone. Init is not
        // the only reaper -- under a user session manager an orphan is adopted by a
        // subreaper (`systemd --user`) and its parent is never 1.
        static HOST: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
        let now = unsafe { getppid() };
        host_gone(now, *HOST.get_or_init(|| now))
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Whether a child that started under `started_under` and now has parent `parent` lost its host.
#[cfg(unix)]
fn host_gone(parent: i32, started_under: i32) -> bool {
    parent == 1 || parent != started_under
}

#[cfg(all(test, unix))]
mod host_tests {
    use super::host_gone;

    #[test]
    fn a_child_is_orphaned_when_its_parent_changes() {
        assert!(!host_gone(4242, 4242));
        assert!(host_gone(1, 4242), "adopted by init");
        assert!(host_gone(977, 4242), "adopted by a subreaper (systemd --user)");
    }
}

/// Start the orphan guard every `--stdin-loop` child needs (idempotent,
/// and a no-op outside that mode).
///
/// The host owns the child's whole reason to run: it draws into the host's
/// swapchain and its only input is the host's message stream. When the host
/// dies the child must follow, and its own event loop cannot be trusted to
/// notice — a busy handler (an terminal tile parsing a `yes` flood) can sit
/// between two socket reads for minutes, which is exactly how orphans that
/// burn a core were surviving their wm. This is a separate, tiny thread so
/// the check keeps running no matter what the event loop is doing, and it is
/// independent of the (opt-in) memory watchdog, which almost no app starts.
// Browser workers are never stdin-loop child processes.
#[cfg(not(target_arch = "wasm32"))]
pub fn start_stdin_orphan_watchdog() {
    if !crate::app_main::launched_by_host() {
        return;
    }
    if ORPHAN_WATCHDOG_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    // Records the host's pid now, while it is still the parent.
    orphaned_stdin_app();
    std::thread::Builder::new()
        .name("stdin-orphan-watchdog".into())
        .spawn(|| loop {
            std::thread::sleep(std::time::Duration::from_millis(ORPHAN_POLL_MS));
            if orphaned_stdin_app() {
                crate::error!(
                    "stdin-loop host is gone (reparented to init) — exiting orphaned app instance"
                );
                std::thread::sleep(std::time::Duration::from_millis(100));
                makepad_core_util::process_end::end(0);
            }
        })
        .ok();
}

#[cfg(target_arch = "wasm32")]
pub fn start_stdin_orphan_watchdog() {}

// Process sampling and termination are native-only watchdog operations.
#[cfg(not(target_arch = "wasm32"))]
fn watchdog_main(limits: MemoryLimits) {
    let mut last_warn = crate::Cx::monotonic_now() - 3600.0;
    let mut prev_sample: Option<(f64, u64)> = None;
    let mut peak: u64 = 0;
    loop {
        std::thread::sleep(std::time::Duration::from_secs(2));
        if orphaned_stdin_app() {
            crate::error!(
                "memory watchdog: stdin-loop host is gone (orphaned) — exiting to avoid a zombie app instance"
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
            makepad_core_util::process_end::end(0);
        }
        // Host-silence guard: parent may outlive us (studio spawns apps
        // directly), so also exit when the studio websocket goes quiet.
        let last_msg = STDIN_LAST_HOST_MSG_UNIX.load(Ordering::Relaxed);
        if last_msg != 0 && now_unix().saturating_sub(last_msg) > STDIN_HOST_SILENCE_LIMIT_S {
            crate::error!(
                "memory watchdog: no studio host traffic for {}s — exiting abandoned stdin-loop instance",
                STDIN_HOST_SILENCE_LIMIT_S
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
            makepad_core_util::process_end::end(0);
        }
        let Some(footprint) = process_footprint_bytes() else {
            return;
        };
        peak = peak.max(footprint);
        let rate_gb_min = prev_sample
            .map(|(t, b)| {
                let dt = (crate::Cx::monotonic_now() - t).max(0.001);
                (footprint as f64 - b as f64) / 1e9 / (dt / 60.0)
            })
            .unwrap_or(0.0);
        prev_sample = Some((crate::Cx::monotonic_now(), footprint));

        if footprint >= limits.hard_bytes {
            crate::error!(
                "memory watchdog: HARD LIMIT — footprint {:.1} GB >= {:.1} GB (peak {:.1} GB, growing {:+.2} GB/min). Aborting to protect the machine.",
                gb(footprint), gb(limits.hard_bytes), gb(peak), rate_gb_min
            );
            // Give the log a moment to flush, then die loudly.
            std::thread::sleep(std::time::Duration::from_millis(300));
            std::process::abort();
        }
        if footprint >= limits.soft_bytes && crate::Cx::monotonic_now() - last_warn >= 30.0 {
            last_warn = crate::Cx::monotonic_now();
            crate::log!(
                "memory watchdog: footprint {:.1} GB over soft limit {:.1} GB (hard {:.1} GB, growing {:+.2} GB/min)",
                gb(footprint), gb(limits.soft_bytes), gb(limits.hard_bytes), rate_gb_min
            );
        }
    }
}

/// Physical footprint of this process in bytes (what Activity Monitor's
/// "Memory" column shows on macOS — includes compressed pages that RSS
/// hides).
pub fn process_footprint_bytes() -> Option<u64> {
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
    {
        // task_info(TASK_VM_INFO).phys_footprint — plain mach syscall, no
        // external deps.
        #[repr(C)]
        #[derive(Default)]
        struct TaskVmInfo {
            virtual_size: u64,
            region_count: i32,
            page_size: i32,
            resident_size: u64,
            resident_size_peak: u64,
            device: u64,
            device_peak: u64,
            internal: u64,
            internal_peak: u64,
            external: u64,
            external_peak: u64,
            reusable: u64,
            reusable_peak: u64,
            purgeable_volatile_pmap: u64,
            purgeable_volatile_resident: u64,
            purgeable_volatile_virtual: u64,
            compressed: u64,
            compressed_peak: u64,
            compressed_lifetime: u64,
            phys_footprint: u64,
            // struct continues in newer revisions; count below stops here
        }
        const TASK_VM_INFO: u32 = 22;
        // natural_t count up to and including phys_footprint
        let count =
            (std::mem::size_of::<TaskVmInfo>() / std::mem::size_of::<u32>()) as u32;
        extern "C" {
            fn mach_task_self() -> u32;
            fn task_info(
                task: u32,
                flavor: u32,
                task_info_out: *mut TaskVmInfo,
                task_info_out_count: *mut u32,
            ) -> i32;
        }
        let mut info = TaskVmInfo::default();
        let mut out_count = count;
        let kr = unsafe { task_info(mach_task_self(), TASK_VM_INFO, &mut info, &mut out_count) };
        if kr == 0 && info.phys_footprint > 0 {
            return Some(info.phys_footprint);
        }
        if kr == 0 {
            return Some(info.resident_size);
        }
        None
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                let kb: u64 = rest.trim().trim_end_matches("kB").trim().parse().ok()?;
                return Some(kb * 1024);
            }
        }
        None
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "linux",
        target_os = "android"
    )))]
    {
        None
    }
}

/// Bytes currently handed out by malloc, excluding free pages retained for reuse.
/// A leak grows this value; retained free memory grows only the footprint.
pub fn heap_in_use_bytes() -> Option<u64> {
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
    {
        #[repr(C)]
        #[derive(Default)]
        struct MallocStatistics {
            _blocks_in_use: u32,
            size_in_use: usize,
            _max_size_in_use: usize,
            _size_allocated: usize,
        }
        extern "C" {
            fn malloc_zone_statistics(zone: *mut std::ffi::c_void, stats: *mut MallocStatistics);
        }
        let mut stats = MallocStatistics::default();
        // A null zone sums every zone.
        unsafe { malloc_zone_statistics(std::ptr::null_mut(), &mut stats) };
        Some(stats.size_in_use as u64)
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        #[repr(C)]
        struct Mallinfo2 {
            _arena: usize,
            _ordblks: usize,
            _smblks: usize,
            _hblks: usize,
            hblkhd: usize,
            _usmblks: usize,
            _fsmblks: usize,
            uordblks: usize,
            _fordblks: usize,
            _keepcost: usize,
        }
        extern "C" {
            fn mallinfo2() -> Mallinfo2;
        }
        let m = unsafe { mallinfo2() };
        Some((m.uordblks + m.hblkhd) as u64)
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        all(target_os = "linux", target_env = "gnu")
    )))]
    {
        None
    }
}

/// Gives the allocator's free pages back to the system after a burst of frees: glibc trims
/// its arenas, Apple's malloc relieves every zone. Elsewhere (musl, Android, Windows, wasm)
/// it does nothing. Never call on the UI thread: this walks allocator arenas or zones.
pub fn release_unused_heap_pages() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: glibc declares `int malloc_trim(size_t pad)`; it reads no caller memory, takes
        // the arena locks itself and may run on any thread at any time. A pad of 0 keeps no slack.
        unsafe { malloc_trim(0) };
    }
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
    {
        extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        // SAFETY: libmalloc declares `size_t malloc_zone_pressure_relief(malloc_zone_t *zone,
        // size_t goal)`; a null zone means every registered zone, which libmalloc owns and locks
        // itself, and a goal of 0 means as much as it can. No caller memory is touched.
        unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
    }
}

/// [`release_unused_heap_pages`], under the name existing callers use.
pub fn release_free_memory() {
    release_unused_heap_pages();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_release_unused_heap_pages_is_safe_and_idempotent() {
        let buffers: Vec<Vec<u8>> = (0..32u8).map(|i| vec![i; 256 << 10]).collect();
        assert!(buffers.iter().enumerate().all(|(i, b)| b.len() == 256 << 10 && b[b.len() - 1] == i as u8));
        drop(buffers);
        release_unused_heap_pages();
        release_unused_heap_pages();
        release_free_memory();
        // The allocator still hands out working memory after giving pages back.
        let again = vec![7u8; 1 << 20];
        assert!(again.iter().all(|&b| b == 7));
    }
}
