// SPDX-License-Identifier: MIT OR Apache-2.0
//! R570 direct, unprivileged user channels. See gb202-gsp.md (USERD,
//! SET_PAGE_DIRECTORY) and gb202-compute-3d.md §§1.5–1.6. No host heap,
//! USERD, command stream, or user mapping enters the guest directory.
#![forbid(unsafe_code)]

use super::*;
use crate::gpu_exec::{exec::{Budget, GpuError, Fault, Teardown, MAX_UPDATE_BYTES}, DOMAIN_TEXTURE_POOL_BYTES};
use crate::transport::DmaChunks;
use crate::gsp_rpc::gb202::mmu_v3::PHYS_LIMIT;
use std::collections::BTreeSet;
use std::sync::{OnceLock, RwLock, atomic::{AtomicBool, AtomicU64, AtomicU8}};

type Result<T, E = GpuError> = std::result::Result<T, E>;
use crate::gpu_exec::gpu_error;

pub(crate) const BARRIER: u64 = VA_GR_SEM + crate::cmd::SEM_OFF_GRAPH_BARRIER;
pub(crate) const QMD: u64 = VA_GR_QMD;
pub(crate) const BANK: u64 = VA_GR_CBUF0;
pub(crate) const UPLOAD: u64 = VA_CE_STAGING;
pub(crate) const TEXTURES: u64 = 0x0040_0000;
const ZERO: u64 = 0x0050_0000;
const ZERO_BYTES: usize = 64 << 10;
const CODE: u64 = HEAP_VA_BASE;
pub(crate) const INDICES: u64 = 0x8000_0000;
const INDEX_END: u64 = 0xf000_0000;
// SM global address slots resolve only into this high window. All CPU
// command and shader addresses are below 4 GiB. See guest::check_compute.
pub(crate) const DATA: u64 = 128 << 30;
const DATA_END: u64 = SPARSE_VA_LIMIT;
const _: () = assert!(TEXTURES + DOMAIN_TEXTURE_POOL_BYTES as u64 <= ZERO
    && ZERO + ZERO_BYTES as u64 <= VA_FIXED_VRAM_START && UPLOAD + MAX_UPDATE_BYTES as u64 <= CODE);
const LAST_CHID: u32 = 2047;
const GUEST_HANDLES: u32 = 0x0001_0000;

fn lost() -> GpuError { GpuError::ContextLost(Fault::Lost) }

pub(super) struct Setup {
    slices: Vec<CtxSlice>,
    base: u64,
    bytes: u64,
    ce_engine: u32,
    ce_rl: u32,
    gr_rl: u32,
    method_bytes: u32,
}

impl Setup {
    pub(super) fn from_boot(fb: Bump, slices: Vec<CtxSlice>, ce_engine: u32,
        ce_rl: u32, gr_rl: u32, method_bytes: u32) -> Option<Self> {
        let base = fb.cursor.checked_next_multiple_of(PAGE as u64)?;
        let bytes = fb.limit.checked_sub(base)?;
        let needed = slices.iter().filter(|s| !s.spec.global).map(|s| s.spec.alloc_size).sum::<u64>();
        if needed == 0 || bytes < needed || ce_rl == gr_rl || ce_rl > 0x3fff || gr_rl > 0x3fff
            || !slices.iter().map(|s| s.spec.buffer_id).eq([0, 2, 3, 4, 5, 6, 9, 10]) {
            return None;
        }
        Some(Self { slices, base, bytes, ce_engine, ce_rl, gr_rl, method_bytes })
    }
}

const COPY: u8 = 1;
const GRAPHICS: u8 = 2;

struct Owner {
    root: u64,
    rm: Mutex<Option<OwnedRm>>,
    fault: OnceLock<Fault>,
    engines: AtomicU8,
    released: AtomicBool,
}

impl Owner {
    fn new(root: u64) -> Self {
        Self {
            root, rm: Mutex::new(Some(OwnedRm::new(CLIENT))),
            fault: OnceLock::new(), engines: AtomicU8::new(0), released: AtomicBool::new(false),
        }
    }

    fn with_rpc<'a,T: NvTransport, R>(&self, rpc: &mut GspRpcChannel<'a,T>,
        run: impl for<'r> FnOnce(&mut Objects<'r,'a,T>) -> Result<R, NvError>) -> Result<R, NvError> {
        let mut rm = self.rm.lock().map_err(|_| NvError::NoDevice)?;
        rm.as_mut().ok_or(NvError::NoDevice)?.with_rpc(rpc, run)
    }

    fn release<T: NvTransport>(&self, device: &Device<'_,T>) -> Result<(), NvError> {
        if self.released.load(Ordering::Acquire) { return Ok(()); }
        // Consumed once. A failed disable or UNSET must never be retried
        // from a shortened RM live list as though the first succeeded.
        let mut rm = self.rm.lock().map_err(|_| NvError::NoDevice)?.take().ok_or(NvError::NoDevice)?;
        let mut rpc = device.gsp.rpc_mut();
        rm.release(&mut rpc)?;
        // The global post-RC cleanup protocol can tolerate a rejected
        // disable during unload. That is not proof this pair is idle.
        let global_rc = rpc.rc_faulted;
        drop(rpc);
        device.flush(self.root)?;
        if global_rc { return Err(NvError::Mmu("guest release after unclassified fault")); }
        self.released.store(true, Ordering::Release);
        Ok(())
    }
}

