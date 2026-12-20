//! `AVD` codec capabilities, DPB reference pool, PIODMA command buffer, and driver lifecycle.
#![forbid(unsafe_code)]

use crate::regs::{init_avd_dart, power_down_avd, power_up_and_reset_avd, AvdError, AvdStreamRole};
use makepad_os_apple_core::apple_adt::AdtAvd;
use makepad_os_apple_core::apple_dart::{DartStreamMapper, IovaAllocator};
use makepad_os_apple_core::apple_pmgr::PmgrBus;
use makepad_os_apple_core::apple_silicon::PAGE_SIZE_16K;
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem};

pub const MAX_DPB_SLOTS: usize = 16;
pub const PIODMA_RING_BYTES: usize = 4 * PAGE_SIZE_16K;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvdCodec {
    H264,
    Hevc,
    Av1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvdPixelFormat {
    Nv12,
    P010,
}

impl AvdPixelFormat {
    pub const fn bytes_per_sample(self) -> u32 {
        match self {
            Self::Nv12 => 1,
            Self::P010 => 2,
        }
    }
}

/// Hardware decode capabilities derived directly from `/arm-io/avd` ADT properties.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvdCaps {
    pub avd_version: u32,
    pub decode_h264: bool,
    pub decode_hevc: bool,
    pub decode_av1: bool,
    pub h264_playback_level: u32,
    pub decode_samples_per_sec: u32,
    pub ads_present: bool,
}

impl AvdCaps {
    pub const fn from_adt(desc: &AdtAvd) -> Self {
        Self {
            avd_version: desc.avd_version,
            decode_h264: true,
            decode_hevc: true,
            decode_av1: desc.supports_av1(),
            h264_playback_level: desc.h264_playback_level,
            decode_samples_per_sec: desc.decode_samples_per_sec,
            ads_present: desc.ads_present,
        }
    }

    pub const fn supports(&self, codec: AvdCodec) -> bool {
        match codec {
            AvdCodec::H264 => self.decode_h264,
            AvdCodec::Hevc => self.decode_hevc,
            AvdCodec::Av1 => self.decode_av1,
        }
    }
}

/// DART-mapped output surface in `AVD`'s decoded picture buffer (DPB).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvdSurface {
    pub format: AvdPixelFormat,
    pub width: u32,
    pub height: u32,
    pub y_iova: u64,
    pub y_stride: u32,
    pub uv_iova: u64,
    pub uv_stride: u32,
}

impl AvdSurface {
    pub fn validate(&self) -> Result<(), AvdError> {
        let min_row = self.width.saturating_mul(self.format.bytes_per_sample());
        if self.width == 0
            || self.height == 0
            || (self.width & 1) != 0
            || (self.height & 1) != 0
            || self.y_iova == 0
            || self.uv_iova == 0
            || self.y_stride < min_row
            || self.uv_stride < min_row
        {
            return Err(AvdError::InvalidSurface);
        }
        Ok(())
    }
}

/// Fixed 16-slot DPB reference pool tracking active surfaces and reference counts.
#[derive(Clone, Debug)]
pub struct AvdDpbPool {
    slots: [Option<AvdSurface>; MAX_DPB_SLOTS],
    in_use: [bool; MAX_DPB_SLOTS],
}

impl Default for AvdDpbPool {
    fn default() -> Self {
        Self::new()
    }
}

impl AvdDpbPool {
    pub const fn new() -> Self {
        Self { slots: [None; MAX_DPB_SLOTS], in_use: [false; MAX_DPB_SLOTS] }
    }

    pub fn register_slot(&mut self, idx: u8, surface: AvdSurface) -> Result<(), AvdError> {
        let i = usize::from(idx);
        if i >= MAX_DPB_SLOTS {
            return Err(AvdError::InvalidDpbSlot);
        }
        surface.validate()?;
        self.slots[i] = Some(surface);
        self.in_use[i] = false;
        Ok(())
    }

    pub fn acquire_free(&mut self) -> Result<u8, AvdError> {
        for i in 0..MAX_DPB_SLOTS {
            if self.slots[i].is_some() && !self.in_use[i] {
                self.in_use[i] = true;
                return Ok(i as u8);
            }
        }
        Err(AvdError::DpbFull)
    }

    pub fn release(&mut self, idx: u8) -> Result<(), AvdError> {
        let i = usize::from(idx);
        if i >= MAX_DPB_SLOTS || self.slots[i].is_none() {
            return Err(AvdError::InvalidDpbSlot);
        }
        self.in_use[i] = false;
        Ok(())
    }

    pub fn surface(&self, idx: u8) -> Option<AvdSurface> {
        self.slots.get(usize::from(idx)).copied().flatten()
    }
}

