//! `--mock-nv`: the Mock-Blackwell GPU (`makepad_os_nv::mock_hw`) on a PCIe bus the guest finds
//! through ACPI `MCFG`.
//!
//! ```text
//! 0xB000_0000 .. 0xB020_0000  ECAM, buses 0..=1 (the GPU is 00:01.0)      MMIO exits
//! 0xC000_0000 .. 0xC100_0000  BAR0: registers, MSI-X table at +0xF0_0000  MMIO exits
//! 0xC100_0000 .. 0xC110_0000  BAR3 (reads zero)                           MMIO exits
//! 0x1_0000_0000 .. 0x1_2000_0000  BAR1: 512 MiB of demand-paged VRAM above 4 GiB
//! ```
//! The device reads and writes guest RAM directly and raises its interrupts with
//! `KVM_SIGNAL_MSI` from the address and data the guest programmed into its MSI-X table: real
//! LAPIC interrupts, routed by the kernel's own vector setup.
//!
//! A channel doorbell runs asynchronously, as on real hardware: the MMIO exit that rings it only
//! queues the token (`DoorbellQueue`) and returns at once, and the host thread `mock-nv-gpu`
//! runs the channel's work (whole kernels) and raises its fence interrupt. The ringing vCPU is
//! free meanwhile, so a TLB shootdown never waits behind GPU work. Every other access (ECAM,
//! any other BAR0 register) first waits until the queued doorbells ran, then is served in its
//! own exit: the device sees every guest access in the order the guest made it. The queue's
//! lock and the device's lock are never held together.

use crate::kvm_abi::{ioctl, KvmMsi, KVM_SIGNAL_MSI};
use crate::virtio_mmio::GuestRam;
use makepad_os_nv::disp::WINDOW_FORMAT_X8R8G8B8;
use makepad_os_nv::mock_disp::{is_disp_class, MockDispConfig};
use makepad_os_nv::mock_hw::{MockBlackwell, MockConfig, MockIrq, MockMem, MOCK_BAR0_SIZE, MOCK_BAR3_SIZE};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use crate::vm::{FB_HEIGHT, FB_PHYS, FB_WIDTH};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DisplayCase {
    Normal,
    NoClass,
    RefuseWindow,
    NoLatch,
}

pub const ECAM_PHYS: u64 = 0xB000_0000;
pub const ECAM_BUSES: u64 = 2;
pub const ECAM_LEN: u64 = ECAM_BUSES << 20;
pub const BAR0_PHYS: u64 = 0xC000_0000;
pub const BAR3_PHYS: u64 = 0xC100_0000;
pub const BAR1_PHYS: u64 = 0x1_0000_0000;
pub const VRAM_LEN: usize = 512 << 20;
/// Guest RAM must end below the ECAM window.
pub const RAM_LIMIT_MB: u64 = ECAM_PHYS >> 20;
/// Where the GPU sits: bus 0, device 1, function 0.
const GPU_DEVFN: (u64, u64, u64) = (0, 1, 0);
/// The BAR0 register a channel's doorbell is: the work-submit token is written there.
const DOORBELL_BAR0_OFF: u32 = makepad_os_nv::regs::NV_USERMODE_BASE + makepad_os_nv::regs::NV_USERMODE_NOTIFY_CHANNEL_PENDING;

fn mock_config(disp: MockDispConfig) -> MockConfig {
    MockConfig { bar0: BAR0_PHYS, bar1: BAR1_PHYS, bar3: BAR3_PHYS, vram_size: VRAM_LEN as u64, disp: Some(disp), ..MockConfig::default() }
}

/// The device's view of memory: guest RAM by physical address, VRAM through BAR1's slot.
#[derive(Clone)]
struct Mem {
    // Display scan reads and draw stores may touch the same scanline in degraded mode.
    // Hold this only for an individual host memory transfer.
    access: Arc<Mutex<()>>,
    ram: GuestRam,
    fb: GuestRam,
    vram: GuestRam,
}

impl Mem {
    fn ram_span(&self, addr: u64, len: usize) -> Option<*mut u8> {
        let (slot, off) = match addr.checked_sub(FB_PHYS) {
            Some(off) => (self.fb, off),
            None => (self.ram, addr),
        };
        (off.checked_add(len as u64)? <= slot.len as u64).then(|| unsafe { slot.ptr.add(off as usize) })
    }
    fn vram_span(&self, off: u64, len: usize) -> Option<*mut u8> {
        let end = off.checked_add(len as u64)?;
        (end <= self.vram.len as u64).then(|| unsafe { self.vram.ptr.add(off as usize) })
    }
}