struct Arena {
    next: u32,
    live: BTreeMap<u32, Arc<Owner>>,
    retired: BTreeMap<u32, u8>,
    fb: VramAllocator,
}

impl Arena {
    fn next_chid(&mut self) -> Result<u32> {
        // The RC wire has no generation tag. Rotate through the full
        // hardware range before ever reusing a retired channel number.
        let first = FIRST_HW_CHID + 1;
        let chid = (self.next..=LAST_CHID).chain(first..self.next)
            .find(|n| !self.live.contains_key(n)).ok_or(GpuError::OutOfMemory)?;
        self.next = if chid == LAST_CHID { first } else { chid + 1 };
        Ok(chid)
    }

    fn route(&self, ce: u32, rc: crate::gsp_rpc::ChannelFault) -> bool {
        let bit = if rc.engine == ce { COPY } else if rc.engine == NV2080_ENGINE_TYPE_GR0 { GRAPHICS } else { return false; };
        let old = self.retired.get(&rc.chid).is_some_and(|mask| mask & bit != 0);
        let Some(owner) = self.live.get(&rc.chid) else {
            // Delayed notice for an already-disabled pair. It cannot
            // refer to the desktop, which never uses a guest CHID.
            return old;
        };
        if owner.engines.load(Ordering::Acquire) & bit == 0 { return old; }
        // After CHID reuse the generation cannot be identified. Fail
        // closed on that private pair, never attribute stale VA details.
        let fault = if old { Fault::Lost } else { rc.mmu_va.map_or(Fault::Engine(rc.xid), |va| Fault::Mmu { va }) };
        let _ = owner.fault.set(fault);
        true
    }
}

// One per booted device. The owner closes admission and waits for current
// driver operations before unloading RM. No guest operation takes a host
// adapter/display lock. Only GSP exchanges and BAR0 TLB invalidations serialize.
pub(crate) struct Device<'a, T: NvTransport> {
    tx: &'a T,
    gsp: Gsp<'a, T>,
    setup: Setup,
    timeout: u32,
    online: RwLock<bool>,
    failed: Arc<AtomicBool>,
    invalidate: Mutex<()>,
    arena: Arc<Mutex<Arena>>,
    quarantine: Mutex<Vec<Box<Session<'a,T>>>>,
}

impl<'a, T: NvTransport> Device<'a, T> {
    pub(super) fn new(tx: &'a T, gsp: &Gsp<'a, T>, setup: Setup, cfg: &NvConfig) -> Arc<Self> {
        let fb = VramAllocator::new(setup.bytes);
        let arena = Arc::new(Mutex::new(Arena {
            next: FIRST_HW_CHID + 1, live: BTreeMap::new(), retired: BTreeMap::new(), fb,
        }));
        let routes = arena.clone();
        let ce = setup.ce_engine;
        let failed = Arc::new(AtomicBool::new(false));
        let fatal = failed.clone();
        gsp.rpc_mut().guest_rc = Some(Box::new(move |report| {
            if report.is_some_and(|rc| routes.lock().is_ok_and(|a| a.route(ce, rc))) { return true; }
            fatal.store(true, Ordering::Release);
            false
        }));
        Arc::new(Self {
            tx, gsp: Gsp(gsp.0.clone()), setup, timeout: cfg.rpc_timeout_ms,
            online: RwLock::new(true), failed, invalidate: Mutex::new(()),
            arena, quarantine: Mutex::default(),
        })
    }

    pub(super) fn stop(&self) -> Result<(), NvError> {
        let mut online = self.online.write().unwrap_or_else(|e| e.into_inner());
        if !*online { return Ok(()); }
        *online = false;
        // Parent DEVICE and CLIENT cannot be freed before their guest
        // children. The exclusive gate also covers a worker still opening.
        let owners = self.arena.lock().map_err(|_| NvError::NoDevice)?.live.clone();
        let mut result = Ok(());
        for owner in owners.values() { result = result.and(owner.release(self)); }
        result
    }

    pub(super) fn fail(&self) { self.failed.store(true, Ordering::Release); }

    pub(crate) fn healthy(&self) -> bool {
        !self.failed.load(Ordering::Acquire) && self.online.try_read().is_ok_and(|v| *v)
    }

    pub(super) fn flush(&self, root: u64) -> Result<(), NvError> {
        let _turn = self.invalidate.lock().map_err(|_| NvError::Mmu("GB202 invalidate interrupted"))?;
        flush_tlb(self.tx, root, None)
    }

    fn enter(&self) -> Result<std::sync::RwLockReadGuard<'_, bool>> {
        let gate = self.online.read().map_err(|_| lost())?;
        if !*gate || self.failed.load(Ordering::Acquire) { return Err(lost()); }
        Ok(gate)
    }

    pub(crate) fn open(self: &Arc<Self>, cap: u64, used: Arc<AtomicU64>) -> Result<Queue<'a,T>> {
        let gate = self.enter()?;
        let mut session = Session::new(self, Charge { cap, used, own: 0 })?;
        let result = session.bind(self).and_then(|_| {
            if session.owner.fault.get().is_some() { return Err(NvError::Mmu("guest channel failed during initialization")); }
            Ok(())
        });
        drop(gate);
        let mut queue = Queue { device: self.clone(), session: Some(Box::new(session)) };
        if let Err(e) = result {
            // A lost allocation response can hide an object from the live
            // RM list. Never make its backing or channel number available.
            if !matches!(e, NvError::GspRpc { .. }) && queue.channel_fault().is_none() {
                queue.inner_mut().uncertain = true;
            }
            queue.close();
            return Err(gpu_error(e));
        }
        Ok(queue)
    }
}