/// One hardware decode picture submission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvdDecodeJob {
    pub codec: AvdCodec,
    pub bitstream_iova: u64,
    pub bitstream_len: u32,
    pub target_dpb_slot: u8,
    pub ref_slots: [Option<u8>; 8],
    pub pts_100ns: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvdDriverState {
    Unpowered,
    PoweredAndReset,
    DartReady,
    Quiescing,
}

/// Chip-generic `AVD` hardware bring-up and decode controller.
pub struct AvdDriver<B: DmaMem> {
    desc: AdtAvd,
    caps: AvdCaps,
    state: AvdDriverState,
    main_iova: Option<IovaAllocator>,
    piodma_iova: Option<IovaAllocator>,
    piodma_ring: Option<(u64, B)>,
    pub dpb: AvdDpbPool,
}

impl<B: DmaMem> AvdDriver<B> {
    pub fn new(desc: AdtAvd) -> Result<Self, AvdError> {
        if desc.regs[0].is_none() || desc.dart.is_none() {
            return Err(AvdError::MissingHardware);
        }
        let caps = AvdCaps::from_adt(&desc);
        Ok(Self {
            desc,
            caps,
            state: AvdDriverState::Unpowered,
            main_iova: None,
            piodma_iova: None,
            piodma_ring: None,
            dpb: AvdDpbPool::new(),
        })
    }

    pub const fn caps(&self) -> AvdCaps {
        self.caps
    }

    pub const fn state(&self) -> AvdDriverState {
        self.state
    }

    pub fn piodma_ring_iova(&self) -> Option<u64> {
        self.piodma_ring.as_ref().map(|(iova, _)| *iova)
    }

    pub fn power_up_and_reset(&mut self, pmgr: &impl PmgrBus, clock: &impl Clock) -> Result<(), AvdError> {
        if self.state != AvdDriverState::Unpowered {
            return Err(AvdError::BadState);
        }
        power_up_and_reset_avd(&self.desc, pmgr, clock)?;
        self.state = AvdDriverState::PoweredAndReset;
        Ok(())
    }

    pub fn init_dart_and_ring<A: DmaAlloc<Buf = B>>(
        &mut self,
        dart: &mut impl DartStreamMapper,
        dma: &mut A,
    ) -> Result<(), AvdError> {
        if self.state != AvdDriverState::PoweredAndReset {
            return Err(AvdError::BadState);
        }
        let (main_alloc, mut piodma_alloc) = init_avd_dart(&self.desc, dart)?;
        let ring_iova = piodma_alloc.alloc(PIODMA_RING_BYTES)?;
        let ring_buf = dma.alloc(PIODMA_RING_BYTES, true)?;
        if let Err(e) = dart.map_range(AvdStreamRole::PioDma as u8, ring_iova, ring_buf.bus(), PIODMA_RING_BYTES, true, true) {
            if e == makepad_os_core::hal::HalError::Io {
                self.piodma_ring = Some((ring_iova, ring_buf));
                self.state = AvdDriverState::Quiescing;
            } else {
                dma.free(ring_buf);
            }
            return Err(e.into());
        }
        self.main_iova = Some(main_alloc);
        self.piodma_iova = Some(piodma_alloc);
        self.piodma_ring = Some((ring_iova, ring_buf));
        self.state = AvdDriverState::DartReady;
        Ok(())
    }

    pub fn main_iova_alloc_mut(&mut self) -> Option<&mut IovaAllocator> {
        self.main_iova.as_mut()
    }

    /// Validates codec support, DPB slot references, and bitstream IOVA. Returns
    /// [`AvdError::ProtocolUnbound`] until live Stage 1/2 macOS traces capture exact `AVD`
    /// PIODMA descriptor words and kick registers.
    pub fn submit_picture(&mut self, job: &AvdDecodeJob) -> Result<(), AvdError> {
        if self.state != AvdDriverState::DartReady {
            return Err(AvdError::BadState);
        }
        if !self.caps.supports(job.codec) {
            return Err(AvdError::UnsupportedCodec);
        }
        if job.bitstream_iova == 0 || job.bitstream_len == 0 {
            return Err(AvdError::InvalidSurface);
        }
        if self.dpb.surface(job.target_dpb_slot).is_none() {
            return Err(AvdError::InvalidDpbSlot);
        }
        for r in job.ref_slots.into_iter().flatten() {
            if self.dpb.surface(r).is_none() {
                return Err(AvdError::InvalidDpbSlot);
            }
        }
        Err(AvdError::ProtocolUnbound)
    }

