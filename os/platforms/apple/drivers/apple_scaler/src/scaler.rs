//! `SCALER0` pixel formats, Q12 fixed-point CSC matrices, job validation, and driver lifecycle.
#![forbid(unsafe_code)]

use crate::apiodma::{build_bgra_to_nv12_cmdlist, submit_piodma_frame};
use crate::regs::{init_scaler_dart, power_down_scaler, power_up_and_reset_scaler, ScalerError, ScalerStreamRole};
use makepad_os_apple_core::apple_adt::AdtScaler;
use makepad_os_apple_core::apple_dart::{DartStreamMapper, IovaAllocator};
use makepad_os_apple_core::apple_pmgr::PmgrBus;
use makepad_os_apple_core::apple_silicon::PAGE_SIZE_16K;
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};

pub const SCALER_PIODMA_BYTES: usize = 2 * PAGE_SIZE_16K;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalerPixelFormat {
    Bgra8888,
    Rgbx8888,
    Nv12,
    P010,
}

impl ScalerPixelFormat {
    pub const fn is_yuv420(self) -> bool {
        matches!(self, Self::Nv12 | Self::P010)
    }

    pub const fn plane0_bpp(self) -> u32 {
        match self {
            Self::Bgra8888 | Self::Rgbx8888 => 4,
            Self::Nv12 => 1,
            Self::P010 => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorSpace {
    Bt601,
    Bt709,
    Bt2020,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorRange {
    /// Video / studio swing (`Y` in `[16..235]`, `CbCr` in `[16..240]`).
    Limited,
    /// Full `[0..255]` swing.
    Full,
}

/// 3x3 linear matrix + 3 bias offsets in Q12 fixed-point (`4096 == 1.0`, output bias in 8-bit units * 4096).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CscMatrix3x4 {
    pub coeffs: [[i32; 3]; 3],
    pub offsets: [i32; 3],
}

impl CscMatrix3x4 {
    /// Exact ITU-R `RGB -> YCbCr` Q12 fixed-point matrix for `BGRA/RGBX -> NV12` encode paths.
    pub const fn rgb_to_ycbcr(space: ColorSpace, range: ColorRange) -> Self {
        match (space, range) {
            (ColorSpace::Bt709, ColorRange::Limited) => Self {
                coeffs: [
                    [748, 2516, 254],
                    [-412, -1387, 1799],
                    [1799, -1634, -165],
                ],
                offsets: [16 * 4096, 128 * 4096, 128 * 4096],
            },
            (ColorSpace::Bt709, ColorRange::Full) => Self {
                coeffs: [
                    [871, 2929, 296],
                    [-469, -1579, 2048],
                    [2048, -1860, -188],
                ],
                offsets: [0, 128 * 4096, 128 * 4096],
            },
            (ColorSpace::Bt601, ColorRange::Limited) => Self {
                coeffs: [
                    [1052, 2065, 401],
                    [-607, -1191, 1798],
                    [1798, -1506, -292],
                ],
                offsets: [16 * 4096, 128 * 4096, 128 * 4096],
            },
            (ColorSpace::Bt601, ColorRange::Full) => Self {
                coeffs: [
                    [1225, 2404, 467],
                    [-691, -1357, 2048],
                    [2048, -1715, -333],
                ],
                offsets: [0, 128 * 4096, 128 * 4096],
            },
            (ColorSpace::Bt2020, ColorRange::Limited) => Self {
                coeffs: [
                    [924, 2384, 208],
                    [-490, -1308, 1798],
                    [1798, -1653, -145],
                ],
                offsets: [16 * 4096, 128 * 4096, 128 * 4096],
            },
            (ColorSpace::Bt2020, ColorRange::Full) => Self {
                coeffs: [
                    [1076, 2777, 243],
                    [-572, -1476, 2048],
                    [2048, -1883, -165],
                ],
                offsets: [0, 128 * 4096, 128 * 4096],
            },
        }
    }

    /// Evaluates the Q12 matrix on an 8-bit triple `(c0, c1, c2)`, clamping to `[0, 255]`.
    pub fn apply_u8(&self, v: [u8; 3]) -> [u8; 3] {
        let mut out = [0u8; 3];
        for row in 0..3 {
            let acc = self.coeffs[row][0] * i32::from(v[0])
                + self.coeffs[row][1] * i32::from(v[1])
                + self.coeffs[row][2] * i32::from(v[2])
                + self.offsets[row]
                + 2048;
            out[row] = (acc >> 12).clamp(0, 255) as u8;
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScalerRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScalerSurface {
    pub format: ScalerPixelFormat,
    pub width: u32,
    pub height: u32,
    pub plane0_iova: u64,
    pub plane0_stride: u32,
    pub plane1_iova: u64,
    pub plane1_stride: u32,
    pub color_space: ColorSpace,
    pub color_range: ColorRange,
}

impl ScalerSurface {
    pub fn validate(&self) -> Result<(), ScalerError> {
        if self.width == 0 || self.height == 0 || self.plane0_iova == 0 {
            return Err(ScalerError::InvalidSurface);
        }
        let min0 = self.width.saturating_mul(self.format.plane0_bpp());
        if self.plane0_stride < min0 {
            return Err(ScalerError::InvalidSurface);
        }
        if self.format.is_yuv420() {
            if (self.width & 1) != 0
                || (self.height & 1) != 0
                || self.plane1_iova == 0
                || self.plane1_stride < min0
            {
                return Err(ScalerError::InvalidSurface);
            }
        }
        Ok(())
    }

    pub fn validate_rect(&self, r: ScalerRect) -> Result<(), ScalerError> {
        if r.w == 0
            || r.h == 0
            || r.x.saturating_add(r.w) > self.width
            || r.y.saturating_add(r.h) > self.height
        {
            return Err(ScalerError::InvalidCrop);
        }
        if self.format.is_yuv420() && ((r.x | r.y | r.w | r.h) & 1) != 0 {
            return Err(ScalerError::InvalidCrop);
        }
        Ok(())
    }
}

/// One hardware CSC / scaling job (e.g. DeskLink `BGRA -> NV12`, or `AVD` `NV12 -> BGRA`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScalerJob {
    pub src: ScalerSurface,
    pub src_rect: ScalerRect,
    pub dst: ScalerSurface,
    pub dst_rect: ScalerRect,
}

impl ScalerJob {
    pub fn validate(&self) -> Result<(), ScalerError> {
        self.src.validate()?;
        self.dst.validate()?;
        self.src.validate_rect(self.src_rect)?;
        self.dst.validate_rect(self.dst_rect)?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalerDriverState {
    Unpowered,
    PoweredAndReset,
    DartReady,
    AwaitingFrame,
    Quiescing,
}

/// Chip-generic `SCALER0` hardware bring-up and CSC/scale controller.
pub struct ScalerDriver<B: DmaMem> {
    desc: AdtScaler,
    state: ScalerDriverState,
    pixel_iova: Option<IovaAllocator>,
    piodma_iova: Option<IovaAllocator>,
    piodma_ring: Option<(u64, B)>,
    frame_seq: u32,
}

impl<B: DmaMem> ScalerDriver<B> {
    pub fn new(desc: AdtScaler) -> Result<Self, ScalerError> {
        if desc.regs[0].is_none() || desc.dart.is_none() {
            return Err(ScalerError::MissingHardware);
        }
        Ok(Self {
            desc,
            state: ScalerDriverState::Unpowered,
            pixel_iova: None,
            piodma_iova: None,
            piodma_ring: None,
            frame_seq: 0,
        })
    }

    pub const fn hardware_version(&self) -> u32 {
        self.desc.hardware_version
    }

    pub const fn state(&self) -> ScalerDriverState {
        self.state
    }

    pub fn piodma_ring_iova(&self) -> Option<u64> {
        self.piodma_ring.as_ref().map(|(iova, _)| *iova)
    }

    pub fn power_up_and_reset(&mut self, pmgr: &impl PmgrBus, clock: &impl Clock) -> Result<(), ScalerError> {
        if self.state != ScalerDriverState::Unpowered {
            return Err(ScalerError::BadState);
        }
        power_up_and_reset_scaler(&self.desc, pmgr, clock)?;
        self.state = ScalerDriverState::PoweredAndReset;
        Ok(())
    }

    pub fn init_dart_and_ring<A: DmaAlloc<Buf = B>>(
        &mut self,
        dart: &mut impl DartStreamMapper,
        dma: &mut A,
    ) -> Result<(), ScalerError> {
        if self.state != ScalerDriverState::PoweredAndReset {
            return Err(ScalerError::BadState);
        }
        let (pixel_alloc, mut piodma_alloc) = init_scaler_dart(&self.desc, dart)?;
        let ring_iova = piodma_alloc.alloc(SCALER_PIODMA_BYTES)?;
        let ring = dma.alloc(SCALER_PIODMA_BYTES, true)?;
        if let Err(e) = dart.map_range(ScalerStreamRole::PioDma as u8, ring_iova, ring.bus(), SCALER_PIODMA_BYTES, true, true) {
            if e == makepad_os_core::hal::HalError::Io {
                self.piodma_ring = Some((ring_iova, ring));
                self.state = ScalerDriverState::Quiescing;
            } else {
                dma.free(ring);
            }
            return Err(e.into());
        }
        self.pixel_iova = Some(pixel_alloc);
        self.piodma_iova = Some(piodma_alloc);
        self.piodma_ring = Some((ring_iova, ring));
        self.state = ScalerDriverState::DartReady;
        Ok(())
    }

    pub fn pixel_iova_alloc_mut(&mut self) -> Option<&mut IovaAllocator> {
        self.pixel_iova.as_mut()
    }

    /// Builds and submits a verified `APIODMA 5.0` `BGRA/RGBX -> NV12` CSC/scale job to live
    /// `SCALER0` hardware (`reg[0]` core + `reg[1]` PIODMA) and waits for completion (`§8.2`–`§8.4`).
    pub fn submit_bgra_to_nv12(
        &mut self,
        job: &ScalerJob,
        core_mmio: &impl Mmio,
        piodma_mmio: &impl Mmio,
        clock: &impl Clock,
        timeout_ns: u64,
    ) -> Result<u32, ScalerError> {
        if self.state != ScalerDriverState::DartReady {
            return Err(ScalerError::BadState);
        }
        let cmd = build_bgra_to_nv12_cmdlist(job)?;
        let (ring_iova, ring_buf) = self.piodma_ring.as_ref().ok_or(ScalerError::BadState)?;
        let word_count = cmd.write_to_dma(ring_buf)?;
        self.frame_seq = self.frame_seq.wrapping_add(1).max(1);
        let seq = self.frame_seq;
        let result = submit_piodma_frame(&self.desc, core_mmio, piodma_mmio, *ring_iova, word_count, seq, clock, timeout_ns);
        if matches!(result, Err(ScalerError::Timeout)) {
            self.state = ScalerDriverState::AwaitingFrame;
        }
        result.map(|()| seq)
    }

    /// Wait for a timed-out transfer before reusing its command ring or unmapping it.
    pub fn drain_frame(&mut self, core_mmio: &impl Mmio, clock: &impl Clock, timeout_ns: u64) -> Result<(), ScalerError> {
        if self.state == ScalerDriverState::AwaitingFrame {
            crate::apiodma::wait_piodma_frame(core_mmio, clock, timeout_ns)?;
            self.state = ScalerDriverState::DartReady;
        }
        Ok(())
    }

    /// Validates a CSC/scaling job without live MMIO handles (kept for offline validation tests).
    pub fn submit_job(&mut self, job: &ScalerJob) -> Result<(), ScalerError> {
        if self.state != ScalerDriverState::DartReady {
            return Err(ScalerError::BadState);
        }
        let cmd = build_bgra_to_nv12_cmdlist(job)?;
        let (_, ring_buf) = self.piodma_ring.as_ref().ok_or(ScalerError::BadState)?;
        let _ = cmd.write_to_dma(ring_buf)?;
        Ok(())
    }

    pub fn power_down(
        &mut self,
        dart: &mut impl DartStreamMapper,
        dma: &mut impl DmaAlloc<Buf = B>,
        pmgr: &impl PmgrBus,
        clock: &impl Clock,
    ) -> Result<(), ScalerError> {
        if self.state == ScalerDriverState::AwaitingFrame {
            return Err(ScalerError::BadState);
        }
        self.state = ScalerDriverState::Quiescing;
        self.pixel_iova = None;
        self.piodma_iova = None;
        if let Some((ring_iova, _)) = self.piodma_ring.as_ref() {
            dart.unmap_range(ScalerStreamRole::PioDma as u8, *ring_iova, SCALER_PIODMA_BYTES)?;
        }
        if let Some((_, ring)) = self.piodma_ring.take() {
            dma.free(ring);
        }
        power_down_scaler(&self.desc, pmgr, clock)?;
        self.state = ScalerDriverState::Unpowered;
        Ok(())
    }
}

impl<B: DmaMem> Drop for ScalerDriver<B> {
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

    #[test]
    fn csc_bt709_maps_black_and_white_accurately() {
        let lim = CscMatrix3x4::rgb_to_ycbcr(ColorSpace::Bt709, ColorRange::Limited);
        assert_eq!(lim.apply_u8([0, 0, 0]), [16, 128, 128]);
        assert_eq!(lim.apply_u8([255, 255, 255]), [235, 128, 128]);

        let full = CscMatrix3x4::rgb_to_ycbcr(ColorSpace::Bt709, ColorRange::Full);
        assert_eq!(full.apply_u8([0, 0, 0]), [0, 128, 128]);
        assert_eq!(full.apply_u8([255, 255, 255]), [255, 128, 128]);
    }

    #[test]
    fn scaler_bringup_resets_enables_two_sids_and_validates_bgra_to_nv12_job() {
        let mut dart_desc = AdtMediaDart {
            dart_id: 0x16,
            vm_base: 0x100_0000_0000,
            vm_size: 0x300_0000_0000,
            fpag_reg: Some(DtbMemRegion { base: 0x3_8079_c000, size: 0x4000 }),
            fpag_slice_count: 1,
            sid_count: 2,
            ..AdtMediaDart::default()
        };
        dart_desc.sids[0..2].copy_from_slice(&[0, 1]);
        dart_desc.fpag_slices[0] = 34;

        let mut sc_desc = AdtScaler {
            index: 0,
            reg_count: 1,
            hardware_version: 20,
            pmgr_chain_len: 2,
            reset_ps_reg: Some(0x3_8070_0560),
            dart: Some(dart_desc),
            ..AdtScaler::default()
        };
        sc_desc.regs[0] = Some(DtbMemRegion { base: 0x5_0500_0000, size: 0x38000 });
        sc_desc.pmgr_chain[0] = 0x3_8070_0560;
        sc_desc.pmgr_chain[1] = 0x3_8070_0568;

        let pmgr = MockPmgr(RefCell::new(Vec::new()));
        let clk = MockClock(Cell::new(0));
        let mut dart = MockDart::default();
        let mut dma = MockDma(0x104_0000_0000, 0);

        let mut drv = ScalerDriver::<MockBuf>::new(sc_desc).unwrap();
        assert_eq!(drv.hardware_version(), 20);
        drv.power_up_and_reset(&pmgr, &clk).unwrap();
        assert!(pmgr.0.borrow().iter().any(|&(pa, v)| pa == 0x3_8070_0560 && (v & PMGR_PS_RESET) != 0));
        drv.init_dart_and_ring(&mut dart, &mut dma).unwrap();
        assert_eq!(dart.enabled, vec![0, 1]);
        assert_eq!(dart.mapped[0].0, ScalerStreamRole::PioDma as u8);

        let job = ScalerJob {
            src: ScalerSurface {
                format: ScalerPixelFormat::Bgra8888,
                width: 1920,
                height: 1080,
                plane0_iova: 0x100_0100_0000,
                plane0_stride: 1920 * 4,
                plane1_iova: 0,
                plane1_stride: 0,
                color_space: ColorSpace::Bt709,
                color_range: ColorRange::Full,
            },
            src_rect: ScalerRect { x: 0, y: 0, w: 1920, h: 1080 },
            dst: ScalerSurface {
                format: ScalerPixelFormat::Nv12,
                width: 1920,
                height: 1080,
                plane0_iova: 0x100_0200_0000,
                plane0_stride: 1920,
                plane1_iova: 0x100_0220_0000,
                plane1_stride: 1920,
                color_space: ColorSpace::Bt709,
                color_range: ColorRange::Limited,
            },
            dst_rect: ScalerRect { x: 0, y: 0, w: 1920, h: 1080 },
        };
        assert_eq!(drv.submit_job(&job), Ok(()));

        // Non-1:1 polyphase scaling returns ProtocolUnbound until filter tap banks are emitted.
        let mut scaled = job;
        scaled.src.width = 2560;
        scaled.src.height = 1440;
        scaled.src.plane0_stride = 2560 * 4;
        scaled.src_rect = ScalerRect { x: 0, y: 0, w: 2560, h: 1440 };
        assert_eq!(drv.submit_job(&scaled), Err(ScalerError::ProtocolUnbound));

        // Odd NV12 crop rectangle must be rejected cleanly.
        let mut bad = job;
        bad.dst_rect.w = 1919;
        assert_eq!(drv.submit_job(&bad), Err(ScalerError::InvalidCrop));
        dart.stuck = true;
        assert!(drv.power_down(&mut dart, &mut dma, &pmgr, &clk).is_err());
        assert_eq!(dma.1, 0);
        assert!(drv.piodma_ring_iova().is_some());
        assert_eq!(drv.init_dart_and_ring(&mut dart, &mut dma), Err(ScalerError::BadState));
        assert_eq!(drv.submit_job(&bad), Err(ScalerError::BadState));
        dart.stuck = false;
        drv.power_down(&mut dart, &mut dma, &pmgr, &clk).unwrap();
        assert_eq!(dma.1, 1);
        assert_eq!(drv.piodma_ring_iova(), None);
    }
}