struct Charge {
    cap: u64,
    used: Arc<AtomicU64>,
    own: u64,
}

impl Charge {
    fn reserve(&mut self, n: u64) -> Result<()> {
        self.used.try_update(Ordering::AcqRel, Ordering::Acquire, |v| v.checked_add(n).filter(|&v| v <= self.cap))
            .map_err(|_| GpuError::BudgetExceeded)?;
        self.own += n;
        Ok(())
    }

    fn give_back(&mut self, n: u64) {
        self.own -= n;
        self.used.fetch_sub(n, Ordering::AcqRel);
    }
}

impl Drop for Charge {
    fn drop(&mut self) { self.give_back(self.own); }
}

type Read = Box<dyn Fn(u64, &mut [u8]) -> bool + Send>;
type Write = Box<dyn Fn(u64, &[u8]) -> bool + Send>;
pub(crate) type Pinned = (Vec<u64>, Read, Write);
type Provider = Box<dyn FnMut(u64) -> Option<Pinned> + Send>;

enum Backing<'a,T: NvTransport> {
    Dma(DmaChunks<'a,T>),
    Pins { read: Read, write: Write },
}

struct Mapping<'a,T: NvTransport> {
    backing: Backing<'a,T>,
    runs: Vec<(u64, usize)>,
    bytes: u64,
}

struct Session<'a,T: NvTransport> {
    chid: u32,
    owner: Arc<Owner>,
    pt: SparsePageTables<'a,T>,
    ce: RingChannel<'a,T>,
    gr: RingChannel<'a,T>,
    qmd: DmaBuf<'a,T>,
    bank: DmaBuf<'a,T>,
    upload: DmaBuf<'a,T>,
    textures: DmaBuf<'a,T>,
    _zero: DmaBuf<'a,T>,
    fb: Vec<u64>,
    slices: Vec<CtxSlice>,
    code: Bump,
    data: VramAllocator,
    mappings: BTreeMap<u64, Mapping<'a,T>>,
    idle: BTreeSet<(u64, u64)>,
    reusable: u64,
    indices: Vec<(u64, DmaChunks<'a,T>)>,
    index_bytes: u64,
    provider: Option<Provider>,
    provider_fault: Option<Arc<AtomicBool>>,
    uncertain: bool,
    charge: Charge,
}

fn dma<T: NvTransport>(tx: &T, n: usize) -> Result<DmaBuf<'_,T>, NvError> {
    let buf = DmaBuf::new(tx, n, 0)?;
    if buf.len() != n { return Err(NvError::DmaOutOfMemory); }
    buf.fill(0, n, 0)?;
    buf.sync()?;
    Ok(buf)
}

fn ring<T: NvTransport>(tx: &T, method_cap: usize, token: u32, copy: bool) -> Result<RingChannel<'_,T>, NvError> {
    let (push, va_push, va_sem) = if copy { (CE_PUSH_BYTES, VA_CE_PUSH, VA_CE_SEM) }
        else { (GR_PUSH_BYTES, VA_GR_PUSH, VA_GR_SEM) };
    Ok(RingChannel {
        ring: dma(tx, PAGE)?, push: dma(tx, push)?, userd: dma(tx, PAGE)?, sem: Arc::new(dma(tx, PAGE)?),
        inst: dma(tx, PAGE)?, _mthd: dma(tx, method_cap)?, notify_irq: false, token,
        gp_put: 0, pb_put: 0, seq: 0, in_flight: VecDeque::new(), va_push, va_sem,
    })
}