    pub fn power_down(
        &mut self,
        dart: &mut impl DartStreamMapper,
        dma: &mut impl DmaAlloc<Buf = B>,
        pmgr: &impl PmgrBus,
        clock: &impl Clock,
    ) -> Result<(), AvdError> {
        self.state = AvdDriverState::Quiescing;
        self.main_iova = None;
        self.piodma_iova = None;
        if let Some((ring_iova, _)) = self.piodma_ring.as_ref() {
            dart.unmap_range(AvdStreamRole::PioDma as u8, *ring_iova, PIODMA_RING_BYTES)?;
        }
        if let Some((_, ring)) = self.piodma_ring.take() {
            dma.free(ring);
        }
        power_down_avd(&self.desc, pmgr, clock)?;
        self.state = AvdDriverState::Unpowered;
        Ok(())
    }
}

impl<B: DmaMem> Drop for AvdDriver<B> {
    fn drop(&mut self) {
        // An abandoned ring has no unmap acknowledgement.
        if let Some((_, ring)) = self.piodma_ring.take() {
            core::mem::forget(ring);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::cell::{Cell, RefCell};
    use makepad_os_apple_core::apple_adt::AdtMediaDart;
    use makepad_os_apple_core::apple_pmgr::{PMGR_PS_ACTUAL_MASK, PMGR_PS_MANUAL_MASK, PMGR_PS_RESET};
    use makepad_os_core::dtb::DtbMemRegion;
    use makepad_os_core::hal::HalError;

    struct MockPmgr(RefCell<Vec<(u64, u32)>>);
    impl PmgrBus for MockPmgr {
        fn read_u32(&self, pa: u64) -> Result<u32, HalError> {
            Ok(self
                .0
                .borrow()
                .iter()
                .rev()
                .find(|&&(p, _)| p == pa)
                .map(|&(_, v)| (v & !PMGR_PS_ACTUAL_MASK) | ((v & PMGR_PS_MANUAL_MASK) << 4))
                .unwrap_or(0))
        }
        fn write_u32(&self, pa: u64, val: u32) -> Result<(), HalError> {
            self.0.borrow_mut().push((pa, val));
            Ok(())
        }
    }

    #[derive(Default)]
    struct MockDart {
        mapped: Vec<(u8, u64, u64, usize)>,
        enabled: Vec<u8>,
        stuck: bool,
    }
    impl DartStreamMapper for MockDart {
        fn map_range(&mut self, sid: u8, iova: u64, pa: u64, len: usize, _r: bool, _w: bool) -> Result<(), HalError> {
            self.mapped.push((sid, iova, pa, len));
            Ok(())
        }
        fn unmap_range(&mut self, _sid: u8, _iova: u64, _len: usize) -> Result<(), HalError> {
            if self.stuck { Err(HalError::Io) } else { Ok(()) }
        }
        fn enable_stream(&mut self, sid: u8) -> Result<(), HalError> { self.enabled.push(sid); Ok(()) }
        fn set_bypass(&mut self, _sid: u8) -> Result<(), HalError> { Ok(()) }
        fn remap_stream(&mut self, _src: u8, _dst: u8) -> Result<(), HalError> { Ok(()) }
    }

    struct MockClock(Cell<u64>);
    impl Clock for MockClock {
        fn now_ns(&self) -> u64 { self.0.get() }
        fn wait(&self, ns: u64) { self.0.set(self.0.get() + ns); }
    }

    struct MockBuf { bus: u64, data: RefCell<Vec<u8>> }
    impl DmaMem for MockBuf {
        fn bus(&self) -> u64 { self.bus }
        fn len(&self) -> usize { self.data.borrow().len() }
        fn read(&self, off: usize, dst: &mut [u8]) { dst.copy_from_slice(&self.data.borrow()[off..off + dst.len()]); }
        fn write(&self, off: usize, src: &[u8]) { self.data.borrow_mut()[off..off + src.len()].copy_from_slice(src); }
        fn r32(&self, off: usize) -> u32 { let mut b = [0u8; 4]; self.read(off, &mut b); u32::from_le_bytes(b) }
        fn w32(&self, off: usize, v: u32) { self.write(off, &v.to_le_bytes()); }
        fn r64(&self, off: usize) -> u64 { let mut b = [0u8; 8]; self.read(off, &mut b); u64::from_le_bytes(b) }
        fn w64(&self, off: usize, v: u64) { self.write(off, &v.to_le_bytes()); }
    }

    struct MockDma(u64, usize);
    impl DmaAlloc for MockDma {
        type Buf = MockBuf;
        fn alloc(&mut self, bytes: usize, _c: bool) -> Result<Self::Buf, HalError> {
            let aligned = bytes.next_multiple_of(16384);
            let bus = self.0;
            self.0 += aligned as u64;
            Ok(MockBuf { bus, data: RefCell::new(vec![0; aligned]) })
        }
        fn free(&mut self, _buf: Self::Buf) { self.1 += 1; }
    }

    fn avd_desc(version: u32) -> AdtAvd {
        let mut dart = AdtMediaDart {
            dart_id: 0x1a,
            vm_base: 0x100_0000_0000,
            vm_size: 0x300_0000_0000,
            fpag_reg: Some(DtbMemRegion { base: 0x3_8079_c000, size: 0x4000 }),
            fpag_slice_count: 1,
            sid_count: 3,
            ..AdtMediaDart::default()
        };
        dart.sids[0..3].copy_from_slice(&[0, 1, 2]);
        dart.fpag_slices[0] = 40;

        let mut avd = AdtAvd {
            reg_count: 1,
            avd_version: version,
            h264_playback_level: 42,
            decode_samples_per_sec: 0x1b703,
            ads_present: true,
            pmgr_chain_len: 1,
            reset_ps_reg: Some(0x3_8070_0580),
            dart: Some(dart),
            ..AdtAvd::default()
        };
        avd.regs[0] = Some(DtbMemRegion { base: 0x3_a000_0000, size: 0x140_4000 });
        avd.pmgr_chain[0] = 0x3_8070_0580;
        avd
    }

    #[test]
    fn avd_bringup_resets_enables_three_sids_and_gates_av1_by_version() {
        let pmgr = MockPmgr(RefCell::new(Vec::new()));
        let clk = MockClock(Cell::new(0));
        let mut dart = MockDart::default();
        let mut dma = MockDma(0x103_0000_0000, 0);

        let mut m4 = AvdDriver::<MockBuf>::new(avd_desc(4)).unwrap();
        assert!(m4.caps().decode_av1);
        m4.power_up_and_reset(&pmgr, &clk).unwrap();
        assert!(pmgr.0.borrow().iter().any(|&(pa, v)| pa == 0x3_8070_0580 && (v & PMGR_PS_RESET) != 0));
        m4.init_dart_and_ring(&mut dart, &mut dma).unwrap();
        assert_eq!(dart.enabled, vec![0, 1, 2]);
        assert_eq!(dart.mapped.len(), 1);
        assert_eq!(dart.mapped[0].0, AvdStreamRole::PioDma as u8);
        assert_eq!(m4.piodma_ring_iova(), Some(0x100_0000_0000));

        let surf = AvdSurface {
            format: AvdPixelFormat::Nv12,
            width: 1920,
            height: 1080,
            y_iova: 0x100_0100_0000,
            y_stride: 1920,
            uv_iova: 0x100_0120_0000,
            uv_stride: 1920,
        };
        m4.dpb.register_slot(0, surf).unwrap();
        let slot = m4.dpb.acquire_free().unwrap();
        assert_eq!(slot, 0);
        let job = AvdDecodeJob {
            codec: AvdCodec::Av1,
            bitstream_iova: 0x100_0200_0000,
            bitstream_len: 8192,
            target_dpb_slot: slot,
            ref_slots: [None; 8],
            pts_100ns: 0,
        };
        assert_eq!(m4.submit_picture(&job), Err(AvdError::ProtocolUnbound));
        m4.dpb.release(slot).unwrap();

        dart.stuck = true;
        assert!(m4.power_down(&mut dart, &mut dma, &pmgr, &clk).is_err());
        assert_eq!(dma.1, 0);
        assert!(m4.piodma_ring_iova().is_some());
        assert_eq!(m4.init_dart_and_ring(&mut dart, &mut dma), Err(AvdError::BadState));
        assert_eq!(m4.submit_picture(&job), Err(AvdError::BadState));
        dart.stuck = false;
        m4.power_down(&mut dart, &mut dma, &pmgr, &clk).unwrap();
        assert_eq!(dma.1, 1);
        assert_eq!(m4.piodma_ring_iova(), None);
        // Older AVD (< v4) must reject AV1 cleanly while accepting H.264/HEVC.
        let mut m2 = AvdDriver::<MockBuf>::new(avd_desc(3)).unwrap();
        assert!(!m2.caps().decode_av1);
        m2.power_up_and_reset(&pmgr, &clk).unwrap();
        m2.init_dart_and_ring(&mut dart, &mut dma).unwrap();
        m2.dpb.register_slot(0, surf).unwrap();
        assert_eq!(m2.submit_picture(&job), Err(AvdError::UnsupportedCodec));
        m2.power_down(&mut dart, &mut dma, &pmgr, &clk).unwrap();
        assert_eq!(dma.1, 2);
    }
}
