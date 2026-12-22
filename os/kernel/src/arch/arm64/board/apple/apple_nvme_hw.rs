//! The internal SSD (`apple,nvme-ans2` / `apple,nvme-ans3`) and the MakepadOS store on it.
//!
//! Order: the PMGR domain chain on; an 8 MiB DMA arena allowed in the SART (one entry of our own,
//! boot firmware slots untouched); the ANS coprocessor woken through RTKit (its buffers come from
//! the same arena); `AnsNvme` started, which examines the GPT. Then `store_plan` decides, with
//! reads only: a verified store partition is mounted; an empty one is formatted only on a valid
//! `MKPFMT01` request (when [`WritePolicy::StorePartitionOnly`] is active); any other disk
//! (macOS / APFS) is refused and never written.
//!
//! Shutdown (restart): store flushed, controller shut down and the coprocessor put to sleep,
//! then our SART entry removed. The arena is never reused while the coprocessor could reach it.
//!
//! Any number of threads read and write at once ([`AnsPort`]). The controller's lock is held to
//! submit one command or to take completions, never across a copy or a wait. One of the waiting
//! threads looks after the completion queue: it spins for `SPIN_NS`, then sleeps on the
//! controller's interrupt; the others sleep on their own tag's word (`nvme::Tags`).
//!
//! Cost per tick: the coprocessor's mailbox drained (system endpoints: syslog, crashlog).
//!
//! Crash slot: once `crash_harvest::harvest` has the store's crash extent, the store's device
//! publishes it ([`AnsBlockDev::publish_crash_extent`]) and [`fatal_write_crash_slot`] can write
//! there with every other CPU stopped. See "The fatal path" below.
use super::super::{apple_aic::media::{self, Engine}, sched_arm64::{futex_wait, futex_wake, Arm64MutexBackend, KMutex}, timer};
use super::apple_dma::{AppleDmaBuf, ArenaDma};
use super::apple_gpu::find_adt;
use super::apple_hw::{
    clear_dma_owner, mark_dma_owner, pmgr_power_on, pmgr_state, seam_faults, serror_pending, Regs,
    TimerClock, DMA_OWNER_ANS,
};
use alloc::{format, string::String, sync::Arc, vec, vec::Vec};
use apple_ans_nvme::{
    regs as ans_regs, store_plan, Access, AnsConfig, AnsGen, AnsNvme, AppleSart, Coprocessor,
    Io, IoPort, Partition, SartGen, Shared, StorePlan, Volume, WritePolicy,
};
use apple_rtkit::{
    mailbox::{ASC_CPU_CONTROL, ASC_CPU_CONTROL_RUN},
    rtkit, BufferProvider, Mailbox, MailboxKind, MboxMsg, Rtkit, RtkitError, RtkitEvent,
};
use core::cell::UnsafeCell;
use core::fmt::Write;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicU8, Ordering};
use makepad_os_core::dtb::{DtbMemRegion, DtbView};
use makepad_os_core::hal::HalError;
use makepad_os_core::lockdep::rank;
use makepad_os_core::nvme::{self, Reaper, Tags};
use makepad_os_core::ota::StoreFlashImage;
use makepad_os_core::store::{workspace_len, BlockDevice, Store, StoreSuperblock, STORE_BLOCK_SIZE};

/// 6 MiB for the pages of 24 commands, 208 KiB of queues and lists, and at least the 1.8 MiB
/// the coprocessor's own buffers always had. `ArenaDma` allocates powers of two.
const ARENA_BYTES: usize = 8 << 20;
/// How long the thread that looks after the completion queue spins before it sleeps. A sleep and
/// a wake cost several microseconds and a 4 KiB read from flash some tens.
const SPIN_NS: u64 = 20_000;
/// Its sleep without a working interrupt: the shortest the timer gives.
const BLIND_SLEEP_NS: i64 = 50_000;
/// Its sleep on an interrupt that has been seen to arrive, in case one is lost.
const IRQ_SLEEP_NS: i64 = 1_000_000;
/// The ASC block's mailbox, from the start of its register range (as the SMC's).
const ASC_MAILBOX: u32 = 0x8000;

struct ArenaBuffers(ArenaDma);
impl BufferProvider for ArenaBuffers {
    fn alloc_buffer(&mut self, _ep: u8, bytes: usize) -> Result<u64, HalError> {
        self.0.carve(bytes)
    }
}

struct AnsCoprocessor {
    kit: Rtkit<Regs, ArenaBuffers, TimerClock>,
    mbox: Regs,
    kind: MailboxKind,
    queued_hello: Option<u64>,
    need_wake: bool,
}