impl<'a,T: NvTransport> Session<'a,T> {
    fn new(device: &Device<'a,T>, mut charge: Charge) -> Result<Self> {
        let tx = device.tx;
        let setup = &device.setup;
        let method_cap = method_buffer_capacity(setup.method_bytes).map_err(gpu_error)?;
        let mut slices = setup.slices.clone();
        let image = slices.iter().filter(|s| !s.spec.global).map(|s| s.spec.alloc_size).sum::<u64>();
        let fixed = 2 * (4 * PAGE + method_cap) + CE_PUSH_BYTES + GR_PUSH_BYTES + ZERO_BYTES
            + crate::DOMAIN_QMD_RING_BYTES + crate::DOMAIN_CBUF0_RING_BYTES + MAX_UPDATE_BYTES + DOMAIN_TEXTURE_POOL_BYTES;
        charge.reserve(fixed as u64 + image)?;
        let mut pt = SparsePageTables::new(tx).map_err(gpu_error)?;
        let mut ce = ring(tx, method_cap, 0, true).map_err(gpu_error)?;
        let mut gr = ring(tx, method_cap, 0, false).map_err(gpu_error)?;
        let qmd = dma(tx, crate::DOMAIN_QMD_RING_BYTES).map_err(gpu_error)?;
        let bank = dma(tx, crate::DOMAIN_CBUF0_RING_BYTES).map_err(gpu_error)?;
        let upload = dma(tx, MAX_UPDATE_BYTES).map_err(gpu_error)?;
        let textures = dma(tx, DOMAIN_TEXTURE_POOL_BYTES).map_err(gpu_error)?;
        let zero = dma(tx, ZERO_BYTES).map_err(gpu_error)?;
        crate::gsp_boot::validate_dma(&tx.pci_desc(), [
            &ce.ring, &ce.push, &ce.inst, &ce.userd, &ce._mthd, &*ce.sem,
            &gr.ring, &gr.push, &gr.inst, &gr.userd, &gr._mthd, &*gr.sem,
            &qmd, &bank, &upload, &textures, &zero,
        ].into_iter()).map_err(gpu_error)?;
        // USERD, RAMFC and method buffers are addressed only by RM using
        // physical descriptors. No shader-visible aliases are necessary.
        for (va, buf) in [
            (VA_CE_RING, &ce.ring), (VA_CE_PUSH, &ce.push), (VA_CE_SEM, &*ce.sem),
            (VA_GR_RING, &gr.ring), (VA_GR_PUSH, &gr.push), (VA_GR_SEM, &*gr.sem),
            (QMD, &qmd), (BANK, &bank), (UPLOAD, &upload), (TEXTURES, &textures), (ZERO, &zero),
        ] {
            pt.map(va, buf.dma(), buf.len(), Aperture::Coherent).map_err(gpu_error)?;
        }
        let mut arena = device.arena.lock().map_err(|_| lost())?;
        let chid = arena.next_chid()?;
        let off = arena.fb.alloc_extent(image, PAGE as u64).ok_or(GpuError::OutOfMemory)?;
        let mut at = setup.base + off;
        let init = (|| {
            for s in &mut slices {
                let ap = if !s.spec.global {
                    s.phys = at;
                    at += s.spec.alloc_size;
                    Aperture::Vram // private, only until the initial CE zero
                } else if s.spec.ro { Aperture::VramPrivRo } else { Aperture::VramPrivRw };
                pt.map(s.va, s.phys, s.spec.alloc_size as usize, ap).map_err(gpu_error)?;
            }
            charge.reserve(pt.table_bytes())?;
            pt.sync().map_err(gpu_error)
        })();
        if let Err(e) = init { arena.fb.free(off); return Err(e); }
        let owner = Arc::new(Owner::new(pt.root_dma()));
        arena.live.insert(chid, owner.clone());
        ce.token = work_submit_token(setup.ce_rl, chid);
        gr.token = work_submit_token(setup.gr_rl, chid);
        Ok(Self {
            chid, owner, pt, ce, gr, qmd, bank, upload, textures, _zero: zero,
            fb: vec![off], slices, code: Bump { cursor: CODE, limit: INDICES },
            data: VramAllocator::new(DATA_END - DATA), mappings: BTreeMap::new(), indices: Vec::new(),
            idle: BTreeSet::new(), reusable: 0,
            index_bytes: 0, provider: None, provider_fault: None, uncertain: false, charge,
        })
    }