impl MockMem for Mem {
    fn sys_read(&self, addr: u64, dst: &mut [u8]) -> bool {
        let _access = lock(&self.access);
        self.ram_span(addr, dst.len()).map(|p| unsafe { core::ptr::copy_nonoverlapping(p, dst.as_mut_ptr(), dst.len()) }).is_some()
    }
    fn sys_write(&self, addr: u64, src: &[u8]) -> bool {
        let _access = lock(&self.access);
        self.ram_span(addr, src.len()).map(|p| unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), p, src.len()) }).is_some()
    }
    fn vram_read(&self, off: u64, dst: &mut [u8]) -> bool {
        let _access = lock(&self.access);
        self.vram_span(off, dst.len()).map(|p| unsafe { core::ptr::copy_nonoverlapping(p, dst.as_mut_ptr(), dst.len()) }).is_some()
    }
    fn vram_write(&self, off: u64, src: &[u8]) -> bool {
        let _access = lock(&self.access);
        self.vram_span(off, src.len()).map(|p| unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), p, src.len()) }).is_some()
    }
    fn release64(&self, vram: bool, addr: u64, value: u64) -> bool {
        let _access = lock(&self.access);
        let p = if vram { self.vram_span(addr, 8) } else { self.ram_span(addr, 8) };
        let Some(p) = p.filter(|p| (*p as usize) % 8 == 0) else { return false };
        unsafe { p.cast::<u64>().write_volatile(value.to_le()) };
        true
    }
}

struct Msi {
    vm_fd: i32,
}

impl MockIrq for Msi {
    fn msi(&self, addr: u64, data: u32) {
        let msi = KvmMsi { address_lo: addr as u32, address_hi: (addr >> 32) as u32, data, flags: 0, devid: 0, pad: [0; 12] };
        let r = unsafe { ioctl(self.vm_fd, KVM_SIGNAL_MSI, &msi as *const KvmMsi) };
        if r < 0 {
            eprintln!("[makepad-kvm] mock-nv: KVM_SIGNAL_MSI {addr:#x}/{data:#x}: {}", std::io::Error::last_os_error());
        }
    }
}

/// Doorbells rung and not yet run, in the order they were rung.
struct DoorbellQueue {
    pending: VecDeque<u32>,
    /// The worker is running one (popped from `pending`, not finished).
    busy: bool,
    shutdown: bool,
}

type Queue = (Mutex<DoorbellQueue>, Condvar);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub struct MockNv {
    hw: Arc<Mutex<MockBlackwell>>,
    queue: Arc<Queue>,
    worker: Option<JoinHandle<()>>,
    vblank: Option<JoinHandle<()>>,
    mem: Mem,
    vm_fd: i32,
}

/// The worker: runs queued doorbells one at a time, each under the device's lock only (the
/// queue's lock is let go first), until `shutdown`.
fn doorbell_worker(hw: Arc<Mutex<MockBlackwell>>, queue: Arc<Queue>, mem: Mem, vm_fd: i32) {
    let irq = Msi { vm_fd };
    loop {
        let token = {
            let mut q = lock(&queue.0);
            while q.pending.is_empty() && !q.shutdown {
                q = queue.1.wait(q).unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            if q.shutdown {
                return;
            }
            let Some(token) = q.pending.pop_front() else { continue };
            q.busy = true;
            token
        };
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| lock(&hw).bar0_write32(DOORBELL_BAR0_OFF, token, &mem, &irq)));
        if ran.is_err() {
            eprintln!("[makepad-kvm] mock-nv: the doorbell {token:#x} panicked in the device model");
        }
        let mut q = lock(&queue.0);
        q.busy = false;
        queue.1.notify_all();
    }
}

impl MockNv {
    pub fn new(ram: GuestRam, fb: GuestRam, vram: GuestRam, vm_fd: i32, case: DisplayCase) -> Result<MockNv, String> {
        let disp = MockDispConfig { w: FB_WIDTH, h: FB_HEIGHT, pitch: FB_WIDTH * 4, fb_phys: FB_PHYS, fb_in_vram: false, format: WINDOW_FORMAT_X8R8G8B8,
            refresh_hz: 60, fw_window: 0 };
        let mut hw = MockBlackwell::new(mock_config(disp));
        match case {
            DisplayCase::NoClass => hw.classes.retain(|c| !is_disp_class(*c)),
            DisplayCase::RefuseWindow => hw.display().unwrap().refuse_window = true,
            DisplayCase::NoLatch => hw.display().unwrap().hold_latch = true,
            DisplayCase::Normal => {}
        }
        let display = hw.display_clock().expect("display configured");
        let hw = Arc::new(Mutex::new(hw));
        let queue: Arc<Queue> = Arc::new((Mutex::new(DoorbellQueue { pending: VecDeque::new(), busy: false, shutdown: false }), Condvar::new()));
        let mem = Mem { ram, fb, vram, access: Arc::new(Mutex::new(())) };
        let worker_mem = mem.clone();
        let (whw, wq) = (hw.clone(), queue.clone());
        let worker = std::thread::Builder::new().name("mock-nv-gpu".into())
            .spawn(move || doorbell_worker(whw, wq, worker_mem, vm_fd)).map_err(|e| e.to_string())?;
        let mut device = MockNv { hw: hw.clone(), queue: queue.clone(), worker: Some(worker), vblank: None, mem: mem.clone(), vm_fd };
        device.vblank = Some(std::thread::Builder::new().name("mock-nv-vblank".into()).spawn(move || {
            let period = Duration::from_nanos(1_000_000_000 / u64::from(disp.refresh_hz));
            let mut deadline = Instant::now() + period;
            loop {
                std::thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
                if lock(&queue.0).shutdown { break }
                if Instant::now() < deadline { continue }
                let wake = {
                    let mut d = lock(&display);
                    d.vblank(&mem);
                    !d.events.is_empty()
                };
                if wake {
                    // Event delivery may be delayed by a draw. The next vblank (or a
                    // guest window PUT) retries; the latch itself never needs that lock.
                    if let Ok(mut device) = hw.try_lock() { device.disp_post(&mem, &Msi { vm_fd }); }
                }
                deadline += period;
                if deadline <= Instant::now() { deadline = Instant::now() + period; }
            }
        }).map_err(|e| e.to_string())?);
        Ok(device)
    }