impl Coprocessor for AnsCoprocessor {
    fn boot(&mut self) -> Result<(), HalError> {
        if self.kind == MailboxKind::AscV6 {
            let mb = Mailbox::new(self.mbox, self.kind);
            mb.enable_outbox();
            if let Some(hello) = self.queued_hello.take() {
                self.kit.set_iop_wake_sent();
                return self.kit.boot_with_hello(hello).map_err(|_| HalError::Io);
            }
            if self.need_wake {
                let wake = MboxMsg::new(rtkit::EP_MGMT, rtkit::pwr_state(rtkit::MGMT_IOP_PWR_STATE, rtkit::PWR_INIT));
                if !mb.try_send(wake) {
                    return Err(HalError::Io);
                }
                self.kit.set_iop_wake_sent();
            }
            return self.kit.boot().map_err(|_| HalError::Io);
        }
        // ANS2 / AscV4: firmware may have left it asleep; asking for ON makes it say HELLO again.
        let wake = MboxMsg::new(rtkit::EP_MGMT, rtkit::pwr_state(rtkit::MGMT_IOP_PWR_STATE, rtkit::PWR_ON));
        if !Mailbox::new(self.mbox, self.kind).try_send(wake) {
            return Err(HalError::Io);
        }
        self.kit.boot().map_err(|_| HalError::Io)
    }

    fn shutdown(&mut self) -> Result<(), HalError> {
        if self.kind == MailboxKind::AscV6 {
            if self.kit.quiesce().is_ok() {
                return Ok(());
            }
        }
        self.kit.set_iop_power(rtkit::PWR_SLEEP).map_err(|_| HalError::Io)
    }

    fn poll(&mut self) {
        let _ = self.drain();
    }

    fn io_completed(&mut self) {
        super::apple_wdt::store_progress();
    }
}

impl AnsCoprocessor {
    fn drain(&mut self) -> Result<(), RtkitError> {
        for _ in 0..8 {
            match self.kit.poll()? {
                None => break,
                Some(RtkitEvent::App { ep }) => { let _ = self.kit.recv(ep); }
                Some(_) => {}
            }
        }
        Ok(())
    }
}

type Ans = AnsNvme<Regs, ArenaDma, TimerClock, AnsCoprocessor>;
type AnsLock = KMutex<(), { rank::KMUTEX_BLK_DEV }>;
type AnsHeld<'a> = makepad_os_core::sync::KMutexGuard<'a, (), Arm64MutexBackend, { rank::KMUTEX_BLK_DEV }>;

/// The controller and the lock the service thread and the mounted store take for it. The lock
/// guards no data of its own so the fatal path can take its terminal lease instead.
struct AnsShared {
    lock: AnsLock,
    ans: UnsafeCell<Ans>,
    /// The I/O tags and the answers to their commands.
    tags: Tags,
    pages: Arc<Shared<AppleDmaBuf>>,
    /// The completion interrupt is routed to `Engine::Ans`.
    irq: AtomicBool,
    /// What a sleep without the interrupt waits on; nothing wakes it.
    no_irq: AtomicU32,
    /// The partitions of the disk the boot probe found. A reset that finds others keeps the
    /// controller offline.
    store_blocks: u64,
    home_blocks: u64,
    writable: bool,
}

// SAFETY: `ans` is reached only through an `AnsGuard`, which holds `lock`, or by the one fatal
// write of the boot after every other CPU was stopped (`try_acquire_fatal`).
unsafe impl Sync for AnsShared {}

struct AnsGuard<'a> {
    _held: AnsHeld<'a>,
    ans: &'a mut Ans,
}

impl Deref for AnsGuard<'_> {
    type Target = Ans;
    fn deref(&self) -> &Ans { self.ans }
}

impl DerefMut for AnsGuard<'_> {
    fn deref_mut(&mut self) -> &mut Ans { self.ans }
}

impl AnsShared {
    fn new(ans: Ans) -> Self {
        let tags = Tags::new();
        tags.open(apple_ans_nvme::io::SLOTS);
        Self {
            lock: KMutex::new(()),
            tags,
            pages: ans.shared().clone(),
            irq: AtomicBool::new(false),
            no_irq: AtomicU32::new(0),
            store_blocks: ans.blocks_of(Partition::Store),
            home_blocks: if ans.has_home() { ans.blocks_of(Partition::Home) } else { 0 },
            writable: ans.is_writable(),
            ans: UnsafeCell::new(ans),
        }
    }

    fn guard<'a>(&'a self, held: AnsHeld<'a>) -> AnsGuard<'a> {
        // SAFETY: `held` admits one guard at a time; the fatal path never returns control.
        AnsGuard { _held: held, ans: unsafe { &mut *self.ans.get() } }
    }

    fn lock(&self) -> AnsGuard<'_> {
        self.guard(self.lock.lock())
    }

    fn try_lock(&self) -> Option<AnsGuard<'_>> {
        self.lock.try_lock().map(|held| self.guard(held))
    }

    /// The controller once every command in flight was answered, or given up.
    fn lock_idle(&self) -> AnsGuard<'_> {
        loop {
            self.reap();
            let ans = self.lock();
            if ans.in_flight() == 0 { return ans; }
            drop(ans);
            timer::delay_us(5);
        }
    }

    fn volume(&self, part: Partition) -> Volume<AnsPort<'_>> {
        let blocks = if part == Partition::Home { self.home_blocks } else { self.store_blocks };
        Volume { port: AnsPort(self), part, blocks, writable: self.writable }
    }

    /// Sleeps until the controller may have posted a completion, for a bounded time.
    fn sleep(&self) {
        if !self.irq.load(Ordering::Acquire) {
            futex_wait(self.no_irq.as_ptr(), 0, BLIND_SLEEP_NS);
            return;
        }
        // Snapshot, unmask, look: a completion that comes later raises an interrupt that moves
        // the word past the snapshot. The line stays masked from its interrupt to the next arm.
        let seen = media::sequence(Engine::Ans);
        let armed = media::arm(Engine::Ans);
        if self.pages.completion_pending() { return; }
        let proven = armed && media::hits(Engine::Ans) != 0;
        media::wait(Engine::Ans, seen, if proven { IRQ_SLEEP_NS } else { BLIND_SLEEP_NS });
    }
}