    fn bind(&mut self, device: &Device<'a,T>) -> Result<(), NvError> {
        let setup = &device.setup;
        let base = GUEST_HANDLES + 32 * self.chid;
        let vas = base + VASPACE;
        let direct = ChannelParent::Device { device: DEVICE, vaspace: vas };
        let backing = |c: &RingChannel<'_,T>| ChannelMemory {
            instance: c.inst.dma(), userd: c.userd.dma(), methods: c._mthd.dma(), method_bytes: setup.method_bytes,
        };
        let root = self.pt.root_dma();
        self.owner.with_rpc(&mut device.gsp.rpc_mut(), |rm| {
            rm.bind_vaspace(DEVICE, vas, root, (VA_BASE, VA_SIZE))?;
            device.flush(root)?;
            for (handle, buf) in [
                (MEM_CE_RING, &self.ce.ring), (MEM_CE_PUSH, &self.ce.push), (MEM_CE_USERD, &self.ce.userd),
                (MEM_GR_RING, &self.gr.ring), (MEM_GR_PUSH, &self.gr.push), (MEM_GR_USERD, &self.gr.userd),
            ] {
                rm.register_memory(DEVICE, base + handle, MemoryList::System, buf.dma(), buf.len())?;
            }
            let ch = base + CE_CHANNEL;
            let response = rm.alloc(DEVICE, ch, Allocation::ChannelPinned {
                memory: backing(&self.ce), ring_va: VA_CE_RING, parent: direct,
                engine_type: setup.ce_engine, hw_chid: self.chid, admin: false,
            })?;
            if response.len() != 368 { return Err(NvError::FirmwareBad("guest COPY channel reply")); }
            self.owner.engines.store(COPY, Ordering::Release);
            rm.bind_channel(ch, setup.ce_engine)?;
            rm.schedule(ch)?;
            rm.alloc(ch, base + CE_OBJ, Allocation::CopyEngine { engine_type: setup.ce_engine })?;
            Ok(())
        })?;
        let mut pb = PushBuf::new();
        pb.set_object(SUBCH_COPY, BLACKWELL_DMA_COPY_B);
        for s in self.slices.iter().filter(|s| !s.spec.global) {
            ce::ce_memset32(&mut pb, s.va, 0, (s.spec.alloc_size / 4) as u32);
        }
        self.copy_sync(device, pb)?;
        for s in self.slices.iter().filter(|s| !s.spec.global) {
            self.pt.remap_aperture(s.va, s.spec.alloc_size as usize, Aperture::VramPrivRw)?;
        }
        self.pt.sync()?;
        device.flush(root)?;
        let entries = user_entries(&self.slices);
        self.owner.with_rpc(&mut device.gsp.rpc_mut(), |rm| {
            let ch = base + GR_CHANNEL;
            let response = rm.alloc(DEVICE, ch, Allocation::ChannelPinned {
                memory: backing(&self.gr), ring_va: VA_GR_RING, parent: direct,
                engine_type: NV2080_ENGINE_TYPE_GR0, hw_chid: self.chid, admin: false,
            })?;
            if response.len() != 368 { return Err(NvError::FirmwareBad("guest GR channel reply")); }
            self.owner.engines.store(COPY | GRAPHICS, Ordering::Release);
            rm.promote_ctx_multi(SUBDEVICE, NV2080_ENGINE_TYPE_GR0, self.chid, ch, &entries)?;
            rm.bind_channel(ch, NV2080_ENGINE_TYPE_GR0)?;
            rm.schedule(ch)?;
            rm.alloc(ch, base + GR_COMPUTE, Allocation::Compute)?;
            rm.alloc(ch, base + GR_3D, Allocation::ThreeD)?;
            Ok(())
        })?;
        let pb = init_gr(GpuPtr(ZERO))?;
        let seq = self.gr.try_submit(device.tx, pb)?.ok_or(NvError::Mmu("guest GR init"))?;
        self.gr.wait_hw(device.tx, None, &mut || Ok(()), seq, device.timeout, "guest GR init")
    }

    fn copy_sync(&mut self, device: &Device<'a,T>, pb: PushBuf) -> Result<(), NvError> {
        let seq = self.ce.try_submit(device.tx, pb)?.ok_or(NvError::Mmu("guest COPY init"))?;
        self.ce.wait_hw(device.tx, None, &mut || Ok(()), seq, device.timeout, "guest COPY init")
    }

    fn unbind(&mut self, device: &Device<'a,T>) -> Result<(), NvError> {
        let _gate = device.online.read().map_err(|_| NvError::NoDevice)?;
        if !*_gate {
            return if self.owner.released.load(Ordering::Acquire) { Ok(()) } else { Err(NvError::NoDevice) };
        }
        // GPU-visible fences alone never authorize reuse. Both channels
        // must be disabled and freed, their directory unset, then all MMU
        // caches invalidated before any pin, DMA, chid or VRAM is released.
        let mut drain = Ok(());
        for ring in [&mut self.ce, &mut self.gr] {
            if self.owner.fault.get().is_some() { break; }
            if let Err(e) = ring.wait_hw(device.tx, None, &mut || Ok(()), ring.seq, device.timeout, "guest drain") {
                drain = Err(e);
            }
        }
        self.owner.release(device)?;
        drain?;
        if self.uncertain { return Err(NvError::Mmu("uncertain guest ownership")); }
        let mut arena = device.arena.lock().map_err(|_| NvError::NoDevice)?;
        arena.live.remove(&self.chid);
        *arena.retired.entry(self.chid).or_default() |= self.owner.engines.load(Ordering::Acquire);
        for &off in &self.fb { arena.fb.free(off); }
        Ok(())
    }
}

pub(crate) struct Queue<'a,T: NvTransport> {
    device: Arc<Device<'a,T>>,
    session: Option<Box<Session<'a,T>>>,
}

impl<'a,T: NvTransport> Queue<'a,T> {
    fn inner(&self) -> &Session<'a,T> { self.session.as_deref().expect("live guest") }
    fn inner_mut(&mut self) -> &mut Session<'a,T> { self.session.as_deref_mut().expect("live guest") }

    pub(crate) fn budget(&self) -> Budget {
        let charge = &self.inner().charge;
        Budget { cap: charge.cap, used: charge.own - self.inner().reusable }
    }

    pub(crate) fn close(&mut self) -> Teardown {
        let Some(mut s) = self.session.take() else { return Teardown::default() };
        let bytes = s.charge.own;
        if let Err(e) = s.unbind(&self.device) {
            eprintln!("GB202 guest channel {} quarantined after {e}", s.chid);
            self.device.fail();
            if let Some(flag) = &s.provider_fault { flag.store(true, Ordering::Release); }
            let pinned = s.mappings.values().filter(|m| matches!(m.backing, Backing::Pins { .. }))
                .map(|m| m.bytes).sum::<u64>();
            self.device.quarantine.lock().unwrap_or_else(|e| e.into_inner()).push(s);
            return Teardown { reclaimed_bytes: 0, quarantined_bytes: bytes + pinned };
        }
        Teardown { reclaimed_bytes: bytes, quarantined_bytes: 0 }
    }
}

impl<T: NvTransport> Drop for Queue<'_,T> {
    fn drop(&mut self) { self.close(); }
}

