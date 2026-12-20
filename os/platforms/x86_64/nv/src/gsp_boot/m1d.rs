//! GB202 offscreen proof (nvidia.gb202-gsp r19).
//! The host maps just the eight copy buffers in a private VER3 directory.
//! RM binds the directory and owns scheduling and object lifetimes.

use super::{resources::is_pri_invalid, validate_dma, DmaBuf, NvError, NvTransport, R570Boot, R570StaticInfo, PAGE};
use crate::gb202_copy::{CopyVas, HostBuffers, BYTES, VA_BASE};
use crate::pushbuf::{USERD_GP_GET, USERD_GP_PUT};
use crate::gsp_rpc::gb202::mmu_v3::Aperture;
use crate::gsp_rpc::gb202::rm::{work_submit_token, Allocation, ChannelMemory, ChannelParent, MemoryList, Objects, FIRST_HW_CHID};
use crate::regs::{NV_MMU_INVALIDATE, NV_MMU_INVALIDATE_PDB, NV_MMU_INVALIDATE_UPPER_PDB,
    NV_OK, NV_VGPU_MSG_FUNCTION_GSP_RM_ALLOC, NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL};
use crate::GpuPtr;

// Host-chosen object names in a single private client namespace.
const CLIENT: u32 = 0xc1d0_0001;
const DEVICE: u32 = 1;
const SUBDEVICE: u32 = 2;
const VASPACE: u32 = 3;
const VRAM_A: u32 = 5;
const VRAM_B: u32 = 6;
const SRC: u32 = 7;
const DST: u32 = 8;
const SEMAPHORE: u32 = 9;
const RING: u32 = 10;
const PUSH: u32 = 11;
const USERD: u32 = 12;
const USERMODE: u32 = 13;
const GROUP: u32 = 14;
const CONTEXT_SHARE: u32 = 15;
const CHANNEL: u32 = 16;
const CE: u32 = 17;
const GOP_END: u64 = 0x0168_0000;
const VA_SIZE: u64 = 1 << 40;
const COPY_LIMIT: u64 = VA_BASE + 0x5_0000;
const COPY_BYTES: u64 = BYTES as u64;
const PAGE_BYTES: u64 = PAGE as u64;

/// The host owns the physical heap. Exclude the live firmware scanout
/// from FB[1] and validate both slices before registering either PFN list.
fn vram_slices(info: &R570StaticInfo) -> Result<(u64, u64), NvError> {
    const STRIDE: u64 = 0x0010_0000;
    let free = info.fb_regions.get(1).ok_or(NvError::FirmwareBad("missing GB202 FB[1]"))?;
    let lo = free.base.max(GOP_END);
    let hi = free.limit;
    if free.b_protected || free.reserved != 0 || hi >= info.fb_length
        || hi.checked_sub(lo).is_none_or(|span| span < 2 * COPY_BYTES - 1)
        || info.fb_regions.iter().enumerate().any(|(i, r)| i != 1 && r.base <= hi && lo <= r.limit)
        || [info.bar1_pde_base, info.bar2_pde_base, info.non_wpr_heap_offset, info.frts_offset]
            .into_iter().any(|offset| (lo..=hi).contains(&offset))
    {
        return Err(NvError::FirmwareBad("GB202 FB[1] unavailable or overlaps reserved memory"));
    }
    let a = lo.checked_add(0x0098_0000).and_then(|v| v.checked_next_multiple_of(STRIDE))
        .ok_or(NvError::FirmwareBad("GB202 VRAM A offset wraps"))?;
    let b = a.checked_add(STRIDE).ok_or(NvError::FirmwareBad("GB202 VRAM B offset wraps"))?;
    if a.abs_diff(b) < COPY_BYTES || [a, b].into_iter().any(|base| {
        base < lo || base % COPY_BYTES != 0 || base.checked_add(COPY_BYTES - 1).is_none_or(|last| last > hi)
    }) {
        return Err(NvError::FirmwareBad("GB202 unsafe VRAM slices in FB[1]"));
    }
    Ok((a, b))
}

fn validate_mappings(spans: &[(u64, u64)]) -> Result<(), NvError> {
    for (i, &(va, len)) in spans.iter().enumerate() {
        let end = va.checked_add(len).ok_or(NvError::Mmu("GB202 mapped VA wraps"))?;
        if va < VA_BASE || va % PAGE_BYTES != 0 || len == 0 || len % PAGE_BYTES != 0 || end > COPY_LIMIT
            || spans[..i].iter().any(|&(other, size)| va < other + size && other < end)
        {
            return Err(NvError::Mmu("GB202 invalid or overlapping copy mappings"));
        }
    }
    Ok(())
}