/// Before the scheduler runs there is no thread to put to sleep: every wait here returns at once
/// and `Tags` looks again.
impl Reaper for AnsShared {
    fn park(&self, word: &AtomicU32, seen: u32) {
        futex_wait(word.as_ptr(), seen, nvme::POLL_NS as i64);
        core::hint::spin_loop();
    }
    fn wake(&self, word: &AtomicU32, threads: u32) {
        futex_wake(word.as_ptr(), threads);
    }
    fn reap(&self) {
        self.lock().reap(|tag, ok| self.tags.answer(tag, ok, self));
    }
    fn idle(&self) {
        let start = timer::monotonic_ns();
        while timer::monotonic_ns().wrapping_sub(start) < SPIN_NS {
            if self.pages.completion_pending() { return; }
            core::hint::spin_loop();
        }
        self.sleep();
    }
}

/// One caller's way to the shared controller.
struct AnsPort<'a>(&'a AnsShared);

impl IoPort for AnsPort<'_> {
    type Buf = AppleDmaBuf;

    fn shared(&self) -> &Shared<AppleDmaBuf> { &self.0.pages }
    fn claim(&mut self, want: usize) -> u64 { self.0.tags.claim(want, self.0) }
    fn release(&mut self, tags: u64) { self.0.tags.release(tags, self.0) }
    fn open(&mut self, io: Io) -> Result<usize, HalError> { self.0.lock().open(io) }
    fn submit(&mut self, tag: usize, io: Io) -> Result<(), HalError> {
        self.0.tags.expect(tag);
        let submitted = self.0.lock().submit(tag, io);
        if submitted.is_err() { self.0.tags.answer(tag, false, self.0); }
        submitted
    }
    fn wait(&mut self, tag: usize) -> bool { self.0.tags.wait(1 << tag, self.0) == 0 }
}

/// The internal SSD's store partition, usable from any number of threads. A failed mount leaves
/// the original handle in rescue mode.
pub struct AnsBlockDev(Arc<AnsShared>);

impl AnsBlockDev {
    /// This read bypasses the store cache because it targets a disjoint, read-only partition.
    pub fn installer_bluetooth(&mut self) -> Result<(Vec<u8>, Option<[u8; 6]>), apple_ans_nvme::apfs::Error> {
        let blocks = self.0.lock().blocks_of(Partition::Installer);
        Volume { port: AnsPort(&self.0), part: Partition::Installer, blocks, writable: false }.installer_data()?.bluetooth()
    }

    /// Another handle on the same controller: its transfers run beside this one's.
    pub fn share(&self) -> Self { Self(self.0.clone()) }

    pub fn with_home<T>(&self, f: impl FnOnce(&mut dyn BlockDevice) -> Result<T, HalError>) -> Result<T, HalError> {
        if self.0.home_blocks == 0 { return Err(HalError::NotFound); }
        f(&mut self.0.volume(Partition::Home))
    }

    pub fn validate_image<'a>(&self, image: &'a [u8]) -> Result<StoreFlashImage<'a>, HalError> {
        let ans = self.0.lock();
        let window = match ans.access() {
            Access::Store(w) if ans.is_writable() => Some(w),
            _ => None,
        };
        StoreFlashImage::validate(image, window)
    }

    /// The image replaces the store and its crash extent: the fatal path stops writing there.
    pub fn write_image(&mut self, image: StoreFlashImage<'_>) -> Result<usize, HalError> {
        CRASH_EXTENT.store(0, Ordering::Release);
        image.write_to(self, || { super::apple_wdt::arm_recovery(30); })
    }

    pub fn shutdown(self) -> Result<(), HalError> {
        media::disarm(Engine::Ans);
        self.0.irq.store(false, Ordering::Release);
        self.0.lock_idle().shutdown()
    }

    /// Arms the fatal path with the crash extent `crash_harvest::harvest` returned: store
    /// blocks `start_block..start_block + block_count` of this device. The store window
    /// translates them to namespace LBAs, here once to refuse an extent outside it and again by
    /// each write. Returns the extent's first LBA and its LBA count.
    pub fn publish_crash_extent(&self, start_block: u64, block_count: u64) -> Result<(u64, u64), HalError> {
        if !(1..=CRASH_EXTENT_MAX_BLOCKS).contains(&block_count) || start_block >> (64 - CRASH_EXTENT_COUNT_BITS) != 0 {
            return Err(HalError::InvalidArg);
        }
        let lbas = {
            let ans = self.0.lock();
            let Access::Store(w) = ans.access() else { return Err(HalError::Unsupported) };
            if !ans.is_writable() { return Err(HalError::Unsupported); }
            let first = w.block_range(start_block, block_count as usize * STORE_BLOCK_SIZE)?;
            (first, block_count << (STORE_BLOCK_SIZE.trailing_zeros() - u32::from(w.lba_shift())))
        };
        let me = Arc::as_ptr(&self.0).cast_mut();
        match FATAL_STATE.load(Ordering::Acquire) {
            FATAL_NONE => FATAL_DEV.store(Arc::into_raw(self.0.clone()).cast_mut(), Ordering::Release),
            FATAL_ARMED if FATAL_DEV.load(Ordering::Acquire) == me => {}
            _ => return Err(HalError::Unsupported),
        }
        CRASH_EXTENT.store(start_block << CRASH_EXTENT_COUNT_BITS | block_count, Ordering::Release);
        FATAL_STATE.store(FATAL_ARMED, Ordering::Release);
        Ok(lbas)
    }
}