impl<'a,T: NvTransport> Session<'a,T> {
    fn flush(&mut self, device: &Device<'a,T>) -> Result<()> {
        self.pt.sync().and_then(|_| device.flush(self.pt.root_dma())).map_err(|_| lost())
    }

    fn import(&mut self, device: &Device<'a,T>, va: u64, len: u64, bytes: u64, shared: bool) -> Result<()> {
        let tables = self.pt.extra_table_bytes(va, bytes).map_err(gpu_error)?;
        let cost = tables + if shared { 0 } else { bytes };
        self.charge.reserve(cost)?;
        let mut spans: Vec<(u64, usize)> = Vec::new();
        let mut make = || -> Result<Backing<'a,T>> {
            if shared {
                let (pages, read, write) = self.provider.as_mut().and_then(|take| take(len))
                    .ok_or(GpuError::InvalidHandle)?;
                if pages.len() as u64 != bytes / PAGE as u64 { return Err(GpuError::InvalidHandle); }
                let pci = device.tx.pci_desc();
                for pa in pages {
                    if pa >= PHYS_LIMIT || crate::gsp_boot::dma_end(&pci, pa, PAGE).is_err() {
                        return Err(GpuError::InvalidAlignment);
                    }
                    // These buffers have only physical descriptors and
                    // so are absent from the PTE alias checks below.
                    if [&self.ce.userd, &self.ce.inst, &self.ce._mthd, &self.gr.userd, &self.gr.inst, &self.gr._mthd]
                        .iter().any(|b| (b.dma()..b.dma() + b.len() as u64).contains(&pa)) {
                        return Err(GpuError::InvalidHandle);
                    }
                    if let Some((start, n)) = spans.last_mut() {
                        if *start + *n as u64 == pa { *n += PAGE; continue; }
                    }
                    spans.try_reserve(1).map_err(|_| GpuError::OutOfMemory)?;
                    spans.push((pa, PAGE));
                }
                Ok(Backing::Pins { read, write })
            } else {
                let data = DmaChunks::staging(device.tx, bytes as usize).map_err(gpu_error)?;
                spans.extend(data.segments().map(|(_, p)| (p.dma(), p.len())));
                Ok(Backing::Dma(data))
            }
        };
        let backing = match make() {
            Ok(b) => b,
            Err(e) => { self.charge.give_back(cost); return Err(e); }
        };
        // Retain every backing before the first PTE write. A partial mapping
        // or failed invalidate must not drop a pin or allow another submit.
        self.mappings.insert(va, Mapping { backing, bytes, runs: Vec::new() });
        let mut cur = va;
        for (pa, n) in spans {
            self.pt.map(cur, pa, n, Aperture::Coherent).map_err(|_| lost())?;
            self.mappings.get_mut(&va).expect("held").runs.push((cur, n));
            cur += n as u64;
        }
        self.flush(device)
    }

    fn allocate(&mut self, device: &Device<'a,T>, len: u64, align: u64, visible: bool) -> Result<u64> {
        if len == 0 || len > DATA_END - DATA { return Err(GpuError::OutOfBounds); }
        if !align.is_power_of_two() || align > DATA { return Err(GpuError::InvalidAlignment); }
        let bytes = len.next_multiple_of(PAGE as u64);
        let align = align.max(PAGE as u64);
        let shared = visible && self.provider.is_some();
        if !shared {
            if let Some(&(size, va)) = self.idle.range((bytes, 0)..).find(|&&(_, v)| v % align == 0) {
                let Backing::Dma(dma) = &self.mappings[&va].backing else { return Err(lost()); };
                dma.zero(bytes as usize).map_err(|_| lost())?;
                self.idle.remove(&(size, va));
                self.reusable -= size;
                return Ok(va);
            }
        }
        let off = self.data.alloc_extent(bytes, align).ok_or(GpuError::OutOfMemory)?;
        let va = DATA + off;
        if let Err(e) = self.import(device, va, len, bytes, shared) {
            if !self.mappings.contains_key(&va) { self.data.free(off); }
            return Err(e);
        }
        Ok(va)
    }

    fn recycle(&mut self, device: &Device<'a,T>, va: u64) -> Result<()> {
        let m = self.mappings.get(&va).ok_or_else(lost)?;
        if matches!(m.backing, Backing::Dma(_)) {
            // A GPU-visible fence can only authorize reuse inside this VM.
            if !self.idle.insert((m.bytes, va)) { return Err(lost()); }
            self.reusable += m.bytes;
        } else {
            // These pins belong to a PAL pool scoped to this VM. Only
            // release the mapping after the hardware translation is gone.
            for &(at, n) in &m.runs { self.pt.unmap(at, n).map_err(|_| lost())?; }
            self.flush(device)?;
            self.mappings.remove(&va);
            self.data.free(va - DATA);
        }
        Ok(())
    }

    fn grow_indices(&mut self, device: &Device<'a,T>, bytes: u64) -> Result<()> {
        if bytes <= self.index_bytes { return Ok(()); }
        if bytes > INDEX_END - INDICES { return Err(GpuError::OutOfBounds); }
        let new_len = bytes.next_multiple_of(PAGE as u64);
        let va = INDICES + self.index_bytes;
        let n = new_len - self.index_bytes;
        let cost = n + self.pt.extra_table_bytes(va, n).map_err(gpu_error)?;
        self.charge.reserve(cost)?;
        let dma = match DmaChunks::staging(device.tx, n as usize) {
            Ok(d) => d,
            Err(e) => { self.charge.give_back(cost); return Err(gpu_error(e)); }
        };
        self.indices.push((self.index_bytes, dma));
        for (offset, p) in self.indices.last().expect("held").1.segments() {
            self.pt.map(va + offset, p.dma(), p.len(), Aperture::Coherent).map_err(|_| lost())?;
        }
        self.flush(device)?;
        self.index_bytes = new_len;
        Ok(())
    }

    fn program(&mut self, device: &Device<'a,T>, code: &[u8]) -> Result<GpuPtr> {
        if code.is_empty() || code.len() as u64 > INDICES - CODE - ICACHE_GUARD_BYTES {
            return Err(GpuError::OutOfBounds);
        }
        let len = (code.len() as u64 + ICACHE_GUARD_BYTES).next_multiple_of(PAGE as u64);
        let mut next = Bump { cursor: self.code.cursor, limit: self.code.limit };
        let va = next.alloc(len, ICACHE_GUARD_BYTES).map_err(gpu_error)?;
        let cost = len + self.pt.extra_table_bytes(va, len).map_err(gpu_error)?;
        self.charge.reserve(cost)?;
        let Some(off) = device.arena.lock().map_err(|_| lost())?.fb.alloc_extent(len, PAGE as u64) else {
            self.charge.give_back(cost);
            return Err(GpuError::OutOfMemory);
        };
        self.fb.push(off);
        self.code = next;
        // A pipeline may be created while an accepted queue slice is
        // draining. Never reuse its upload bank, or change code permissions,
        // until both engines are idle. Only CE sees the writable image.
        for ring in [&mut self.ce, &mut self.gr] {
            ring.wait_hw(device.tx, None, &mut || Ok(()), ring.seq, device.timeout, "guest code upload")
                .map_err(|_| lost())?;
        }
        self.pt.map(va, device.setup.base + off, len as usize, Aperture::Vram).map_err(|_| lost())?;
        self.flush(device)?;
        let mut pb = PushBuf::new();
        ce::ce_memset32(&mut pb, va, 0, (len / 4) as u32);
        self.copy_sync(device, pb).map_err(|_| lost())?;
        for (i, chunk) in code.chunks(MAX_UPDATE_BYTES).enumerate() {
            publish(&self.upload, 0, chunk)?;
            let mut pb = PushBuf::new();
            ce::ce_copy(&mut pb, UPLOAD, va + (i * MAX_UPDATE_BYTES) as u64, chunk.len() as u64);
            self.copy_sync(device, pb).map_err(|_| lost())?;
        }
        self.pt.remap_aperture(va, len as usize, Aperture::VramRo).map_err(|_| lost())?;
        self.flush(device)?;
        Ok(GpuPtr(va))
    }
}

