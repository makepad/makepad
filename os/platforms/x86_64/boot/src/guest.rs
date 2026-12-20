//! Synchronous boot-disk transport for the VM runner's whole GPT image.
//! Compiled in the guest kernels, never in firmware. A single pinned queue
//! serves both files, and no caller-owned memory is ever visible to DMA.
use alloc::{sync::Arc, vec, vec::Vec};
use makepad_os_boot_volume as volume;
use makepad_os_core::{
    abi::{BootArch, VIRTIO_ID_BLK}, extent_blk::ExtentBlockDevice, hal::HalError,
    lockdep::rank, safe_hw::poll_bounded, store::{workspace_len, BlockDevice, Store, STORE_BLOCK_SIZE as B},
    virtio::{self, reg, DescBuf, DriverQueue, MmioBus, BLK_REQ_HDR_LEN, VIRTIO_BLK_F_FLUSH,
        VIRTIO_BLK_S_OK, VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT},
};
#[cfg(target_arch = "aarch64")]
use crate::arch::arm64::{mm_heap, mmu, sched_arm64::KMutex, timer::monotonic_ns};
#[cfg(target_arch = "x86_64")]
use crate::{arch::x86_64::time::monotonic_ns, mm, sched::mutex::KMutex};

type Result<T> = core::result::Result<T, HalError>;
const SECTORS: u64 = (B / virtio::SECTOR_SIZE) as u64;

struct Bus(u64);

impl MmioBus for Bus {
    // SAFETY: the caller mapped the device slot for the lifetime of the kernel.
    fn read32(&self, off: u64) -> u32 { unsafe { ((self.0 + off) as *const u32).read_volatile() } }
    fn write32(&self, off: u64, val: u32) { unsafe { ((self.0 + off) as *mut u32).write_volatile(val) } }
    fn read_config8(&self, off: u64) -> u8 { unsafe { ((self.0 + reg::CONFIG + off) as *const u8).read_volatile() } }
}

struct Queue {
    bus: Bus,
    queue: DriverQueue,
    dma: u64,
    pa: u64,
    chunk: usize,
    flush: bool,
    failed: bool,
}