impl BlockDevice for AnsBlockDev {
    fn block_count(&self) -> u64 {
        self.0.store_blocks
    }
    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        self.0.volume(Partition::Store).read_blocks(start_block, buf)
    }
    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        self.0.volume(Partition::Store).write_blocks(start_block, buf)
    }
    fn flush(&mut self) -> Result<(), HalError> {
        self.0.volume(Partition::Store).flush()
    }
}

struct AnsHwDesc {
    nvme: (u64, u64),
    queue_bar: Option<(u64, u64)>,
    asc: (u64, u64),
    sart: (u64, u64),
    sart_canary: Option<u64>,
    sart_gen: SartGen,
    sart_exclusive_bounds: bool,
    gen: AnsGen,
    mbox_kind: MailboxKind,
    nvme_tl_wa: bool,
    pmgr_chain: Vec<u64>,
    /// The AIC line of the NVMe completion interrupt.
    irq: Option<u32>,
}

/// `/arm-io/ans` lists the block's interrupts; `nvme-interrupt-idx` says which one is NVMe's. The
/// others are the coprocessor's mailbox.
fn completion_irq(adt: &makepad_os_apple_core::apple_adt::AdtView) -> Option<u32> {
    let node = adt.find_path("/arm-io/ans")?;
    let word = |key, index: u32| {
        let bytes = node.prop(key)?.chunks_exact(4).nth(index as usize)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    };
    word("interrupts", word("nvme-interrupt-idx", 0)?)
}

fn discover_hw(dtb: &DtbView, chip: u16, reserved: &[DtbMemRegion]) -> Result<AnsHwDesc, String> {
    if chip == 0x8132 {
        if let Some(adt) = find_adt(reserved) {
            if let Some(a) = adt.ans_nvme().ok().flatten() {
                let sart = a.sart.ok_or("no ADT SART: DMA cannot be allowed")?;
                let sart_gen = if a.sart_v3 { SartGen::V3 } else { SartGen::V2 };
                let mut pmgr_chain = Vec::new();
                for &pa in &a.pmgr_chain[..usize::from(a.pmgr_chain_len)] {
                    if pa != 0 && !pmgr_chain.contains(&pa) {
                        pmgr_chain.push(pa);
                    }
                }
                if pmgr_chain.is_empty() {
                    if let Some(ps) = a.pmgr_ps_reg {
                        pmgr_chain.push(ps);
                    }
                }
                return Ok(AnsHwDesc {
                    nvme: (a.nvme.base, a.nvme.size),
                    queue_bar: a.queue_bar.map(|r| (r.base, r.size)),
                    asc: (a.asc.base, a.asc.size),
                    sart: (sart.base, sart.size),
                    sart_canary: a.sart_canary.map(|r| r.base),
                    sart_gen,
                    sart_exclusive_bounds: a.sart_exclusive_bounds,
                    gen: if a.is_ans3 { AnsGen::Ans3 } else { AnsGen::Ans2 },
                    mbox_kind: if a.asc_v6 { MailboxKind::AscV6 } else { MailboxKind::AscV4 },
                    nvme_tl_wa: a.nvme_tl_wa,
                    pmgr_chain,
                    irq: completion_irq(&adt),
                });
            }
        }
    }

    let n = dtb
        .find_by_compatible("apple,nvme-ans3")
        .or_else(|| dtb.find_by_compatible("apple,nvme-ans2"))
        .filter(|n| n.is_enabled())
        .ok_or("no ANS node")?;
    let is_ans3 = n
        .prop("compatible")
        .is_some_and(|p| p.strings().any(|s| s == "apple,nvme-ans3"));
    let (nvme, nvme_len) = n.reg_by_name("nvme").ok_or("no NVMe registers")?;
    let (asc, asc_len) = n.reg_by_name("asc").ok_or("no ASC registers")?;
    let (sart_base, sart_len) = n.reg_by_name("sart").ok_or("no SART: DMA cannot be allowed")?;
    let queue_bar = n.reg_by_name("queue");
    let sart_canary = n.reg_by_name("sart-canary").map(|(base, _)| base);
    let sart_gen = match n.prop("apple,sart-version").and_then(|p| p.as_u32()) {
        Some(2) => SartGen::V2,
        Some(3) => SartGen::V3,
        _ => return Err("unknown SART version".into()),
    };
    let mut pmgr_chain = Vec::new();
    if let Some(prop) = n.prop("apple,pmgr-ps-reg") {
        for chunk in prop.value.chunks_exact(8) {
            let pa = u64::from_be_bytes(chunk.try_into().unwrap());
            if pa != 0 && !pmgr_chain.contains(&pa) {
                pmgr_chain.push(pa);
            }
        }
    }
    Ok(AnsHwDesc {
        nvme: (nvme, nvme_len),
        queue_bar,
        asc: (asc, asc_len),
        sart: (sart_base, sart_len),
        sart_canary,
        sart_gen,
        sart_exclusive_bounds: n.prop("apple,sart-exclusive-bounds").is_some() || !is_ans3,
        gen: if is_ans3 { AnsGen::Ans3 } else { AnsGen::Ans2 },
        mbox_kind: if n.prop("apple,asc-v6").is_some() { MailboxKind::AscV6 } else { MailboxKind::AscV4 },
        nvme_tl_wa: n.prop("apple,nvme-tl-wa").is_some(),
        pmgr_chain,
        irq: None,
    })
}