    pub fn scanout(&self) -> Result<Vec<u8>, String> {
        self.drain_doorbells();
        lock(&self.hw).display().and_then(|d| d.scanout(&self.mem)).ok_or_else(|| "display cannot read its armed surface".into())
    }

    /// Waits until every queued doorbell ran (the device's lock is not held meanwhile).
    fn drain_doorbells(&self) {
        let mut q = lock(&self.queue.0);
        while (!q.pending.is_empty() || q.busy) && !q.shutdown {
            q = self.queue.1.wait(q).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// One guest access in the device's windows; false when `addr` is none of them.
    pub fn mmio(&self, addr: u64, is_write: bool, data: &mut [u8]) -> bool {
        if is_write && addr == BAR0_PHYS + u64::from(DOORBELL_BAR0_OFF) && data.len() >= 4 {
            // A doorbell: queued for the worker, the exit returns now.
            let token = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            let mut q = lock(&self.queue.0);
            q.pending.push_back(token);
            self.queue.1.notify_all();
            return true;
        }
        let ecam = addr.checked_sub(ECAM_PHYS).filter(|&o| o < ECAM_LEN);
        let bar0 = addr.checked_sub(BAR0_PHYS).filter(|&o| o < MOCK_BAR0_SIZE);
        if ecam.is_none() && bar0.is_none() {
            if addr.checked_sub(BAR3_PHYS).is_some_and(|o| o < MOCK_BAR3_SIZE) {
                if !is_write {
                    let len = data.len().min(8);
                    data[..len].fill(0);
                }
                return true;
            }
            return false;
        }
        // Anything else sees the device after the doorbells rung before it.
        self.drain_doorbells();
        let (mem, irq) = (&self.mem, Msi { vm_fd: self.vm_fd });
        let mut hw = lock(&self.hw);
        let len = data.len().min(8);
        if let Some(off) = ecam {
            let (bus, dev, func) = (off >> 20, (off >> 15) & 31, (off >> 12) & 7);
            let ours = (bus, dev, func) == GPU_DEVFN;
            access32(data, len, off & 0xFFF, is_write, |at, val| match (ours, val) {
                (false, _) => u32::MAX,
                (true, None) => hw.cfg_read32(at as u16),
                (true, Some(v)) => {
                    hw.cfg_write32(at as u16, v);
                    0
                }
            });
            return true;
        }
        if let Some(off) = bar0 {
            access32(data, len, off, is_write, |at, val| match val {
                None => hw.bar0_read32(at as u32, mem, &irq),
                Some(v) => {
                    hw.bar0_write32(at as u32, v, mem, &irq);
                    0
                }
            });
        }
        true
    }
}

impl Drop for MockNv {
    /// Stops the worker (doorbells still queued are dropped: the guest is gone) and joins it, so
    /// it never touches guest RAM or VRAM after their mappings go.
    fn drop(&mut self) {
        {
            let mut q = lock(&self.queue.0);
            q.shutdown = true;
            q.pending.clear();
            self.queue.1.notify_all();
        }
        if let Some(vblank) = self.vblank.take() {
            vblank.thread().unpark();
            let _ = vblank.join();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// A guest access of `len` (at most 8) bytes at `at`, through 32-bit register accesses
/// (`rw(reg, None)` reads, `rw(reg, Some(v))` writes): a read takes its bytes from the dwords it
/// covers; a write narrower than its dwords merges into what they hold first.
fn access32(data: &mut [u8], len: usize, at: u64, is_write: bool, mut rw: impl FnMut(u64, Option<u32>) -> u32) {
    let first = at & !3;
    let dwords = ((at + len as u64).div_ceil(4) - first / 4) as usize;
    let skip = (at - first) as usize;
    let mut bytes = [0u8; 16];
    if !is_write || skip != 0 || len % 4 != 0 {
        for k in 0..dwords {
            bytes[4 * k..4 * k + 4].copy_from_slice(&rw(first + 4 * k as u64, None).to_le_bytes());
        }
    }
    if is_write {
        bytes[skip..skip + len].copy_from_slice(&data[..len]);
        for k in 0..dwords {
            let v = u32::from_le_bytes([bytes[4 * k], bytes[4 * k + 1], bytes[4 * k + 2], bytes[4 * k + 3]]);
            rw(first + 4 * k as u64, Some(v));
        }
    } else {
        data[..len].copy_from_slice(&bytes[skip..skip + len]);
    }
}