fn publish<T: NvTransport>(dst: &DmaBuf<'_,T>, at: usize, bytes: &[u8]) -> Result<()> {
    if !bytes.is_empty() {
        dst.write(at, bytes).and_then(|_| dst.sync_range(at, bytes.len())).map_err(|_| lost())?;
    }
    Ok(())
}

pub(crate) struct Submission {
    pub methods: PushBuf,
    pub copy: bool,
    pub graphics: bool,
    pub qmds: Vec<u8>,
    pub banks: Vec<u8>,
    pub upload: Vec<u8>,
    pub headers: Vec<u8>,
    pub samplers: Vec<u8>,
}

impl<'a,T: NvTransport> Queue<'a,T> {
    pub(crate) fn provider(&mut self, take: Provider, fault: Arc<AtomicBool>) {
        let s = self.inner_mut();
        s.provider = Some(take);
        s.provider_fault = Some(fault);
    }

    pub(crate) fn fault(&self) {
        if let Some(f) = &self.inner().provider_fault { f.store(true, Ordering::Release); }
    }

    pub(crate) fn channel_fault(&self) -> Option<Fault> { self.inner().owner.fault.get().copied() }

    pub(crate) fn reserve_host(&mut self, n: u64) -> Result<()> { self.inner_mut().charge.reserve(n) }
    pub(crate) fn release_host(&mut self, n: u64) { self.inner_mut().charge.give_back(n); }

    pub(crate) fn allocate(&mut self, len: u64, align: u64, visible: bool) -> Result<u64> {
        let device = self.device.clone();
        let _gate = device.enter()?;
        self.inner_mut().allocate(&device, len, align, visible)
    }

    pub(crate) fn recycle(&mut self, va: u64) -> Result<()> {
        let device = self.device.clone();
        let _gate = device.enter()?;
        self.inner_mut().recycle(&device, va)
    }

    pub(crate) fn read(&self, va: u64, off: u64, dst: &mut [u8]) -> Result<()> {
        let m = self.inner().mappings.get(&va).ok_or(GpuError::InvalidHandle)?;
        if off.checked_add(dst.len() as u64).is_none_or(|n| n > m.bytes) { return Err(GpuError::OutOfBounds); }
        match &m.backing {
            Backing::Dma(dma) => dma.read(off as usize, dst).map_err(gpu_error),
            Backing::Pins { read, .. } => read(off, dst).then_some(()).ok_or_else(lost),
        }
    }