fn log_rtkit_failure(kit: &Rtkit<Regs, ArenaBuffers, TimerClock>, nvme: Regs, log: &mut dyn Write) {
    let mb = kit.mailbox();
    let r = mb.regs();
    let _ = writeln!(
        log,
        "[ans] rtkit diag: state={:?} ver={} iop={:#x} ap={:#x} A2I={:#x} I2A={:#x} boot_status={:#010x}",
        kit.state(),
        kit.version(),
        kit.iop_power(),
        kit.ap_power(),
        mb.mmio().read(r.a2i_control).unwrap_or(0xffff_ffff),
        mb.mmio().read(r.i2a_control).unwrap_or(0xffff_ffff),
        nvme.read(ans_regs::BOOT_STATUS).unwrap_or(0xffff_ffff),
    );
    for (i, &(tx, ep, data)) in kit.trace().iter().enumerate() {
        let dir = if tx { "TX" } else { "RX" };
        let _ = writeln!(log, "[ans] trace #{i}: {dir} ep={ep:#x} data={data:#018x}");
    }
}

// Two 2 MiB bitmaps cover the largest installer partition (64 GiB).
const STORE_GROW_BLOCKS: u64 = (64 << 30) / STORE_BLOCK_SIZE as u64;

fn open_store(ans: &mut Ans, plan: &StorePlan, log: &mut dyn Write) -> Result<u64, HalError> {
    let blocks = ans.block_count();
    let mut ws = vec![0; STORE_BLOCK_SIZE];
    let mounted = *plan == StorePlan::Mount;
    let old = if mounted { StoreSuperblock::read(ans, &mut ws)?.total_blocks } else { blocks };
    let mut target = if mounted && ans.is_writable() && matches!(ans.access(), Access::Store(_)) {
        blocks.min(STORE_GROW_BLOCKS).max(old)
    } else { old };
    if ws.try_reserve_exact(workspace_len(target) - ws.len()).is_err() {
        if target == old { return Err(HalError::OutOfMemory); }
        let _ = writeln!(log, "[ans] no memory for larger store bitmap, retaining current capacity");
        target = old;
        ws.try_reserve_exact(workspace_len(old) - ws.len()).map_err(|_| HalError::OutOfMemory)?;
    }
    ws.resize(workspace_len(target), 0);
    if target > old {
        match Store::mount_growing(&mut *ans, &mut ws, target) {
            Ok((s, before)) => {
                let _ = writeln!(log, "[ans] grew MakepadOS-Store from {} MiB to {} MiB",
                    before * STORE_BLOCK_SIZE as u64 >> 20, target * STORE_BLOCK_SIZE as u64 >> 20);
                return Ok(s.free_blocks());
            }
            Err(e) => {
                // A failed final flush can leave either generation current. Reselect it from disk.
                let _ = writeln!(log, "[ans] store growth failed ({e:?}), reopening committed generation");
            }
        }
    }
    let store = if mounted { Store::mount(ans, &mut ws)? } else { Store::format(ans, &mut ws)? };
    Ok(store.free_blocks())
}

enum Disk {
    StoreReady,
    HandedToStore,
    Bare,
}

pub struct AnsStore {
    disk: Disk,
    dev: AnsBlockDev,
    arena: ArenaDma,
    sart: AppleSart<Regs>,
    gen: AnsGen,
    /// The completion interrupt until it is routed.
    irq: Option<u32>,
    pub state: String,
}

