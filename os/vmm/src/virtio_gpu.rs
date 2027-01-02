//! VirtIO-GPU device shared by the control and cursor queues. The transport owns
//! the descriptor chains until their (possibly out-of-order) completions arrive.
//! Wire definitions and limits follow os/docs/hw/vmm/{virtio-gpu-pci,venus-wire}.md.

use crate::fast_hash::{FastMap, FastSet};
use crate::{GuestMemory, VmFrames, VmmError};
use makepad_os_core::hv::HvSharedFrame;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

const VIRGL: u64 = 1;
const EDID: u64 = 1 << 1;
const RESOURCE_BLOB: u64 = 1 << 3;
const CONTEXT_INIT: u64 = 1 << 4;
const ALIGNMENT: u64 = 1 << 5;
pub const FEATURES: u64 = VIRGL | EDID | RESOURCE_BLOB | CONTEXT_INIT | ALIGNMENT;
pub use makepad_os_core::hv::SHARED_FRAME_BAR_SIZE as SHM_SIZE;
pub const BLOB_ALIGNMENT: u32 = 4096;
/// Native Apple Stage-2 frame size. x86 nested paging uses one page per pin.
pub const FRAME_SIZE: u64 = 16 << 10;
const MAX_SUBMIT: usize = 4 << 20;
pub const MAX_REQUEST: usize = 32 + MAX_SUBMIT;
const MAX_SG_ENTRIES: usize = 65536;
const MAX_RESOURCES: usize = 65536;
const MAX_CONTEXTS: usize = 256;
const MAX_PENDING: usize = 1024;
/// Copies of commands which wait for others. All descriptors of a hostile
/// queue may name the same large request.
const MAX_PARKED: usize = 64 << 20;
const MAX_DIMENSION: u32 = 16384;
const FENCE: u32 = 1;
const INFO_RING_IDX: u32 = 2;
const OK: u32 = 0x1100;
const VENUS: u32 = 4;

/// One virtual monitor. Its preferred timing must fit a base-block EDID DTD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

impl Default for DisplayMode {
    fn default() -> Self {
        Self { width: 1280, height: 720, refresh_hz: 60 }
    }
}

impl DisplayMode {
    // Multiples of 100 on both axes give an exact clock in 10 kHz units
    // at every integral refresh rate, including on odd-sized windows.
    fn totals(self) -> (u32, u32) {
        ((self.width + 80).next_multiple_of(100), (self.height + 20).next_multiple_of(100))
    }

    /// Keep each axis within 64..=4095 and the refresh within 30..=240 Hz,
    /// reducing refresh when the requested timing exceeds 655.35 MHz.
    pub fn clamped(width: u32, height: u32, refresh_hz: u32) -> Self {
        // The DTD has 12-bit active dimensions and a 16-bit pixel clock.
        let mut mode = Self { width: width.clamp(64, 4095), height: height.clamp(64, 4095), refresh_hz };
        let (h, v) = mode.totals();
        let max_hz = u32::from(u16::MAX) / (h * v / 10_000);
        mode.refresh_hz = refresh_hz.clamp(30, max_hz.min(240));
        mode
    }

    fn edid(self) -> [u8; 128] {
        let mut edid = [0; 128];
        edid[..8].copy_from_slice(&makepad_os_core::edid::EDID_HEADER);
        edid[8..10].copy_from_slice(&((13u16 << 10) | (11 << 5) | 16).to_be_bytes());
        edid[16..25].copy_from_slice(&[1, 36, 1, 4, 0xA5, 32, 18, 120, 2]);
        edid[38..54].fill(1);
        let (h, v) = self.totals();
        let clock = (h * v / 10_000 * self.refresh_hz) as u16;
        edid[54..56].copy_from_slice(&clock.to_le_bytes());
        for (at, active, blank) in [(56, self.width, h - self.width), (59, self.height, v - self.height)] {
            edid[at] = active as u8;
            edid[at + 1] = blank as u8;
            edid[at + 2] = ((active >> 8) << 4 | (blank >> 8)) as u8;
        }
        // Front porch and sync (16/32 pixels, 3/5 lines), size and sync flags.
        edid[62..72].copy_from_slice(&[16, 32, 0x35, 0, 64, 180, 0x10, 0, 0, 0x1E]);
        edid[75] = 0xFC;
        edid[77..90].copy_from_slice(b"Makepad GPU\n ");
        edid[93] = 0x10;
        edid[111] = 0x10;
        edid[127] = edid[..127].iter().fold(0u8, |sum, &byte| sum.wrapping_sub(byte));
        edid
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuError {
    Unspecified,
    OutOfMemory,
    InvalidScanout,
    InvalidResource,
    InvalidContext,
    InvalidParameter,
    ContextLost,
}
use GpuError::*;
type Result<T> = std::result::Result<T, GpuError>;

impl GpuError {
    fn code(self) -> u32 {
        match self {
            Unspecified | ContextLost => 0x1200,
            OutOfMemory => 0x1201,
            InvalidScanout => 0x1202,
            InvalidResource => 0x1203,
            InvalidContext => 0x1204,
            InvalidParameter => 0x1205,
        }
    }
}

const CHUNK: u64 = 64 * 1024;
pub(crate) const PAGE: u64 = BLOB_ALIGNMENT as u64;

// Each mappable page has its own exclusive, stable, page-aligned extent.
// Growing a Vec of ordinary words would also expose adjacent heap data.
#[repr(C, align(4096))]
struct BlobPage([AtomicU32; BLOB_ALIGNMENT as usize / 4]);
const _: () = assert!(align_of::<BlobPage>() == PAGE as usize && size_of::<BlobPage>() == PAGE as usize);

/// One owner for a scatter list of exclusive host frames. The frame records
/// and atomic views remain stable until the last clone of the blob is gone.
pub trait PinnedFrames: Send + Sync {
    fn count(&self) -> usize;
    fn frame(&self, index: usize) -> (&HvSharedFrame, &[AtomicU32]);
}

struct Pins {
    frames: Box<dyn PinnedFrames>,
    granule: u64,
}

struct Storage {
    pinned: Option<Pins>,
    chunks: Vec<OnceLock<Box<[BlobPage]>>>,
    // Non-mappable images can end in a partial page. Charge only actual bytes.
    tail: OnceLock<Box<[AtomicU32]>>,
    size: u64,
    charged: OnceLock<Arc<AtomicU64>>,
}

impl Drop for Storage {
    fn drop(&mut self) {
        if let Some(total) = self.charged.get().filter(|_| self.pinned.is_none()) {
            total.fetch_sub(self.size, Ordering::Relaxed);
        }
    }
}

/// Shared words, never a borrowed slice of guest memory. Ring atomics and
/// partial MMIO accesses operate on the very same storage. Commit fresh
/// zeroed chunks on demand so reserving the aperture does not fault it all in.
#[derive(Clone)]
pub struct SharedBlob(Arc<Storage>);

/// A live view of the visible rectangle. Offset points at its first pixel,
/// damage is [x, y, width, height] relative to that pixel. The guest may
/// continue writing the storage, even while the compositor holds a frame.
#[derive(Clone)]
pub struct ScanoutFrame {
    pub resource_id: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub offset: u64,
    pub format: u32,
    pub damage: [u32; 4],
    pub blob: SharedBlob,
    pub flush_seq: u64,
    pub is_blob_scanout: bool,
}

/// Called inline on the device thread. Publish to a non-blocking mailbox.
/// Never wait for the compositor or re-enter the VM from either callback.
pub trait ScanoutSink: Send + Sync {
    fn present(&self, frame: ScanoutFrame);
    fn blank(&self);
}

fn reserve(total: &AtomicU64, cap: u64, bytes: u64) -> Result<()> {
    total.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(bytes).filter(|&v| v <= cap))
        .map(|_| ()).map_err(|_| OutOfMemory)
}

impl SharedBlob {
    pub fn new(size: u64) -> Result<Self> {
        if size == 0 { return Err(InvalidParameter) }
        let count = usize::try_from((size - size % PAGE).div_ceil(CHUNK)).map_err(|_| OutOfMemory)?;
        let mut chunks = Vec::new();
        chunks.try_reserve_exact(count).map_err(|_| OutOfMemory)?;
        chunks.resize_with(count, OnceLock::new);
        Ok(Self(Arc::new(Storage { pinned: None, chunks, tail: OnceLock::new(), size, charged: OnceLock::new() })))
    }

    pub fn pinned(frames: impl PinnedFrames + 'static) -> Result<Self> {
        let count = frames.count();
        if count == 0 { return Err(InvalidParameter) }
        let granule = frames.frame(0).0.len;
        if !matches!(granule, PAGE | FRAME_SIZE) { return Err(InvalidParameter) }
        let size = (count as u64).checked_mul(granule).filter(|&size| size <= SHM_SIZE).ok_or(InvalidParameter)?;
        for i in 0..count {
            let (pin, words) = frames.frame(i);
            if pin.len != granule || words.len() != (granule / 4) as usize {
                return Err(InvalidParameter)
            }
        }
        Ok(Self(Arc::new(Storage {
            pinned: Some(Pins { frames: Box::new(frames), granule }),
            chunks: Vec::new(), tail: OnceLock::new(), size, charged: OnceLock::new(),
        })))
    }

    pub(crate) fn granule(&self) -> Option<u64> { self.0.pinned.as_ref().map(|pins| pins.granule) }

    pub fn frame(&self, offset: u64) -> Result<&HvSharedFrame> {
        let pins = self.0.pinned.as_ref().ok_or(InvalidResource)?;
        if offset % pins.granule != 0 || offset >= self.len() { return Err(InvalidParameter) }
        Ok(pins.frames.frame((offset / pins.granule) as usize).0)
    }

    pub fn len(&self) -> u64 { self.0.size }

    // A renderer ring or reply stream can outlive RESOURCE_UNREF. Keep the
    // charge until the last reference dies and refuse cross-VM aliases.
    fn charge(&self, total: &Arc<AtomicU64>, cap: u64) -> Result<()> {
        // The frame pool owns the physical charge even between uses.
        let bytes = if self.0.pinned.is_some() { 0 } else { self.len() };
        if self.0.charged.get().is_none() {
            reserve(total, cap, bytes)?;
            if self.0.charged.set(total.clone()).is_err() { total.fetch_sub(bytes, Ordering::Relaxed); }
        }
        if !self.0.charged.get().is_some_and(|owner| Arc::ptr_eq(owner, total)) { return Err(InvalidResource) }
        Ok(())
    }

    /// Full, aligned host page for a mapper. Keep a blob clone alive until
    /// translations have been removed and the shootdown has completed.
    pub fn page(&self, offset: u64) -> Result<&[AtomicU32]> {
        if offset % PAGE != 0 || offset.checked_add(PAGE).is_none_or(|end| end > self.len()) {
            return Err(InvalidParameter)
        }
        if let Some(pins) = &self.0.pinned {
            let words = pins.frames.frame((offset / pins.granule) as usize).1;
            let first = ((offset % pins.granule) / 4) as usize;
            return words.get(first..first + PAGE as usize / 4).ok_or(InvalidResource)
        }
        let chunk = offset / CHUNK;
        let slot = self.0.chunks.get(chunk as usize).ok_or(InvalidParameter)?;
        let pages = if let Some(pages) = slot.get() { pages } else {
            let count = ((self.len() - chunk * CHUNK).min(CHUNK) / PAGE) as usize;
            let mut pages = Vec::new();
            pages.try_reserve_exact(count).map_err(|_| OutOfMemory)?;
            pages.resize_with(count, || BlobPage([const { AtomicU32::new(0) }; BLOB_ALIGNMENT as usize / 4]));
            slot.get_or_init(|| pages.into_boxed_slice())
        };
        Ok(&pages[((offset % CHUNK) / PAGE) as usize].0)
    }

