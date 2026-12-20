//! High-level `AVE` H.264 / H.265 hardware encoder session configuration and bring-up driver.
#![forbid(unsafe_code)]

use crate::regs::{init_ave_dart, power_down_ave, power_up_ave, AveError};
use crate::rtkit::{AveRtkitTransport, RtkitBootInfo};
use makepad_os_apple_core::apple_adt::AdtAve;
use makepad_os_apple_core::apple_dart::{DartStreamMapper, IovaAllocator};
use makepad_os_apple_core::apple_pmgr::PmgrBus;
use makepad_os_core::drv::Clock;

pub const AVE_MAX_WIDTH: u32 = 4096;
pub const AVE_MAX_HEIGHT: u32 = 4096;
pub const AVE_HEVC_MAX_WIDTH: u32 = 8192;
pub const AVE_HEVC_MAX_HEIGHT: u32 = 4320;
pub const AVE_MIN_DIM: u32 = 64;

/// Per-frame `AVE` hardware ME/RDO speed-vs-quality tier (`Process_AVC +0x1680`, `§9.15.3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum AveThroughputMode {
    Slow = 1,
    Medium = 2,
    Normal = 3,
    TurboLow = 4,
    Turbo = 5,
    Ultra = 6,
    Ultra1 = 7,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AveCodec {
    H264,
    Hevc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvePixelFormat {
    /// 8-bit 4:2:0 semi-planar Y + interleaved CbCr.
    Nv12,
    /// 10-bit 4:2:0 semi-planar Y + interleaved CbCr (16-bit LE words, upper 10 bits active).
    P010,
}

impl AvePixelFormat {
    pub const fn bytes_per_sample(self) -> u32 {
        match self {
            Self::Nv12 => 1,
            Self::P010 => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AveRateControl {
    Cbr { kbps: u32 },
    Vbr { target_kbps: u32, max_kbps: u32 },
    ConstantQp { qp: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AveColorInfo {
    pub full_range: bool,
    pub bt709: bool,
}

impl Default for AveColorInfo {
    fn default() -> Self {
        Self { full_range: false, bt709: true }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AveSessionConfig {
    pub codec: AveCodec,
    pub format: AvePixelFormat,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub keyframe_interval: u32,
    pub rate_control: AveRateControl,
    pub low_latency: bool,
    pub color: AveColorInfo,
    /// Per-frame hardware ME/RDO tier (`Process_AVC +0x1680`, `§9.15.3`).
    pub throughput_mode: AveThroughputMode,
    /// H.264 PPS entropy coding mode (`Start_AVC +0x2fd8`: `true` = CABAC, `false` = CAVLC).
    pub cabac: bool,
    /// Lookahead frame depth (`Start_AVC +0x02fc`: `0` = immediate emit, `1` = 1-frame lookahead).
    pub max_lookahead: u32,
}

impl AveSessionConfig {
    /// Preset tailored for DeskLink low-latency desktop streaming (H.264 NV12 CBR, zero B-frames,
    /// zero lookahead per live-verified `§9.15.3`).
    pub const fn desklink_h264(width: u32, height: u32, fps: u32, kbps: u32) -> Self {
        Self {
            codec: AveCodec::H264,
            format: AvePixelFormat::Nv12,
            width,
            height,
            fps_num: fps,
            fps_den: 1,
            keyframe_interval: fps.saturating_mul(2),
            rate_control: AveRateControl::Cbr { kbps },
            low_latency: true,
            color: AveColorInfo { full_range: false, bt709: true },
            throughput_mode: AveThroughputMode::Normal,
            cabac: true,
            max_lookahead: 0,
        }
    }

    /// Preset tailored for DeskLink low-latency desktop streaming (H.265 / HEVC 8-bit 4:2:0 Main
    /// Profile, NV12 CBR, zero B-frames, zero lookahead — 2× H.264 4K pixel rate on `t8132`, `§9.16`).
    pub const fn desklink_hevc(width: u32, height: u32, fps: u32, kbps: u32) -> Self {
        Self {
            codec: AveCodec::Hevc,
            format: AvePixelFormat::Nv12,
            width,
            height,
            fps_num: fps,
            fps_den: 1,
            keyframe_interval: fps.saturating_mul(2),
            rate_control: AveRateControl::Cbr { kbps },
            low_latency: true,
            color: AveColorInfo { full_range: false, bt709: true },
            throughput_mode: AveThroughputMode::Ultra1,
            cabac: true,
            max_lookahead: 0,
        }
    }

    /// Overrides the hardware ME/RDO tier, CABAC/CAVLC entropy mode, and lookahead depth (`§9.15.3`).
    pub const fn with_tuning(
        mut self,
        throughput_mode: AveThroughputMode,
        cabac: bool,
        max_lookahead: u32,
    ) -> Self {
        self.throughput_mode = throughput_mode;
        self.cabac = cabac;
        self.max_lookahead = max_lookahead;
        self
    }

    pub fn for_frame(&self, frame_num: u32, bitrate_kbps: u32) -> Self {
        let mut frame = *self;
        // Start HEVC reference state with the Normal-tier IDR used by the hardware bring-up.
        // Subsequent Process commands can use the session's full throughput tier.
        if self.codec == AveCodec::Hevc && frame_num == 0
            && self.throughput_mode as u32 > AveThroughputMode::Normal as u32
        {
            frame.throughput_mode = AveThroughputMode::Normal;
        }
        if bitrate_kbps != 0 { frame.rate_control = AveRateControl::Cbr { kbps: bitrate_kbps }; }
        frame
    }

    pub fn validate(&self) -> Result<(), AveError> {
        let (max_w, max_h) = match self.codec {
            AveCodec::H264 => (AVE_MAX_WIDTH, AVE_MAX_HEIGHT),
            AveCodec::Hevc => (AVE_HEVC_MAX_WIDTH, AVE_HEVC_MAX_HEIGHT),
        };
        if self.width < AVE_MIN_DIM
            || self.height < AVE_MIN_DIM
            || self.width > max_w
            || self.height > max_h
            || (self.width & 1) != 0
            || (self.height & 1) != 0
        {
            return Err(AveError::InvalidConfig);
        }
        if self.fps_num == 0 || self.fps_den == 0 {
            return Err(AveError::InvalidConfig);
        }
        match self.rate_control {
            AveRateControl::Cbr { kbps } if kbps == 0 => return Err(AveError::InvalidConfig),
            AveRateControl::Vbr { target_kbps, max_kbps } if target_kbps == 0 || max_kbps < target_kbps => {
                return Err(AveError::InvalidConfig);
            }
            AveRateControl::ConstantQp { qp } if qp > 51 => return Err(AveError::InvalidConfig),
            _ => {}
        }
        Ok(())
    }
}

/// DART-mapped YUV input surface for `AVE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AveSurface {
    pub format: AvePixelFormat,
    pub width: u32,
    pub height: u32,
    pub y_iova: u64,
    pub y_stride: u32,
    pub uv_iova: u64,
    pub uv_stride: u32,
}

impl AveSurface {
    pub fn validate(&self) -> Result<(), AveError> {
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
            return Err(AveError::InvalidSurface);
        }
        Ok(())
    }
}

/// One hardware encode submission job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AveEncodeJob {
    pub input: AveSurface,
    pub bitstream_iova: u64,
    pub bitstream_capacity: u32,
    pub pts_100ns: i64,
    pub force_idr: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AveDriverState {
    Unpowered,
    Powered,
    DartReady,
    RtkitBooted(RtkitBootInfo),
}

/// Chip-generic `AVE` hardware bring-up and session controller.
pub struct AveDriver {
    desc: AdtAve,
    state: AveDriverState,
    iova: Option<IovaAllocator>,
    active_config: Option<AveSessionConfig>,
}

impl AveDriver {
    pub fn new(desc: AdtAve) -> Result<Self, AveError> {
        if desc.asc_mailbox.is_none() || desc.dart.is_none() {
            return Err(AveError::MissingHardware);
        }
        Ok(Self { desc, state: AveDriverState::Unpowered, iova: None, active_config: None })
    }

    pub const fn desc(&self) -> &AdtAve {
        &self.desc
    }

    pub const fn state(&self) -> AveDriverState {
        self.state
    }

    pub fn iova_alloc(&self) -> Option<&IovaAllocator> {
        self.iova.as_ref()
    }

    pub fn power_up(&mut self, pmgr: &impl PmgrBus, clock: &impl Clock) -> Result<(), AveError> {
        power_up_ave(&self.desc, pmgr, clock)?;
        self.state = AveDriverState::Powered;
        Ok(())
    }

    pub fn init_dart(&mut self, dart: &mut impl DartStreamMapper) -> Result<IovaAllocator, AveError> {
        if self.state != AveDriverState::Powered {
            return Err(AveError::BadState);
        }
        let alloc = init_ave_dart(&self.desc, dart)?;
        self.iova = Some(alloc);
        self.state = AveDriverState::DartReady;
        Ok(alloc)
    }

    pub fn boot_rtkit(&mut self, rtkit: &mut impl AveRtkitTransport) -> Result<RtkitBootInfo, AveError> {
        if self.state != AveDriverState::DartReady {
            return Err(AveError::BadState);
        }
        let info = rtkit.boot()?;
        self.state = AveDriverState::RtkitBooted(info);
        Ok(info)
    }

    pub fn configure_session(&mut self, cfg: AveSessionConfig) -> Result<(), AveError> {
        if !matches!(self.state, AveDriverState::RtkitBooted(_)) {
            return Err(AveError::BadState);
        }
        cfg.validate()?;
        self.active_config = Some(cfg);
        Ok(())
    }

    /// Validates an encode job against the active session. Returns [`AveError::ProtocolUnbound`]
    /// until live Stage 1/2 macOS EL2 captures populate the exact `AVE` application-endpoint
    /// command buffer schema.
    pub fn submit_encode(&mut self, job: &AveEncodeJob) -> Result<(), AveError> {
        let cfg = self.active_config.ok_or(AveError::BadState)?;
        job.input.validate()?;
        if job.input.format != cfg.format
            || job.input.width != cfg.width
            || job.input.height != cfg.height
            || job.bitstream_iova == 0
            || job.bitstream_capacity < 4096
        {
            return Err(AveError::InvalidSurface);
        }
        Err(AveError::ProtocolUnbound)
    }

    pub fn power_down(&mut self, pmgr: &impl PmgrBus, clock: &impl Clock) -> Result<(), AveError> {
        self.active_config = None;
        power_down_ave(&self.desc, pmgr, clock)?;
        self.state = AveDriverState::Unpowered;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regs::{AscMailbox, ASC_CPU_CONTROL, MBOX_A2I_SEND0, MBOX_A2I_SEND1, MBOX_I2A_CONTROL, MBOX_I2A_RECV0, MBOX_I2A_RECV1, MBOX_CTRL_EMPTY};
    use crate::rtkit::{AscRtkitSession, RTKIT_EP_MGMT, RTKIT_EP_SYSLOG};
    use alloc::collections::VecDeque;
    use alloc::rc::Rc;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::cell::{Cell, RefCell};
    use makepad_os_apple_core::apple_adt::{AdtFwSegment, AdtMediaDart};
    use makepad_os_apple_core::apple_pmgr::{PMGR_PS_ACTUAL_MASK, PMGR_PS_MANUAL_MASK};
    use makepad_os_core::drv::{DmaAlloc, DmaMem, Mmio};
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
        mapped: Vec<(u8, u64, u64, usize, bool, bool)>,
        fail_map: Option<HalError>,
        fail_unmap: bool,
        unmapped: Vec<(u8, u64, usize)>,
        enabled: Vec<u8>,
        bypassed: Vec<u8>,
        remaps: Vec<(u8, u8)>,
    }
    impl DartStreamMapper for MockDart {
        fn map_range(&mut self, sid: u8, iova: u64, pa: u64, len: usize, read: bool, write: bool) -> Result<(), HalError> {
            self.mapped.push((sid, iova, pa, len, read, write));
            if let Some(e) = self.fail_map { return Err(e); }
            Ok(())
        }
        fn unmap_range(&mut self, sid: u8, iova: u64, len: usize) -> Result<(), HalError> {
            if self.fail_unmap { return Err(HalError::Io); }
            self.unmapped.push((sid, iova, len));
            Ok(())
        }
        fn enable_stream(&mut self, sid: u8) -> Result<(), HalError> {
            self.enabled.push(sid);
            Ok(())
        }
        fn set_bypass(&mut self, sid: u8) -> Result<(), HalError> {
            self.bypassed.push(sid);
            Ok(())
        }
        fn remap_stream(&mut self, src_sid: u8, dst_sid: u8) -> Result<(), HalError> {
            self.remaps.push((src_sid, dst_sid));
            Ok(())
        }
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

    struct MockDma(u64, Rc<Cell<usize>>);
    impl DmaAlloc for MockDma {
        type Buf = MockBuf;
        fn alloc(&mut self, bytes: usize, _coherent: bool) -> Result<Self::Buf, HalError> {
            let aligned = bytes.next_multiple_of(16384);
            let bus = self.0;
            self.0 += aligned as u64;
            Ok(MockBuf { bus, data: RefCell::new(vec![0; aligned]) })
        }
        fn free(&mut self, _buf: Self::Buf) { self.1.set(self.1.get() + 1); }
    }

    /// Simulates an `AVE` ASC RTKit v12 coprocessor responding to `HELLO_REPLY`, `EPMAP`, `STARTEP`,
    /// `SYSLOG` buffer request, and `IOP_PWR_STATE(0x20)`.
    struct SimAveMailbox {
        cpu_ctrl: Cell<u32>,
        pending_w0: Cell<u64>,
        i2a: Rc<RefCell<VecDeque<(u64, u64)>>>,
        ack_sleep: bool,
        a2i_seen: RefCell<Vec<(u8, u64)>>,
        cur_recv: Cell<(u64, u64)>,
    }

    impl SimAveMailbox {
        fn new() -> Self {
            let mut q = VecDeque::new();
            // Coprocessor greets with HELLO(min=12, max=12).
            q.push_back(((1u64 << 52) | (12 << 16) | 12, u64::from(RTKIT_EP_MGMT)));
            Self {
                cpu_ctrl: Cell::new(0),
                pending_w0: Cell::new(0),
                i2a: Rc::new(RefCell::new(q)),
                ack_sleep: true,
                a2i_seen: RefCell::new(Vec::new()),
                cur_recv: Cell::new((0, 0)),
            }
        }
    }

    impl Mmio for SimAveMailbox {
        fn r8(&self, off: u32) -> u8 { self.r32(off) as u8 }
        fn r16(&self, off: u32) -> u16 { self.r32(off) as u16 }
        fn r32(&self, off: u32) -> u32 {
            match off {
                ASC_CPU_CONTROL => self.cpu_ctrl.get(),
                MBOX_I2A_CONTROL => if self.i2a.borrow().is_empty() { MBOX_CTRL_EMPTY } else { 0 },
                _ => 0,
            }
        }
        fn r64(&self, off: u32) -> u64 {
            match off {
                MBOX_I2A_RECV0 => {
                    let front = self.i2a.borrow_mut().pop_front().unwrap_or((0, 0));
                    self.cur_recv.set(front);
                    front.0
                }
                MBOX_I2A_RECV1 => self.cur_recv.get().1,
                _ => 0,
            }
        }
        fn w8(&self, _off: u32, _v: u8) {}
        fn w16(&self, _off: u32, _v: u16) {}
        fn w32(&self, off: u32, v: u32) {
            if off == ASC_CPU_CONTROL {
                self.cpu_ctrl.set(v);
            }
        }
        fn w64(&self, off: u32, v: u64) {
            if off == MBOX_A2I_SEND0 {
                self.pending_w0.set(v);
            } else if off == MBOX_A2I_SEND1 {
                let ep = (v & 0xff) as u8;
                let data = self.pending_w0.get();
                self.a2i_seen.borrow_mut().push((ep, data));
                if ep == RTKIT_EP_MGMT {
                    let ty = (data >> 52) & 0xff;
                    if ty == 2 {
                        // Send EPMAP base=0 (sys ep 2 SYSLOG) then base=1 (app ep 0x20, last=1).
                        self.i2a.borrow_mut().push_back(((8u64 << 52) | (1u64 << 2), 0));
                        self.i2a.borrow_mut().push_back(((8u64 << 52) | (1u64 << 51) | (1u64 << 32) | 1, 0));
                    } else if ty == 5 && ((data >> 32) & 0xff) == u64::from(RTKIT_EP_SYSLOG) {
                        // Request 2 pages for SYSLOG buffer.
                        self.i2a.borrow_mut().push_back(((1u64 << 52) | (2u64 << 44), u64::from(RTKIT_EP_SYSLOG)));
                    } else if ty == 6 && (data & 0xffff) == 0x20 {
                        // Ack IOP power ON.
                        self.i2a.borrow_mut().push_back(((7u64 << 52) | 0x20, 0));
                    } else if ty == 6 && (data & 0xffff) == 1 && self.ack_sleep {
                        self.i2a.borrow_mut().push_back(((7u64 << 52) | 1, 0));
                    }
                }
            }
        }
    }

    fn t8132_ave_desc() -> AdtAve {
        let mut dart = AdtMediaDart {
            dart_id: 0x19,
            vm_base: 0x100_0000_0000,
            vm_size: 0x300_0000_0000,
            bypass_mask: 1 << 15,
            fpag_reg: Some(DtbMemRegion { base: 0x3_8079_c000, size: 0x4000 }),
            fpag_slice_count: 2,
            sid_count: 2,
            remap_count: 1,
            ..AdtMediaDart::default()
        };
        dart.sids[0] = 0;
        dart.sids[1] = 15;
        dart.remaps[0] = (1, 0);
        dart.fpag_slices[0] = 10;
        dart.fpag_slices[1] = 11;

        let mut ave = AdtAve {
            asc_mailbox: Some(DtbMemRegion { base: 0x4_2105_0000, size: 0x4000 }),
            pmgr_chain_len: 2,
            preloaded_fw: true,
            fw_segment_count: 2,
            dart: Some(dart),
            ..AdtAve::default()
        };
        ave.pmgr_chain[0] = 0x3_8070_0308;
        ave.pmgr_chain[1] = 0x3_8070_8000;
        ave.fw_segments[0] = AdtFwSegment { phys: 0x100_00b7_8000, iova: 0, remap: 0x100_0000_0000, size: 0x14_8000, flags: 1 };
        ave.fw_segments[1] = AdtFwSegment { phys: 0x100_0102_4000, iova: 0x14_8000, remap: 0x100_0014_8000, size: 0x12_c000, flags: 0 };
        ave
    }

    #[test]
    fn ave_bringup_powers_pmgr_maps_firmware_and_completes_rtkit_v12_handshake() {
        let pmgr = MockPmgr(RefCell::new(Vec::new()));
        let clk = MockClock(Cell::new(0));
        let mut dart = MockDart::default();
        let mut drv = AveDriver::new(t8132_ave_desc()).unwrap();

        drv.power_up(&pmgr, &clk).unwrap();
        let alloc = drv.init_dart(&mut dart).unwrap();
        assert_eq!(dart.bypassed, vec![15]);
        assert_eq!(dart.remaps, vec![(1, 0)]);
        assert_eq!(dart.enabled, vec![0]);
        assert_eq!(dart.mapped.len(), 2);
        assert_eq!((dart.mapped[0].1, dart.mapped[0].5), (0x100_0000_0000, false), "__TEXT mapped RO");
        assert_eq!((dart.mapped[1].1, dart.mapped[1].5), (0x100_0014_8000, true), "__DATA mapped RW");

        let mut rtkit_dart = MockDart::default();
        let freed = Rc::new(Cell::new(0));
        let mailbox = SimAveMailbox::new();
        let queue = mailbox.i2a.clone();
        let mut sess = AscRtkitSession::new(
            AscMailbox::new(mailbox),
            MockClock(Cell::new(0)),
            MockDma(0x102_0000_0000, freed.clone()),
            &mut rtkit_dart,
            alloc,
            0,
        );
        let info = drv.boot_rtkit(&mut sess).unwrap();
        assert_eq!(info.version, 12);
        assert!(info.has_endpoint(RTKIT_EP_SYSLOG));
        assert!(info.has_endpoint(0x20));
        assert_eq!(sess.dart_mut().mapped.len(), 1, "SYSLOG 2-page buffer mapped in DART");
        assert_eq!(sess.dart_mut().mapped[0].1, 0x100_0027_4000, "IOVA starts cleanly after firmware spans");
        let request = ((1u64 << 52) | (2u64 << 44), u64::from(RTKIT_EP_SYSLOG));
        queue.borrow_mut().resize(257, request);
        assert_eq!(sess.recv(), Err(AveError::Timeout));
        assert_eq!(queue.borrow().len(), 1);
        assert_eq!(sess.dart_mut().mapped.len(), 1, "replayed requests reused the same buffer");
        sess.dart_mut().fail_unmap = true;
        assert_eq!(sess.shutdown(), Err(AveError::Hal(HalError::Io)));
        assert_eq!(freed.get(), 0, "the DART has not acknowledged unmap");
        sess.dart_mut().fail_unmap = false;
        sess.shutdown().unwrap();
        assert_eq!(freed.get(), 1);
        assert_eq!(*sess.iova_alloc_mut(), alloc);
        drop(sess);
        assert_eq!(rtkit_dart.unmapped, [(0, 0x100_0027_4000, 2 * 16384)]);

        let cfg = AveSessionConfig::desklink_h264(1920, 1080, 60, 12_000);
        drv.configure_session(cfg).unwrap();
        let job = AveEncodeJob {
            input: AveSurface {
                format: AvePixelFormat::Nv12,
                width: 1920,
                height: 1080,
                y_iova: 0x100_0100_0000,
                y_stride: 1920,
                uv_iova: 0x100_0120_0000,
                uv_stride: 1920,
            },
            bitstream_iova: 0x100_0140_0000,
            bitstream_capacity: 512 * 1024,
            pts_100ns: 166_667,
            force_idr: true,
        };
        assert_eq!(drv.submit_encode(&job), Err(AveError::ProtocolUnbound));
    }

    #[test]
    fn ave_rtkit_rolls_back_mappings_and_requires_sleep_ack() {
        for fail_map in [Some(HalError::AlreadyMapped), Some(HalError::OutOfMemory), Some(HalError::Io), None] {
            let mut mailbox = SimAveMailbox::new();
            mailbox.ack_sleep = fail_map.is_some();
            let queue = mailbox.i2a.clone();
            let mut dart = MockDart { fail_map, ..Default::default() };
            let freed = Rc::new(Cell::new(0));
            let alloc = IovaAllocator::new(0, 0x40000);
            let mut sess = AscRtkitSession::new(
                AscMailbox::new(mailbox), MockClock(Cell::new(0)),
                MockDma(0x102_0000_0000, freed.clone()), &mut dart, alloc, 0,
            );
            if let Some(e) = fail_map {
                assert_eq!(sess.boot(), Err(AveError::Hal(e)));
                assert_eq!(sess.dart_mut().unmapped.len(), usize::from(e == HalError::Io));
                assert_eq!(*sess.iova_alloc_mut(), alloc);
                assert_eq!(freed.get(), 1);
            } else {
                sess.boot().unwrap();
                queue.borrow_mut().push_back(((7u64 << 52) | 0x20, 0));
                assert_eq!(sess.shutdown(), Err(AveError::Timeout), "an unrelated reply is not a sleep ACK");
                drop(sess);
                assert!(dart.unmapped.is_empty());
                assert_eq!(freed.get(), 0);
            }
        }
    }

    impl DartStreamMapper for &mut MockDart {
        fn map_range(&mut self, sid: u8, iova: u64, pa: u64, len: usize, read: bool, write: bool) -> Result<(), HalError> {
            (**self).map_range(sid, iova, pa, len, read, write)
        }
        fn unmap_range(&mut self, sid: u8, iova: u64, len: usize) -> Result<(), HalError> {
            (**self).unmap_range(sid, iova, len)
        }
        fn enable_stream(&mut self, sid: u8) -> Result<(), HalError> { (**self).enable_stream(sid) }
        fn set_bypass(&mut self, sid: u8) -> Result<(), HalError> { (**self).set_bypass(sid) }
        fn remap_stream(&mut self, src_sid: u8, dst_sid: u8) -> Result<(), HalError> { (**self).remap_stream(src_sid, dst_sid) }
    }
}