impl AnsStore {
    pub fn probe(
        dtb: &DtbView,
        chip: u16,
        reserved: &[DtbMemRegion],
        write_policy: WritePolicy,
        log: &mut dyn Write,
    ) -> Result<Self, String> {
        let hw = discover_hw(dtb, chip, reserved)?;
        let faults0 = seam_faults();
        let _ = writeln!(
            log,
            "[ans] {:?} ({:?}, {:?}): nvme={:#x}+{:#x} qbar={:#x} asc={:#x} sart={:#x} canary={:#x} excl={} pmgr={}",
            hw.gen,
            hw.mbox_kind,
            write_policy,
            hw.nvme.0,
            hw.nvme.1,
            hw.queue_bar.map_or(0, |(b, _)| b),
            hw.asc.0,
            hw.sart.0,
            hw.sart_canary.unwrap_or(0),
            hw.sart_exclusive_bounds,
            hw.pmgr_chain.len(),
        );
        for &ps in &hw.pmgr_chain {
            let cur = pmgr_state(ps).unwrap_or(0);
            if cur & 0xf0 != 0xf0 {
                pmgr_power_on(ps).map_err(|e| format!("power {ps:#x}: {e}"))?;
            }
        }

        let nvme = Regs::map(hw.nvme.0, u32::try_from(hw.nvme.1.min(0x8_0000)).unwrap_or(0x8_0000))?;
        let queue_bar = match hw.queue_bar {
            Some((base, len)) => Some(Regs::map(base, u32::try_from(len.min(0x1_0000)).unwrap_or(0x1_0000))?),
            None => None,
        };
        let asc_len = u32::try_from(hw.asc.1.min(u64::from(ASC_MAILBOX + 0x4000))).unwrap_or(ASC_MAILBOX + 0x4000);
        let asc = Regs::map(hw.asc.0, asc_len.max(ASC_MAILBOX + 0x4000))?;
        let sart_regs = Regs::map(hw.sart.0, 0x100)?;
        let canary_regs = match hw.sart_canary {
            Some(pa) => Some(Regs::map(pa, 4)?),
            None => None,
        };
        let mut sart = AppleSart::with_options(sart_regs, hw.sart_gen, canary_regs, hw.sart_exclusive_bounds);
        let mbox = asc.sub(ASC_MAILBOX, 0x4000);
        let (cpu_control, queued_hello, need_wake) = if hw.mbox_kind == MailboxKind::AscV6 {
            let control = asc.read(ASC_CPU_CONTROL)?;
            let mailbox = Mailbox::new(mbox, hw.mbox_kind);
            mailbox.enable_outbox();
            let mr = hw.mbox_kind.regs();
            let _ = writeln!(
                log,
                "[ans] ASC CPU_CONTROL={control:#x} A2I={:#x} I2A={:#x} BOOT_STATUS={:#010x}",
                mbox.read(mr.a2i_control)?,
                mbox.read(mr.i2a_control)?,
                nvme.read(ans_regs::BOOT_STATUS).unwrap_or(0xffff_ffff),
            );
            let mut hello = None;
            for _ in 0..64 {
                let Some(msg) = mailbox.recv() else { break };
                if msg.ep == rtkit::EP_MGMT && rtkit::mgmt_type(msg.data) == rtkit::MGMT_HELLO {
                    hello = Some(msg.data);
                    break;
                }
            }
            if control & ASC_CPU_CONTROL_RUN != 0 {
                (None, hello, hello.is_none())
            } else {
                (Some(asc.sub(0, 0x4000)), None, false)
            }
        } else {
            (Some(asc.sub(0, 0x4000)), None, false)
        };

        let arena = ArenaDma::new(ARENA_BYTES).map_err(|_| "no memory for the DMA arena")?;
        let coproc = AnsCoprocessor {
            kit: Rtkit::new(mbox, hw.mbox_kind, cpu_control, ArenaBuffers(arena.clone()), TimerClock),
            mbox,
            kind: hw.mbox_kind,
            queued_hello,
            need_wake,
        };
        let config = AnsConfig { gen: hw.gen, write_policy, nvme_tl_wa: hw.nvme_tl_wa, irq: hw.irq.is_some() };
        let mut ans = match AnsNvme::prepare(nvme, queue_bar, arena.clone(), TimerClock, coproc, config) {
            Ok(ans) => ans,
            Err(e) => {
                arena.release();
                return Err(format!("{:?} queues: {e:?}", hw.gen));
            }
        };
        let (pa, len) = arena.range();
        let sart_slot = match sart.add_region(pa, len) {
            Ok(slot) => {
                mark_dma_owner(DMA_OWNER_ANS);
                slot
            }
            Err(e) => {
                drop(ans);
                arena.release();
                return Err(format!("SART: {e:?}"));
            }
        };
        let _ = writeln!(
            log,
            "[ans] SART slot={sart_slot} protected={:#06x} arena={pa:#x}+{len:#x}",
            sart.protected_mask(),
        );

        let plan = match ans.initialize().and_then(|()| store_plan(&mut ans)) {
            Ok(plan) => plan,
            Err(e) => {
                log_rtkit_failure(&ans.coprocessor_mut().kit, nvme, log);
                let _ = writeln!(
                    log,
                    "[ans] probe failed: {e:?} faults={} serr={}",
                    seam_faults().saturating_sub(faults0),
                    serror_pending(),
                );
                if ans.shutdown().is_ok() {
                    drop(ans);
                    sart.remove_os_region();
                    clear_dma_owner(DMA_OWNER_ANS);
                    arena.release();
                } else {
                    let _ = writeln!(log, "[ans] shutdown failed, retaining DMA arena until reset");
                }
                return Err(format!("{:?} probe: {e:?}", hw.gen));
            }
        };
        let _ = writeln!(
            log,
            "[ans] online: nn={} mdts={} xfer={} tags={} irq={:x?} lbas={} lba_shift={} writable={} faults={} serr={}",
            ans.controller_nn(),
            ans.controller_mdts(),
            ans.xfer_bytes(),
            apple_ans_nvme::io::SLOTS,
            hw.irq.filter(|_| ans.interrupts()),
            ans.lba_count(),
            ans.lba_shift(),
            ans.is_writable(),
            seam_faults().saturating_sub(faults0),
            serror_pending(),
        );
        let refusal = match ans.access() {
            Access::ReadOnly(r) => format!("{r:?}"),
            _ => String::new(),
        };
        let mut state = String::new();
        let ready = if write_policy == WritePolicy::ReadOnly {
            state = match ans.access() {
                Access::Store(w) => format!(
                    "read-only probe: MakepadOS-Store found ({}..={}, {} MiB), plan={plan:?}, 0 writes",
                    w.first_lba(),
                    w.last_lba(),
                    (w.blocks_4k() * 4096) >> 20,
                ),
                Access::ReadOnly(r) => format!("read-only probe: not a MakepadOS disk ({r:?}), 0 writes"),
            };
            false
        } else {
            match plan {
                StorePlan::Mount | StorePlan::Format => {
                    match open_store(&mut ans, &plan, log) {
                        Ok(free) => {
                            state = format!(
                                "{} store, {} MiB free",
                                if plan == StorePlan::Mount { "mounted" } else { "formatted" },
                                free * STORE_BLOCK_SIZE as u64 >> 20
                            );
                            true
                        }
                        Err(e) => {
                            state = format!("store {plan:?} failed: {e:?}");
                            false
                        }
                    }
                }
                StorePlan::LeaveUnformatted => false,
                StorePlan::Refused => false,
            }
        };
        if state.is_empty() {
            state = match plan {
                StorePlan::LeaveUnformatted => String::from("store partition empty, no format request: left alone"),
                _ => format!("not a MakepadOS disk ({refusal}): read-only, not mounted"),
            };
        }
        let irq = hw.irq.filter(|_| ans.interrupts());
        let dev = AnsBlockDev(Arc::new(AnsShared::new(ans)));
        let disk = if ready { Disk::StoreReady } else { Disk::Bare };
        Ok(Self { disk, dev, arena, sart, gen: hw.gen, irq, state })
    }