pub(crate) fn flush_tlb<T: NvTransport>(tx: &T, pgd: u64, log: Option<fn(&str)>) -> Result<(), NvError> {
    let read = |reg| {
        let value = tx.bar0_read32(reg);
        if is_pri_invalid(value) {
            if let Some(log) = log { log(&format!("[nv-m1d] tlb_flush inaccessible BAR0[{reg:#010x}]={value:#010x}")); }
            return Err(NvError::Mmu("GB202 inaccessible MMU invalidate register"));
        }
        Ok(value)
    };
    // Test the whole VF window before the first write.
    for reg in [NV_MMU_INVALIDATE_PDB, NV_MMU_INVALIDATE_UPPER_PDB, NV_MMU_INVALIDATE] {
        read(reg)?;
    }
    // Root PGD lives in coherent host SYSMEM (bit 1 = APERTURE_SYS_MEM).
    // Trigger ALL_VA | ALL_PDB (0x8000_0003) so dynamic page-table updates
    // invalidate cached PDEs and PTEs across HUBTLB and all engine TLBs.
    tx.bar0_write32(NV_MMU_INVALIDATE_PDB, ((pgd >> 8) as u32) | 0x2);
    tx.bar0_write32(NV_MMU_INVALIDATE_UPPER_PDB, (pgd >> 40) as u32);
    tx.bar0_write32(NV_MMU_INVALIDATE, 0x8000_0003);
    let deadline = tx.monotonic_ns().saturating_add(100_000_000);
    loop {
        let status = read(NV_MMU_INVALIDATE)?;
        if status & (1 << 31) == 0 {
            if let Some(log) = log { log("[nv-m1d] tlb_flush ok"); }
            return Ok(());
        }
        if tx.monotonic_ns() >= deadline {
            if let Some(log) = log { log(&format!("[nv-m1d] tlb_flush timeout status={status:#010x}")); }
            return Err(NvError::GspTimeout("GB202 MMU invalidate"));
        }
        tx.delay_us(10);
    }
}

pub(crate) fn method_buffer_capacity(size: u32) -> Result<usize, NvError> {
    // RM takes a single bus address for the channel's fault methods.
    if size == 0 || size as usize > crate::transport::MAX_CONTIGUOUS_DMA_BYTES {
        return Err(NvError::FirmwareBad("invalid GB202 fault method buffer size"));
    }
    Ok((size as usize).next_multiple_of(PAGE))
}

struct Progress {
    get: u32,
    put: u32,
    semaphore: u64,
}

impl Progress {
    fn read<T: NvTransport>(host: &HostBuffers<'_, T>) -> Result<Self, NvError> {
        let [_, _, semaphore, _, _, userd] = host.buffers();
        userd.sync_range(USERD_GP_GET, 8)?;
        semaphore.sync_range(PAGE, 8)?;
        Ok(Self {
            get: userd.read_u32(USERD_GP_GET)?,
            put: userd.read_u32(USERD_GP_PUT)?,
            semaphore: semaphore.read_u64(PAGE)?,
        })
    }
}

const USERMODE_BASE: u32 = 0x00bb_0000;

fn usermode_time<T: NvTransport>(tx: &T) -> Option<u64> {
    let hi = tx.bar0_read32(USERMODE_BASE + 0x84);
    let lo = tx.bar0_read32(USERMODE_BASE + 0x80);
    let after = tx.bar0_read32(USERMODE_BASE + 0x84);
    (hi == after && !is_pri_invalid(hi) && !is_pri_invalid(lo))
        .then_some((u64::from(hi) << 32) | u64::from(lo))
}