    fn words(&self, offset: u64) -> Result<&[AtomicU32]> {
        let base = offset - offset % PAGE;
        if self.len() - base >= PAGE { return self.page(base) }
        if let Some(words) = self.0.tail.get() { return Ok(words) }
        let count = (self.len() % PAGE).div_ceil(4) as usize;
        let mut words = Vec::new();
        words.try_reserve_exact(count).map_err(|_| OutOfMemory)?;
        words.resize_with(count, || AtomicU32::new(0));
        Ok(self.0.tail.get_or_init(|| words.into_boxed_slice()))
    }

    pub fn word(&self, offset: u64) -> Result<&AtomicU32> {
        if offset & 3 != 0 || offset.checked_add(4).is_none_or(|end| end > self.len()) {
            return Err(InvalidParameter)
        }
        Ok(&self.words(offset)?[((offset % PAGE) / 4) as usize])
    }

    fn visit(&self, offset: u64, len: usize, mut f: impl FnMut(&AtomicU32, usize, usize, usize)) -> Result<()> {
        if offset.checked_add(len as u64).is_none_or(|end| end > self.len()) { return Err(InvalidParameter) }
        let mut done = 0;
        while done < len {
            let at = offset + done as u64;
            let mut first = (at & 3) as usize;
            for word in &self.words(at)?[((at % PAGE) / 4) as usize..] {
                let bytes = (4 - first).min(len - done);
                f(word, first, done, bytes);
                done += bytes;
                first = 0;
                if done == len { break }
            }
        }
        Ok(())
    }

    pub fn read(&self, offset: u64, dst: &mut [u8]) -> Result<()> {
        self.visit(offset, dst.len(), |word, first, done, n| {
            let bytes = word.load(Ordering::SeqCst).to_le_bytes();
            dst[done..done + n].copy_from_slice(&bytes[first..first + n]);
        })
    }

    pub fn write(&self, offset: u64, src: &[u8]) -> Result<()> {
        self.visit(offset, src.len(), |word, first, done, n| {
            let merge = |old: u32| {
                let mut bytes = old.to_le_bytes();
                bytes[first..first + n].copy_from_slice(&src[done..done + n]);
                u32::from_le_bytes(bytes)
            };
            if n == 4 {
                word.store(merge(0), Ordering::SeqCst);
            } else {
                let _ = word.try_update(Ordering::SeqCst, Ordering::SeqCst, |v| Some(merge(v)));
            }
        })
    }
}

/// One backend per VM. All handles are opaque and local to this instance.
pub trait VirtioGpuBackend: Send {
    fn create_context(&mut self, ctx: u32) -> Result<()>;
    fn destroy_context(&mut self, ctx: u32);
    fn create_blob(&mut self, ctx: u32, resource: u32, blob: u64, size: u64) -> Result<SharedBlob>;
    fn unref(&mut self, ctx: u32, resource: u32);
    /// Return false to defer a fenced command until a cumulative completion.
    /// An unfenced command which returns false holds back every later command
    /// that depends on its context until `barrier_passed`.
    fn submit_3d(&mut self, ctx: u32, ring: u8, fence: Option<u64>, cs: &[u8]) -> Result<bool>;
    /// Whether the last unfenced command of this context is done. Never waits.
    fn barrier_passed(&mut self, _ctx: u32) -> bool { true }
    /// Drive the renderer and return retired (context, ring, fence) triples.
    fn service(&mut self) -> Vec<(u32, u8, u64)> { Vec::new() }
    fn lost_contexts(&mut self) -> Vec<u32> { Vec::new() }
    /// The device gives up a context, which the guest may still destroy. Run
    /// nothing more for it, and let its guest see the loss.
    fn fail_context(&mut self, _ctx: u32) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum CacheMode {
    Cached = 1,
    Uncached = 2,
    WriteCombining = 3,
}

/// A checked guest-physical range and its offset within the BAR4 aperture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShmSlot {
    pub gpa: u64,
    pub offset: u64,
    pub len: u64,
}

impl ShmSlot {
    fn base(self, granule: u64) -> Result<u64> {
        let base = self.gpa.checked_sub(self.offset).ok_or(InvalidParameter)?;
        if self.len == 0 || self.len % granule != 0 || self.offset % granule != 0
            || self.offset.checked_add(self.len).is_none_or(|end| end > SHM_SIZE)
            || base < 2 * SHM_SIZE || base % SHM_SIZE != 0 || self.gpa.checked_add(self.len).is_none()
        {
            return Err(InvalidParameter)
        }
        Ok(base)
    }

    /// Validate a complete mapping before any leaf is visible to the guest.
    pub(crate) fn check(self, blob: &SharedBlob, granule: u64) -> Result<u64> {
        let base = self.base(granule)?;
        if self.len != blob.len() || blob.granule().ok_or(InvalidResource)? != granule { return Err(InvalidParameter) }
        Ok(base)
    }
}

/// Install only non-executable RW translations at the returned cacheability,
/// using [`SharedBlob::page`] for each page. A failed map must roll back any
/// partial installation. The GPU retains the backing through shootdown.
/// Unmap must clear every translation. Shootdown must wait for all vCPUs to
/// discard stale entries before returning, including during reset and teardown.
pub trait ShmMapper: Send {
    /// A clone-bound mapper cannot be moved to another VM even before use.
    fn owner(&self) -> Option<&Arc<dyn VmFrames>> { None }
    fn map(&mut self, slot: ShmSlot, memory: &SharedBlob) -> Result<CacheMode>;
    fn unmap(&mut self, slot: ShmSlot);
    fn shootdown(&mut self);
}

/// One clone's fixed x86 BAR4. IMPORT verifies each pin and installs one
/// WB, RW, XN leaf. REVOKE waits for every vCPU's EPT/NPT invalidation.
pub(crate) struct X86Shm {
    pub vm: Arc<dyn VmFrames>,
    pub base: u64,
}

impl X86Shm {
    fn revoke(&self, gpa: u64, len: u64) {
        if let Err(e) = self.vm.revoke(gpa, len) {
            // A failed shootdown keeps the pins live until VM destruction.
            self.vm.record_fault(match e { VmmError::Hv(rc) if rc < 0 => rc, _ => -5 });
        }
    }
}

impl ShmMapper for X86Shm {
    fn owner(&self) -> Option<&Arc<dyn VmFrames>> { Some(&self.vm) }

    fn map(&mut self, slot: ShmSlot, blob: &SharedBlob) -> Result<CacheMode> {
        if self.vm.faulted() { return Err(ContextLost) }
        if slot.check(blob, PAGE)? != self.base { return Err(InvalidParameter) }
        let install = |at| {
            let pin = blob.frame(at)?;
            if pin.len != PAGE || pin.token == 0 || pin.ipa != 0 || pin.pa == 0 || pin.pa % PAGE != 0
                || pin.host_va % PAGE != 0 || pin.host_va != blob.page(at)?.as_ptr() as u64
            {
                return Err(InvalidResource)
            }
            self.vm.import(slot.gpa + at, pin).map_err(|e| match e {
                VmmError::Hv(-12) => OutOfMemory,
                _ => InvalidResource,
            })
        };
        for at in (0..slot.len).step_by(PAGE as usize) {
            if let Err(error) = install(at) {
                if at != 0 { self.revoke(slot.gpa, at); }
                return Err(if self.vm.faulted() { ContextLost } else { error })
            }
        }
        Ok(CacheMode::Cached)
    }

    fn unmap(&mut self, slot: ShmSlot) {
        if slot.base(PAGE) != Ok(self.base) {
            self.vm.record_fault(-22);
            return
        }
        self.revoke(slot.gpa, slot.len);
    }
    fn shootdown(&mut self) {} // REVOKE is synchronous.
}

/// The VMM services every aperture access as MMIO. No translations to invalidate.
pub struct EmulatedShm;
impl ShmMapper for EmulatedShm {
    fn map(&mut self, _: ShmSlot, _: &SharedBlob) -> Result<CacheMode> { Ok(CacheMode::Cached) }
    fn unmap(&mut self, _: ShmSlot) {}
    fn shootdown(&mut self) {}
}

#[derive(Clone, Copy)]
struct Request<'a>(&'a [u8]);

impl<'a> Request<'a> {
    fn bytes(self, at: usize, size: usize) -> Result<&'a [u8]> {
        self.0.get(at..at.checked_add(size).ok_or(InvalidParameter)?).ok_or(InvalidParameter)
    }

    fn u32(self, at: usize) -> Result<u32> {
        Ok(u32::from_le_bytes(self.bytes(at, 4)?.try_into().map_err(|_| InvalidParameter)?))
    }

    fn u64(self, at: usize) -> Result<u64> {
        Ok(u64::from_le_bytes(self.bytes(at, 8)?.try_into().map_err(|_| InvalidParameter)?))
    }

    fn rect(self, width: u32, height: u32) -> Result<[u32; 4]> {
        let (x, y, w, h) = (self.u32(24)?, self.u32(28)?, self.u32(32)?, self.u32(36)?);
        if w == 0 || h == 0 || x.checked_add(w).is_none_or(|end| end > width)
            || y.checked_add(h).is_none_or(|end| end > height)
        {
            return Err(InvalidParameter)
        }
        Ok([x, y, w, h])
    }
}