    pub fn label(&self) -> &'static str {
        match self.gen {
            AnsGen::Ans2 => "ANS2",
            AnsGen::Ans3 => "ANS3",
        }
    }

    pub fn mount_ready_store(&mut self) -> Option<Result<String, HalError>> {
        let Disk::StoreReady = self.disk else { return None };
        let result = super::super::boot_store::mount_nvme_store(self.dev.share());
        if result.is_ok() {
            self.disk = Disk::HandedToStore;
        }
        Some(result)
    }

    pub fn flash_verified_store_image(&mut self, image: &mut [u8]) -> Result<usize, HalError> {
        match self.disk {
            // A store that is there but not mounted still keeps its device state.
            Disk::Bare | Disk::StoreReady => super::super::boot_store::flash_unmounted_store_image(&mut self.dev, image),
            Disk::HandedToStore => super::super::boot_store::flash_verified_store_image(image),
        }
    }

    /// Service idle system endpoints even while mounted. An in-progress command
    /// drains its own mailbox, so the service thread never waits for disk I/O.
    pub fn poll(&mut self) -> Result<(), String> {
        self.route_irq();
        let Some(mut ans) = self.dev.0.try_lock() else { return Ok(()) };
        ans.coprocessor_mut().drain().map_err(|e| format!("ANS RTKit: {e:?}"))
    }

    /// Once: gives the completion interrupt to the threads that wait for the disk. Only after
    /// another engine has its line, as the first one unmasks external interrupts on every CPU.
    fn route_irq(&mut self) {
        if !media::ready() { return; }
        let Some(line) = self.irq.take() else { return };
        let routed = media::register_engine(Engine::Ans, &[line], None);
        self.dev.0.irq.store(routed, Ordering::Release);
        let _ = writeln!(super::apple_hw::LogWriter, "[ans] completion interrupt {line:#x} routed={routed}");
    }

    /// The arena remains pinned on any failure to confirm the controller and coprocessor stopped.
    pub fn shutdown(self) -> Result<(), String> {
        let Self { disk, dev, arena, mut sart, gen, .. } = self;
        retire_fatal().map_err(|e| format!("{gen:?} shutdown: {e:?}"))?;
        match disk {
            Disk::StoreReady | Disk::Bare => dev.shutdown(),
            Disk::HandedToStore => {
                drop(dev);
                super::super::boot_store::shutdown_nvme_store()
            }
        }.map_err(|e| format!("{gen:?} shutdown: {e:?}"))?;
        sart.remove_os_region();
        clear_dma_owner(DMA_OWNER_ANS);
        arena.release();
        Ok(())
    }
}