    pub(crate) fn write(&self, va: u64, off: u64, data: &[u8]) -> Result<()> {
        let m = self.inner().mappings.get(&va).ok_or(GpuError::InvalidHandle)?;
        if off.checked_add(data.len() as u64).is_none_or(|n| n > m.bytes) { return Err(GpuError::OutOfBounds); }
        match &m.backing {
            Backing::Dma(dma) => dma.write(off as usize, data).map_err(gpu_error),
            Backing::Pins { write, .. } => write(off, data).then_some(()).ok_or_else(lost),
        }
    }

    pub(crate) fn reserve_indices(&mut self, bytes: u64) -> Result<()> {
        let device = self.device.clone();
        let _gate = device.enter()?;
        self.inner_mut().grow_indices(&device, bytes)
    }

    pub(crate) fn index_write(&self, at: u64, bytes: &[u8]) -> Result<()> {
        let s = self.inner();
        if at.checked_add(bytes.len() as u64).is_none_or(|n| n > s.index_bytes) { return Err(GpuError::OutOfBounds); }
        // Every call is a single page or part thereof. Growth happens
        // only at a page boundary between draw submissions.
        let end = s.indices.partition_point(|(start, _)| *start <= at);
        let (start, dma) = s.indices[..end].last().ok_or_else(lost)?;
        dma.write((at - start) as usize, bytes).map_err(gpu_error)
    }

    pub(crate) fn program(&mut self, code: &[u8]) -> Result<GpuPtr> {
        let device = self.device.clone();
        let _gate = device.enter()?;
        self.inner_mut().program(&device, code)
    }

    pub(crate) fn ready(&mut self) -> Result<bool> {
        let device = self.device.clone();
        let _gate = device.enter()?;
        match device.gsp.0.link.try_lock() {
            Ok(mut link) => {
                if link.fault.is_some() { return Err(lost()); }
                let rpc = link.guard.as_mut().ok_or_else(lost)?.rpc_mut();
                if rpc.rc_faulted { return Err(lost()); }
                // The shared GSP receiver may be drained by either the
                // desktop or this worker. Preserve every unowned error
                // for the display driver, including during idle scanout.
                if let Err(e) = self.inner().owner.with_rpc(rpc, |rm| rm.check_channel_events()) {
                    link.fault = Some(e);
                    device.fail();
                    return Err(lost());
                }
            }
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(TryLockError::Poisoned(_)) => return Err(lost()),
        }
        if let Some(f) = self.channel_fault() { return Err(GpuError::ContextLost(f)); }
        let s = self.inner_mut();
        let mut ready = true;
        for ring in [&mut s.ce, &mut s.gr] {
            let done = ring.reclaim_finished();
            if done > ring.seq { return Err(lost()); }
            ready &= done == ring.seq;
        }
        Ok(ready)
    }

    pub(crate) fn submit(&mut self, job: Submission) -> Result<()> {
        let device = self.device.clone();
        let _gate = device.enter()?;
        if let Some(f) = self.channel_fault() { return Err(GpuError::ContextLost(f)); }
        let s = self.inner_mut();
        publish(&s.qmd, 0, &job.qmds)?;
        publish(&s.bank, 0, &job.banks)?;
        publish(&s.upload, 0, &job.upload)?;
        publish(&s.textures, 0, &job.headers)?;
        publish(&s.textures, crate::gpu_exec::TSC_OFFSET, &job.samplers)?;
        let mut pb = PushBuf::new();
        if job.graphics { Push3d::new(&mut pb).invalidate_shader_caches(); }
        pb.words.extend(job.methods.words);
        let (ring, subch) = if job.copy {
            (&mut s.ce, SUBCH_COPY)
        } else if job.graphics {
            pb.inc(SUBCH_3D, NVCE97_FLUSH_PENDING_WRITES, &[0]);
            (&mut s.gr, SUBCH_3D)
        } else {
            (&mut s.gr, SUBCH_COMPUTE)
        };
        push_membar(&mut pb, subch, true);
        ring.try_submit(device.tx, pb).map_err(|_| lost())?.ok_or_else(lost)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_reuse_never_discloses_a_previous_fault_address() {
        let first = FIRST_HW_CHID + 1;
        let mut arena = Arena {
            next: LAST_CHID, live: BTreeMap::new(), retired: BTreeMap::from([(first, COPY)]),
            fb: VramAllocator::new(PAGE as u64),
        };
        assert_eq!(arena.next_chid().unwrap(), LAST_CHID);
        assert_eq!(arena.next_chid().unwrap(), first);
        let report = |engine, chid| crate::gsp_rpc::ChannelFault { engine, chid, xid: 32, mmu_va: Some(DATA) };
        assert!(!arena.route(13, report(13, FIRST_HW_CHID)));
        assert!(arena.route(13, report(13, first)));
        let current = Arc::new(Owner::new(0));
        arena.live.insert(first, current.clone());
        assert!(!arena.route(13, report(NV2080_ENGINE_TYPE_GR0, first)));
        assert!(arena.route(13, report(13, first)));
        assert_eq!(current.fault.get(), None);
        current.engines.store(COPY, Ordering::Release);
        assert!(arena.route(13, report(13, first)));
        assert_eq!(current.fault.get(), Some(&Fault::Lost));
    }
}