fn put(out: &mut [u8], at: usize, value: u32) {
    out[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

#[derive(Clone, Copy, Default)]
struct Header {
    ctx: u32,
    flags: u32,
    fence: u64,
    ring: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Timeline {
    Legacy,
    Ring(u32, u8),
}

impl Header {
    fn decode(req: Request<'_>) -> Result<Self> {
        Ok(Self { ctx: req.u32(16)?, flags: req.u32(4)?, fence: req.u64(8)?, ring: req.u32(20)? as u8 })
    }

    fn timeline(self) -> Timeline {
        if self.flags & INFO_RING_IDX != 0 { Timeline::Ring(self.ctx, self.ring) } else { Timeline::Legacy }
    }

    fn response(self, code: u32, len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        put(&mut out, 0, code);
        if self.flags & FENCE != 0 {
            put(&mut out, 4, self.flags & (FENCE | INFO_RING_IDX));
            out[8..16].copy_from_slice(&self.fence.to_le_bytes());
            if self.flags & INFO_RING_IDX != 0 {
                put(&mut out, 16, self.ctx);
                out[20] = self.ring;
            }
        }
        out
    }
}

#[derive(Default)]
struct Backing {
    // Guest address and exclusive end offset in the logical backing store.
    entries: Vec<(u64, u64)>,
    len: u64,
}

impl Backing {
    fn decode(mem: &GuestMemory, req: Request<'_>, at: usize, count: u32) -> Result<Self> {
        let n = count as usize;
        if n > MAX_SG_ENTRIES { return Err(InvalidParameter) }
        let bytes = req.bytes(at, n.checked_mul(16).ok_or(InvalidParameter)?)?;
        let mut entries = Vec::with_capacity(n);
        let mut len = 0u64;
        for entry in bytes.chunks_exact(16).map(Request) {
            let (addr, size) = (entry.u64(0)?, u64::from(entry.u32(8)?));
            if size == 0 || addr.checked_add(size).is_none() || !mem.contains(addr, size) {
                return Err(InvalidParameter)
            }
            len = len.checked_add(size).ok_or(InvalidParameter)?;
            entries.push((addr, len));
        }
        Ok(Self { entries, len })
    }

    fn cost(&self) -> u64 {
        self.len + self.entries.len() as u64 * 16
    }

    /// Span lengths are checked before the first copy. A row can straddle any
    /// number of SG boundaries, including inside a pixel.
    fn copy(&self, mem: &mut GuestMemory, mut at: u64, data: &SharedBlob, mut pos: u64, len: u64, to_host: bool) -> Result<()> {
        let end = at.checked_add(len).ok_or(InvalidParameter)?;
        if end > self.len || pos.checked_add(len).is_none_or(|end| end > data.len()) {
            return Err(InvalidParameter)
        }
        let mut index = self.entries.partition_point(|&(_, end)| end <= at);
        let mut scratch = [0; 4096];
        while at < end {
            let (addr, limit) = self.entries[index];
            let base = if index == 0 { 0 } else { self.entries[index - 1].1 };
            let gpa = addr + (at - base);
            let n = (limit.min(end) - at).min(scratch.len() as u64) as usize;
            if to_host {
                mem.read_bytes(gpa, &mut scratch[..n]).map_err(|_| InvalidParameter)?;
                data.write(pos, &scratch[..n])?;
            } else {
                data.read(pos, &mut scratch[..n])?;
                mem.write_bytes(gpa, &scratch[..n]).map_err(|_| InvalidParameter)?;
            }
            at += n as u64;
            pos += n as u64;
            if at == limit { index += 1 }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Image,
    Guest,
    Host,
    HostGuest,
}

struct Resource {
    kind: Kind,
    owner: Option<u32>,
    image: Option<Image>,
    mappable: bool,
    mapping: Option<ShmSlot>,
    backing: Backing,
    data: SharedBlob,
}

#[derive(Clone, Copy)]
struct Image {
    width: u32,
    height: u32,
    format: u32,
    stride: u32,
    offset: u64,
}

struct Scanout {
    resource_id: u32,
    rect: [u32; 4],
}

fn image_size(width: u32, height: u32, format: u32) -> Result<u64> {
    if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height)
        || !matches!(format, 1..=4 | 67 | 68 | 121 | 134)
    {
        return Err(InvalidParameter)
    }
    Ok(u64::from(width) * u64::from(height) * 4)
}

struct Blob {
    id: u32,
    kind: Kind,
    mappable: bool,
    blob: u64,
    size: u64,
    backing: Backing,
}

impl Blob {
    fn decode(mem: &GuestMemory, req: Request<'_>, features: u64) -> Result<Self> {
        let flags = req.u32(32)?;
        let entries = req.u32(36)?;
        let blob = req.u64(40)?;
        let size = req.u64(48)?;
        let kind = match req.u32(28)? {
            1 if blob == 0 => Kind::Guest,
            2 if features & VIRGL != 0 && entries == 0 => Kind::Host,
            3 if features & VIRGL != 0 => Kind::HostGuest,
            _ => return Err(InvalidParameter),
        };
        let mappable = flags & 1 != 0;
        if flags & !7 != 0 || size == 0 || (mappable && kind != Kind::Host)
            || ((features & ALIGNMENT != 0 || mappable) && size % u64::from(BLOB_ALIGNMENT) != 0)
        {
            return Err(InvalidParameter)
        }
        let backing = Backing::decode(mem, req, 56, entries)?;
        if entries != 0 && backing.len < size { return Err(InvalidParameter) }
        Ok(Self { id: req.u32(24)?, kind, mappable, blob, size, backing })
    }
}

#[derive(Default)]
struct Context {
    lost: bool,
    attached: BTreeSet<u32>,
}

enum State {
    Ready(Vec<u8>),
    Wait,
    /// The command itself is in `VirtioGpu::parked`.
    Parked,
}

struct Pending {
    queue: u16,
    head: u16,
    header: Header,
    state: State,
}

/// What the control stream orders. A command waits for every earlier parked
/// command with which it shares a key, and for nothing else.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Context(u32),
    Resource(u32),
    Scanout,
    Cursor,
}

impl Key {
    /// Linux names no context when it maps or closes a resource, so the
    /// resource alone must order these behind its creation.
    fn all(h: Header, req: Request<'_>) -> [Option<Self>; 2] {
        let op = req.u32(0).unwrap_or(0);
        let at = match op {
            0x0101 | 0x0102 | 0x0106 | 0x0107 | 0x010C | 0x0202 | 0x0203 | 0x0208 | 0x0209 => Some(24),
            0x0104 | 0x0300 => Some(40),
            0x0103 | 0x010D => Some(44),
            0x0105 => Some(48),
            0x0205 | 0x0206 => Some(56),
            _ => None,
        };
        let resource = at.and_then(|at| req.u32(at).ok()).filter(|&id| id != 0).map(Self::Resource);
        let stream = match op {
            0x0103 | 0x010D => Some(Self::Scanout),
            0x0300 | 0x0301 => Some(Self::Cursor),
            // Only the context key cancels these, before the guest reuses its ID.
            0x0202 | 0x0203 | 0x0205..=0x0207 => Some(Self::Context(h.ctx)),
            0x010C if req.u32(28) != Ok(1) => Some(Self::Context(h.ctx)), // not guest memory
            _ => None,
        };
        [stream, resource]
    }
}

enum Step {
    /// Not yet run, behind an earlier command.
    Request(Vec<u8>),
    /// An unfenced submission which the backend has taken but not finished.
    Submitted,
}

struct Parked {
    queue: u16,
    head: u16,
    header: Header,
    features: u64,
    keys: [Option<Key>; 2],
    step: Step,
}

impl Parked {
    fn len(&self) -> usize { if let Step::Request(data) = &self.step { data.len() } else { 0 } }
}

type Completion = (u16, u16, Vec<u8>);

pub struct VirtioGpu {
    backend: Box<dyn VirtioGpuBackend>,
    mapper: Box<dyn ShmMapper>,
    // Reset clears guest state but cannot change which VM owns the backend
    // and its frame provider. A clone must receive an unused endpoint.
    pristine: bool,
    shm_base: u64,
    // Offset -> resource id. Ranges never overlap.
    mappings: BTreeMap<u64, u32>,
    resources: FastMap<u32, Resource>,
    contexts: FastMap<u32, Context>,
    budget: u64,
    host_bytes: Arc<AtomicU64>,
    display_mode: DisplayMode,
    scanout: Option<Scanout>,
    sink: Option<Arc<dyn ScanoutSink>>,
    flush_seq: u64,
    cursor: u32,
    cursor_pos: (u32, u32),
    hot_spot: (u32, u32),
    // Fenced commands, in fence order on each timeline.
    pending: BTreeMap<Timeline, VecDeque<Pending>>,
    // In submission order. At most one for each descriptor of the queues.
    parked: Vec<Parked>,
    // The keys of `parked`.
    held: FastSet<Key>,
    completed: Vec<Completion>,
}

impl VirtioGpu {
    pub fn new(backend: Box<dyn VirtioGpuBackend>, mapper: Box<dyn ShmMapper>) -> Self {
        Self::with_budget(backend, mapper, SHM_SIZE)
    }

    /// The VM budget charges host storage, attached guest bytes and SG metadata.
    pub fn with_budget(backend: Box<dyn VirtioGpuBackend>, mapper: Box<dyn ShmMapper>, budget: u64) -> Self {
        Self::with_shared_budget(backend, mapper, budget, Arc::default())
    }

    /// The frame allocator and GPU context charge this same counter for
    /// pinned and device-private pages, including pages awaiting retirement.
    pub fn with_shared_budget(backend: Box<dyn VirtioGpuBackend>, mapper: Box<dyn ShmMapper>,
        budget: u64, host_bytes: Arc<AtomicU64>) -> Self {
        Self {
            backend, mapper, budget, host_bytes, pristine: true, shm_base: u64::MAX,
            mappings: BTreeMap::new(), resources: FastMap::default(), contexts: FastMap::default(),
            display_mode: DisplayMode::default(), scanout: None, sink: None, flush_seq: 0,
            cursor: 0, cursor_pos: (0, 0), hot_spot: (0, 0),
            pending: BTreeMap::new(), parked: Vec::new(), held: FastSet::default(), completed: Vec::new(),
        }
    }

    pub fn has_mappings(&self) -> bool { !self.mappings.is_empty() }

    pub(crate) fn is_pristine(&self) -> bool { self.pristine }

    pub(crate) fn frame_owner(&self) -> Option<&Arc<dyn VmFrames>> { self.mapper.owner() }

    pub fn display_mode(&self) -> DisplayMode { self.display_mode }

    /// Returns true if the transport must signal a display configuration change.
    pub fn set_display_mode(&mut self, width: u32, height: u32, refresh_hz: u32) -> bool {
        let mode = DisplayMode::clamped(width, height, refresh_hz);
        if self.display_mode == mode { return false }
        self.display_mode = mode;
        true
    }

    pub fn set_scanout_sink(&mut self, sink: Option<Arc<dyn ScanoutSink>>) {
        if let (Some(_), Some(old)) = (&self.scanout, &self.sink) { old.blank(); }
        self.sink = sink;
    }

    fn blank(&mut self) {
        self.scanout = None;
        if let Some(sink) = &self.sink { sink.blank(); }
    }

    fn set_scanout(&mut self, req: Request<'_>, blob: bool) -> Result<()> {
        if req.u32(40)? != 0 { return Err(InvalidScanout) }
        let resource_id = req.u32(44)?;
        if resource_id == 0 {
            self.blank();
            return Ok(())
        }
        let res = self.resources.get_mut(&resource_id).ok_or(InvalidResource)?;
        let image = if blob {
            if res.kind == Kind::Image { return Err(InvalidResource) }
            let (width, height, format) = (req.u32(48)?, req.u32(52)?, req.u32(56)?);
            image_size(width, height, format)?;
            let stride = req.u32(64)?;
            let offset = u64::from(req.u32(80)?);
            // Dimensions are bounded by MAX_DIMENSION and both byte fields are u32.
            if stride < width * 4 || offset + u64::from(height - 1) * u64::from(stride)
                + u64::from(width) * 4 > res.data.len()
            {
                return Err(InvalidParameter)
            }
            Image { width, height, format, stride, offset }
        } else {
            if res.kind != Kind::Image { return Err(InvalidResource) }
            res.image.ok_or(InvalidResource)?
        };
        let rect = req.rect(image.width, image.height)?;
        res.image = Some(image);
        self.scanout = Some(Scanout { resource_id, rect });
        Ok(())
    }

    fn flush(&mut self, req: Request<'_>) -> Result<()> {
        let resource_id = req.u32(40)?;
        let res = self.resources.get(&resource_id).ok_or(InvalidResource)?;
        let image = res.image.ok_or(InvalidParameter)?;
        let [x, y, w, h] = req.rect(image.width, image.height)?;
        let (Some(sink), Some(scanout)) = (&self.sink, &self.scanout) else { return Ok(()) };
        if scanout.resource_id != resource_id { return Ok(()) }
        // Both rectangles were checked against this image. Intersect in
        // resource coordinates, then translate into the scanout's space.
        let [sx, sy, width, height] = scanout.rect;
        let (left, top) = (x.max(sx), y.max(sy));
        let (right, bottom) = ((x + w).min(sx + width), (y + h).min(sy + height));
        if left >= right || top >= bottom { return Ok(()) }
        self.flush_seq = self.flush_seq.saturating_add(1);
        sink.present(ScanoutFrame {
            resource_id, width, height, stride: image.stride, format: image.format,
            offset: image.offset + u64::from(sy) * u64::from(image.stride) + u64::from(sx) * 4,
            damage: [left - sx, top - sy, right - left, bottom - top],
            blob: res.data.clone(), flush_seq: self.flush_seq, is_blob_scanout: res.kind != Kind::Image,
        });
        Ok(())
    }

    pub fn set_shm_base(&mut self, gpa: u64) {
        self.pristine = false;
        if !self.has_mappings() { self.shm_base = gpa; }
    }

    fn mapped(&self, offset: u64) -> Option<(&SharedBlob, u64)> {
        let (&start, id) = self.mappings.range(..=offset).next_back()?;
        Some((&self.resources.get(id)?.data, offset - start))
    }

    pub fn shm_read(&self, offset: u64, size: u8) -> u64 {
        let mut bytes = [0; 8];
        if let (Some((data, at)), Some(dst)) = (self.mapped(offset), bytes.get_mut(..size as usize)) {
            if data.read(at, dst).is_ok() { return u64::from_le_bytes(bytes) }
        }
        u64::MAX
    }

    pub fn shm_write(&self, offset: u64, size: u8, value: u64) {
        if let (Some((data, at)), Some(src)) = (self.mapped(offset), value.to_le_bytes().get(..size as usize)) {
            let _ = data.write(at, src);
        }
    }

    fn map(&mut self, id: u32, offset: u64) -> Result<CacheMode> {
        let res = self.resources.get(&id).ok_or(InvalidResource)?;
        if res.mapping.is_some() || !res.mappable || res.owner.is_none() { return Err(InvalidResource) }
        let end = offset.checked_add(res.data.len()).ok_or(InvalidParameter)?;
        if end > SHM_SIZE || offset % u64::from(BLOB_ALIGNMENT) != 0
            || self.shm_base.checked_add(end).is_none() || self.shm_base % u64::from(BLOB_ALIGNMENT) != 0
        {
            return Err(InvalidParameter)
        }
        if let Some((&start, other)) = self.mappings.range(..end).next_back() {
            if start + self.resources[other].data.len() > offset { return Err(InvalidParameter) }
        }
        let slot = ShmSlot { gpa: self.shm_base + offset, offset, len: res.data.len() };
        let mode = self.mapper.map(slot, &res.data)?;
        self.mappings.insert(offset, id);
        self.resources.get_mut(&id).ok_or(InvalidResource)?.mapping = Some(slot);
        Ok(mode)
    }

    fn unmap(&mut self, id: u32) -> Result<()> {
        let res = self.resources.get_mut(&id).ok_or(InvalidResource)?;
        let slot = res.mapping.take().ok_or(InvalidResource)?;
        self.mappings.remove(&slot.offset);
        self.mapper.unmap(slot);
        self.mapper.shootdown();
        if self.frame_owner().is_some_and(|vm| vm.faulted()) { return Err(ContextLost) }
        Ok(())
    }

    pub fn reset(&mut self) {
        if self.has_mappings() {
            self.mappings.clear();
            for slot in self.resources.values_mut().filter_map(|res| res.mapping.take()) {
                self.mapper.unmap(slot);
            }
            self.mapper.shootdown();
        }
        self.pending.clear();
        self.parked.clear();
        self.held.clear();
        self.completed.clear();
        for (id, res) in std::mem::take(&mut self.resources) {
            self.host_bytes.fetch_sub(res.backing.cost(), Ordering::Relaxed);
            if let Some(ctx) = res.owner { self.backend.unref(ctx, id); }
        }
        for (ctx, _) in std::mem::take(&mut self.contexts) { self.backend.destroy_context(ctx); }
        if self.scanout.is_some() { self.blank(); }
        self.cursor = 0;
        self.cursor_pos = (0, 0);
        self.hot_spot = (0, 0);
    }

    fn available(&self) -> u64 {
        self.budget.saturating_sub(self.host_bytes.load(Ordering::Relaxed))
    }

    fn check_resource(&self, id: u32, size: u64) -> Result<()> {
        if id == 0 || self.resources.contains_key(&id) { return Err(InvalidResource) }
        if self.resources.len() >= MAX_RESOURCES || size > self.available() {
            return Err(OutOfMemory)
        }
        Ok(())
    }

    fn context(&self, ctx: u32) -> Result<&Context> {
        let context = self.contexts.get(&ctx).ok_or(InvalidContext)?;
        if context.lost { return Err(ContextLost) }
        Ok(context)
    }

    fn create_blob(&mut self, ctx: u32, blob: Blob) -> Result<()> {
        let Blob { id, kind, mappable, blob, size, backing } = blob;
        if size > self.budget { return Err(OutOfMemory) }
        self.check_resource(id, if kind == Kind::Guest { size } else { 0 })?;
        let (owner, data) = if kind == Kind::Guest {
            (None, SharedBlob::new(size)?)
        } else {
            self.context(ctx)?;
            let data = self.backend.create_blob(ctx, id, blob, size)?;
            if data.len() != size {
                self.backend.unref(ctx, id);
                return Err(InvalidParameter)
            }
            (Some(ctx), data)
        };
        if let Err(error) = data.charge(&self.host_bytes, self.budget)
            .and_then(|_| reserve(&self.host_bytes, self.budget, backing.cost()))
        {
            if let Some(ctx) = owner { self.backend.unref(ctx, id); }
            return Err(error)
        }
        self.resources.insert(id, Resource {
            kind, owner, image: None, mappable, mapping: None, backing, data,
        });
        Ok(())
    }

    fn unref(&mut self, id: u32) -> Result<()> {
        if self.resources.get(&id).ok_or(InvalidResource)?.mapping.is_some() { return Err(InvalidResource) }
        let res = self.resources.remove(&id).ok_or(InvalidResource)?;
        if let Some(ctx) = res.owner { self.backend.unref(ctx, id); }
        self.host_bytes.fetch_sub(res.backing.cost(), Ordering::Relaxed);
        for ctx in self.contexts.values_mut() { ctx.attached.remove(&id); }
        if self.scanout.as_ref().is_some_and(|s| s.resource_id == id) { self.blank(); }
        if self.cursor == id { self.cursor = 0; }
        Ok(())
    }

    /// Descriptor ownership stays with the transport. Every request contributes
    /// exactly one completion to service(), even a command-level protocol error.
    pub fn request(&mut self, mem: &mut GuestMemory, queue: u16, head: u16, features: u64, data: &[u8]) {
        self.pristine = false;
        let req = Request(data);
        let Ok(header) = Header::decode(req) else {
            self.completed.push((queue, head, Header::default().response(InvalidParameter.code(), 24)));
            return
        };
        let timeline = header.timeline();
        let fenced = header.flags & FENCE != 0;
        let pending = self.pending.get(&timeline);
        let invalid = data.len() > MAX_REQUEST || header.flags & !(FENCE | INFO_RING_IDX) != 0
            || header.ring > 63 || (header.flags & INFO_RING_IDX != 0 && features & CONTEXT_INIT == 0)
            || (header.flags & INFO_RING_IDX == 0 && header.ring != 0);
        let mut item = Parked { queue, head, header, features, keys: Key::all(header, req), step: Step::Submitted };
        let state = if invalid {
            State::Ready(header.response(InvalidParameter.code(), 24))
        } else if fenced && pending.is_some_and(|p| p.len() >= MAX_PENDING) {
            State::Ready(header.response(OutOfMemory.code(), 24))
        } else if fenced && pending.and_then(|p| p.back()).is_some_and(|prev| prev.header.fence >= header.fence) {
            State::Ready(header.response(InvalidParameter.code(), 24))
        } else if !self.blocked(&item, req) {
            self.run(mem, &item, data)
        } else if self.parked.iter().map(Parked::len).sum::<usize>() + data.len() <= MAX_PARKED {
            item.step = Step::Request(data.to_vec());
            State::Parked
        } else if req.u32(0) == Ok(0x0207) {
            // Later commands may rely on this one, so it cannot just be dropped.
            self.fail_context(header.ctx);
            State::Ready(header.response(ContextLost.code(), 24))
        } else {
            State::Ready(header.response(OutOfMemory.code(), 24))
        };
        if matches!(state, State::Parked) { self.park(item); }
        if fenced {
            self.enqueue(timeline, Pending { queue, head, header, state });
        } else if let State::Ready(response) = state {
            self.completed.push((queue, head, response));
        }
    }

    fn run(&mut self, mem: &mut GuestMemory, item: &Parked, data: &[u8]) -> State {
        let header = item.header;
        match self.execute(mem, item.queue, item.features, header, Request(data)) {
            Ok(state) => state,
            Err(error) => {
                if error == ContextLost { self.fail_context(header.ctx); }
                State::Ready(header.response(error.code(), 24))
            }
        }
    }

    fn blocked(&self, item: &Parked, req: Request<'_>) -> bool {
        item.keys.iter().flatten().any(|key| self.held.contains(key))
            || (req.u32(0) == Ok(0x010C) && matches!(item.keys[0], Some(Key::Context(ctx)) if self.export_barrier(ctx)))
    }

    fn park(&mut self, item: Parked) {
        self.held.extend(item.keys.into_iter().flatten());
        self.parked.push(item);
    }

    /// One pass in submission order. A command can only wait for earlier ones.
    fn resume(&mut self, mem: &mut GuestMemory) {
        self.held.clear();
        for mut item in std::mem::take(&mut self.parked) {
            let state = match std::mem::replace(&mut item.step, Step::Submitted) {
                Step::Submitted if self.backend.barrier_passed(item.header.ctx) =>
                    State::Ready(item.header.response(OK, 24)),
                Step::Submitted => State::Parked,
                Step::Request(data) if self.blocked(&item, Request(&data)) => {
                    item.step = Step::Request(data);
                    State::Parked
                }
                Step::Request(data) => self.run(mem, &item, &data),
            };
            if matches!(state, State::Parked) { self.park(item) } else { self.finish(&item, state) }
        }
    }

    /// Give a command which has left `parked` its state.
    fn finish(&mut self, item: &Parked, state: State) {
        if item.header.flags & FENCE == 0 {
            if let State::Ready(response) = state { self.completed.push((item.queue, item.head, response)); }
            return
        }
        let timeline = item.header.timeline();
        let Some(mut pending) = self.pending.remove(&timeline) else { return };
        if let Some(slot) = pending.iter_mut().find(|p| (p.queue, p.head) == (item.queue, item.head)) { slot.state = state; }
        for item in pending { self.enqueue(timeline, item); }
    }

    fn enqueue(&mut self, timeline: Timeline, item: Pending) {
        if !self.pending.contains_key(&timeline) {
            if let State::Ready(response) = item.state {
                self.completed.push((item.queue, item.head, response));
                return
            }
        }
        self.pending.entry(timeline).or_default().push_back(item);
    }

    /// Whether a fenced CPU timeline wait of this context is still pending.
    fn export_barrier(&self, ctx: u32) -> bool {
        [Timeline::Ring(ctx, 0), Timeline::Legacy].into_iter()
            .filter_map(|key| self.pending.get(&key)).flatten()
            .any(|item| item.header.ctx == ctx && matches!(item.state, State::Wait))
    }

    fn fail_context(&mut self, ctx: u32) {
        if let Some(state) = self.contexts.get_mut(&ctx) {
            if !std::mem::replace(&mut state.lost, true) { self.backend.fail_context(ctx); }
        }
        self.retire(&[], &[ctx]);
        self.held.clear();
        for item in std::mem::take(&mut self.parked) {
            if item.keys[0] == Some(Key::Context(ctx)) {
                self.finish(&item, State::Ready(item.header.response(ContextLost.code(), 24)));
            } else {
                self.park(item);
            }
        }
    }

    // Visit each outstanding descriptor once per completion batch.
    fn retire(&mut self, completions: &[(u32, u8, u64)], lost: &[u32]) {
        if completions.is_empty() && lost.is_empty() { return }
        let mut retired = BTreeMap::new();
        for &(ctx, ring, fence) in completions {
            let last = retired.entry((ctx, ring)).or_insert(0);
            *last = fence.max(*last);
        }
        for (timeline, pending) in std::mem::take(&mut self.pending) {
            for mut item in pending {
                let h = item.header;
                item.state = match item.state {
                    State::Wait if lost.contains(&h.ctx) => State::Ready(h.response(ContextLost.code(), 24)),
                    State::Wait if retired.get(&(h.ctx, h.ring)).is_some_and(|&last| last >= h.fence) =>
                        State::Ready(h.response(OK, 24)),
                    state => state,
                };
                self.enqueue(timeline, item);
            }
        }
    }

    pub fn service(&mut self, mem: &mut GuestMemory) -> Vec<Completion> {
        let retired = self.backend.service();
        for ctx in self.backend.lost_contexts() { self.fail_context(ctx); }
        self.retire(&retired, &[]);
        self.resume(mem);
        std::mem::take(&mut self.completed)
    }

    fn execute(&mut self, mem: &mut GuestMemory, queue: u16, features: u64,
        h: Header, req: Request<'_>) -> Result<State>
    {
        let op = req.u32(0)?;
        let required = match op {
            0x0100 | 0x0201 => 24,
            0x0102 | 0x0106..=0x010A | 0x0202 | 0x0203 | 0x0207 | 0x0209 => 32,
            0x0101 | 0x0208 => 40,
            0x0103 | 0x0104 => 48,
            0x0105 | 0x010C | 0x0300 | 0x0301 => 56,
            0x0205 | 0x0206 => 72,
            0x010D | 0x0200 => 96,
            _ => return Err(InvalidParameter),
        };
        if req.0.len() < required || queue != u16::from(op >= 0x0300)
            || ((0x0200..=0x0207).contains(&op) && features & VIRGL == 0)
            || (matches!(op, 0x010C | 0x010D | 0x0208 | 0x0209) && features & RESOURCE_BLOB == 0)
        {
            return Err(InvalidParameter)
        }
        let ctx = h.ctx;
        match op {
            0x0100 => {
                let mut out = h.response(0x1101, 408);
                put(&mut out, 32, self.display_mode.width);
                put(&mut out, 36, self.display_mode.height);
                put(&mut out, 40, 1);
                return Ok(State::Ready(out))
            }
            0x0101 => {
                let (id, width, height) = (req.u32(24)?, req.u32(32)?, req.u32(36)?);
                let format = req.u32(28)?;
                let size = image_size(width, height, format)?;
                self.check_resource(id, size)?;
                let data = SharedBlob::new(size)?;
                data.charge(&self.host_bytes, self.budget)?;
                self.resources.insert(id, Resource {
                    kind: Kind::Image, owner: None, mappable: false, mapping: None,
                    image: Some(Image { width, height, format, stride: width * 4, offset: 0 }),
                    backing: Backing::default(), data,
                });
            }
            0x0102 => self.unref(req.u32(24)?)?,
            0x0103 | 0x010D => self.set_scanout(req, op == 0x010D)?,
            0x0104 => self.flush(req)?,
            0x0105 => {
                let res = self.resources.get(&req.u32(48)?).ok_or(InvalidResource)?;
                if res.kind != Kind::Image { return Err(InvalidResource) }
                let image = res.image.ok_or(InvalidResource)?;
                let [x, y, width, height] = req.rect(image.width, image.height)?;
                let offset = req.u64(40)?;
                let stride = u64::from(image.stride);
                let row = u64::from(width) * 4;
                let span = u64::from(height - 1) * stride + row;
                if offset.checked_add(span).is_none_or(|end| end > res.backing.len) {
                    return Err(InvalidParameter)
                }
                for i in 0..height {
                    let src = offset + u64::from(i) * stride;
                    let dst = u64::from(y + i) * stride + u64::from(x) * 4;
                    res.backing.copy(mem, src, &res.data, dst, row, true)?;
                }
            }
            0x0106 | 0x0107 => {
                let res = self.resources.get_mut(&req.u32(24)?).ok_or(InvalidResource)?;
                if op == 0x0106 {
                    if res.kind == Kind::Host || res.backing.len != 0 { return Err(InvalidResource) }
                    let backing = Backing::decode(mem, req, 32, req.u32(28)?)?;
                    if backing.len == 0 || (res.kind != Kind::Image && backing.len < res.data.len()) {
                        return Err(InvalidParameter)
                    }
                    reserve(&self.host_bytes, self.budget, backing.cost())?;
                    res.backing = backing;
                } else {
                    if res.backing.len == 0 { return Err(InvalidResource) }
                    self.host_bytes.fetch_sub(res.backing.cost(), Ordering::Relaxed);
                    res.backing = Backing::default();
                }
            }
            0x0108 => {
                if req.u32(24)? != 0 { return Err(InvalidParameter) }
                let mut out = h.response(0x1102, 40);
                put(&mut out, 24, VENUS);
                put(&mut out, 32, 160);
                return Ok(State::Ready(out))
            }
            0x0109 => {
                if req.u32(24)? != VENUS || req.u32(28)? != 0 { return Err(InvalidParameter) }
                let mut out = h.response(0x1103, 24 + 160);
                let cap = &mut out[24..];
                put(cap, 0, 1);
                put(cap, 4, 0x0040_1000); // Vulkan 1.1
                put(cap, 8, 1);
                put(cap, 12, 2);
                put(cap, 16, 1); // blob_id = 0
                for (i, bits) in crate::venus::extension_mask().into_iter().enumerate() {
                    put(cap, 20 + i * 4, bits);
                }
                put(cap, 148, 1); // allow_vk_wait_syncs
                put(cap, 152, 1); // supports_multiple_timelines
                return Ok(State::Ready(out))
            }
            0x010A => {
                if features & EDID == 0 { return Err(InvalidParameter) }
                if req.u32(24)? != 0 { return Err(InvalidScanout) }
                let mut out = h.response(0x1104, 1056);
                put(&mut out, 24, 128);
                out[32..160].copy_from_slice(&self.display_mode.edid());
                return Ok(State::Ready(out))
            }
            0x010C => {
                let blob = Blob::decode(mem, req, features)?;
                self.create_blob(ctx, blob)?;
            }
            0x0200 => {
                if ctx == 0 || self.contexts.contains_key(&ctx) { return Err(InvalidContext) }
                let init = req.u32(28)?;
                if req.u32(24)? > 64 || (init != 0 && (features & CONTEXT_INIT == 0 || init != VENUS)) {
                    return Err(InvalidParameter)
                }
                if self.contexts.len() >= MAX_CONTEXTS { return Err(OutOfMemory) }
                self.backend.create_context(ctx)?;
                self.contexts.insert(ctx, Context::default());
            }
            0x0201 => {
                self.contexts.remove(&ctx).ok_or(InvalidContext)?;
                self.fail_context(ctx);
                // Resource lifetimes are independent of context IDs, which
                // the guest may reuse immediately after destruction.
                for res in self.resources.values_mut() {
                    if res.owner == Some(ctx) { res.owner = None; }
                }
                self.backend.destroy_context(ctx);
            }
            0x0202 | 0x0203 => {
                self.context(ctx)?;
                let id = req.u32(24)?;
                let res = self.resources.get(&id).ok_or(InvalidResource)?;
                if matches!(res.kind, Kind::Host | Kind::HostGuest) && res.owner != Some(ctx) {
                    return Err(InvalidResource)
                }
                let state = self.contexts.get_mut(&ctx).ok_or(InvalidContext)?;
                if op == 0x0202 {
                    state.attached.insert(id);
                } else if !state.attached.remove(&id) {
                    return Err(InvalidResource)
                }
            }
            // This capset uses buffer blobs only. A 3D transfer describes one
            // byte range in a buffer and has no mip levels or image planes.
            0x0205 | 0x0206 => {
                let id = req.u32(56)?;
                let context = self.context(ctx)?;
                let res = self.resources.get(&id).ok_or(InvalidResource)?;
                if !matches!(res.kind, Kind::Guest | Kind::HostGuest)
                    || !(res.owner == Some(ctx) || context.attached.contains(&id))
                {
                    return Err(InvalidResource)
                }
                if req.u32(28)? != 0 || req.u32(32)? != 0 || req.u32(40)? != 1
                    || req.u32(44)? != 1 || req.u32(60)? != 0 || req.u32(36)? == 0
                {
                    return Err(InvalidParameter)
                }
                res.backing.copy(mem, req.u64(48)?, &res.data, req.u32(24)?.into(), req.u32(36)?.into(), op == 0x0205)?;
            }
            0x0207 => {
                self.context(ctx)?;
                let size = req.u32(24)? as usize;
                if size > MAX_SUBMIT { return Err(InvalidParameter) }
                let cs = req.bytes(32, size)?;
                let fence = (h.flags & FENCE != 0).then_some(h.fence);
                if !self.backend.submit_3d(ctx, h.ring, fence, cs)? {
                    return Ok(if fence.is_some() { State::Wait } else { State::Parked })
                }
            }
            0x0208 => {
                let mode = self.map(req.u32(24)?, req.u64(32)?)?;
                let mut out = h.response(0x1106, 32);
                put(&mut out, 24, mode as u32);
                return Ok(State::Ready(out))
            }
            0x0209 => self.unmap(req.u32(24)?)?,
            0x0300 | 0x0301 => {
                if req.u32(24)? != 0 { return Err(InvalidScanout) }
                if op == 0x0300 {
                    let id = req.u32(40)?;
                    let (x, y) = (req.u32(44)?, req.u32(48)?);
                    if id != 0 {
                        let res = self.resources.get(&id).ok_or(InvalidResource)?;
                        if !matches!(res.image, Some(Image { width: 64, height: 64, .. })) || x >= 64 || y >= 64 {
                            return Err(InvalidParameter)
                        }
                    }
                    self.cursor = id;
                    self.hot_spot = (x, y);
                }
                self.cursor_pos = (req.u32(28)?, req.u32(32)?);
            }
            _ => return Err(InvalidParameter),
        }
        Ok(State::Ready(h.response(OK, 24)))
    }
}

impl Drop for VirtioGpu {
    fn drop(&mut self) { self.reset(); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    type Events = Arc<Mutex<Vec<&'static str>>>;
    type Retired = Arc<Mutex<Vec<(u32, u8, u64)>>>;

    #[derive(Default)]
    struct Renderer {
        events: Events,
        retired: Retired,
        /// Contexts whose unfenced wait has passed.
        passed: Arc<Mutex<Vec<u32>>>,
    }

    impl VirtioGpuBackend for Renderer {
        fn create_context(&mut self, _: u32) -> Result<()> { Ok(()) }
        fn destroy_context(&mut self, _: u32) { self.events.lock().unwrap().push("destroy"); }
        fn create_blob(&mut self, _: u32, _: u32, _: u64, size: u64) -> Result<SharedBlob> {
            self.events.lock().unwrap().push("create");
            SharedBlob::new(size)
        }
        fn unref(&mut self, _: u32, _: u32) { self.events.lock().unwrap().push("unref"); }
        fn submit_3d(&mut self, _: u32, _: u8, _: Option<u64>, cs: &[u8]) -> Result<bool> {
            if cs == b"lost" { return Err(ContextLost) }
            Ok(cs != b"wait")
        }
        fn barrier_passed(&mut self, ctx: u32) -> bool { self.passed.lock().unwrap().contains(&ctx) }
        fn service(&mut self) -> Vec<(u32, u8, u64)> {
            std::mem::take(&mut *self.retired.lock().unwrap())
        }
    }

    impl Default for VirtioGpu {
        fn default() -> Self {
            Self::new(Box::<Renderer>::default(), Box::new(EmulatedShm))
        }
    }

    struct Mapper {
        events: Events,
        expected: ShmSlot,
        live: Option<SharedBlob>,
    }

    impl ShmMapper for Mapper {
        fn map(&mut self, slot: ShmSlot, memory: &SharedBlob) -> Result<CacheMode> {
            assert_eq!(slot, self.expected);
            assert_eq!(memory.len(), slot.len);
            assert!(self.live.replace(memory.clone()).is_none());
            for offset in (0..slot.len).step_by(PAGE as usize) {
                let page = memory.page(offset)?;
                assert_eq!(page.as_ptr().align_offset(PAGE as usize), 0);
                assert_eq!(std::mem::size_of_val(page), PAGE as usize);
                page[123].store(0xabcd, Ordering::SeqCst);
            }
            self.events.lock().unwrap().push("map");
            Ok(CacheMode::Cached)
        }
        fn unmap(&mut self, slot: ShmSlot) {
            assert_eq!(slot, self.expected);
            assert!(self.live.is_some());
            self.events.lock().unwrap().push("unmap");
        }
        fn shootdown(&mut self) {
            assert!(self.live.take().is_some());
            self.events.lock().unwrap().push("invalidate");
        }
    }

    fn command(op: u32, ctx: u32, payload: &[u32]) -> Vec<u8> {
        let mut data = vec![0; 24];
        put(&mut data, 0, op);
        put(&mut data, 16, ctx);
        for word in payload { data.extend_from_slice(&word.to_le_bytes()); }
        data
    }

    fn submit(ctx: u32, ring: u8, seq: u64) -> Vec<u8> {
        let mut req = command(0x0207, ctx, &[4, 0, u32::from_le_bytes(*b"wait")]);
        put(&mut req, 4, FENCE | INFO_RING_IDX);
        req[8..16].copy_from_slice(&seq.to_le_bytes());
        req[20] = ring;
        req
    }

    fn blob(ctx: u32, id: u32) -> Vec<u8> {
        command(0x010C, ctx, &[id, 2, 1, 0, 0, 0, 4096, 0])
    }

    fn response(gpu: &mut VirtioGpu, mem: &mut GuestMemory, req: &[u8], code: u32) -> Vec<u8> {
        gpu.request(mem, 0, 0, FEATURES, req);
        let mut done = gpu.service(mem);
        assert_eq!(done.len(), 1);
        let (queue, head, data) = done.pop().unwrap();
        assert_eq!((queue, head), (0, 0));
        assert_eq!(Request(&data).u32(0), Ok(code));
        data
    }

    fn create_context(gpu: &mut VirtioGpu, mem: &mut GuestMemory, ctx: u32) {
        let mut create = command(0x0200, ctx, &[64, VENUS]);
        create.resize(96, 0xff);
        response(gpu, mem, &create, OK);
        response(gpu, mem, &create, 0x1204);
    }

    #[test]
    fn offscreen_display_edid_and_venus_profile() {
        let mut gpu = VirtioGpu::default();
        let mut mem = GuestMemory::new();
        let display = response(&mut gpu, &mut mem, &command(0x0100, 0, &[]), 0x1101);
        assert_eq!(display.len(), 408);
        let edid = response(&mut gpu, &mut mem, &command(0x010A, 0, &[0, 0]), 0x1104);
        assert_eq!(edid.len(), 1056);
        assert_eq!(Request(&edid).u32(24), Ok(128));
        let mode = makepad_os_core::edid::parse_edid_slice(&edid[32..160]).unwrap().preferred_mode;
        assert_eq!((mode.hactive, mode.vactive, mode.refresh_mhz()), (1280, 720, 60000));
        assert_eq!(Request(&display).u32(32), Ok(mode.hactive));
        assert_eq!(Request(&display).u32(36), Ok(mode.vactive));
        assert_eq!(Request(&display).u32(40), Ok(1));
        assert!(display[44..].iter().all(|&b| b == 0));
        response(&mut gpu, &mut mem, &command(0x010A, 0, &[1, 0]), 0x1202);
        response(&mut gpu, &mut mem, &command(0x0108, 0, &[1, 0]), 0x1205);
        let info = response(&mut gpu, &mut mem, &command(0x0108, 0, &[0, 0]), 0x1102);
        assert_eq!(info, command(0x1102, 0, &[4, 0, 160, 0]));
        response(&mut gpu, &mut mem, &command(0x0109, 0, &[4, 1]), 0x1205);
        let cap = response(&mut gpu, &mut mem, &command(0x0109, 0, &[4, 0]), 0x1103);
        let mut expected = [0; 40];
        expected[..6].copy_from_slice(&[1, 0x0040_1000, 1, 2, 1, 1]);
        expected[8] = 1 << 14; // VK_KHR_create_renderpass2
        expected[9] = 1 << 4; // VK_KHR_storage_buffer_storage_class
        expected[11] = 1 << 8; // VK_KHR_depth_stencil_resolve
        expected[12] = 1 << 14; // VK_EXT_memory_budget
        expected[17] = 3;
        expected[37] = 1;
        expected[38] = 1;
        assert_eq!(cap, command(0x1103, 0, &expected));
    }

    #[test]
    fn preferred_timing_never_truncates_geometry_or_clock() {
        let mut gpu = VirtioGpu::default();
        for (w, h, hz) in [(0, 0, 0), (641, 481, 241), (3840, 2160, 120), (u32::MAX, u32::MAX, u32::MAX)] {
            assert!(gpu.set_display_mode(w, h, hz));
            let mode = gpu.display_mode();
            let timing = makepad_os_core::edid::parse_edid_slice(&mode.edid()).unwrap().preferred_mode;
            assert_eq!(timing.hactive, w.clamp(64, 4095));
            assert_eq!(timing.vactive, h.clamp(64, 4095));
            assert_eq!(timing.refresh_mhz(), mode.refresh_hz * 1000);
            assert!((30..=240).contains(&mode.refresh_hz));
        }
    }

    #[test]
    fn flush_shares_only_the_bound_image_and_preserves_crop_and_blob_layout() {
        use std::sync::mpsc::{sync_channel, SyncSender};
        struct Sink(SyncSender<Option<ScanoutFrame>>);
        impl ScanoutSink for Sink {
            fn present(&self, frame: ScanoutFrame) { self.0.try_send(Some(frame)).unwrap(); }
            fn blank(&self) { self.0.try_send(None).unwrap(); }
        }

        let (tx, rx) = sync_channel(8);
        let mut gpu = VirtioGpu::default();
        let mut mem = GuestMemory::new();
        gpu.set_scanout_sink(Some(Arc::new(Sink(tx))));
        response(&mut gpu, &mut mem, &command(0x0101, 0, &[1, 67, 16, 8]), OK);
        let flush = command(0x0104, 0, &[1, 2, 5, 6, 1, 0]);
        response(&mut gpu, &mut mem, &flush, OK);
        assert!(rx.try_recv().is_err());
        response(&mut gpu, &mut mem, &command(0x0103, 0, &[0, 0, 16, 8, 0, 1]), OK);
        response(&mut gpu, &mut mem, &flush, OK);
        let frame = rx.try_recv().unwrap().unwrap();
        assert!(Arc::ptr_eq(&frame.blob.0, &gpu.resources[&1].data.0));
        assert_eq!((frame.resource_id, frame.width, frame.height, frame.stride, frame.offset, frame.format),
                   (1, 16, 8, 64, 0, 67));
        assert_eq!(frame.damage, [1, 2, 5, 6]);
        assert!(!frame.is_blob_scanout);
        assert_eq!(frame.flush_seq, 1);
        assert!(frame.blob.0.tail.get().is_none(), "flush did not fault in any pixels");

        create_context(&mut gpu, &mut mem, 1);
        response(&mut gpu, &mut mem, &blob(1, 2), OK);
        let mut bind = command(0x010D, 0, &[2, 1, 10, 5, 0, 2, 16, 8, 1, 0, 80, 0, 0, 0, 32, 0, 0, 0]);
        response(&mut gpu, &mut mem, &bind, OK);
        // A bad rebind must leave both the old layout and crop intact.
        put(&mut bind, 80, u32::MAX);
        response(&mut gpu, &mut mem, &bind, 0x1205);
        response(&mut gpu, &mut mem, &flush, OK);
        response(&mut gpu, &mut mem, &command(0x0104, 0, &[0, 0, 2, 1, 2, 0]), OK);
        response(&mut gpu, &mut mem, &command(0x0104, 0, &[1, 0, u32::MAX, 1, 2, 0]), 0x1205);
        assert!(rx.try_recv().is_err());
        response(&mut gpu, &mut mem, &command(0x0104, 0, &[0, 3, 7, 5, 2, 0]), OK);
        let frame = rx.try_recv().unwrap().unwrap();
        assert!(Arc::ptr_eq(&frame.blob.0, &gpu.resources[&2].data.0));
        assert_eq!((frame.resource_id, frame.width, frame.height, frame.stride, frame.offset, frame.format),
                   (2, 10, 5, 80, 120, 1));
        assert_eq!(frame.damage, [0, 2, 5, 3]);
        assert!(frame.is_blob_scanout);
        assert_eq!(frame.flush_seq, 2);
        gpu.resources[&2].data.write(120, &[42]).unwrap();
        assert_eq!(frame.blob.word(frame.offset).unwrap().load(Ordering::SeqCst), 42);
        response(&mut gpu, &mut mem, &command(0x0103, 0, &[0; 6]), OK);
        assert!(rx.try_recv().unwrap().is_none());
        response(&mut gpu, &mut mem, &command(0x0103, 0, &[0, 0, 16, 8, 0, 1]), OK);
        response(&mut gpu, &mut mem, &command(0x0102, 0, &[1, 0]), OK);
        assert!(rx.try_recv().unwrap().is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn mapping_is_exclusive_and_shootdown_precedes_completion_and_reclamation() {
        let backend = Renderer::default();
        let events = backend.events.clone();
        let expected = ShmSlot { gpa: SHM_SIZE * 2, offset: 0, len: 4096 };
        let mapper = Mapper { events: events.clone(), expected, live: None };
        let mut gpu = VirtioGpu::new(Box::new(backend), Box::new(mapper));
        let mut mem = GuestMemory::new();
        create_context(&mut gpu, &mut mem, 1);
        let resource = 10;
        response(&mut gpu, &mut mem, &blob(1, resource), OK);
        response(&mut gpu, &mut mem, &blob(1, 11), OK);
        let map = command(0x0208, 0, &[resource, 0, 0, 0]);
        let unmap = command(0x0209, 0, &[resource, 0]);
        let unref = command(0x0102, 0, &[resource, 0]);
        response(&mut gpu, &mut mem, &map, 0x1205);
        gpu.set_shm_base(SHM_SIZE * 2);
        for (lo, hi) in [(1, 0), (0, 1), (0xffff_f000, u32::MAX)] {
            response(&mut gpu, &mut mem, &command(0x0208, 0, &[resource, 0, lo, hi]), 0x1205);
        }
        assert_eq!(response(&mut gpu, &mut mem, &map, 0x1106), command(0x1106, 0, &[1, 0]));
        response(&mut gpu, &mut mem, &map, 0x1203);
        response(&mut gpu, &mut mem, &command(0x0208, 0, &[11, 0, 0, 0]), 0x1205);
        response(&mut gpu, &mut mem, &unref, 0x1203);
        assert_eq!(gpu.shm_read(123 * 4, 4), 0xabcd);
        assert_eq!(gpu.shm_read(0, 8), 0);
        gpu.shm_write(3, 2, 0x1234);
        assert_eq!(gpu.shm_read(0, 8), 0x1234_000000);
        gpu.shm_write(4095, 2, 0x3456);
        assert_eq!(gpu.shm_read(4095, 1), 0);
        assert_eq!(gpu.shm_read(4095, 2), u64::MAX);
        assert_eq!(gpu.shm_read(u64::MAX, 255), u64::MAX);
        gpu.set_shm_base(0);
        response(&mut gpu, &mut mem, &unmap, OK);
        assert_eq!(*events.lock().unwrap(), ["create", "create", "map", "unmap", "invalidate"]);
        assert_eq!(gpu.shm_read(3, 2), u64::MAX);
        response(&mut gpu, &mut mem, &unmap, 0x1203);
        response(&mut gpu, &mut mem, &unref, OK);
        response(&mut gpu, &mut mem, &command(0x0208, 0, &[11, 0, 0, 0]), 0x1106);
        gpu.reset();
        assert_eq!(&events.lock().unwrap()[5..], ["unref", "map", "unmap", "invalidate", "unref", "destroy"]);
        assert!(!gpu.has_mappings());
        assert_eq!(gpu.available(), gpu.budget);
    }

    #[test]
    fn drop_unmaps_the_exact_nonzero_slot_before_destroying_the_renderer() {
        let backend = Renderer::default();
        let events = backend.events.clone();
        let expected = ShmSlot { gpa: SHM_SIZE * 3 + PAGE, offset: PAGE, len: CHUNK + PAGE };
        let mapper = Mapper { events: events.clone(), expected, live: None };
        let mut gpu = VirtioGpu::new(Box::new(backend), Box::new(mapper));
        let mut mem = GuestMemory::new();
        gpu.set_shm_base(SHM_SIZE * 3);
        create_context(&mut gpu, &mut mem, 1);
        let mut create = blob(1, 7);
        put(&mut create, 48, expected.len as u32);
        response(&mut gpu, &mut mem, &create, OK);
        response(&mut gpu, &mut mem, &command(0x0208, 0, &[7, 0, PAGE as u32, 0]), 0x1106);
        assert_eq!(gpu.shm_read(PAGE + CHUNK + 123 * 4, 4), 0xabcd);
        let data = &gpu.resources[&7].data;
        assert!(data.page(1).is_err());
        assert!(data.page(expected.len).is_err());
        assert!(data.page(u64::MAX).is_err());
        drop(gpu);
        assert_eq!(*events.lock().unwrap(), ["create", "map", "unmap", "invalidate", "unref", "destroy"]);
    }

    #[test]
    fn fences_are_cumulative_only_on_their_own_timeline() {
        let backend = Renderer::default();
        let retired = backend.retired.clone();
        let mut gpu = VirtioGpu::new(Box::new(backend), Box::new(EmulatedShm));
        let mut mem = GuestMemory::new();
        for ctx in [1, 2] { create_context(&mut gpu, &mut mem, ctx); }
        let requests = [submit(1, 1, 31), submit(1, 2, 1), submit(1, 1, 32), submit(2, 1, 31)];
        for (head, req) in requests.iter().enumerate() {
            gpu.request(&mut mem, 0, head as u16, FEATURES, req);
        }
        let mut malformed = submit(1, 1, 33);
        put(&mut malformed, 24, u32::MAX);
        gpu.request(&mut mem, 0, 4, FEATURES, &malformed);
        assert!(gpu.service(&mut mem).is_empty());
        response(&mut gpu, &mut mem, &command(0x0100, 0, &[]), 0x1101);
        retired.lock().unwrap().push((1, 2, 1));
        let done = gpu.service(&mut mem);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].1, 1);
        assert_eq!(&done[0].2[4..], &requests[1][4..24]);
        retired.lock().unwrap().push((1, 1, 32));
        let done = gpu.service(&mut mem);
        assert_eq!(done.iter().map(|(_, head, _)| *head).collect::<Vec<_>>(), [0, 2, 4]);
        assert_eq!(Request(&done[2].2).u32(0), Ok(0x1205));
        assert_eq!(&done[2].2[4..], &malformed[4..24]);
        gpu.request(&mut mem, 0, 5, FEATURES, &command(0x0201, 2, &[]));
        let done = gpu.service(&mut mem);
        assert_eq!(done.len(), 2);
        assert_eq!(done[0].1, 3);
        assert_eq!(Request(&done[0].2).u32(0), Ok(0x1200));
        assert_eq!(Request(&done[1].2).u32(0), Ok(OK));
        response(&mut gpu, &mut mem, &command(0x0201, 1, &[]), OK);
        assert!(gpu.contexts.is_empty());
    }

    #[test]
    fn cpu_wait_orders_host_blob_export_and_context_loss_releases_waiters() {
        let backend = Renderer::default();
        let events = backend.events.clone();
        let retired = backend.retired.clone();
        let mut gpu = VirtioGpu::new(Box::new(backend), Box::new(EmulatedShm));
        let mut mem = GuestMemory::new();
        create_context(&mut gpu, &mut mem, 7);
        gpu.request(&mut mem, 0, 11, FEATURES, &submit(7, 0, 1));
        gpu.request(&mut mem, 0, 12, FEATURES, &blob(7, 2));
        assert!(gpu.service(&mut mem).is_empty());
        assert!(events.lock().unwrap().is_empty());
        retired.lock().unwrap().push((7, 0, 1));
        let done = gpu.service(&mut mem);
        assert_eq!(done.iter().map(|(_, head, _)| *head).collect::<Vec<_>>(), [11, 12]);
        assert_eq!(*events.lock().unwrap(), ["create"]);
        let mut export = blob(7, 3);
        put(&mut export, 4, FENCE);
        put(&mut export, 8, 99);
        gpu.request(&mut mem, 0, 15, FEATURES, &submit(7, 0, 2));
        gpu.request(&mut mem, 0, 16, FEATURES, &export);
        assert!(gpu.service(&mut mem).is_empty());
        assert_eq!(*events.lock().unwrap(), ["create"]);
        retired.lock().unwrap().push((7, 0, 2));
        let done = gpu.service(&mut mem);
        assert_eq!(done.len(), 2);
        assert!(done.iter().all(|(_, _, bytes)| Request(bytes).u32(0) == Ok(OK)));
        assert_eq!(*events.lock().unwrap(), ["create", "create"]);
        gpu.request(&mut mem, 0, 13, FEATURES, &submit(7, 1, 3));
        gpu.request(&mut mem, 0, 14, FEATURES, &command(0x0207, 7, &[4, 0, u32::from_le_bytes(*b"lost")]));
        let done = gpu.service(&mut mem);
        assert_eq!(done.len(), 2);
        assert!(done.iter().all(|(_, _, bytes)| Request(bytes).u32(0) == Ok(0x1200)));
        response(&mut gpu, &mut mem, &submit(7, 2, 3), 0x1200);
    }

    /// Linux sends vkWaitRingSeqnoMESA, RESOURCE_CREATE_BLOB and
    /// RESOURCE_MAP_BLOB in one kick. None has a fence, the map no context.
    #[test]
    fn an_unfenced_wait_holds_back_only_what_depends_on_it() {
        let backend = Renderer::default();
        let (events, passed) = (backend.events.clone(), backend.passed.clone());
        let mut gpu = VirtioGpu::new(Box::new(backend), Box::new(EmulatedShm));
        let mut mem = GuestMemory::new();
        gpu.set_shm_base(SHM_SIZE * 2);
        for ctx in [1, 2] { create_context(&mut gpu, &mut mem, ctx); }
        let wait = command(0x0207, 1, &[4, 0, u32::from_le_bytes(*b"wait")]);
        let mut later = submit(2, 1, 1);
        put(&mut later, 32, u32::from_le_bytes(*b"done"));
        let mut fenced = submit(1, 1, 1);
        put(&mut fenced, 32, u32::from_le_bytes(*b"done"));
        let map = |id, offset| command(0x0208, 0, &[id, 0, offset, 0]);
        let kick = |gpu: &mut VirtioGpu, mem: &mut GuestMemory, requests: &[(u16, &[u8])]| {
            for &(head, req) in requests { gpu.request(mem, 0, head, FEATURES, req); }
            gpu.service(mem).iter().map(|(_, head, data)| (*head, Request(data).u32(0).unwrap())).collect::<Vec<_>>()
        };
        // The other context, the display and guest memory do not wait.
        let guest = command(0x010C, 1, &[9, 1, 0, 0, 0, 0, 4096, 0]);
        let done = kick(&mut gpu, &mut mem, &[(0, &wait), (1, &blob(1, 5)), (2, &map(5, 0)), (3, &fenced), (4, &wait),
            (5, &blob(1, 6)), (6, &blob(2, 7)), (7, &map(7, 4096)), (8, &later), (9, &command(0x0100, 0, &[])), (10, &guest)]);
        assert_eq!(done, [(6, OK), (7, 0x1106), (8, OK), (9, 0x1101), (10, OK)]);
        assert_eq!(*events.lock().unwrap(), ["create"]);
        // The rest runs in its order, up to the next wait.
        passed.lock().unwrap().push(1);
        assert_eq!(kick(&mut gpu, &mut mem, &[]), [(0, OK), (1, OK), (2, 0x1106), (3, OK)]);
        assert_eq!(kick(&mut gpu, &mut mem, &[]), [(4, OK), (5, OK)]);
        assert!(gpu.parked.is_empty() && gpu.held.is_empty() && gpu.pending.is_empty());

        // A resource that is still to be created orders its display, too.
        passed.lock().unwrap().clear();
        let scanout = |id| command(0x0103, 0, &[0, 0, 0, 0, 0, id]);
        assert_eq!(kick(&mut gpu, &mut mem, &[(0, &wait), (1, &blob(1, 8)), (2, &scanout(8)), (3, &scanout(0))]), []);
        // Destroying the context cancels its commands, and frees those of others.
        assert_eq!(kick(&mut gpu, &mut mem, &[(4, &command(0x0201, 1, &[]))]),
            [(0, 0x1200), (1, 0x1200), (4, OK), (2, 0x1203), (3, OK)]);
        assert!(gpu.parked.is_empty() && gpu.held.is_empty());

        // A reset forgets what waits, and a hostile queue cannot copy without bound.
        create_context(&mut gpu, &mut mem, 1);
        let mut large = wait.clone();
        large.resize(MAX_REQUEST, 0);
        assert_eq!(kick(&mut gpu, &mut mem, &[(0, &wait), (1, &blob(1, 8))]), []);
        let count = (MAX_PARKED / MAX_REQUEST) as u16;
        for head in 0..count { assert_eq!(kick(&mut gpu, &mut mem, &[(2 + head, &large)]), [], "{head}"); }
        let lost = kick(&mut gpu, &mut mem, &[(100, &large)]);
        assert_eq!(lost.len(), usize::from(count) + 3);
        assert!(lost.iter().all(|&(_, code)| code == 0x1200));
        assert_eq!(kick(&mut gpu, &mut mem, &[(0, &command(0x0201, 1, &[]))]), [(0, OK)]);
        create_context(&mut gpu, &mut mem, 1);
        assert_eq!(kick(&mut gpu, &mut mem, &[(0, &wait), (1, &blob(1, 8))]), []);
        gpu.reset();
        assert_eq!(kick(&mut gpu, &mut mem, &[]), []);
        assert!(gpu.parked.is_empty() && gpu.held.is_empty() && gpu.pending.is_empty());
        assert_eq!(gpu.available(), gpu.budget);
    }

    /// Attach, detach and both transfers may wait for a resource only, behind
    /// the work of another context. They still belong to their own context.
    #[test]
    fn a_reused_context_id_never_sees_the_commands_of_the_old_context() {
        let backend = Renderer::default();
        let passed = backend.passed.clone();
        let mut gpu = VirtioGpu::new(Box::new(backend), Box::new(EmulatedShm));
        let mut mem = GuestMemory::new();
        for ctx in [1, 2] { create_context(&mut gpu, &mut mem, ctx); }
        let guest = command(0x010C, 0, &[9, 1, 0, 0, 0, 0, 4096, 0]);
        response(&mut gpu, &mut mem, &guest, OK);
        let codes = |done: Vec<Completion>| -> Vec<_> {
            done.iter().map(|(_, head, data)| (*head, Request(data).u32(0).unwrap())).collect()
        };
        let scanout = |id| command(0x010D, 0, &[0, 0, 16, 8, 0, id, 16, 8, 1, 0, 64, 0, 0, 0, 0, 0, 0, 0]);
        let attach = command(0x0202, 2, &[9, 0]);
        let detach = command(0x0203, 2, &[9, 0]);
        let transfer = |op| command(op, 2, &[0, 0, 0, 4, 1, 1, 0, 0, 9, 0, 0, 0]);
        let wait = command(0x0207, 1, &[4, 0, u32::from_le_bytes(*b"wait")]);
        for round in [vec![attach.clone()], vec![transfer(0x0205)], vec![transfer(0x0206)], vec![detach.clone()],
            vec![attach.clone(), transfer(0x0205), transfer(0x0206), detach]]
        {
            // The scanout joins the blob of context 1 with the resource of context 2.
            passed.lock().unwrap().clear();
            for (head, req) in [&wait, &blob(1, 5), &scanout(5), &scanout(9)].into_iter().chain(&round).enumerate() {
                gpu.request(&mut mem, 0, head as u16, FEATURES, req);
            }
            assert_eq!(codes(gpu.service(&mut mem)), []);
            gpu.request(&mut mem, 0, 20, FEATURES, &command(0x0201, 2, &[]));
            let mut expected: Vec<_> = (4..4 + round.len() as u16).map(|head| (head, 0x1200)).collect();
            expected.push((20, OK));
            assert_eq!(codes(gpu.service(&mut mem)), expected);
            create_context(&mut gpu, &mut mem, 2);
            passed.lock().unwrap().push(1);
            assert_eq!(codes(gpu.service(&mut mem)), [(0, OK), (1, OK), (2, OK), (3, OK)]);
            assert!(gpu.contexts[&2].attached.is_empty());
            assert!(gpu.parked.is_empty() && gpu.held.is_empty());
            // The new context starts with a clean slate, and its own commands work.
            response(&mut gpu, &mut mem, &attach, OK);
            response(&mut gpu, &mut mem, &command(0x0102, 0, &[5, 0]), OK);
        }
    }

    #[test]
    fn partial_image_tail_cannot_be_mapped_as_a_full_page() {
        let blob = SharedBlob::new(CHUNK + 5).unwrap();
        blob.write(CHUNK - 2, &[1, 2, 3, 4, 5, 6, 7]).unwrap();
        assert_eq!(blob.word(CHUNK).unwrap().load(Ordering::SeqCst), 0x0605_0403);
        assert!(blob.word(CHUNK + 4).is_err());
        assert!(blob.page(CHUNK).is_err());
        assert_eq!(blob.write(CHUNK + 4, &[8, 9]), Err(InvalidParameter));
        let mut bytes = [0; 7];
        blob.read(CHUNK - 2, &mut bytes).unwrap();
        assert_eq!(bytes, [1, 2, 3, 4, 5, 6, 7]);
    }

    #[test]
    fn shared_storage_stays_charged_until_the_last_renderer_reference_drops() {
        let mut gpu = VirtioGpu::with_budget(Box::<Renderer>::default(), Box::new(EmulatedShm), CHUNK * 2);
        let mut mem = GuestMemory::new();
        create_context(&mut gpu, &mut mem, 1);
        let mut create = blob(1, 2);
        put(&mut create, 48, (CHUNK * 2) as u32);
        response(&mut gpu, &mut mem, &create, OK);
        let ring = gpu.resources[&2].data.clone();
        assert!(ring.0.chunks.iter().all(|slot| slot.get().is_none()));
        ring.write(CHUNK - 2, &[1, 2, 3, 4]).unwrap();
        let mut bytes = [0; 6];
        ring.read(CHUNK - 3, &mut bytes).unwrap();
        assert_eq!(bytes, [0, 1, 2, 3, 4, 0]);
        assert!(ring.word(CHUNK - 1).is_err());
        assert!(ring.write(u64::MAX, &[1]).is_err());
        assert_eq!(ring.charge(&Arc::default(), gpu.budget), Err(InvalidResource));
        response(&mut gpu, &mut mem, &command(0x0102, 0, &[2, 0]), OK);
        response(&mut gpu, &mut mem, &create, 0x1201);
        drop(ring);
        response(&mut gpu, &mut mem, &create, OK);
    }

    #[test]
    fn fragmented_rows_and_malformed_guest_ranges() {
        let mut gpu = VirtioGpu::with_budget(Box::<Renderer>::default(), Box::new(EmulatedShm), 64);
        let mut mem = GuestMemory::new();
        mem.add_slot(128, Box::new((0..32u8).collect::<Vec<_>>())).unwrap();
        response(&mut gpu, &mut mem, &command(0x0101, 0, &[1, 1, 2, 2]), OK);
        response(&mut gpu, &mut mem, &command(0x0101, 0, &[2, 1, 4, 4]), 0x1201);
        response(&mut gpu, &mut mem, &command(0x0101, 0, &[3, 1, u32::MAX, 1]), 0x1205);
        for (addr, high, size) in [(0, 0, 4), (128, 0, 0), (159, 0, 2), (u32::MAX, u32::MAX, 8)] {
            response(&mut gpu, &mut mem, &command(0x0106, 0, &[1, 1, addr, high, size, 0]), 0x1205);
        }
        response(&mut gpu, &mut mem, &command(0x0106, 0, &[1, u32::MAX]), 0x1205);
        response(&mut gpu, &mut mem, &command(0x0106, 0, &[1, 2, 128, 0, 3, 0, 144, 0, 13, 0]), OK);
        let mut transfer = command(0x0105, 0, &[0, 0, 2, 2, 0, 0, 1, 0]);
        response(&mut gpu, &mut mem, &transfer, OK);
        let mut pixels = [0; 16];
        gpu.resources[&1].data.read(0, &mut pixels).unwrap();
        assert_eq!(pixels, [0, 1, 2, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28]);
        transfer[40..48].fill(0xff);
        response(&mut gpu, &mut mem, &transfer, 0x1205);
        response(&mut gpu, &mut mem, &command(0x0103, 0, &[u32::MAX, 0, 2, 2, 0, 1]), 0x1205);
        response(&mut gpu, &mut mem, &command(0x0107, 0, &[1, 0]), OK);
        response(&mut gpu, &mut mem, &command(0x0102, 0, &[1, 0]), OK);
        assert_eq!(gpu.available(), gpu.budget);
    }

    #[test]
    fn short_requests_and_unnegotiated_commands_return_protocol_errors() {
        let mut gpu = VirtioGpu::default();
        let mut mem = GuestMemory::new();
        for (op, size) in [(0x0100, 24), (0x0101, 40), (0x010C, 56), (0x010D, 96), (0x0207, 32)] {
            let mut req = command(op, 0, &[]);
            req.resize(size, 0);
            for len in 0..size {
                response(&mut gpu, &mut mem, &req[..len], 0x1205);
            }
        }
        for req in [blob(1, 1), submit(1, 1, 1), command(0x010A, 0, &[0, 0])] {
            gpu.request(&mut mem, 0, 0, 0, &req);
            let result = gpu.service(&mut mem);
            assert_eq!(Request(&result[0].2).u32(0), Ok(0x1205));
        }
        response(&mut gpu, &mut mem, &submit(1, 64, 1), 0x1205);
        response(&mut gpu, &mut mem, &command(0x010C, 0, &[1, 1, 0, 0, 0, 0, 0, 2]), 0x1201);
        response(&mut gpu, &mut mem, &command(0x010C, 0, &[1, 1, 0, 1, 0, 0, 4096, 0]), 0x1205);
        gpu.request(&mut mem, 1, 7, FEATURES, &command(0x0301, 0, &[0, 24, 42, 0, 0, 0, 0, 0]));
        assert_eq!(gpu.service(&mut mem), [(1, 7, command(OK, 0, &[]))]);
        assert_eq!(gpu.cursor_pos, (24, 42));
    }
}