// --- The fatal path ---------------------------------------------------------------------------
//
// One write per boot, with interrupts masked and every other CPU told to park: no lock, no
// futex, no allocation on the way. It goes through the driver's own `write_blocks` and `flush`
// (`AnsNvme::volume`: polled, for a caller alone with the controller), so the store window checks
// it like any write and the data travels through the driver's own pages, carved at probe from
// the arena the SART allows.
//
// Commands may be in flight, and a thread may have stopped inside the driver, on another CPU or
// on this one when the fault came from the driver itself. The fatal path never waits for the
// lock. It takes the lock's terminal lease when it is free: the driver's state is then whole, and
// the commands in flight get a moment to finish. When the lock is held it gives the stop a moment
// to land and uses the controller anyway, since a stopped holder never resumes. In that case, or
// when a command does not finish, `take_over` marks the controller lost and the write's own
// `open` resets it (CC.EN=0 and CSTS.RDY=0 end the old commands' DMA, their TCBs are invalidated,
// the queues rebuilt) before anything touches a tag's pages. Every wait in there is bounded, and
// the terminal path's WD1 safety net bounds them all.

const FATAL_NONE: u8 = 0;
const FATAL_ARMED: u8 = 1;
const FATAL_TAKEN: u8 = 2;
const FATAL_RETIRED: u8 = 3;
/// Who owns `FATAL_DEV`: armed by `publish_crash_extent`, then taken by the fatal write or
/// retired by shutdown, whichever comes first.
static FATAL_STATE: AtomicU8 = AtomicU8::new(FATAL_NONE);
/// The armed controller, holding a strong count of its own so it outlives every other owner.
static FATAL_DEV: AtomicPtr<AnsShared> = AtomicPtr::new(core::ptr::null_mut());
/// The crash extent in store blocks, `start << CRASH_EXTENT_COUNT_BITS | count`; 0 when none.
static CRASH_EXTENT: AtomicU64 = AtomicU64::new(0);
const CRASH_EXTENT_COUNT_BITS: u32 = 8;
const CRASH_EXTENT_MAX_BLOCKS: u64 = (1 << CRASH_EXTENT_COUNT_BITS) - 1;
const _: () = assert!(makepad_os_core::crash_slot::CRASH_EXTENT_BLOCKS <= CRASH_EXTENT_MAX_BLOCKS);
/// How long the fatal path lets a lock holder on another CPU reach its park before it uses
/// the controller anyway.
const HOLDER_PARK_US: u64 = 1_000;

/// The controller, for this boot's one fatal write. Lock-free: a compare-exchange, bounded
/// waits for the hardware, never a wait on the lock.
fn try_acquire_fatal() -> Option<&'static mut Ans> {
    FATAL_STATE.compare_exchange(FATAL_ARMED, FATAL_TAKEN, Ordering::AcqRel, Ordering::Acquire).ok()?;
    // SAFETY: armed means this points at an `AnsShared` kept alive by the count
    // `publish_crash_extent` leaked; only `retire_fatal` gives it back, and it lost the state.
    let shared = unsafe { FATAL_DEV.load(Ordering::Acquire).as_ref() }?;
    let intact = shared.lock.try_acquire_fatal();
    if !intact {
        timer::delay_us(HOLDER_PARK_US);
    }
    // SAFETY: the lease above is taken once per boot. Every other CPU was told to park, and the
    // lock's holder, if any, is one of them or a frame of this CPU the fatal path never returns
    // to, so no other reference to the controller is used again.
    let ans = unsafe { &mut *shared.ans.get() };
    ans.take_over(intact);
    Some(ans)
}

/// Takes the controller back from the fatal path before shutdown. Refused once a fatal write
/// owns it: that path resets the machine.
fn retire_fatal() -> Result<(), HalError> {
    CRASH_EXTENT.store(0, Ordering::Release);
    match FATAL_STATE.compare_exchange(FATAL_ARMED, FATAL_RETIRED, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => {
            let shared = FATAL_DEV.swap(core::ptr::null_mut(), Ordering::AcqRel);
            if !shared.is_null() {
                // SAFETY: the count `publish_crash_extent` leaked with `Arc::into_raw`; winning
                // the state made it ours, and the fatal path can no longer take it.
                drop(unsafe { Arc::from_raw(shared) });
            }
            Ok(())
        }
        Err(FATAL_TAKEN) => Err(HalError::Io),
        Err(_) => Ok(()),
    }
}

/// Writes `data` (whole 4 KiB blocks) `slot_offset_blocks` blocks into the published crash
/// extent and flushes it. The writer `crash_harvest::capture` calls from the terminal path;
/// false when nothing is published, the range leaves the extent, or the disk refused.
pub fn fatal_write_crash_slot(slot_offset_blocks: u64, data: &[u8]) -> bool {
    let extent = CRASH_EXTENT.load(Ordering::Acquire);
    let (start, count) = (extent >> CRASH_EXTENT_COUNT_BITS, extent & CRASH_EXTENT_MAX_BLOCKS);
    let blocks = (data.len() / STORE_BLOCK_SIZE) as u64;
    if count == 0 || blocks == 0 || data.len() % STORE_BLOCK_SIZE != 0
        || slot_offset_blocks.checked_add(blocks).is_none_or(|end| end > count)
    {
        return false;
    }
    let Some(ans) = try_acquire_fatal() else { return false };
    ans.write_blocks(start + slot_offset_blocks, data).and_then(|()| ans.flush()).is_ok()
}