impl Queue {
    fn request(&mut self, kind: u32, sector: u64, len: usize) -> Result<()> {
        if self.failed { return Err(HalError::Io); }
        let dma = self.dma as *mut u8;
        // SAFETY: one outstanding chain, with header and status in the private
        // page before the data area. A failed transfer quarantines all pages.
        unsafe {
            core::ptr::copy_nonoverlapping(virtio::blk_req_header(kind, sector).as_ptr(), dma, BLK_REQ_HDR_LEN);
            dma.add(BLK_REQ_HDR_LEN).write_volatile(0xff);
        }
        let head = DescBuf { addr: self.pa, len: BLK_REQ_HDR_LEN as u32, device_writes: false };
        let data = DescBuf { addr: self.pa + B as u64, len: len as u32, device_writes: kind == VIRTIO_BLK_T_IN };
        let status = DescBuf { addr: self.pa + BLK_REQ_HDR_LEN as u64, len: 1, device_writes: true };
        let chain = if len == 0 { self.queue.add_chain(&[head, status]) } else { self.queue.add_chain(&[head, data, status]) }
            .ok_or(HalError::Io)?;
        self.bus.write32(reg::QUEUE_NOTIFY, 0);
        let done = poll_bounded(monotonic_ns, 10_000_000_000, u32::MAX, || Ok(self.queue.pop_used()), core::hint::spin_loop);
        virtio::driver_ack_interrupt(&self.bus);
        let expected = 1 + if kind == VIRTIO_BLK_T_IN { len as u32 } else { 0 };
        if !matches!(done, Ok((id, bytes)) if id == chain && bytes == expected) {
            self.failed = true;
            virtio::driver_reset(&self.bus);
            return Err(HalError::Io);
        }
        // SAFETY: pop_used returned ownership of this chain.
        if unsafe { dma.add(BLK_REQ_HDR_LEN).read_volatile() } != VIRTIO_BLK_S_OK { return Err(HalError::Io); }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Disk {
    queue: Arc<KMutex<Queue, { rank::KMUTEX_DMA }>>,
    blocks: u64,
}

impl Disk {
    pub fn open(base: u64) -> Result<Self> {
        let bus = Bus(base);
        if bus.read32(reg::STATUS) != 0 { return Err(HalError::AlreadyMapped); }
        let features = virtio::driver_negotiate(&bus, VIRTIO_ID_BLK, VIRTIO_BLK_F_FLUSH)?;
        let sectors = u64::from_le_bytes(core::array::from_fn(|i| bus.read_config8(i as u64)));
        if sectors % SECTORS != 0 { return Err(HalError::UnalignedAddress); }
        // Queue, header/status, then at least one data page. Fall back to
        // smaller transfers if the physical allocator is fragmented.
        let (pa, va, order) = (2..=6).rev().find_map(|order| {
            #[cfg(target_arch = "aarch64")]
            let (pa, va) = { let pa = mm_heap::alloc_frames(order)?; (pa, mmu::phys_to_virt(pa)) };
            #[cfg(target_arch = "x86_64")]
            let (pa, va) = { let pa = mm::alloc_zeroed_order(order)?.0; (pa, mm::phys_to_virt(pa) as u64) };
            Some((pa, va, order))
        }).ok_or(HalError::OutOfMemory)?;
        // SAFETY: exclusive aligned frames in the direct map, pinned until reset.
        let queue = unsafe { DriverQueue::bind(va as *mut u8) };
        virtio::driver_set_queue(&bus, 0, pa)?;
        virtio::driver_start(&bus);
        let q = Queue { bus, queue, dma: va + B as u64, pa: pa + B as u64, chunk: ((1 << order) - 2) * B,
            flush: features & VIRTIO_BLK_F_FLUSH != 0, failed: false };
        Ok(Self { queue: Arc::new(KMutex::new(q)), blocks: sectors / SECTORS })
    }

    fn sector(&self, start: u64, len: usize) -> Result<u64> {
        if len % B != 0 || start > self.blocks || (len / B) as u64 > self.blocks - start {
            return Err(HalError::InvalidArg);
        }
        Ok(start * SECTORS)
    }
}

impl BlockDevice for Disk {
    fn block_count(&self) -> u64 { self.blocks }

    fn read_blocks(&mut self, start: u64, dst: &mut [u8]) -> Result<()> {
        let mut sector = self.sector(start, dst.len())?;
        let mut q = self.queue.lock();
        for buf in dst.chunks_mut(q.chunk) {
            q.request(VIRTIO_BLK_T_IN, sector, buf.len())?;
            // SAFETY: the device returned this data area and its whole length.
            unsafe { core::ptr::copy_nonoverlapping((q.dma as *const u8).add(B), buf.as_mut_ptr(), buf.len()); }
            sector += (buf.len() / 512) as u64;
        }
        Ok(())
    }

    fn write_blocks(&mut self, start: u64, src: &[u8]) -> Result<()> {
        let mut sector = self.sector(start, src.len())?;
        let mut q = self.queue.lock();
        if q.failed { return Err(HalError::Io); }
        for buf in src.chunks(q.chunk) {
            // SAFETY: lock excludes all other requests. The pinned data area
            // fits one complete chunk and the preceding chain retired.
            unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), (q.dma as *mut u8).add(B), buf.len()); }
            q.request(VIRTIO_BLK_T_OUT, sector, buf.len())?;
            sector += (buf.len() / 512) as u64;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        let mut q = self.queue.lock();
        if q.flush { q.request(VIRTIO_BLK_T_FLUSH, 0, 0)?; }
        Ok(())
    }
}

pub type Device = ExtentBlockDevice<Disk>;

pub struct Mount {
    pub cache: Device,
    pub home: Option<Device>,
    pub ram: Option<Vec<u8>>,
}

pub fn discover(mut disk: Disk, arch: BootArch) -> Result<Mount> {
    let Some(layout) = volume::probe(&mut disk, arch)? else {
        let windows = volume::Sectors::new(&mut disk)?.legacy()?;
        let device = |w: makepad_os_core::gpt::WriteWindow| ExtentBlockDevice::new(disk.clone(),
            &[(w.first_lba() << w.lba_shift(), w.blocks_4k() * B as u64)]);
        return Ok(Mount { cache: device(windows.store)?, home: windows.home.map(device).transpose()?, ram: None });
    };
    let mut cache = layout.cache.device(disk.clone())?;
    let home = Some(layout.home.device(disk.clone())?);
    let mut assets = [None, None, None];
    for (asset, bytes) in layout.assets.iter().zip(&mut assets) {
        *bytes = asset.as_ref().map(|f| f.load(&mut disk)).transpose()?;
    }
    let sources = assets.each_ref().map(|v| v.as_deref());
    let mut ws = vec![0; workspace_len(cache.block_count())];
    let mut store = Store::mount(&mut cache, &mut ws)?;
    let ram = match volume::install_assets(&mut store, sources, layout.app.as_bytes()) {
        Err(HalError::NoSpace) => {
            kprintln!("[store] boot assets exceed cache free space, using a volatile cache");
            let mut bytes = layout.cache.load(&mut disk)?;
            volume::prepare_ram_store(&mut bytes, sources, layout.app.as_bytes(), None)?;
            Some(bytes)
        }
        result => { result?; None }
    };
    Ok(Mount { cache, home, ram })
}