fn log_timeout<T: NvTransport>(
    tx: &T, host: &HostBuffers<'_, T>, start: Option<u64>, state: Progress, log: fn(&str),
) {
    let end = usermode_time(tx);
    let delta = start.zip(end).and_then(|(a, b)| b.checked_sub(a));
    let time = |value: Option<u64>| value.map_or_else(|| "unavailable".to_owned(), |v| format!("{v:#018x}"));
    log(&format!("[nv-m1d] USERD +0x88={:#010x} +0x8c={:#010x} sem_lo={:#010x} sem_hi={:#010x} TIME_0/1={}..{} delta={}",
        state.get, state.put, state.semaphore as u32, state.semaphore >> 32, time(start), time(end), time(delta)));
    // Capture the bytes published to DMA, including the actual GPFIFO entry.
    let [_, _, _, ring, push, _] = host.buffers();
    let dump = || -> Result<(), NvError> {
        ring.sync_range(0, 8)?;
        let entry = ring.read_u64(0)?;
        let len = ((entry >> 42) & 0x1f_ffff) as usize * 4;
        log(&format!("[nv-m1d] GP_ENTRY={entry:#018x} PB_DMA={:#x} bytes={len}", push.dma()));
        push.sync_range(0, len)?;
        let mut bytes = vec![0; len];
        push.read(0, &mut bytes)?;
        for (i, chunk) in bytes.chunks(32).enumerate() {
            log(&format!("[nv-m1d] PB_DMA+{:#05x} {chunk:02x?}", i * 32));
        }
        Ok(())
    };
    if let Err(e) = dump() { log(&format!("[nv-m1d] PB_DMA unavailable ({e})")); }
}

fn alloc_channel<T: NvTransport>(
    rm: &mut Objects<'_, '_, T>, parent: ChannelParent, memory: ChannelMemory,
    ring_va: u64, engine_type: u32, log: Option<fn(&str)>,
) -> Result<(), NvError> {
    let ch = rm.alloc(parent.handle(), CHANNEL, Allocation::Channel {
        memory, ring_va, parent, engine_type, admin: false,
    })?;
    if ch.len() != 368 { return Err(NvError::FirmwareBad("GB202 invalid V570 channel reply")); }
    if let Some(log) = log {
        let path = match parent {
            ChannelParent::Device { .. } => "direct",
            ChannelParent::Group { .. } => "grouped",
        };
        log(&format!("[nv-m1d] channel ok cid={} path={path} (software)", super::le32(&ch, 0x84)));
    }
    Ok(())
}

