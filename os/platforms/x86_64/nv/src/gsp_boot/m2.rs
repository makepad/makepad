//! GB202 seamless display proof (nvidia.gb202-display r5).
//! Populates display instance memory and a non-destructive VRAM test surface
//! through the verified 0xcab5 Copy Engine over static multi-window NV_MMU_VER3
//! page tables (zero unmapped BAR1 writes, zero runtime TLB remapping),
//! discovers the active UEFI GOP head/SOR/window, snapshots the armed mirror
//! before Core allocation, binds Core (0xca7d) + Window (0xca7e) pushbuffers
//! via 0x20800a58, commits an interlocked flip to the VRAM test surface,
//! commits a standalone Window flip back to UEFI GOP, and tears down
//! cooperatively.

use super::m1d::{flush_tlb, method_buffer_capacity};
use super::{le32, le64, resources::is_pri_invalid, validate_dma, DmaBuf, NvError, NvTransport, R570Boot, R570StaticInfo, PAGE};
use crate::ce;
use crate::disp_gb202::{
    self, nvca7d, nvca7e, AddrSpace, AddressTarget, ChannelPbSize, CpuCacheAttr, DispAddress,
    DispChannel, DispChannelPushbuffer, DispInstMemParams, DispNotifier, DispQuery, DispReply,
    DispStaticInfo, HeadMirrorSnapshot, NotifierStatus, Nvca70AllocParams, PBTargetAperture,
    WindowFlip, WindowFormat,
};
use crate::gb202_copy::VA_BASE;
use crate::gsp_rpc::gb202::mmu_v3::{Aperture, PageTables};
use crate::gsp_rpc::gb202::rm::{
    work_submit_token, Allocation, ChannelMemory, ChannelParent, MemoryList, Objects, FIRST_HW_CHID,
};
use crate::pushbuf::{PushBuf, SUBCH_COPY, USERD_GP_PUT};
use crate::regs::{
    BLACKWELL_DMA_COPY_B, NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2, NV_USERMODE_NOTIFY_CHANNEL_PENDING,
};
use crate::surface::SurfaceLayout;
use std::sync::atomic::{fence, Ordering};

const CLIENT: u32 = 0xc1d0_0001;
const DEVICE: u32 = 1;
const SUBDEVICE: u32 = 2;
const VASPACE: u32 = 3;
const MEM_SRC: u32 = 4;
const MEM_DST: u32 = 5;
const MEM_SEM: u32 = 6;
const MEM_RING: u32 = 7;
const MEM_PUSH: u32 = 8;
const MEM_USERD: u32 = 9;
const USERMODE: u32 = 10;
const CHANNEL: u32 = 11;
const CE: u32 = 12;
const DISP_COMMON: u32 = 20;
const DISP_ROOT: u32 = 21;
const DISP_CORE: u32 = 22;
const DISP_WINDOW: u32 = 23;

const GOP_END: u64 = 0x0168_0000;
const INST_MEM_BYTES: u64 = 0x1_0000;
const FB_MAP_WINDOWS: usize = 16; // 32 MiB static VRAM aperture (covers up to 4K 32bpp).
const FB_MAP_BYTES: usize = FB_MAP_WINDOWS * (2 * 1024 * 1024);
const VA_SIZE: u64 = 1 << 40;
const SLAB_BYTES: usize = 64 * 1024;
const SRC_SLABS: usize = 5;
const SRC_BYTES: usize = SRC_SLABS * SLAB_BYTES;
const GPFIFO_ENTRIES: u32 = 128;
const USERMODE_BASE: u32 = 0x00bb_0000;
const CE_FENCE_BASE: u64 = 0xcafe_d15a_0000_0000;
const CE_TIMEOUT_NS: u64 = 2_000_000_000;

const VA_SRC: u64 = VA_BASE;
const VA_DST: u64 = VA_SRC + SRC_BYTES as u64;
const VA_SEM: u64 = VA_DST + PAGE as u64;
const VA_RING: u64 = VA_SEM + PAGE as u64;
const VA_PUSH: u64 = VA_RING + PAGE as u64;
const VA_USERD: u64 = VA_PUSH + PAGE as u64;
const VA_INST: u64 = VA_BASE + 0x10_0000;
const VA_FB: u64 = VA_BASE + 0x20_0000;

const PB_SIZE: ChannelPbSize = ChannelPbSize::KiB16;
const PB_BYTES: usize = PB_SIZE.bytes() as usize;
const WIN_NOTIF1_OFFSET: usize = 0x00;
const WIN_NOTIF2_OFFSET: usize = 0x40;
const WIN_SEM1_OFFSET: usize = 0x100;
const WIN_SEM2_OFFSET: usize = 0x140;
const SEM_FLIP1: u64 = 0xcafe_d15b_0000_0001;
const SEM_FLIP2: u64 = 0xcafe_d15b_0000_0002;
const FLIP_TIMEOUT_NS: u64 = 1_500_000_000;
const STANDALONE_PROBE_NS: u64 = 400_000_000;
const HOLD_VISIBLE_MS: u64 = 500;
const PDISP_EN1_VBLANK_A: u32 = 0x0061_1800;
const PDISP_EN1_VBLANK_B: u32 = 0x0061_1ef0;
const PDISP_FE_REARM: u32 = 0x0061_1f34;

const CLASSLIST_SLOTS: usize = 200;
const CLASSLIST_BYTES: usize = 4 + 4 * CLASSLIST_SLOTS;

const DISP_CAPS_SYS_CAP: u32 = 0x0064_0000;
const SYSTEM_GET_CAPS_V2: u32 = 0x0073_0101;
const SYSTEM_GET_SCANLINE: u32 = 0x0073_0104;
const SYSTEM_GET_VBLANK_COUNTER: u32 = 0x0073_0105;
const SYSTEM_GET_VBLANK_ENABLE: u32 = 0x0073_0106;
const SYSTEM_GET_BOOT_DISPLAYS: u32 = 0x0073_011e;
const SPECIFIC_GET_ALL_HEAD_MASK: u32 = 0x0073_0287;
const SPECIFIC_OR_GET_INFO: u32 = 0x0073_028b;
const IDLE_CHANNEL: u32 = 0xc370_0101;
const GET_CHANNEL_INFO: u32 = 0xc370_0104;