pub(super) fn run<'a, T: NvTransport>(
    tx: &'a T, state: &mut R570Boot<'a, T>, info: &R570StaticInfo, log: Option<fn(&str)>,
) -> Result<(), NvError> {
    let R570Boot { rpc, copy, logs, pinned, .. } = state;
    let host = copy.as_mut().ok_or(NvError::InvalidArg("GB202 missing copy buffers"))?;
    let (a, b) = vram_slices(info)?;
    Objects::with_client(rpc, CLIENT, |rm| {
        rm.alloc_root()?;
        rm.alloc(CLIENT, DEVICE, Allocation::Device {
            id: 0, client_share: 0, target_client: 0, target_device: 0, flags: 0,
            va_size: 0, va_start_internal: 0, va_limit_internal: 0, va_mode: 0,
        })?;
        rm.alloc(DEVICE, SUBDEVICE, Allocation::Subdevice)?;
        // Use the same physical spans for the SPT and RM registrations.
        // Neither exposes the surrounding host guard pages.
        let mut memory = vec![(VRAM_A, MemoryList::Framebuffer, a, BYTES),
            (VRAM_B, MemoryList::Framebuffer, b, BYTES)];
        let sys = [
            (SRC, PAGE, BYTES), (DST, PAGE, BYTES), (SEMAPHORE, PAGE, PAGE),
            (RING, 0, PAGE), (PUSH, 0, PAGE), (USERD, 0, PAGE),
        ];
        for ((handle, offset, len), buf) in sys.into_iter().zip(host.buffers()) {
            if offset + len > buf.len() { return Err(NvError::InvalidArg("GB202 short host buffer")); }
            let phys = buf.dma().checked_add(offset as u64).ok_or(NvError::InvalidArg("GB202 host offset wraps"))?;
            memory.push((handle, MemoryList::System, phys, len));
        }
        let mut spans = [(0, 0); 8];
        let mut next = VA_BASE;
        for (span, &(_, _, _, len)) in spans.iter_mut().zip(&memory) {
            *span = (next, len as u64);
            next += len as u64;
        }
        validate_mappings(&spans)?;
        for ((va, _), &(_, list, phys, len)) in spans.into_iter().zip(&memory) {
            let aperture = match list {
                MemoryList::Framebuffer => Aperture::Vram,
                MemoryList::System | MemoryList::SystemUncached => Aperture::Coherent,
            };
            host.tables.map(va, phys, len, aperture)?;
        }
        host.tables.sync()?;
        let pgd = host.tables.root_dma();
        rm.bind_vaspace(DEVICE, VASPACE, pgd, (VA_BASE, VA_SIZE))?;
        flush_tlb(tx, pgd, log)?;
        let engine_type = rm.copy_engine(SUBDEVICE)?;
        let runlist_id = rm.runlist_id(SUBDEVICE, engine_type)?;
        if let Some(log) = log { log(&format!("[nv-m1d] VRAM A={a:#010x} B={b:#010x}")); }
        for (handle, list, phys, len) in memory {
            rm.register_memory(DEVICE, handle, list, phys, len)?;
        }
        let [vram_a, vram_b, src, dst, semaphore, ring, push, _userd] = spans.map(|(va, _)| GpuPtr(va));
        let vas = CopyVas { src, vram_a, vram_b, dst, semaphore };
        rm.alloc(SUBDEVICE, USERMODE, Allocation::Usermode)?;
        let method_bytes = rm.fault_method_buffer_size(SUBDEVICE)?;
        let methods = DmaBuf::new(tx, method_buffer_capacity(method_bytes)?, 0)?;
        // The size is known only after boot. Check the new allocation against
        // every live span before writing, and pin it before publishing its PA.
        validate_dma(&tx.pci_desc(), pinned.iter().chain(logs.iter()).chain(host.allocations())
            .chain([rm.shared_dma()?, &methods]))?;
        let backing = host.channel_memory(&methods, method_bytes);
        let method_index = pinned.len();
        pinned.push(methods);
        host.reset_channel_memory(&pinned[method_index])?;
        let direct = ChannelParent::Device { device: DEVICE, vaspace: VASPACE };
        let activation = alloc_channel(rm, direct, backing, ring.0, engine_type, log)
            .and_then(|()| rm.bind_channel(CHANNEL, engine_type))
            .and_then(|()| rm.schedule(CHANNEL));
        match activation {
            Ok(()) => {
                rm.alloc(CHANNEL, CE, Allocation::CopyEngine { engine_type })?;
            }
            // Only a definitive rejection before submission permits reusing the slot.
            Err(NvError::GspRpc { function, status }) if status != NV_OK
                && matches!(function, NV_VGPU_MSG_FUNCTION_GSP_RM_ALLOC | NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL) => {
                if function == NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL {
                    rm.free_last(DEVICE, CHANNEL)?;
                }
                if let Some(log) = log { log("[nv-m1d] direct path rejected, retrying grouped"); }
                host.reset_channel_memory(&pinned[method_index])?;
                rm.alloc(DEVICE, GROUP, Allocation::ChannelGroup { error: 0, ecc_error: 0, vaspace: VASPACE, engine_type })?;
                rm.alloc(GROUP, CONTEXT_SHARE, Allocation::ContextShare { vaspace: VASPACE })?;
                let group = ChannelParent::Group { group: GROUP, context: CONTEXT_SHARE };
                alloc_channel(rm, group, backing, ring.0, engine_type, log)?;
                rm.alloc(CHANNEL, CE, Allocation::CopyEngine { engine_type })?;
                rm.bind_channel(CHANNEL, engine_type)?;
                rm.schedule(GROUP)?;
            }
            Err(err) => return Err(err),
        }
        let token = work_submit_token(runlist_id, FIRST_HW_CHID);
        if let Some(log) = log {
            log(&format!("[nv-m1d] runlist_id={runlist_id:#06x} hw_chid={FIRST_HW_CHID} token={token:#010x}"));
        }
        host.submit(&vas, push.0, token, log, || rm.set_pending(true))?;
        let start = usermode_time(tx);
        let fence = host.wait_for_fence(log);
        if fence.is_ok() { rm.set_pending(false); }
        // The WFI release proves completion. USERD +0x88 is ignored on 0xca6f.
        if let Some(log) = log {
            match Progress::read(host) {
                Ok(state) if fence.is_err() => log_timeout(tx, host, start, state, log),
                Ok(state) => log(&format!("[nv-m1d] USERD +0x88={:#010x} +0x8c={:#010x} semaphore={:#018x}",
                    state.get, state.put, state.semaphore)),
                Err(err) => log(&format!("[nv-m1d] USERD/semaphore unavailable ({err})")),
            }
        }
        rm.check_channel_events()?;
        fence?;
        if let Some(log) = log {
            log(&format!("[nv-m1d] fence ok hw_chid={FIRST_HW_CHID} token={token:#010x}"));
        }
        host.verify()?;
        if let Some(log) = log { log("[nv-m1d] 65536/65536 matched, host guards intact"); }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_diagnostic_rejects_torn_or_inaccessible_readings() {
        let tx = crate::gsp_boot::gb202::fsp::tests::Channel::cold();
        tx.samples(0xbb0084, [1, 1, 1, 2, 2, 2, u32::MAX, u32::MAX]);
        tx.samples(0xbb0080, [27, 0, 0xbadf_5040, 31]);
        assert_eq!(usermode_time(&tx), Some((1 << 32) + 27));
        for _ in 0..3 { assert_eq!(usermode_time(&tx), None); }
    }

    #[test]
    fn channel_reset_clears_userd_and_method_padding_without_touching_copy_buffers() {
        let tx = crate::SimNvTransport::default();
        let host = crate::gb202_copy::HostBuffers::prepare(&tx).unwrap();
        let methods = DmaBuf::new(&tx, 3 * PAGE, 0).unwrap();
        let [src, dst, semaphore, ring, push, userd] = host.buffers();
        for buf in [src, dst, semaphore, ring, push, userd, &methods] {
            buf.fill(0, buf.len(), 0xab).unwrap();
        }
        host.reset_channel_memory(&methods).unwrap();
        assert_eq!(userd.read_u64(0x88).unwrap(), 0);
        assert_eq!(userd.read_u64(PAGE - 8).unwrap(), 0);
        assert_eq!(methods.read_u64(methods.len() - 8).unwrap(), 0);
        for buf in [src, dst, semaphore, ring, push] {
            assert_eq!(buf.read_u32(0).unwrap(), 0xabab_abab);
        }
    }

    #[test]
    fn fence_timeout_reports_both_cursors_and_full_semaphore() {
        use std::cell::RefCell;
        thread_local! { static LOG: RefCell<String> = const { RefCell::new(String::new()) }; }
        let tx = crate::SimNvTransport::default();
        let host = HostBuffers::prepare(&tx).unwrap();
        let [_, _, semaphore, _, _, userd] = host.buffers();
        userd.write_u32(0x88, 3).unwrap();
        userd.write_u32(0x8c, 5).unwrap();
        semaphore.write_u64(PAGE, 0x1234_5678_89ab_cdef).unwrap();
        let result = host.wait_for_fence(Some(|line| LOG.with(|s| s.borrow_mut().push_str(line))));
        assert_eq!(result, Err(NvError::GspTimeout("GB202 64-bit copy fence")));
        assert_eq!(LOG.with(|s| s.take()), "[nv-m1d] fence timeout USERD GPGet=0x00000003 GPPut=0x00000005 semaphore=0x1234567889abcdef expected=0xdeadbeefcafe1d01");
    }

    #[test]
    fn fault_method_buffer_rounds_only_the_allocation_and_bounds_firmware_sizes() {
        for (size, capacity) in [(1, PAGE), (4095, PAGE), (4096, PAGE), (4097, 2 * PAGE),
            (0x43f1, 5 * PAGE), (0x007f_ffff, 0x0080_0000), (0x0080_0000, 0x0080_0000)]
        {
            assert_eq!(method_buffer_capacity(size), Ok(capacity));
        }
        for size in [0, 0x0080_0001, 0x0100_0000, 0x0100_0001, u32::MAX] {
            assert!(matches!(method_buffer_capacity(size), Err(NvError::FirmwareBad(_))));
        }
    }

    #[test]
    fn validates_all_mappings_including_control_pages() {
        let mut spans = [(VA_BASE, COPY_BYTES), (VA_BASE + COPY_BYTES, PAGE_BYTES), (COPY_LIMIT - PAGE_BYTES, PAGE_BYTES)];
        assert!(validate_mappings(&spans).is_ok());
        for va in [0, VA_BASE - PAGE_BYTES, VA_BASE + 1, VA_BASE + COPY_BYTES - PAGE_BYTES,
            VA_BASE + COPY_BYTES, COPY_LIMIT, u64::MAX - 4095]
        {
            spans[2].0 = va;
            assert!(validate_mappings(&spans).is_err());
        }
    }

    #[test]
    fn tlb_flush_checks_all_registers_splits_high_pgd_and_bounds_poll() {
        use crate::gsp_boot::gb202::fsp::tests::Channel;
        let tx = Channel::cold();
        let root = 0x000a_bc12_3456_7000;
        for invalid in [0xbadf_5040, u32::MAX] {
            for bad in [0xb830a0, 0xb830a4, 0xb830b0] {
                for reg in [0xb830a0, 0xb830a4, 0xb830b0] {
                    tx.samples(reg, [if reg == bad { invalid } else { 0 }]);
                }
                assert!(matches!(flush_tlb(&tx, root, None), Err(NvError::Mmu(_))));
                assert!(tx.writes.lock().unwrap().is_empty());
            }
        }
        tx.samples(0xb830b0, [0, 0xbadf_4100]);
        assert!(matches!(flush_tlb(&tx, root, None), Err(NvError::Mmu(_))));
        assert_eq!(*tx.writes.lock().unwrap(), [(0xb830a0, 0x1234_5672), (0xb830a4, 0xabc), (0xb830b0, 0x8000_0003)]);
        tx.samples(0xb830b0, [0, 0x8000_0003]);
        assert!(matches!(flush_tlb(&tx, root, None), Err(NvError::GspTimeout(_))));
        assert_eq!(tx.monotonic_ns(), 100_000_000);
    }

    fn framebuffer() -> R570StaticInfo {
        let mut info = R570StaticInfo {
            reply_len: 2416, anchor_f: 1224, fb_length: 32_607 << 20, gpu_name: "GB202".into(),
            bar1_pde_base: 0x7e7996000, bar2_pde_base: 0x7e7ba2000,
            non_wpr_heap_offset: 0x7e7c00000, frts_offset: 0x7f4200000,
            fb_regions: vec![crate::R570FbRegion {
                base: 0, limit: 0x1ffff, reserved: 0x20000, performance: 0,
                support_compressed: false, support_iso: false, b_protected: false,
            }; 2],
        };
        info.fb_regions[1].base = 0x20000;
        info.fb_regions[1].limit = 0x7e192ffff;
        info.fb_regions[1].reserved = 0;
        info
    }

    #[test]
    fn physical_slices_above_gop_respect_inclusive_fb_limit() {
        let mut info = framebuffer();
        let pair = (0x0200_0000, 0x0210_0000);
        assert_eq!(vram_slices(&info), Ok(pair));
        info.fb_regions[1].base = 0x0168_0001;
        assert_eq!(vram_slices(&info), Ok((0x0210_0000, 0x0220_0000)));
        info.fb_regions[1].base = 0x20000;
        let last = pair.1 + COPY_BYTES - 1;
        info.fb_regions[1].limit = last;
        assert_eq!(vram_slices(&info), Ok(pair));
        for bad in [0x0167_ffff, pair.0, last - 1, info.fb_length] {
            info.fb_regions[1].limit = bad;
            assert!(vram_slices(&info).is_err());
        }
        info.fb_length = u64::MAX;
        info.fb_regions[1].limit = u64::MAX - 1;
        for distance in [0x0040_0000, 0x0098_0000, 0x00a0_0000] {
            info.fb_regions[1].base = u64::MAX - distance;
            assert!(vram_slices(&info).is_err());
        }
    }

    #[test]
    fn refuses_reserved_protected_or_overlapping_fb_before_registration() {
        let mut info = framebuffer();
        info.fb_regions[1].b_protected = true;
        assert!(vram_slices(&info).is_err());
        info.fb_regions[1].b_protected = false;
        info.fb_regions[1].reserved = PAGE_BYTES;
        assert!(vram_slices(&info).is_err());
        let offset = 0x0210_ffff;
        for bad in [
            R570StaticInfo { bar1_pde_base: offset, ..framebuffer() },
            R570StaticInfo { bar2_pde_base: offset, ..framebuffer() },
            R570StaticInfo { non_wpr_heap_offset: offset, ..framebuffer() },
            R570StaticInfo { frts_offset: offset, ..framebuffer() },
        ] {
            assert!(vram_slices(&bad).is_err());
        }
        let mut overlap = framebuffer();
        overlap.fb_regions.push(crate::R570FbRegion {
            base: offset, limit: offset + PAGE_BYTES - 1, ..overlap.fb_regions[0].clone()
        });
        assert!(vram_slices(&overlap).is_err());
        overlap.fb_regions.truncate(1);
        assert!(vram_slices(&overlap).is_err());
    }
}