const WATCH_CLASSES: [u32; 14] = [
    0x0005, 0x0073, 0xc372, 0xca6f, 0xca70, 0xca73, 0xca7a,
    0xca7b, 0xca7d, 0xca7e, 0xcab5, 0xce97, 0xcec0, 0xcfb7,
];
const REQUIRED_DISP_CLASSES: [u32; 4] = [
    disp_gb202::NV04_DISPLAY_COMMON,
    disp_gb202::NVCA70_DISPLAY,
    disp_gb202::NVCA7D_CORE_CHANNEL_DMA,
    disp_gb202::NVCA7E_WINDOW_CHANNEL_DMA,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Band {
    Teal = 1,
    Slate = 2,
    Stripe = 3,
    Amber = 4,
}

impl Band {
    fn of_row(y: u32, height: u32) -> Self {
        let band_h = (height / 12).max(1);
        let mid = height / 2;
        if y < band_h {
            Self::Teal
        } else if y + band_h >= height {
            Self::Amber
        } else if y.abs_diff(mid) < 12 {
            Self::Stripe
        } else {
            Self::Slate
        }
    }

    fn bgra(self) -> [u8; 4] {
        match self {
            Self::Teal => [0x85, 0xa0, 0x16, 0xff],
            Self::Slate => [0x24, 0x1a, 0x18, 0xff],
            Self::Stripe => [0xf0, 0xf0, 0xf0, 0xff],
            Self::Amber => [0x22, 0x7e, 0xe6, 0xff],
        }
    }

    fn slab_offset(self) -> usize {
        (self as usize) * SLAB_BYTES
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OrInfo {
    index: u32,
    or_type: u32,
    protocol: u32,
    dcb_index: u32,
    vbios_address: u64,
    lit_by_vbios: u8,
    disp_dynamic: u8,
}

impl OrInfo {
    fn request(subdevice: u32, display_id: u32) -> [u8; 56] {
        let mut p = [0; 56];
        p[..4].copy_from_slice(&subdevice.to_le_bytes());
        p[4..8].copy_from_slice(&display_id.to_le_bytes());
        p
    }

    fn parse(subdevice: u32, display_id: u32, p: &[u8]) -> Result<Self, NvError> {
        if p.len() != 56 || le32(p, 0) != subdevice || le32(p, 4) != display_id {
            return Err(NvError::FirmwareBad("invalid SPECIFIC_OR_GET_INFO reply"));
        }
        Ok(Self {
            index: le32(p, 0x08),
            or_type: le32(p, 0x0c),
            protocol: le32(p, 0x10),
            dcb_index: le32(p, 0x24),
            vbios_address: le64(p, 0x28),
            lit_by_vbios: p[0x30],
            disp_dynamic: p[0x31],
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PreCoreWindow {
    window: u32,
    fmt_bounds: u32,
    use_bounds: u32,
    phys_mask: u32,
    iso_hi: u32,
    iso_lo: u32,
    planar0: u32,
}

impl PreCoreWindow {
    fn restore_target(self, fallback_pitch: u32) -> (u64, u32) {
        let enabled = self.iso_lo & 1 != 0;
        let is_pitch = self.iso_lo & nvca7e::KIND_BLOCKLINEAR == 0;
        let target = (self.iso_lo >> 2) & 3;
        if enabled && is_pitch && target == AddressTarget::PhysicalNvm as u32 {
            let addr = (u64::from(self.iso_hi) << 32) | u64::from(self.iso_lo & !0xf);
            let pitch_units = self.planar0 & nvca7e::PITCH_MAX;
            let pitch = if pitch_units != 0 { pitch_units << 6 } else { fallback_pitch };
            (addr, pitch)
        } else {
            (0, fallback_pitch)
        }
    }
}

struct CeIndices {
    src: usize,
    dst: usize,
    sem: usize,
    ring: usize,
    push: usize,
    userd: usize,
    token: u32,
    gp_put: u32,
    fence_seq: u64,
}

impl CeIndices {
    fn emit_copy(pb: &mut PushBuf, src_va: u64, dst_va: u64, len: u32) {
        pb.inc(SUBCH_COPY, ce::NVC9B5_OFFSET_IN_UPPER, &[
            (src_va >> 32) as u32, src_va as u32,
            (dst_va >> 32) as u32, dst_va as u32,
            len, len, len, 1,
        ]);
        pb.inc(SUBCH_COPY, ce::NVC9B5_LAUNCH_DMA, &[
            ce::LAUNCH_DMA_TRANSFER_NON_PIPELINED
                | ce::LAUNCH_DMA_FLUSH
                | ce::LAUNCH_DMA_SRC_PITCH
                | ce::LAUNCH_DMA_DST_PITCH,
        ]);
    }

    fn submit_and_wait<T: NvTransport>(
        &mut self, tx: &T, rm: &mut Objects<'_, '_, T>, pinned: &[DmaBuf<'_, T>], pb: &mut PushBuf,
    ) -> Result<(), NvError> {
        self.fence_seq += 1;
        let target_fence = CE_FENCE_BASE + self.fence_seq;
        pb.sem_release(VA_SEM, target_fence, true);
        let bytes = pb.bytes();
        if bytes.len() > PAGE {
            return Err(NvError::InvalidArg("GB202 M2 CE pushbuffer exceeds 4 KiB page"));
        }
        let push = &pinned[self.push];
        let ring = &pinned[self.ring];
        let userd = &pinned[self.userd];
        let sem = &pinned[self.sem];

        push.write(0, &bytes)?;
        push.sync_range(0, bytes.len())?;

        let slot = (self.gp_put % GPFIFO_ENTRIES) as usize;
        ring.write_u32(slot * 8, VA_PUSH as u32)?;
        ring.write_u32(slot * 8 + 4, (VA_PUSH >> 32) as u32 | (pb.words.len() as u32) << 10)?;
        ring.sync_range(slot * 8, 8)?;

        fence(Ordering::SeqCst);
        rm.set_pending(true);
        self.gp_put = (self.gp_put + 1) % GPFIFO_ENTRIES;
        userd.write_u32(USERD_GP_PUT, self.gp_put)?;
        userd.sync_range(USERD_GP_PUT, 4)?;
        fence(Ordering::SeqCst);
        let _flush = userd.read_u32(0)?;
        tx.bar0_write32(USERMODE_BASE + NV_USERMODE_NOTIFY_CHANNEL_PENDING, self.token);

        let deadline = tx.monotonic_ns().saturating_add(CE_TIMEOUT_NS);
        loop {
            sem.sync_range(0, 8)?;
            if sem.read_u64(0)? == target_fence {
                rm.set_pending(false);
                rm.check_channel_events()?;
                return Ok(());
            }
            if tx.monotonic_ns() >= deadline {
                let _ = rm.check_channel_events();
                return Err(NvError::GspTimeout("GB202 M2 CE VRAM upload fence"));
            }
            tx.delay_us(100);
        }
    }

    fn zero_inst_verified<T: NvTransport>(
        &mut self, tx: &T, rm: &mut Objects<'_, '_, T>, pinned: &[DmaBuf<'_, T>], bytes: usize,
    ) -> Result<(), NvError> {
        if bytes == 0 || bytes > SLAB_BYTES || bytes % PAGE != 0 {
            return Err(NvError::InvalidArg("GB202 M2 invalid CE zero size"));
        }
        pinned[self.dst].fill(0, PAGE, 0xa5)?;
        pinned[self.dst].sync()?;
        let mut pb = PushBuf::new();
        pb.set_object(SUBCH_COPY, BLACKWELL_DMA_COPY_B);
        Self::emit_copy(&mut pb, VA_SRC, VA_INST, bytes as u32);
        Self::emit_copy(&mut pb, VA_INST, VA_DST, PAGE as u32);
        self.submit_and_wait(tx, rm, pinned, &mut pb)?;
        pinned[self.dst].sync()?;
        let mut back = [0u8; PAGE];
        pinned[self.dst].read(0, &mut back)?;
        if back.iter().any(|&b| b != 0) {
            return Err(NvError::FirmwareBad("GB202 M2 CE VRAM zero readback mismatch"));
        }
        Ok(())
    }

    fn fill_pattern_verified<T: NvTransport>(
        &mut self, tx: &T, rm: &mut Objects<'_, '_, T>, pinned: &[DmaBuf<'_, T>],
        width: u32, height: u32, pitch: u32, log: Option<fn(&str)>,
    ) -> Result<(u32, u32), NvError> {
        let row_bytes = pitch as usize;
        let total_bytes = u64::from(pitch) * u64::from(height);
        if row_bytes == 0 || row_bytes > SLAB_BYTES || row_bytes % 64 != 0
            || (width as usize) * 4 > row_bytes || total_bytes > FB_MAP_BYTES as u64
        {
            return Err(NvError::InvalidArg("GB202 M2 invalid test surface geometry"));
        }
        let rows_per_slab = (SLAB_BYTES / row_bytes).max(1);
        let build_slab = |band: Band| -> Vec<u8> {
            let mut row = vec![0u8; row_bytes];
            let bgra = band.bgra();
            for px in row[..(width as usize * 4)].chunks_exact_mut(4) {
                px.copy_from_slice(&bgra);
            }
            let mut slab = vec![0u8; SLAB_BYTES];
            for r in 0..rows_per_slab {
                slab[r * row_bytes..(r + 1) * row_bytes].copy_from_slice(&row);
            }
            slab
        };
        let slabs = [
            (Band::Teal, build_slab(Band::Teal)),
            (Band::Slate, build_slab(Band::Slate)),
            (Band::Stripe, build_slab(Band::Stripe)),
            (Band::Amber, build_slab(Band::Amber)),
        ];
        for (band, slab) in &slabs {
            pinned[self.src].write(band.slab_offset(), slab)?;
        }
        pinned[self.src].sync()?;

        let verify_rows = [0u32, height / 2, height - 1];
        let verify_len = row_bytes.min(1024);
        let mut batches = 0u32;
        let mut copies = 0u32;
        let mut verified = [false; 3];
        let mut y = 0u32;

        while y < height {
            let mut pb = PushBuf::new();
            pb.set_object(SUBCH_COPY, BLACKWELL_DMA_COPY_B);
            let y_start = y;
            while y < height && pb.words.len() + 48 <= PAGE / 4 {
                let band = Band::of_row(y, height);
                let mut count = 1u32;
                while (count as usize) < rows_per_slab && y + count < height {
                    if Band::of_row(y + count, height) != band {
                        break;
                    }
                    count += 1;
                }
                let dst_va = VA_FB + u64::from(y) * u64::from(pitch);
                let src_va = VA_SRC + band.slab_offset() as u64;
                Self::emit_copy(&mut pb, src_va, dst_va, count * pitch);
                copies += 1;
                y += count;
            }
            if y == y_start {
                return Err(NvError::InvalidArg("GB202 M2 CE batch made no row progress"));
            }

            let mut checks = Vec::new();
            for (slot, &vy) in verify_rows.iter().enumerate() {
                if !verified[slot] && (y_start..y).contains(&vy) {
                    if checks.is_empty() {
                        pinned[self.dst].fill(0, PAGE, 0xa5)?;
                        pinned[self.dst].sync()?;
                    }
                    let row_va = VA_FB + u64::from(vy) * u64::from(pitch);
                    Self::emit_copy(&mut pb, row_va, VA_DST + (slot * 1024) as u64, verify_len as u32);
                    checks.push((slot, vy, Band::of_row(vy, height)));
                }
            }

            self.submit_and_wait(tx, rm, pinned, &mut pb)?;
            batches += 1;

            if !checks.is_empty() {
                pinned[self.dst].sync()?;
                let mut back = vec![0u8; verify_len];
                for (slot, vy, band) in checks {
                    pinned[self.dst].read(slot * 1024, &mut back)?;
                    let expected = &slabs[band as usize - 1].1[..verify_len];
                    if back != expected {
                        if let Some(log) = log {
                            let n = verify_len.min(16);
                            log(&format!(
                                "[nv-m2] ce verify mismatch batch={batches} slot={slot} vy={vy} band={band:?} got={:02x?} want={:02x?}",
                                &back[..n], &expected[..n]
                            ));
                        }
                        return Err(NvError::FirmwareBad("GB202 M2 CE pattern VRAM readback mismatch"));
                    }
                    verified[slot] = true;
                }
            }
        }
        if !verified.iter().all(|&v| v) {
            return Err(NvError::FirmwareBad("GB202 M2 CE pattern verification incomplete"));
        }
        Ok((batches, copies))
    }
}

fn setup_ce<'a, T: NvTransport>(
    tx: &'a T, rm: &mut Objects<'_, '_, T>,
    logs: &[DmaBuf<'a, T>; 3], pinned: &mut Vec<DmaBuf<'a, T>>,
    m2_tables: &mut Option<PageTables<'a, T>>, inst_vram: u64, fb_vram: u64,
    log: Option<fn(&str)>,
) -> Result<CeIndices, NvError> {
    let mut tables = PageTables::new_windows(tx, VA_BASE, 1 + FB_MAP_WINDOWS)?;
    let src = DmaBuf::new(tx, SRC_BYTES, 0)?;
    let dst = DmaBuf::new(tx, PAGE, 0)?;
    let sem = DmaBuf::new(tx, PAGE, 0)?;
    let ring = DmaBuf::new(tx, PAGE, 0)?;
    let push = DmaBuf::new(tx, PAGE, 0)?;
    let userd = DmaBuf::new(tx, PAGE, 0)?;
    let instance = DmaBuf::new(tx, PAGE, 0)?;
    let method_bytes = rm.fault_method_buffer_size(SUBDEVICE)?;
    let methods = DmaBuf::new(tx, method_buffer_capacity(method_bytes)?, 0)?;

    validate_dma(
        &tx.pci_desc(),
        pinned.iter().chain(logs.iter()).chain(tables.buffers())
            .chain([rm.shared_dma()?, &src, &dst, &sem, &ring, &push, &userd, &instance, &methods]),
    )?;
    for buf in [&src, &dst, &sem, &ring, &push, &userd, &instance, &methods] {
        buf.fill(0, buf.len(), 0)?;
        buf.sync()?;
    }

    let mappings = [
        (MEM_SRC, VA_SRC, src.dma(), SRC_BYTES),
        (MEM_DST, VA_DST, dst.dma(), PAGE),
        (MEM_SEM, VA_SEM, sem.dma(), PAGE),
        (MEM_RING, VA_RING, ring.dma(), PAGE),
        (MEM_PUSH, VA_PUSH, push.dma(), PAGE),
        (MEM_USERD, VA_USERD, userd.dma(), PAGE),
    ];
    for &(_, va, phys, len) in &mappings {
        tables.map(va, phys, len, Aperture::Coherent)?;
    }
    tables.map(VA_INST, inst_vram, INST_MEM_BYTES as usize, Aperture::Vram)?;
    tables.map(VA_FB, fb_vram, FB_MAP_BYTES, Aperture::Vram)?;
    tables.sync()?;
    let pgd = tables.root_dma();
    let backing = ChannelMemory {
        instance: instance.dma(),
        userd: userd.dma(),
        methods: methods.dma(),
        method_bytes,
    };

    let base_idx = pinned.len();
    pinned.extend([src, dst, sem, ring, push, userd, instance, methods]);
    *m2_tables = Some(tables);

    rm.bind_vaspace(DEVICE, VASPACE, pgd, (VA_BASE, VA_SIZE))?;
    flush_tlb(tx, pgd, log)?;
    let engine_type = rm.copy_engine(SUBDEVICE)?;
    let runlist_id = rm.runlist_id(SUBDEVICE, engine_type)?;
    for (handle, _, phys, len) in mappings {
        rm.register_memory(DEVICE, handle, MemoryList::System, phys, len)?;
    }
    rm.alloc(SUBDEVICE, USERMODE, Allocation::Usermode)?;
    let direct = ChannelParent::Device { device: DEVICE, vaspace: VASPACE };
    let ch = rm.alloc(DEVICE, CHANNEL, Allocation::Channel {
        memory: backing, ring_va: VA_RING, parent: direct, engine_type, admin: false,
    })?;
    if ch.len() != 368 {
        return Err(NvError::FirmwareBad("GB202 invalid V570 channel reply"));
    }
    rm.bind_channel(CHANNEL, engine_type)?;
    rm.schedule(CHANNEL)?;
    rm.alloc(CHANNEL, CE, Allocation::CopyEngine { engine_type })?;
    let token = work_submit_token(runlist_id, FIRST_HW_CHID);
    if let Some(log) = log {
        log(&format!(
            "[nv-m2] ce ready engine={engine_type:#x} runlist_id={runlist_id:#06x} token={token:#010x} fb_va={VA_FB:#x}->{fb_vram:#x} ({} MiB static)",
            FB_MAP_BYTES >> 20
        ));
    }
    Ok(CeIndices {
        src: base_idx,
        dst: base_idx + 1,
        sem: base_idx + 2,
        ring: base_idx + 3,
        push: base_idx + 4,
        userd: base_idx + 5,
        token,
        gp_put: 0,
        fence_seq: 0,
    })
}

fn parse_classlist(reply: &[u8]) -> Result<Vec<u32>, NvError> {
    if reply.len() != CLASSLIST_BYTES {
        return Err(NvError::FirmwareBad("invalid GB202 GET_CLASSLIST_V2 reply size"));
    }
    let count = le32(reply, 0) as usize;
    if count > CLASSLIST_SLOTS {
        return Err(NvError::FirmwareBad("invalid GB202 GET_CLASSLIST_V2 count"));
    }
    Ok((0..count).map(|i| le32(reply, 4 + i * 4)).collect())
}

fn vram_disp_slices(info: &R570StaticInfo, fb_bytes: u64) -> Result<(u64, u64), NvError> {
    if fb_bytes == 0 || fb_bytes % 4096 != 0 {
        return Err(NvError::InvalidArg("GB202 invalid M2 test framebuffer size"));
    }
    let free = info.fb_regions.get(1).ok_or(NvError::FirmwareBad("missing GB202 FB[1]"))?;
    let lo = free.base.max(GOP_END);
    let hi = free.limit;
    if free.b_protected || free.reserved != 0 || hi >= info.fb_length
        || info.fb_regions.iter().enumerate().any(|(i, r)| i != 1 && r.base <= hi && lo <= r.limit)
        || [info.bar1_pde_base, info.bar2_pde_base, info.non_wpr_heap_offset, info.frts_offset]
            .into_iter().any(|offset| (lo..=hi).contains(&offset))
    {
        return Err(NvError::FirmwareBad("GB202 FB[1] unavailable or overlaps reserved memory"));
    }
    let inst = lo.checked_add(0x0098_0000)
        .and_then(|v| v.checked_next_multiple_of(0x0010_0000))
        .ok_or(NvError::FirmwareBad("GB202 display inst mem offset wraps"))?;
    let test_fb = inst.checked_add(0x0200_0000)
        .and_then(|v| v.checked_next_multiple_of(0x0020_0000))
        .ok_or(NvError::FirmwareBad("GB202 test framebuffer offset wraps"))?;
    let fits = |base: u64, len: u64| {
        base >= lo && base.checked_add(len - 1).is_some_and(|last| last <= hi)
    };
    if inst % INST_MEM_BYTES != 0 || !fits(inst, INST_MEM_BYTES) || !fits(test_fb, fb_bytes)
        || inst + INST_MEM_BYTES > test_fb
    {
        return Err(NvError::FirmwareBad("GB202 unsafe M2 VRAM slices in FB[1]"));
    }
    Ok((inst, test_fb))
}

fn spans_overlap(a: u64, a_len: u64, b: u64, b_len: u64) -> bool {
    let a_end = a.saturating_add(a_len);
    let b_end = b.saturating_add(b_len);
    a < b_end && b < a_end
}

fn bar0_checked<T: NvTransport>(tx: &T, off: u32) -> Result<u32, NvError> {
    let val = tx.bar0_read32(off);
    if is_pri_invalid(val) {
        return Err(NvError::InvalidArg("GB202 inaccessible display BAR0 register"));
    }
    Ok(val)
}

fn query_common<T: NvTransport>(rm: &mut Objects<'_, '_, T>, q: DispQuery) -> Result<DispReply, NvError> {
    let (cmd, req) = q.request(0)?;
    let reply = rm.control(DISP_COMMON, cmd, &req)?;
    q.parse_reply(0, &reply)
}

fn query_scanline<T: NvTransport>(rm: &mut Objects<'_, '_, T>, head: u32) -> Result<u32, NvError> {
    let mut req = [0u8; 20];
    req[4..8].copy_from_slice(&head.to_le_bytes());
    let reply = rm.control(DISP_COMMON, SYSTEM_GET_SCANLINE, &req)?;
    if reply.len() != 20 {
        return Err(NvError::FirmwareBad("invalid GET_SCANLINE reply"));
    }
    Ok(le32(&reply, 8))
}

fn query_vblank<T: NvTransport>(rm: &mut Objects<'_, '_, T>, head: u32) -> Result<u32, NvError> {
    let mut req = [0u8; 16];
    req[4..8].copy_from_slice(&head.to_le_bytes());
    let reply = rm.control(DISP_COMMON, SYSTEM_GET_VBLANK_COUNTER, &req)?;
    if reply.len() != 16 {
        return Err(NvError::FirmwareBad("invalid GET_VBLANK_COUNTER reply"));
    }
    Ok(le32(&reply, 12))
}

fn query_channel_info<T: NvTransport>(
    rm: &mut Objects<'_, '_, T>, channel: DispChannel,
) -> Result<(u8, u32), NvError> {
    let inst = match channel {
        DispChannel::Core => 0,
        DispChannel::Window(w) | DispChannel::WindowImmediate(w) => w,
        DispChannel::CursorImmediate(h) => h,
    };
    let mut req = [0u8; 20];
    req[4..8].copy_from_slice(&channel.class().to_le_bytes());
    req[8..12].copy_from_slice(&inst.to_le_bytes());
    let reply = rm.control(DISP_ROOT, GET_CHANNEL_INFO, &req)?;
    if reply.len() != 20 {
        return Err(NvError::FirmwareBad("invalid GET_CHANNEL_INFO reply"));
    }
    Ok((reply[12], le32(&reply, 16)))
}

fn idle_channel_req(channel: DispChannel, timeout_ms: u32) -> [u8; 28] {
    let inst = match channel {
        DispChannel::Core => 0,
        DispChannel::Window(w) | DispChannel::WindowImmediate(w) => w,
        DispChannel::CursorImmediate(h) => h,
    };
    let mut req = [0u8; 28];
    req[4..8].copy_from_slice(&channel.class().to_le_bytes());
    req[8..12].copy_from_slice(&inst.to_le_bytes());
    req[12..16].copy_from_slice(&1u32.to_le_bytes()); // desiredChannelStateMask = IDLE
    req[20..24].copy_from_slice(&timeout_ms.to_le_bytes());
    req
}

/// Writes 32-bit display pushbuffer words starting at `start_byte` (4-byte aligned)
/// and returns the next 4-byte-aligned byte offset for BAR0 `PUT` (`bits 15:2`).
fn write_pushbuf_words<T: NvTransport>(
    buf: &DmaBuf<'_, T>, start_byte: u32, words: &[u32],
) -> Result<u32, NvError> {
    if start_byte & 3 != 0 {
        return Err(NvError::InvalidArg("display pushbuffer byte offset must be 4-byte aligned"));
    }
    let start = start_byte as usize;
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let end = start.checked_add(bytes.len())
        .filter(|&end| end < PB_BYTES)
        .ok_or(NvError::InvalidArg("display pushbuffer exceeds 16 KiB ring"))?;
    buf.write(start, &bytes)?;
    buf.sync_range(start, bytes.len())?;
    let next_byte = u32::try_from(end).map_err(|_| NvError::InvalidArg("display pushbuffer offset overflow"))?;
    PB_SIZE.dword_index(next_byte)?;
    Ok(next_byte)
}

fn read_notifier_at<T: NvTransport>(buf: &DmaBuf<'_, T>, off: usize) -> Result<DispNotifier, NvError> {
    buf.sync_range(off, 16)?;
    let mut raw = [0u8; 16];
    buf.read(off, &mut raw)?;
    DispNotifier::parse(&raw)
}

fn read_semaphore_at<T: NvTransport>(buf: &DmaBuf<'_, T>, off: usize) -> Result<u64, NvError> {
    buf.sync_range(off, 8)?;
    buf.read_u64(off)
}

fn armed_window_iso<T: NvTransport>(tx: &T, window: u32) -> Result<(u32, u32), NvError> {
    let armed = DispChannel::Window(window).userd_base()? + 0x800;
    Ok((
        bar0_checked(tx, armed + nvca7e::SET_SURFACE_ADDRESS_HI_ISO_0)?,
        bar0_checked(tx, armed + nvca7e::SET_SURFACE_ADDRESS_LO_ISO_0)?,
    ))
}

fn log_disp_diag<T: NvTransport>(
    tag: &str, tx: &T, rm: &mut Objects<'_, '_, T>, head: u32, sor: u32, window: u32,
    core_notif: &DmaBuf<'_, T>, win_sync: &DmaBuf<'_, T>, log: Option<fn(&str)>,
) {
    let Some(log) = log else { return; };
    let core_info = query_channel_info(rm, DispChannel::Core).ok();
    let win_info = query_channel_info(rm, DispChannel::Window(window)).ok();
    let vb = query_vblank(rm, head).ok();
    let sl = query_scanline(rm, head).ok();
    let fe_regs = [
        tx.bar0_read32(PDISP_EN1_VBLANK_A),
        tx.bar0_read32(PDISP_EN1_VBLANK_B),
        tx.bar0_read32(PDISP_FE_REARM),
    ];
    let woff = window * nvca7d::WINDOW_STRIDE;
    let hoff = head * nvca7d::HEAD_STRIDE;
    let soff = sor * nvca7d::SOR_STRIDE;
    for (kind, base) in [("assy", 0x0068_0000u32), ("armed", nvca7d::ARMED_BASE)] {
        let upd = tx.bar0_read32(base + nvca7d::UPDATE);
        let nctl = tx.bar0_read32(base + nvca7d::SET_NOTIFIER_CONTROL);
        let il = tx.bar0_read32(base + nvca7d::SET_INTERLOCK_FLAGS);
        let wil = tx.bar0_read32(base + nvca7d::SET_WINDOW_INTERLOCK_FLAGS);
        let nhi = tx.bar0_read32(base + nvca7d::SET_SURFACE_ADDRESS_HI_NOTIFIER);
        let nlo = tx.bar0_read32(base + nvca7d::SET_SURFACE_ADDRESS_LO_NOTIFIER);
        let sor_c = tx.bar0_read32(base + nvca7d::SOR_SET_CONTROL + soff);
        let wctl = tx.bar0_read32(base + nvca7d::WINDOW_SET_CONTROL + woff);
        let wfmt = tx.bar0_read32(base + nvca7d::WINDOW_SET_WINDOW_FORMAT_USAGE_BOUNDS + woff);
        let wuse = tx.bar0_read32(base + nvca7d::WINDOW_SET_WINDOW_USAGE_BOUNDS + woff);
        let wphys = tx.bar0_read32(base + nvca7d::WINDOW_SET_PHYSICAL + woff);
        let hout = tx.bar0_read32(base + nvca7d::HEAD_SET_CONTROL_OUTPUT_RESOURCE + hoff);
        let hdid = tx.bar0_read32(base + nvca7d::HEAD_SET_DISPLAY_ID + hoff);
        let hvp = tx.bar0_read32(base + nvca7d::HEAD_SET_VIEWPORT_SIZE_IN + hoff);
        log(&format!(
            "[nv-m2] diag({tag}) core-{kind} upd={upd:#x} nctl={nctl:#x} il={il:#x}:{wil:#x} notif={nhi:#x}:{nlo:#x} sor={sor_c:#x} win=({wctl:#x},{wfmt:#x},{wuse:#x},{wphys:#x}) head=({hout:#x},{hdid:#x},{hvp:#x})"
        ));
    }
    let wbase = 0x0069_0000 + window * 0x1000;
    for (kind, base) in [("assy", wbase), ("armed", wbase + 0x800)] {
        let upd = tx.bar0_read32(base + nvca7e::UPDATE);
        let sctl = tx.bar0_read32(base + nvca7e::SET_SEMAPHORE_CONTROL);
        let sz = tx.bar0_read32(base + nvca7e::SET_SIZE);
        let par = tx.bar0_read32(base + nvca7e::SET_PARAMS);
        let pln = tx.bar0_read32(base + nvca7e::SET_PLANAR_STORAGE_0);
        let comp = tx.bar0_read32(base + nvca7e::SET_COMPOSITION_CONTROL);
        let calp = tx.bar0_read32(base + nvca7e::SET_COMPOSITION_CONSTANT_ALPHA);
        let cfac = tx.bar0_read32(base + nvca7e::SET_COMPOSITION_FACTOR_SELECT);
        let pres = tx.bar0_read32(base + nvca7e::SET_PRESENT_CONTROL);
        let il = tx.bar0_read32(base + nvca7e::SET_INTERLOCK_FLAGS);
        let shi = tx.bar0_read32(base + nvca7e::SET_SURFACE_ADDRESS_HI_SEMAPHORE);
        let slo = tx.bar0_read32(base + nvca7e::SET_SURFACE_ADDRESS_LO_SEMAPHORE);
        let nhi = tx.bar0_read32(base + nvca7e::SET_SURFACE_ADDRESS_HI_NOTIFIER);
        let nlo = tx.bar0_read32(base + nvca7e::SET_SURFACE_ADDRESS_LO_NOTIFIER);
        let ihi = tx.bar0_read32(base + nvca7e::SET_SURFACE_ADDRESS_HI_ISO_0);
        let ilo = tx.bar0_read32(base + nvca7e::SET_SURFACE_ADDRESS_LO_ISO_0);
        log(&format!(
            "[nv-m2] diag({tag}) win-{kind} upd={upd:#x} sctl={sctl:#x} sz={sz:#x} par={par:#x} pln={pln:#x} comp=({comp:#x},{calp:#x},{cfac:#x}) pres={pres:#x} il={il:#x} sem={shi:#x}:{slo:#x} notif={nhi:#x}:{nlo:#x} iso={ihi:#x}:{ilo:#x}"
        ));
    }
    let _ = core_notif.sync_range(0, 16);
    let _ = win_sync.sync_range(0, WIN_SEM2_OFFSET + 8);
    let mut cn_raw = [0u8; 16];
    let mut wn_raw = [0u8; 16];
    let _ = core_notif.read(0, &mut cn_raw);
    let _ = win_sync.read(WIN_NOTIF1_OFFSET, &mut wn_raw);
    let sem_raw = win_sync.read_u64(WIN_SEM1_OFFSET).unwrap_or(0);
    log(&format!(
        "[nv-m2] diag({tag}) state core={core_info:?} win={win_info:?} vb={vb:?} sl={sl:?} fe=[{:#x},{:#x},{:#x}]",
        fe_regs[0], fe_regs[1], fe_regs[2]
    ));
    log(&format!(
        "[nv-m2] diag({tag}) sync cn={cn_raw:02x?} wn={wn_raw:02x?} sem={sem_raw:#018x}"
    ));
}

fn viewport_from_mirror(snapshot: &HeadMirrorSnapshot) -> Result<(u32, u32, u32), NvError> {
    let vp_in = snapshot.words[6];
    let mut w = vp_in & 0x7fff;
    let mut h = (vp_in >> 16) & 0x7fff;
    if w == 0 || h == 0 {
        let t = snapshot.timing();
        w = t.blank_start[0].saturating_sub(t.blank_end[0]);
        h = t.blank_start[1].saturating_sub(t.blank_end[1]);
    }
    if !(1..=8192).contains(&w) || !(1..=8192).contains(&h) {
        return Err(NvError::FirmwareBad("GB202 armed head mirror reports invalid viewport dimensions"));
    }
    let pitch = if (w, h) == (3440, 1440) {
        16384
    } else {
        (w * 4).next_multiple_of(64)
    };
    Ok((w, h, pitch))
}

pub(super) fn run<'a, T: NvTransport>(
    tx: &'a T, state: &mut R570Boot<'a, T>, info: &R570StaticInfo, log: Option<fn(&str)>,
) -> Result<(), NvError> {
    let R570Boot { rpc, logs, pinned, m2_tables, .. } = state;
    Objects::with_client(rpc, CLIENT, |rm| {
        rm.alloc_root()?;
        rm.alloc(CLIENT, DEVICE, Allocation::Device {
            id: 0, client_share: 0, target_client: 0, target_device: 0, flags: 0,
            va_size: 0, va_start_internal: 0, va_limit_internal: 0, va_mode: 0,
        })?;
        rm.alloc(DEVICE, SUBDEVICE, Allocation::Subdevice)?;

        // Diagnostic GB202 class list probe (non-fatal if GSP-RM rejects CPU-RM-only 0x00800292).
        let mut class_req = [0u8; CLASSLIST_BYTES];
        class_req[..4].copy_from_slice(&(CLASSLIST_SLOTS as u32).to_le_bytes());
        match rm.control(DEVICE, NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2, &class_req) {
            Ok(class_reply) => {
                let classes = parse_classlist(&class_reply)?;
                if let Some(log) = log {
                    let found: Vec<String> = WATCH_CLASSES.iter()
                        .filter(|c| classes.contains(c))
                        .map(|c| format!("{c:#06x}"))
                        .collect();
                    log(&format!("[nv-m2] classlist count={} watch=[{}]", classes.len(), found.join(",")));
                }
                for required in REQUIRED_DISP_CLASSES {
                    if !classes.contains(&required) {
                        return Err(NvError::FirmwareBad("GB202 missing required NvDisplay 5.0 class"));
                    }
                }
            }
            Err(err) => {
                if let Some(log) = log {
                    log(&format!("[nv-m2] classlist 0x00800292 skipped ({err})"));
                }
            }
        }

        // Reserve disjoint VRAM slices inside FB[1] strictly above GOP and map
        // both inst_vram (64 KiB) and test_fb_vram (32 MiB) statically before SET_PAGE_DIRECTORY.
        let (inst_vram, test_fb_vram) = vram_disp_slices(info, FB_MAP_BYTES as u64)?;
        let mut ce = setup_ce(tx, rm, logs, pinned, m2_tables, inst_vram, test_fb_vram, log)?;

        // Step 1: CE-zero and register 64 KiB VRAM display instance memory (0x20800a49).
        ce.zero_inst_verified(tx, rm, pinned, INST_MEM_BYTES as usize)?;
        let inst_params = DispInstMemParams {
            phys_addr: inst_vram,
            size: INST_MEM_BYTES,
            addr_space: AddrSpace::Fbmem,
            cpu_cache_attr: CpuCacheAttr::WriteCombined,
        }.encode()?;
        rm.control(SUBDEVICE, disp_gb202::WRITE_INST_MEM, &inst_params)?;
        if let Some(log) = log {
            log(&format!("[nv-m2] write_inst_mem ok vram={inst_vram:#010x} size={INST_MEM_BYTES:#x} (CE zero verified)"));
        }

        // Step 2: Allocate NV04_DISPLAY_COMMON (0x0073).
        rm.alloc(DEVICE, DISP_COMMON, Allocation::DisplayCommon)?;

        // Step 3: Query display static info (0x20800a01).
        let static_reply = rm.control(SUBDEVICE, disp_gb202::GET_STATIC_INFO, &[0u8; 36])?;
        let dinfo = DispStaticInfo::parse(&static_reply)?;
        if let Some(log) = log {
            log(&format!(
                "[nv-m2] disp_static heads={} win_mask={:#x} channels={} fe_cap={:#x} remapper={} i2c={:#x}",
                dinfo.num_heads, dinfo.window_present_mask, dinfo.num_disp_channels,
                dinfo.fe_hw_sys_cap, dinfo.fb_remapper_enabled, dinfo.i2c_port
            ));
        }
        if dinfo.window_present_mask == 0 {
            return Err(NvError::FirmwareBad("GB202 reports zero present display windows"));
        }
        let first_window = dinfo.window_present_mask.trailing_zeros();
        if first_window >= 8 {
            return Err(NvError::FirmwareBad("GB202 first present display window out of range"));
        }

        // Step 4: Discover active firmware head, display ID and SOR via 0x0073.
        let DispReply::NumHeads(num_heads) = query_common(rm, DispQuery::NumHeads { flags: 0 })? else {
            return Err(NvError::FirmwareBad("unexpected GET_NUM_HEADS reply"));
        };
        let head_mask = rm.control(DISP_COMMON, SPECIFIC_GET_ALL_HEAD_MASK, &[0u8; 8])
            .ok().filter(|r| r.len() == 8).map_or(0, |r| le32(&r, 4));
        let (supported_mask, display_mask_ddc) = match query_common(rm, DispQuery::Supported) {
            Ok(DispReply::Supported { display_mask, display_mask_ddc }) => (display_mask, display_mask_ddc),
            _ => (0, 0),
        };
        let boot_mask = rm.control(DISP_COMMON, SYSTEM_GET_BOOT_DISPLAYS, &[0u8; 8])
            .ok().filter(|r| r.len() == 8).map_or(0, |r| le32(&r, 4));
        let (connected_mask, retry_time_ms) = if supported_mask != 0 {
            match query_common(rm, DispQuery::ConnectState { flags: 0, display_mask: supported_mask }) {
                Ok(DispReply::ConnectState { display_mask, retry_time_ms }) => (display_mask, retry_time_ms),
                _ => (0, 0),
            }
        } else {
            (0, 0)
        };
        let caps_reply = rm.control(DISP_COMMON, SYSTEM_GET_CAPS_V2, &[0u8; 2]).ok();
        if let Some(log) = log {
            log(&format!(
                "[nv-m2] disp_common heads={num_heads} head_mask={head_mask:#x} supported={supported_mask:#x} ddc={display_mask_ddc:#x} boot={boot_mask:#x} connected={connected_mask:#x} retry_ms={retry_time_ms} caps={caps_reply:02x?}"
            ));
        }

        let mut active = None;
        for h in 0..num_heads.min(8) {
            let DispReply::Active { display_id } = query_common(rm, DispQuery::Active { head: h, flags: 0 })? else {
                return Err(NvError::FirmwareBad("unexpected GET_ACTIVE reply"));
            };
            if let Some(log) = log { log(&format!("[nv-m2] head={h} active_display_id={display_id:#010x}")); }
            if display_id != 0 && active.is_none() {
                active = Some((h, display_id));
            }
        }
        let (head, display_id) = active.ok_or(NvError::FirmwareBad("GB202 reports no active UEFI GOP head"))?;
        let or_reply = rm.control(DISP_COMMON, SPECIFIC_OR_GET_INFO, &OrInfo::request(0, display_id))?;
        let or_info = OrInfo::parse(0, display_id, &or_reply)?;
        let scanline_pre = query_scanline(rm, head).unwrap_or(u32::MAX);
        let vblank_pre = query_vblank(rm, head).unwrap_or(0);
        let mut vbe_req = [0u8; 12];
        vbe_req[4..8].copy_from_slice(&head.to_le_bytes());
        let vblank_enabled = rm.control(DISP_COMMON, SYSTEM_GET_VBLANK_ENABLE, &vbe_req)
            .ok().and_then(|r| r.get(8).copied()).unwrap_or(0xff);
        if let Some(log) = log {
            log(&format!(
                "[nv-m2] active head={head} display_id={display_id:#010x} sor={} or_type={} protocol={:#x} dcb={} vbios={:#x} lit_vbios={} dyn={} scanline={scanline_pre} vblank={vblank_pre} vblank_en={vblank_enabled}",
                or_info.index, or_info.or_type, or_info.protocol, or_info.dcb_index,
                or_info.vbios_address, or_info.lit_by_vbios, or_info.disp_dynamic
            ));
        }
        if or_info.or_type != 2 || or_info.index >= 8 {
            return Err(NvError::FirmwareBad("GB202 active display OR is not a valid SOR"));
        }
        let sor = or_info.index;

        // Step 5: Snapshot armed UEFI GOP mirror BEFORE Core allocation.
        let sys_cap = bar0_checked(tx, DISP_CAPS_SYS_CAP)?;
        let snapshot = HeadMirrorSnapshot::read(head, sor, |off| bar0_checked(tx, off))?;
        let timing = snapshot.timing();
        let (vp_w, vp_h, default_pitch) = viewport_from_mirror(&snapshot)?;
        if let Some(log) = log {
            log(&format!(
                "[nv-m2] mirror sys_cap={sys_cap:#010x} sor_ctl={:#010x} vp={vp_w}x{vp_h} default_pitch={default_pitch} pclk={}Hz raster={:?} sync={:?} blank_end={:?} blank_start={:?}",
                snapshot.sor_control, timing.pixel_clock_hz, timing.raster_size,
                timing.sync_end, timing.blank_end, timing.blank_start
            ));
            log(&format!("[nv-m2] mirror words={:08x?}", snapshot.words));
        }

        let mut pre_core_win: Option<PreCoreWindow> = None;
        for w in 0..8u32 {
            if dinfo.window_present_mask & (1 << w) != 0 {
                let woff = w * nvca7d::WINDOW_STRIDE;
                let wctl = tx.bar0_read32(nvca7d::ARMED_BASE + nvca7d::WINDOW_SET_CONTROL + woff);
                let wfmt = tx.bar0_read32(nvca7d::ARMED_BASE + nvca7d::WINDOW_SET_WINDOW_FORMAT_USAGE_BOUNDS + woff);
                let wuse = tx.bar0_read32(nvca7d::ARMED_BASE + nvca7d::WINDOW_SET_WINDOW_USAGE_BOUNDS + woff);
                let wphys = tx.bar0_read32(nvca7d::ARMED_BASE + nvca7d::WINDOW_SET_PHYSICAL + woff);
                let armed = 0x690800 + w * 0x1000;
                let wsize = tx.bar0_read32(armed + nvca7e::SET_SIZE);
                let wstor = tx.bar0_read32(armed + nvca7e::SET_STORAGE);
                let wpar = tx.bar0_read32(armed + nvca7e::SET_PARAMS);
                let wpln = tx.bar0_read32(armed + nvca7e::SET_PLANAR_STORAGE_0);
                let hi = tx.bar0_read32(armed + nvca7e::SET_SURFACE_ADDRESS_HI_ISO_0);
                let lo = tx.bar0_read32(armed + nvca7e::SET_SURFACE_ADDRESS_LO_ISO_0);
                if let Some(log) = log {
                    log(&format!(
                        "[nv-m2] pre-core win={w} ctl={wctl:#010x} fmt={wfmt:#010x} use={wuse:#010x} phys={wphys:#010x} size={wsize:#010x} stor={wstor:#010x} par={wpar:#010x} pln={wpln:#010x} iso={hi:#010x}:{lo:#010x}"
                    ));
                }
                if !is_pri_invalid(wctl) && (wctl & 0xf) == head && pre_core_win.is_none() {
                    pre_core_win = Some(PreCoreWindow {
                        window: w, fmt_bounds: wfmt, use_bounds: wuse, phys_mask: wphys,
                        iso_hi: hi, iso_lo: lo, planar0: wpln,
                    });
                }
            }
        }
        let window = pre_core_win.map_or(first_window, |w| w.window);
        let pre_core_fmt = pre_core_win.map_or(nvca7d::RGB_PACKED4BPP, |w| w.fmt_bounds);
        let pre_core_use = pre_core_win.map_or(vp_w | nvca7d::INPUT_SCALER_TAPS_2, |w| w.use_bounds);
        let pre_core_phys = pre_core_win.map_or(0, |w| w.phys_mask);
        let (gop_addr, gop_pitch) = pre_core_win.map_or((0, default_pitch), |w| w.restore_target(default_pitch));
        let pitch = gop_pitch;
        if let Some(log) = log {
            log(&format!("[nv-m2] selected window={window} phys_mask={pre_core_phys:#x} gop_restore={gop_addr:#010x} pitch={pitch}"));
        }

        // Populate non-destructive VRAM test surface via CE + verify 3 bands via D2H readback.
        let test_fb_bytes = u64::from(pitch) * u64::from(vp_h);
        if test_fb_bytes > FB_MAP_BYTES as u64
            || spans_overlap(gop_addr, test_fb_bytes, inst_vram, INST_MEM_BYTES)
            || spans_overlap(gop_addr, test_fb_bytes, test_fb_vram, test_fb_bytes)
        {
            return Err(NvError::InvalidArg("GB202 M2 VRAM slices overlap live UEFI GOP surface or exceed 32 MiB map"));
        }
        let (ce_batches, ce_copies) = ce.fill_pattern_verified(tx, rm, pinned, vp_w, vp_h, pitch, log)?;
        if let Some(log) = log {
            log(&format!(
                "[nv-m2] test surface ready via CE vram={test_fb_vram:#010x} bytes={test_fb_bytes:#x} ({vp_w}x{vp_h} pitch={pitch} batches={ce_batches} copies={ce_copies} readback=3/3)"
            ));
        }

        // Step 6: Allocate Display Root (0xca70) with 0-byte params per R570 GSP-RM.
        let root_reply = rm.alloc(DEVICE, DISP_ROOT, Allocation::DisplayRoot)?;
        if root_reply.len() == Nvca70AllocParams::REQUEST.len() {
            let root_caps = Nvca70AllocParams::parse(&root_reply)?;
            if let Some(log) = log {
                log(&format!("[nv-m2] disp_root ok heads={} sors={} dsis={}",
                    root_caps.num_heads, root_caps.num_sors, root_caps.num_dsis));
            }
            if head >= root_caps.num_heads || sor >= root_caps.num_sors {
                return Err(NvError::FirmwareBad("GB202 active head or SOR outside NVCA70 bounds"));
            }
        } else {
            if let Some(log) = log {
                log(&format!("[nv-m2] disp_root ok reply_bytes={}", root_reply.len()));
            }
            if head >= dinfo.num_heads {
                return Err(NvError::FirmwareBad("GB202 active head outside static display bounds"));
            }
        }

        // Step 7: Allocate pinned coherent pushbuffers & notifiers, bind via 0x20800a58, allocate Core & Window.
        let core_pb = DmaBuf::new(tx, PB_BYTES, 0)?;
        let win_pb = DmaBuf::new(tx, PB_BYTES, 0)?;
        let core_notif = DmaBuf::new(tx, PAGE, 0)?;
        let win_sync = DmaBuf::new(tx, PAGE, 0)?;
        validate_dma(
            &tx.pci_desc(),
            pinned.iter().chain(logs.iter())
                .chain(m2_tables.iter().flat_map(|t| t.buffers()))
                .chain([rm.shared_dma()?, &core_pb, &win_pb, &core_notif, &win_sync]),
        )?;
        for buf in [&core_pb, &win_pb, &core_notif, &win_sync] {
            buf.fill(0, buf.len(), 0)?;
            buf.sync()?;
        }
        let core_pb_dma = core_pb.dma();
        let win_pb_dma = win_pb.dma();
        let core_notif_dma = core_notif.dma();
        let win_notif1_dma = win_sync.dma() + WIN_NOTIF1_OFFSET as u64;
        let win_notif2_dma = win_sync.dma() + WIN_NOTIF2_OFFSET as u64;
        let win_sem1_dma = win_sync.dma() + WIN_SEM1_OFFSET as u64;
        let win_sem2_dma = win_sync.dma() + WIN_SEM2_OFFSET as u64;
        let idx_core_pb = pinned.len();
        pinned.extend([core_pb, win_pb, core_notif, win_sync]);
        let idx_win_pb = idx_core_pb + 1;
        let idx_core_notif = idx_core_pb + 2;
        let idx_win_sync = idx_core_pb + 3;

        let core_binding = DispChannelPushbuffer {
            channel: DispChannel::Core,
            address_space: AddrSpace::Sysmem,
            physical_addr: core_pb_dma,
            limit: u64::from(PB_SIZE.bytes() - 1),
            cache_snoop: true,
            target: PBTargetAperture::PhysPciCoherent,
            pb_size: PB_SIZE,
        };
        rm.alloc_display_channel(SUBDEVICE, DISP_ROOT, DISP_CORE, core_binding)?;
        let (core_put_reg, core_get_reg) = DispChannel::Core.dma_registers()?;
        let core_get_init = bar0_checked(tx, core_get_reg)?;
        let core_info = query_channel_info(rm, DispChannel::Core).ok();
        if let Some(log) = log {
            log(&format!("[nv-m2] core alloc ok GET={core_get_init:#x} info={core_info:?}"));
        }
        if core_get_init != 0 {
            return Err(NvError::FirmwareBad("GB202 Core channel GET nonzero after alloc"));
        }

        let win_chan = DispChannel::Window(window);
        let win_binding = DispChannelPushbuffer {
            channel: win_chan,
            address_space: AddrSpace::Sysmem,
            physical_addr: win_pb_dma,
            limit: u64::from(PB_SIZE.bytes() - 1),
            cache_snoop: true,
            target: PBTargetAperture::PhysPciCoherent,
            pb_size: PB_SIZE,
        };
        rm.alloc_display_channel(SUBDEVICE, DISP_ROOT, DISP_WINDOW, win_binding)?;
        let (win_put_reg, win_get_reg) = win_chan.dma_registers()?;
        let win_get_init = bar0_checked(tx, win_get_reg)?;
        let win_info = query_channel_info(rm, win_chan).ok();
        if let Some(log) = log {
            log(&format!("[nv-m2] window({window}) alloc ok GET={win_get_init:#x} info={win_info:?}"));
        }
        if win_get_init != 0 {
            return Err(NvError::FirmwareBad("GB202 Window channel GET nonzero after alloc"));
        }

        // Step 8: Log post-alloc mirror state, then prove Flip #1 -> test_fb_vram.
        log_disp_diag("post-alloc", tx, rm, head, sor, window, &pinned[idx_core_notif], &pinned[idx_win_sync], log);

        let core_notif_addr = DispAddress { address: core_notif_dma, target: AddressTarget::PhysicalPciCoherent };
        let win_notif1_addr = DispAddress { address: win_notif1_dma, target: AddressTarget::PhysicalPciCoherent };
        let win_notif2_addr = DispAddress { address: win_notif2_dma, target: AddressTarget::PhysicalPciCoherent };
        let win_sem1_addr = DispAddress { address: win_sem1_dma, target: AddressTarget::PhysicalPciCoherent };
        let win_sem2_addr = DispAddress { address: win_sem2_dma, target: AddressTarget::PhysicalPciCoherent };
        let mut zero_notif = [0u8; 16];
        DispNotifier::arm_not_begun(&mut zero_notif);
        let want1 = DispAddress { address: test_fb_vram, target: AddressTarget::PhysicalNvm }.words()?;

        let mut win_put1 = 0u32;
        let mut flip1_done = false;
        let mut last_win_n = DispNotifier::parse(&zero_notif)?;

        // Phase A: If post-alloc armed Window already belongs to active head, execute
        // a glitch-free standalone Window flip (no Core modeset needed). Wait for
        // NV_DISP_NOTIFIER Begun/Finished + armed ISO match per gb202-display.md.
        let post_wctl = tx.bar0_read32(nvca7d::ARMED_BASE + nvca7d::WINDOW_SET_CONTROL + window * nvca7d::WINDOW_STRIDE);
        let (_, post_iso_lo) = armed_window_iso(tx, window).unwrap_or((0, 0));
        if !is_pri_invalid(post_wctl) && (post_wctl & 0xf) == head && (post_iso_lo & 1 != 0) {
            let flip1_sa = WindowFlip {
                surface: DispAddress { address: test_fb_vram, target: AddressTarget::PhysicalNvm },
                width: vp_w,
                height: vp_h,
                pitch,
                format: WindowFormat::A8R8G8B8,
                layout: SurfaceLayout::Pitch,
                notifier: Some(win_notif1_addr),
                release: Some((win_sem1_addr, SEM_FLIP1)),
                interlock_core: false,
            };
            let win_stream_sa = flip1_sa.pushbuf()?;
            win_put1 = write_pushbuf_words(&pinned[idx_win_pb], 0, &win_stream_sa.words)?;
            pinned[idx_win_sync].write(WIN_NOTIF1_OFFSET, &zero_notif)?;
            pinned[idx_win_sync].write(WIN_NOTIF2_OFFSET, &zero_notif)?;
            pinned[idx_win_sync].write_u64(WIN_SEM1_OFFSET, 0)?;
            pinned[idx_win_sync].write_u64(WIN_SEM2_OFFSET, 0)?;
            pinned[idx_win_sync].sync_range(0, WIN_SEM2_OFFSET + 8)?;

            let vblank_before_a = query_vblank(rm, head).unwrap_or(0);
            let t0 = tx.monotonic_ns();
            fence(Ordering::SeqCst);
            tx.bar0_write32(win_put_reg, win_put1);
            if let Some(log) = log {
                log(&format!(
                    "[nv-m2] flip1 phaseA(standalone-win) submitted win_put={win_put1} vblank_before={vblank_before_a} target={test_fb_vram:#010x}"
                ));
            }
            let deadline_sa = t0.saturating_add(STANDALONE_PROBE_NS);
            loop {
                let _ = rm.check_channel_events();
                let wn = read_notifier_at(&pinned[idx_win_sync], WIN_NOTIF1_OFFSET)?;
                let sem = read_semaphore_at(&pinned[idx_win_sync], WIN_SEM1_OFFSET)?;
                let ms = tx.monotonic_ns().saturating_sub(t0) / 1_000_000;
                if wn.status != last_win_n.status {
                    if let Some(log) = log {
                        log(&format!("[nv-m2] flip1 phaseA win_notif {:?} at {ms} ms (cnt={} ts={:#x})",
                            wn.status, wn.present_count, wn.timestamp));
                    }
                    last_win_n = wn;
                }
                if wn.status != NotifierStatus::NotBegun {
                    let iso = armed_window_iso(tx, window).unwrap_or((u32::MAX, u32::MAX));
                    if iso == (want1[0], want1[1]) {
                        if let Some(log) = log {
                            log(&format!("[nv-m2] flip1 phaseA latched at {ms} ms notif={:?} sem1={sem:#018x}", wn.status));
                        }
                        flip1_done = true;
                        break;
                    }
                }
                if tx.monotonic_ns() >= deadline_sa {
                    let wg = bar0_checked(tx, win_get_reg).unwrap_or(u32::MAX);
                    let iso = armed_window_iso(tx, window).unwrap_or((u32::MAX, u32::MAX));
                    if let Some(log) = log {
                        log(&format!(
                            "[nv-m2] flip1 phaseA timeout win_get={wg:#x}/{win_put1:#x} win_notif={:?} sem={sem:#018x} armed_iso={:#010x}:{:#010x}",
                            last_win_n.status, iso.0, iso.1
                        ));
                    }
                    log_disp_diag("phaseA-timeout", tx, rm, head, sor, window, &pinned[idx_core_notif], &pinned[idx_win_sync], log);
                    break;
                }
                tx.delay_us(500);
            }
        }

        // Phase B fallback: Core mirror replay + Window interlock (if Window wasn't already bound to head).
        if !flip1_done {
            let win_state_after_a = query_channel_info(rm, win_chan).ok().map_or(0, |(_, s)| s);
            let win_is_idle = win_put1 == 0 || (win_state_after_a & 1 != 0);
            let mut replay_snap = snapshot;
            if replay_snap.words[3] == 0 && display_id != 0 {
                replay_snap.words[3] = display_id;
            }
            let mut core_stream = disp_gb202::DispPushBuf::new();
            core_stream.method(nvca7d::SET_SURFACE_ADDRESS_HI_NOTIFIER, &core_notif_addr.words()?)?;
            core_stream.method(nvca7d::SET_NOTIFIER_CONTROL, &[nvca7d::NOTIFY_ENABLE])?;
            let head_methods = [
                nvca7d::HEAD_SET_CONTROL_OUTPUT_RESOURCE,
                nvca7d::HEAD_SET_CONTROL,
                nvca7d::HEAD_SET_PIXEL_CLOCK_FREQUENCY,
                nvca7d::HEAD_SET_DISPLAY_ID,
                nvca7d::HEAD_SET_HEAD_USAGE_BOUNDS,
                nvca7d::HEAD_SET_VIEWPORT_POINT_IN,
                nvca7d::HEAD_SET_VIEWPORT_SIZE_IN,
                nvca7d::HEAD_SET_VIEWPORT_SIZE_OUT,
                nvca7d::HEAD_SET_RASTER_SIZE,
                nvca7d::HEAD_SET_RASTER_SYNC_END,
                nvca7d::HEAD_SET_RASTER_BLANK_END,
                nvca7d::HEAD_SET_RASTER_BLANK_START,
                nvca7d::HEAD_SET_PIXEL_CLOCK_FREQUENCY_HI,
            ];
            for (method, word) in head_methods.into_iter().zip(replay_snap.words) {
                core_stream.method(method + head * nvca7d::HEAD_STRIDE, &[word])?;
            }
            core_stream.method(nvca7d::SOR_SET_CONTROL + sor * nvca7d::SOR_STRIDE, &[replay_snap.sor_control])?;
            let wstride = window * nvca7d::WINDOW_STRIDE;
            core_stream.window_owner(window, Some(head))?;
            core_stream.method(nvca7d::WINDOW_SET_WINDOW_FORMAT_USAGE_BOUNDS + wstride, &[pre_core_fmt])?;
            core_stream.method(nvca7d::WINDOW_SET_WINDOW_USAGE_BOUNDS + wstride, &[pre_core_use])?;
            if pre_core_phys != 0 {
                core_stream.window_physical(window, pre_core_phys)?;
            }
            let win_interlock = if win_is_idle { 1u32 << window } else { 0u32 };
            core_stream.method(nvca7d::SET_INTERLOCK_FLAGS, &[0, win_interlock])?;
            core_stream.method(nvca7d::UPDATE, &[0])?;

            let core_put1 = write_pushbuf_words(&pinned[idx_core_pb], 0, &core_stream.words)?;
            if win_is_idle {
                let flip1 = WindowFlip {
                    surface: DispAddress { address: test_fb_vram, target: AddressTarget::PhysicalNvm },
                    width: vp_w,
                    height: vp_h,
                    pitch,
                    format: WindowFormat::A8R8G8B8,
                    layout: SurfaceLayout::Pitch,
                    notifier: Some(win_notif1_addr),
                    release: Some((win_sem1_addr, SEM_FLIP1)),
                    interlock_core: true,
                };
                let win_stream1 = flip1.pushbuf()?;
                win_put1 = write_pushbuf_words(&pinned[idx_win_pb], win_put1, &win_stream1.words)?;
                pinned[idx_win_sync].write(WIN_NOTIF1_OFFSET, &zero_notif)?;
                pinned[idx_win_sync].write_u64(WIN_SEM1_OFFSET, 0)?;
                pinned[idx_win_sync].sync_range(0, WIN_SEM1_OFFSET + 8)?;
                last_win_n = DispNotifier::parse(&zero_notif)?;
            }
            pinned[idx_core_notif].write(0, &zero_notif)?;
            pinned[idx_core_notif].sync_range(0, 16)?;

            let vblank_before_b = query_vblank(rm, head).unwrap_or(0);
            let t0 = tx.monotonic_ns();
            fence(Ordering::SeqCst);
            if win_is_idle {
                tx.bar0_write32(win_put_reg, win_put1);
            }
            tx.bar0_write32(core_put_reg, core_put1);
            if let Some(log) = log {
                log(&format!(
                    "[nv-m2] flip1 phaseB submitted core_put={core_put1} win_put={win_put1} interlock={win_is_idle} vblank_before={vblank_before_b} target={test_fb_vram:#010x}"
                ));
            }

            let deadline1 = t0.saturating_add(FLIP_TIMEOUT_NS);
            let mut last_core_n = DispNotifier::parse(&zero_notif)?;
            loop {
                let _ = rm.check_channel_events();
                let cn = read_notifier_at(&pinned[idx_core_notif], 0)?;
                let wn = read_notifier_at(&pinned[idx_win_sync], WIN_NOTIF1_OFFSET)?;
                let sem = read_semaphore_at(&pinned[idx_win_sync], WIN_SEM1_OFFSET)?;
                let ms = tx.monotonic_ns().saturating_sub(t0) / 1_000_000;
                if cn.status != last_core_n.status {
                    if let Some(log) = log {
                        log(&format!("[nv-m2] flip1 core_notif {:?} at {ms} ms (cnt={} ts={:#x})",
                            cn.status, cn.present_count, cn.timestamp));
                    }
                    last_core_n = cn;
                }
                if wn.status != last_win_n.status {
                    if let Some(log) = log {
                        log(&format!("[nv-m2] flip1 win_notif {:?} at {ms} ms (cnt={} ts={:#x})",
                            wn.status, wn.present_count, wn.timestamp));
                    }
                    last_win_n = wn;
                }
                if cn.status == NotifierStatus::Finished {
                    let iso = armed_window_iso(tx, window).unwrap_or((u32::MAX, u32::MAX));
                    if iso == (want1[0], want1[1]) {
                        break;
                    }
                }
                if tx.monotonic_ns() >= deadline1 {
                    let cg = bar0_checked(tx, core_get_reg).unwrap_or(u32::MAX);
                    let wg = bar0_checked(tx, win_get_reg).unwrap_or(u32::MAX);
                    let iso = armed_window_iso(tx, window).unwrap_or((u32::MAX, u32::MAX));
                    if let Some(log) = log {
                        log(&format!(
                            "[nv-m2] flip1 timeout core_get={cg:#x}/{core_put1:#x} win_get={wg:#x}/{win_put1:#x} core_notif={:?} win_notif={:?} sem={sem:#018x} armed_iso={:#010x}:{:#010x}",
                            last_core_n.status, last_win_n.status, iso.0, iso.1
                        ));
                    }
                    log_disp_diag("phaseB-timeout", tx, rm, head, sor, window, &pinned[idx_core_notif], &pinned[idx_win_sync], log);
                    return Err(NvError::GspTimeout("GB202 M2 flip1 core+window interlock"));
                }
                tx.delay_us(500);
            }
        }
        let cg1 = bar0_checked(tx, core_get_reg)?;
        let wg1 = bar0_checked(tx, win_get_reg)?;
        let (iso1_hi, iso1_lo) = armed_window_iso(tx, window)?;
        let vblank_after_f1 = query_vblank(rm, head).unwrap_or(0);
        if let Some(log) = log {
            log(&format!(
                "[nv-m2] flip1 ok core_get={cg1:#x} win_get={wg1:#x} armed_iso={iso1_hi:#010x}:{iso1_lo:#010x} want={:#010x}:{:#010x} vblank={vblank_after_f1}",
                want1[0], want1[1]
            ));
        }
        let flip1_iso_ok = (iso1_hi, iso1_lo) == (want1[0], want1[1]);
        if !flip1_iso_ok {
            if let Some(log) = log {
                log("[nv-m2] flip1 armed ISO mismatch noted; continuing visible hold and GOP restore");
            }
        }

        // Hold visible test frame on HDMI ~500 ms and prove raster/vblank activity continues.
        let rg_scan_reg = 0x0068_0000 + nvca7d::GET_RG_SCAN_LINE + head * 4;
        let mut scan_samples = Vec::new();
        let hold_end = tx.monotonic_ns().saturating_add(HOLD_VISIBLE_MS * 1_000_000);
        while tx.monotonic_ns() < hold_end {
            rm.check_channel_events()?;
            if scan_samples.len() < 8 {
                let s = query_scanline(rm, head).unwrap_or_else(|_| tx.bar0_read32(rg_scan_reg) & 0xffff);
                scan_samples.push(s);
            }
            tx.delay_us(63_000);
        }
        let vblank_held = query_vblank(rm, head).unwrap_or(0);
        let scanline_held = query_scanline(rm, head).unwrap_or(u32::MAX);
        let rg_raw = tx.bar0_read32(rg_scan_reg);
        let wn1_held = read_notifier_at(&pinned[idx_win_sync], WIN_NOTIF1_OFFSET)?;
        let sem1_held = read_semaphore_at(&pinned[idx_win_sync], WIN_SEM1_OFFSET)?;
        let scan_varied = scan_samples.windows(2).any(|w| w[0] != w[1] && w[0] != u32::MAX && w[1] != u32::MAX);
        if let Some(log) = log {
            log(&format!(
                "[nv-m2] flip1 visible hold ok vblank={vblank_after_f1}->{vblank_held} scanline={scanline_held} rg={rg_raw:#010x} samples={scan_samples:?} wn1={:?} sem1={sem1_held:#018x}",
                wn1_held.status
            ));
        }
        let raster_alive = vblank_held != vblank_after_f1 || scan_varied;

        // Step 9: Flip #2 — Standalone Window-only flip back to UEFI GOP surface
        // using distinct notifier2/sem2 slots so Flip #1 release transitions are observable.
        let want2 = DispAddress { address: gop_addr, target: AddressTarget::PhysicalNvm }.words()?;
        let flip2 = WindowFlip {
            surface: DispAddress { address: gop_addr, target: AddressTarget::PhysicalNvm },
            width: vp_w,
            height: vp_h,
            pitch: gop_pitch,
            format: WindowFormat::A8R8G8B8,
            layout: SurfaceLayout::Pitch,
            notifier: Some(win_notif2_addr),
            release: Some((win_sem2_addr, SEM_FLIP2)),
            interlock_core: false,
        };
        let win_stream2 = flip2.pushbuf()?;
        let win_put2 = write_pushbuf_words(&pinned[idx_win_pb], win_put1, &win_stream2.words)?;
        pinned[idx_win_sync].write(WIN_NOTIF2_OFFSET, &zero_notif)?;
        pinned[idx_win_sync].write_u64(WIN_SEM2_OFFSET, 0)?;
        pinned[idx_win_sync].sync_range(WIN_NOTIF2_OFFSET, 16)?;
        pinned[idx_win_sync].sync_range(WIN_SEM2_OFFSET, 8)?;

        let t1 = tx.monotonic_ns();
        fence(Ordering::SeqCst);
        tx.bar0_write32(win_put_reg, win_put2);
        if let Some(log) = log {
            log(&format!("[nv-m2] flip2 submitted win_put={win_put2} target={gop_addr:#010x} (GOP restore)"));
        }

        let deadline2 = t1.saturating_add(FLIP_TIMEOUT_NS);
        let mut last_win_n2 = DispNotifier::parse(&zero_notif)?;
        loop {
            let _ = rm.check_channel_events();
            let wn2 = read_notifier_at(&pinned[idx_win_sync], WIN_NOTIF2_OFFSET)?;
            let sem2 = read_semaphore_at(&pinned[idx_win_sync], WIN_SEM2_OFFSET)?;
            let ms = tx.monotonic_ns().saturating_sub(t1) / 1_000_000;
            if wn2.status != last_win_n2.status {
                if let Some(log) = log {
                    log(&format!("[nv-m2] flip2 win_notif2 {:?} at {ms} ms (cnt={} ts={:#x})",
                        wn2.status, wn2.present_count, wn2.timestamp));
                }
                last_win_n2 = wn2;
            }
            if wn2.status != NotifierStatus::NotBegun {
                let iso = armed_window_iso(tx, window).unwrap_or((u32::MAX, u32::MAX));
                if iso == (want2[0], want2[1]) {
                    if let Some(log) = log {
                        log(&format!("[nv-m2] flip2 latched at {ms} ms notif2={:?} sem2={sem2:#018x}", wn2.status));
                    }
                    break;
                }
            }
            if tx.monotonic_ns() >= deadline2 {
                let wg = bar0_checked(tx, win_get_reg).unwrap_or(u32::MAX);
                let iso = armed_window_iso(tx, window).unwrap_or((u32::MAX, u32::MAX));
                if let Some(log) = log {
                    log(&format!(
                        "[nv-m2] flip2 timeout win_get={wg:#x}/{win_put2:#x} win_notif2={:?} sem2={sem2:#018x} armed_iso={:#010x}:{:#010x}",
                        last_win_n2.status, iso.0, iso.1
                    ));
                }
                log_disp_diag("flip2-timeout", tx, rm, head, sor, window, &pinned[idx_core_notif], &pinned[idx_win_sync], log);
                return Err(NvError::GspTimeout("GB202 M2 flip2 standalone GOP restore"));
            }
            tx.delay_us(500);
        }
        // Sample 40 ms (~2.5 frames) post-Flip #2 to observe Flip #1 retirement (Begun->Finished & sem1).
        let settle2 = tx.monotonic_ns().saturating_add(40_000_000);
        while tx.monotonic_ns() < settle2 {
            let _ = rm.check_channel_events();
            tx.delay_us(2_000);
        }
        let wn1_post = read_notifier_at(&pinned[idx_win_sync], WIN_NOTIF1_OFFSET)?;
        let sem1_post = read_semaphore_at(&pinned[idx_win_sync], WIN_SEM1_OFFSET)?;
        let wn2_post = read_notifier_at(&pinned[idx_win_sync], WIN_NOTIF2_OFFSET)?;
        let sem2_post = read_semaphore_at(&pinned[idx_win_sync], WIN_SEM2_OFFSET)?;
        let wg2 = bar0_checked(tx, win_get_reg)?;
        let (iso2_hi, iso2_lo) = armed_window_iso(tx, window)?;
        let vblank_after_f2 = query_vblank(rm, head).unwrap_or(0);
        if let Some(log) = log {
            log(&format!(
                "[nv-m2] flip2 ok win_get={wg2:#x} armed_iso={iso2_hi:#010x}:{iso2_lo:#010x} want={:#010x}:{:#010x} vblank={vblank_after_f2}",
                want2[0], want2[1]
            ));
            log(&format!(
                "[nv-m2] latch semantics flip1=(wn1={:?} ts1={:#x} sem1={sem1_post:#018x}) flip2=(wn2={:?} ts2={:#x} sem2={sem2_post:#018x})",
                wn1_post.status, wn1_post.timestamp, wn2_post.status, wn2_post.timestamp
            ));
        }

        // Step 10: Idle both display channels cleanly before bottom-up RM FREE.
        for (name, chan) in [("window", win_chan), ("core", DispChannel::Core)] {
            let idle = rm.control(DISP_ROOT, IDLE_CHANNEL, &idle_channel_req(chan, 1000));
            if let Some(log) = log {
                log(&format!("[nv-m2] idle_channel({name}) result={idle:?}"));
            }
            idle?;
        }
        rm.check_channel_events()?;
        if !flip1_iso_ok {
            return Err(NvError::FirmwareBad("GB202 M2 flip1 armed ISO address mismatch"));
        }
        if !raster_alive {
            return Err(NvError::FirmwareBad("GB202 M2 display raster/vblank stalled after flip1"));
        }
        if (iso2_hi, iso2_lo) != (want2[0], want2[1]) {
            return Err(NvError::FirmwareBad("GB202 M2 flip2 armed ISO restore mismatch"));
        }
        if let Some(log) = log {
            log(&format!(
                "[nv-m2] seamless display proof ok ({vp_w}x{vp_h} head={head} sor={sor} win={window} vblank={vblank_pre}->{vblank_held}->{vblank_after_f2})"
            ));
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn static_info() -> R570StaticInfo {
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
    fn disp_vram_slices_exclude_gop_and_reserved_regions() {
        let info = static_info();
        let (inst, fb) = vram_disp_slices(&info, FB_MAP_BYTES as u64).unwrap();
        assert_eq!((inst, fb), (0x0200_0000, 0x0400_0000));
        assert!(inst >= GOP_END && inst % INST_MEM_BYTES == 0);
        assert!(fb >= inst + INST_MEM_BYTES && fb + FB_MAP_BYTES as u64 - 1 <= info.fb_regions[1].limit);

        let mut protected = info.clone();
        protected.fb_regions[1].b_protected = true;
        assert!(vram_disp_slices(&protected, FB_MAP_BYTES as u64).is_err());

        let mut small = info;
        small.fb_regions[1].limit = 0x0400_0000 + FB_MAP_BYTES as u64 - 2;
        assert!(vram_disp_slices(&small, FB_MAP_BYTES as u64).is_err());
    }

    #[test]
    fn classlist_and_or_info_codecs_validate_bounds() {
        let mut reply = [0u8; CLASSLIST_BYTES];
        reply[..4].copy_from_slice(&3u32.to_le_bytes());
        reply[4..8].copy_from_slice(&0x0073u32.to_le_bytes());
        reply[8..12].copy_from_slice(&0xca70u32.to_le_bytes());
        reply[12..16].copy_from_slice(&0xca7eu32.to_le_bytes());
        assert_eq!(parse_classlist(&reply), Ok(vec![0x0073, 0xca70, 0xca7e]));
        reply[..4].copy_from_slice(&201u32.to_le_bytes());
        assert!(parse_classlist(&reply).is_err());
        assert!(parse_classlist(&reply[..800]).is_err());

        let mut or = OrInfo::request(0, 0x100);
        or[0x08..0x0c].copy_from_slice(&2u32.to_le_bytes());
        or[0x0c..0x10].copy_from_slice(&2u32.to_le_bytes());
        or[0x10..0x14].copy_from_slice(&1u32.to_le_bytes());
        or[0x30] = 1;
        let parsed = OrInfo::parse(0, 0x100, &or).unwrap();
        assert_eq!((parsed.index, parsed.or_type, parsed.protocol, parsed.lit_by_vbios), (2, 2, 1, 1));
        assert!(OrInfo::parse(0, 0x200, &or).is_err());
    }

    #[test]
    fn viewport_and_pre_core_restore_preserve_gop_layout() {
        let snap = HeadMirrorSnapshot::read(0, 0, |off| {
            Ok(match off {
                0x68a04c => (1440 << 16) | 3440,
                _ => 0,
            })
        }).unwrap();
        assert_eq!(viewport_from_mirror(&snap), Ok((3440, 1440, 16384)));

        let snap2 = HeadMirrorSnapshot::read(0, 0, |off| {
            Ok(match off {
                0x68a04c => (2160 << 16) | 3840,
                _ => 0,
            })
        }).unwrap();
        assert_eq!(viewport_from_mirror(&snap2), Ok((3840, 2160, 15360)));

        let gop = PreCoreWindow { window: 0, fmt_bounds: 0x197, use_bounds: 0x110d70, phys_mask: 3, iso_hi: 0, iso_lo: 0x0010_0005, planar0: 0x100 };
        assert_eq!(gop.restore_target(15360), (0x0010_0000, 16384));
        let disabled = PreCoreWindow { window: 0, fmt_bounds: 0, use_bounds: 0, phys_mask: 0, iso_hi: 0, iso_lo: 0, planar0: 0 };
        assert_eq!(disabled.restore_target(16384), (0, 16384));
        assert!(spans_overlap(0, GOP_END, 0x0100_0000, 0x1000));
        assert!(!spans_overlap(0, GOP_END, 0x0200_0000, INST_MEM_BYTES));
    }

    #[test]
    fn idle_channel_request_encodes_class_instance_and_state() {
        let req = idle_channel_req(DispChannel::Window(3), 1000);
        assert_eq!((le32(&req, 0), le32(&req, 4), le32(&req, 8), le32(&req, 12), le32(&req, 20)),
            (0, 0xca7e, 3, 1, 1000));
        let core = idle_channel_req(DispChannel::Core, 500);
        assert_eq!((le32(&core, 4), le32(&core, 8), le32(&core, 20)), (0xca7d, 0, 500));
    }

    #[test]
    fn ce_pattern_bands_and_static_va_windows_stay_disjoint() {
        assert_eq!(Band::of_row(0, 1440), Band::Teal);
        assert_eq!(Band::of_row(119, 1440), Band::Teal);
        assert_eq!(Band::of_row(120, 1440), Band::Slate);
        assert_eq!(Band::of_row(720, 1440), Band::Stripe);
        assert_eq!(Band::of_row(1439, 1440), Band::Amber);
        assert!(VA_USERD + PAGE as u64 <= VA_INST);
        assert!(VA_INST + INST_MEM_BYTES <= VA_FB);
        assert_eq!(VA_FB, VA_BASE + (1 << 21));
    }
}
