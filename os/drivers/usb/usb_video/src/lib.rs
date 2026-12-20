//! MakepadOS class-compliant USB Video driver: UVC 1.0, 1.1 and 1.5 webcams (YUY2, NV12 and
//! MJPEG; isochronous or bulk) over a [`UsbDeviceCap`], with no vendor code.
//!
//! - [`desc`]: the VideoControl topology and the VideoStreaming formats, frames and alternate
//!   settings.
//! - [`probe`]: Probe/Commit negotiation and the choice of isochronous alternate setting or bulk
//!   endpoint.
//! - [`payload`]: payload header parsing, frame reassembly into a triple-buffered ring, and
//!   integer BT.601 pixel conversion.
//!
//! [`UsbVideo::start`] negotiates a frame, switches the streaming interface to the chosen
//! alternate setting (or binds the bulk endpoint) and allocates the frame ring;
//! [`UsbVideo::pump`] feeds payloads to the assembler; [`UsbVideo::stop`] returns the interface
//! to its zero-bandwidth setting 0 and frees the ring.
//!
//! Pure safe Rust, zero external dependencies, no floating point.
//!
//! Cost per pump: at most `MAX_PAYLOADS_PER_PUMP` payloads, each one header parse and one copy
//! into the frame buffer; nothing allocates after `start`.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod desc;
pub mod payload;
pub mod probe;

use alloc::vec;
use alloc::vec::Vec;
use desc::{DescError, PixelFormat, VideoFunction};
use makepad_os_core::safe_hw::{IsochStatus, IsochStreamConfig, IsochStreamId, UsbDeviceCap, UsbError};
use payload::{FrameAssembler, FrameView};
use probe::{Negotiated, ProbeError, Transport, MAX_UVC_FRAME_BYTES};

/// Packets in the isochronous DMA ring (a power of two in `8..=64`).
pub const ISOCH_RING_PACKETS: u8 = 32;
/// Payloads taken per pump (isochronous packets or bulk transfers).
pub const MAX_PAYLOADS_PER_PUMP: usize = 64;
/// How long one bulk read waits for a payload.
pub const BULK_POLL_TIMEOUT_MS: u32 = 1;
/// The largest payload header (2 + PTS 4 + SCR 6).
pub const MAX_HEADER_BYTES: u32 = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoError {
    Desc(DescError),
    Probe(ProbeError),
    Usb(UsbError),
    Disconnected,
    NoMatchingFormat,
    AlreadyStreaming,
    NotStreaming,
}

impl From<UsbError> for VideoError {
    fn from(e: UsbError) -> Self {
        match e {
            UsbError::Disconnected => VideoError::Disconnected,
            e => VideoError::Usb(e),
        }
    }
}

impl From<ProbeError> for VideoError {
    fn from(e: ProbeError) -> Self {
        match e {
            ProbeError::Usb(u) => u.into(),
            e => VideoError::Probe(e),
        }
    }
}

/// What a client asks [`UsbVideo::start`] for. `interval` is in 100 ns units (333333 = 30 fps);
/// 0 takes the frame's default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamRequest {
    pub format: PixelFormat,
    pub width: u16,
    pub height: u16,
    pub interval: u32,
}

/// The stream [`UsbVideo::start`] set up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamInfo {
    pub format: PixelFormat,
    pub width: u16,
    pub height: u16,
    pub interval: u32,
    pub frame_bytes: u32,
    pub max_payload: u32,
    /// The isochronous alternate setting, or `None` for a bulk webcam.
    pub alt: Option<u8>,
}

struct Active {
    info: StreamInfo,
    transport: Transport,
    isoch: Option<IsochStreamId>,
    asm: FrameAssembler,
    buf: Vec<u8>,
}

/// A bound UVC webcam.
pub struct UsbVideo<C: UsbDeviceCap> {
    cap: C,
    func: VideoFunction,
    stream: Option<Active>,
}

impl<C: UsbDeviceCap> UsbVideo<C> {
    /// Parses the device's configuration; touches nothing on the device.
    pub fn probe(cap: C) -> Result<Self, VideoError> {
        let func = desc::parse_video_function(cap.config_desc()).map_err(VideoError::Desc)?;
        Ok(UsbVideo { cap, func, stream: None })
    }

    pub fn function(&self) -> &VideoFunction {
        &self.func
    }

    pub fn cap(&self) -> &C {
        &self.cap
    }

    pub fn cap_mut(&mut self) -> &mut C {
        &mut self.cap
    }

    pub fn stream_info(&self) -> Option<StreamInfo> {
        self.stream.as_ref().map(|s| s.info)
    }

    /// Negotiates and starts a stream.
    pub fn start(&mut self, req: StreamRequest) -> Result<StreamInfo, VideoError> {
        if !self.cap.is_connected() {
            return Err(VideoError::Disconnected);
        }
        if self.stream.is_some() {
            return Err(VideoError::AlreadyStreaming);
        }
        let frame = *self.func.find_frame(req.format, req.width, req.height).ok_or(VideoError::NoMatchingFormat)?;
        let Negotiated { committed, transport, frame_bytes } = probe::negotiate(&mut self.cap, &self.func, &frame, req.interval)?;
        let vs_if = self.func.vs_interface;
        let (isoch, buf_len, alt) = match transport {
            Transport::Isoch(a) => {
                self.cap.set_interface(vs_if, a.alt)?;
                let cfg = IsochStreamConfig {
                    max_packet: a.ep.max_packet_size(),
                    max_burst: a.ss.map_or(a.ep.hs_additional_tx(), |c| c.max_burst),
                    mult: a.ss.map_or(0, |c| c.attributes & 3),
                    bytes_per_interval: a.ss.map_or(0, |c| c.bytes_per_interval),
                    interval: a.ep.interval,
                    ring_packets: ISOCH_RING_PACKETS,
                    dir_in: true,
                };
                match self.cap.open_isoch_stream(a.ep.address, cfg) {
                    Ok(id) => (Some(id), a.bytes_per_interval, Some(a.alt)),
                    Err(e) => {
                        if e != UsbError::Disconnected {
                            let _ = self.cap.set_interface(vs_if, 0);
                        }
                        return Err(e.into());
                    }
                }
            }
            Transport::Bulk { ep, ss } => {
                self.cap.configure_endpoints(&[(ep, ss)])?;
                let payload = match committed.max_payload_transfer_size {
                    0 => frame_bytes.saturating_add(MAX_HEADER_BYTES),
                    n => n,
                };
                (None, payload.clamp(MAX_HEADER_BYTES, MAX_UVC_FRAME_BYTES + MAX_HEADER_BYTES), None)
            }
        };
        let info = StreamInfo {
            format: frame.format,
            width: frame.width,
            height: frame.height,
            interval: committed.frame_interval,
            frame_bytes,
            max_payload: committed.max_payload_transfer_size,
            alt,
        };
        self.stream = Some(Active { info, transport, isoch, asm: FrameAssembler::new(frame.format, frame_bytes as usize), buf: vec![0; buf_len as usize] });
        Ok(info)
    }

    /// Feeds the payloads that arrived to the assembler. Returns the frames published. A device
    /// that went away stops the stream and answers `Disconnected`.
    pub fn pump(&mut self) -> Result<u32, VideoError> {
        if !self.cap.is_connected() {
            self.on_disconnect();
            return Err(VideoError::Disconnected);
        }
        let s = self.stream.as_mut().ok_or(VideoError::NotStreaming)?;
        let mut published = 0;
        let mut result = Ok(());
        for _ in 0..MAX_PAYLOADS_PER_PUMP {
            let got = match (s.isoch, s.transport) {
                (Some(id), _) => self.cap.isoch_poll_in(id, &mut s.buf).map(|m| match m.status {
                    IsochStatus::Ok | IsochStatus::ShortPacket => Some(usize::from(m.len)),
                    _ => None,
                }),
                (None, Transport::Bulk { ep, .. }) => self.cap.bulk_in(ep.address, &mut s.buf, BULK_POLL_TIMEOUT_MS).map(Some),
                (None, Transport::Isoch(_)) => Err(UsbError::InvalidArg),
            };
            match got {
                Ok(Some(n)) => published += s.asm.push(s.buf.get(..n).unwrap_or(&s.buf)),
                Ok(None) => s.asm.mark_lost(),
                Err(UsbError::Timeout) => break,
                Err(e) => {
                    result = Err(e.into());
                    break;
                }
            }
        }
        if result == Err(VideoError::Disconnected) {
            self.on_disconnect();
        }
        result.map(|_| published)
    }

    /// The newest complete frame not yet returned.
    pub fn latest_frame(&mut self) -> Option<FrameView<'_>> {
        self.stream.as_mut()?.asm.ring().take_latest()
    }

    pub fn stats(&self) -> Option<payload::AssemblerStats> {
        self.stream.as_ref().map(|s| s.asm.stats)
    }

    /// Stops the stream: isochronous webcams close their stream and return to the
    /// zero-bandwidth alternate setting 0; bulk webcams get `CLEAR_FEATURE(ENDPOINT_HALT)` on
    /// their endpoint, which ends streaming (UVC 1.5 §4.3.1.1). The frame ring is freed. The
    /// first error is returned after the whole teardown ran.
    pub fn stop(&mut self) -> Result<(), VideoError> {
        let s = self.stream.take().ok_or(VideoError::NotStreaming)?;
        let r = match (s.isoch, s.transport) {
            (Some(id), _) => {
                let closed = self.cap.close_isoch_stream(id);
                let reset = self.cap.set_interface(self.func.vs_interface, 0);
                closed.and(reset)
            }
            (None, Transport::Bulk { ep, .. }) => self.cap.reset_endpoint(ep.address),
            (None, Transport::Isoch(_)) => Ok(()),
        };
        r.map_err(VideoError::from)
    }

    /// The device went away: drops the stream and its ring without touching the bus.
    pub fn on_disconnect(&mut self) {
        self.stream = None;
    }
}

#[cfg(test)]
mod tests {
    use super::desc::{GUID_NV12, GUID_YUY2};
    use super::payload::*;
    use super::probe::*;
    use super::*;
    use makepad_os_core::safe_hw::IsochPacketMeta;
    use makepad_os_core::usb::{DeviceDesc, EndpointDesc, SetupPacket, SsEpCompanionDesc, UsbSpeed};
    use std::collections::{HashMap, VecDeque};

    #[derive(Clone, Debug, PartialEq)]
    enum Ev {
        Ctl(SetupPacket, Vec<u8>),
        SetIf(u8, u8),
        Open(u8, IsochStreamConfig),
        Close(u16),
        Configure(Vec<u8>),
        Reset(u8),
    }

    struct Mock {
        cfg: Vec<u8>,
        connected: bool,
        log: Vec<Ev>,
        answers: HashMap<(u8, u8, u16, u16), Vec<u8>>,
        isoch: VecDeque<(Vec<u8>, IsochStatus)>,
        bulk: VecDeque<Vec<u8>>,
    }

    impl Mock {
        fn new(cfg: Vec<u8>) -> Self {
            Mock { cfg, connected: true, log: Vec::new(), answers: HashMap::new(), isoch: VecDeque::new(), bulk: VecDeque::new() }
        }
        /// The device's `GET_CUR(PROBE)` answer: the request with the sizes it filled in.
        fn probe_answer(&mut self, len: usize, frame_size: u32, payload: u32) {
            let p = UvcProbeCommit { hint: 1, format_index: 1, frame_index: 2, frame_interval: 333_333, max_video_frame_size: frame_size, max_payload_transfer_size: payload, clock_frequency: 48_000_000, ..Default::default() };
            let mut b = vec![0u8; len];
            p.encode(&mut b);
            self.answers.insert((0xA1, 0x81, 0x0100, 1), b);
        }
        fn ctl(&self) -> Vec<(u8, u8, u16, u16, usize)> {
            self.log.iter().filter_map(|e| match e {
                Ev::Ctl(s, _) => Some((s.request_type, s.request, s.value, s.index, usize::from(s.length))),
                _ => None,
            }).collect()
        }
    }

    impl UsbDeviceCap for Mock {
        fn device_desc(&self) -> DeviceDesc {
            DeviceDesc { usb_bcd: 0x0200, class: 0xEF, max_packet0: 64, vendor: 0x1209, product: 0x0002, configs: 1 }
        }
        fn speed(&self) -> UsbSpeed {
            UsbSpeed::High
        }
        fn config_desc(&self) -> &[u8] {
            &self.cfg
        }
        fn control_transfer(&mut self, s: SetupPacket, data: &mut [u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!(usize::from(s.length), data.len(), "wLength must match the data stage");
            if !self.connected {
                return Err(UsbError::Disconnected);
            }
            self.log.push(Ev::Ctl(s, if s.device_to_host() { Vec::new() } else { data.to_vec() }));
            if !s.device_to_host() {
                return Ok(data.len());
            }
            let a = self.answers.get(&(s.request_type, s.request, s.value, s.index)).ok_or(UsbError::Stall)?;
            let n = a.len().min(data.len());
            data[..n].copy_from_slice(&a[..n]);
            Ok(n)
        }
        fn bulk_in(&mut self, ep: u8, buf: &mut [u8], _: u32) -> Result<usize, UsbError> {
            assert_eq!(ep, 0x82);
            if !self.connected {
                return Err(UsbError::Disconnected);
            }
            let p = self.bulk.pop_front().ok_or(UsbError::Timeout)?;
            let n = p.len().min(buf.len());
            buf[..n].copy_from_slice(&p[..n]);
            Ok(n)
        }
        fn bulk_out(&mut self, _: u8, _: &[u8], _: u32) -> Result<usize, UsbError> {
            Err(UsbError::PermissionDenied)
        }
        fn interrupt_in(&mut self, _: u8, _: &mut [u8], _: u32) -> Result<usize, UsbError> {
            Err(UsbError::Timeout)
        }
        fn reset_endpoint(&mut self, ep: u8) -> Result<(), UsbError> {
            self.log.push(Ev::Reset(ep));
            Ok(())
        }
        fn set_interface(&mut self, i: u8, a: u8) -> Result<(), UsbError> {
            self.log.push(Ev::SetIf(i, a));
            Ok(())
        }
        fn configure_endpoints(&mut self, eps: &[(EndpointDesc, Option<SsEpCompanionDesc>)]) -> Result<(), UsbError> {
            self.log.push(Ev::Configure(eps.iter().map(|e| e.0.address).collect()));
            Ok(())
        }
        fn open_isoch_stream(&mut self, ep: u8, cfg: IsochStreamConfig) -> Result<IsochStreamId, UsbError> {
            self.log.push(Ev::Open(ep, cfg));
            Ok(IsochStreamId(7))
        }
        fn close_isoch_stream(&mut self, s: IsochStreamId) -> Result<(), UsbError> {
            self.log.push(Ev::Close(s.0));
            Ok(())
        }
        fn isoch_poll_in(&mut self, s: IsochStreamId, dst: &mut [u8]) -> Result<IsochPacketMeta, UsbError> {
            assert_eq!(s, IsochStreamId(7));
            if !self.connected {
                return Err(UsbError::Disconnected);
            }
            let (p, status) = self.isoch.pop_front().ok_or(UsbError::Timeout)?;
            let n = p.len().min(dst.len());
            dst[..n].copy_from_slice(&p[..n]);
            Ok(IsochPacketMeta { len: n as u16, mfindex: 0, status })
        }
        fn is_connected(&self) -> bool {
            self.connected
        }
    }

    fn config(body: &[Vec<u8>]) -> Vec<u8> {
        let total = 9 + body.iter().map(|b| b.len()).sum::<usize>();
        let mut v = vec![9, 2, total as u8, (total >> 8) as u8, 2, 1, 0, 0x80, 250];
        for b in body {
            v.extend_from_slice(b);
        }
        v
    }

    fn le(v: u32, n: usize) -> Vec<u8> {
        v.to_le_bytes()[..n].to_vec()
    }

    fn format_raw(index: u8, frames: u8, guid: &[u8; 16], bpp: u8) -> Vec<u8> {
        let mut d = vec![27, 0x24, 0x04, index, frames];
        d.extend_from_slice(guid);
        d.extend_from_slice(&[bpp, 1, 0, 0, 0, 0]);
        d
    }

    /// `VS_FRAME_*`: discrete intervals, or continuous `(min, max, step)` when `cont` is set.
    fn frame(subtype: u8, index: u8, w: u16, h: u16, max_buf: u32, intervals: &[u32], cont: bool) -> Vec<u8> {
        let mut d = vec![0, 0x24, subtype, index, 0];
        d.extend(le(u32::from(w), 2));
        d.extend(le(u32::from(h), 2));
        d.extend(le(1_000_000, 4));
        d.extend(le(100_000_000, 4));
        d.extend(le(max_buf, 4));
        d.extend(le(intervals[0], 4));
        d.push(if cont { 0 } else { intervals.len() as u8 });
        for i in intervals {
            d.extend(le(*i, 4));
        }
        d[0] = d.len() as u8;
        d
    }

    fn vc(bcd: u16) -> Vec<Vec<u8>> {
        vec![
            vec![8, 0x0B, 0, 2, 0x0E, 0x03, 0, 0],
            vec![9, 4, 0, 0, 1, 0x0E, 1, 0, 0],
            [vec![13, 0x24, 1], le(u32::from(bcd), 2), le(77, 2), le(48_000_000, 4), vec![1, 1]].concat(),
            vec![18, 0x24, 2, 1, 0x01, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 3, 0x0A, 0x00, 0x00],
            vec![11, 0x24, 5, 2, 1, 0, 0, 2, 0x5B, 0x00, 0],
            vec![9, 0x24, 3, 3, 0x01, 0x01, 0, 2, 0],
            vec![7, 5, 0x83, 3, 16, 0, 8],
        ]
    }

    /// UVC 1.1 high-speed isochronous webcam: YUY2 640x480 + 4x2, NV12 640x480, MJPEG 1280x720,
    /// an I420 format the driver skips, and alternate settings of 128, 512 and 3 x 1024 bytes.
    fn uvc11_config() -> Vec<u8> {
        let i420 = [b'I', b'4', b'2', b'0', 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71];
        let mut v = vc(0x0110);
        v.extend([
            vec![9, 4, 1, 0, 0, 0x0E, 2, 0, 0],
            vec![17, 0x24, 1, 4, 0, 0, 0x81, 0, 3, 0, 0, 0, 1, 0, 0, 0, 0],
            format_raw(1, 2, &GUID_YUY2, 16),
            frame(0x05, 1, 640, 480, 614_400, &[333_333, 666_666], false),
            frame(0x05, 2, 4, 2, 16, &[333_333, 10_000_000, 333_333], true),
            format_raw(2, 1, &GUID_NV12, 12),
            frame(0x05, 1, 640, 480, 460_800, &[333_333], false),
            vec![11, 0x24, 0x06, 3, 1, 0, 1, 0, 0, 0, 0],
            frame(0x07, 1, 1280, 720, 1_843_200, &[333_333], false),
            format_raw(4, 1, &i420, 12),
            frame(0x05, 1, 320, 240, 115_200, &[333_333], false),
            vec![9, 4, 1, 1, 1, 0x0E, 2, 0, 0],
            vec![7, 5, 0x81, 0x05, 128, 0, 1],
            vec![9, 4, 1, 2, 1, 0x0E, 2, 0, 0],
            vec![7, 5, 0x81, 0x05, 0x00, 0x02, 1],
            vec![9, 4, 1, 3, 1, 0x0E, 2, 0, 0],
            vec![7, 5, 0x81, 0x05, 0x00, 0x14, 1],
        ]);
        config(&v)
    }

    /// UVC 1.5 bulk webcam: MJPEG 1280x720 and YUY2 4x2 on a bulk IN endpoint of alt 0.
    fn uvc15_config() -> Vec<u8> {
        let mut v = vc(0x0150);
        v.extend([
            vec![9, 4, 1, 0, 1, 0x0E, 2, 0, 0],
            vec![15, 0x24, 1, 2, 0, 0, 0x82, 0, 3, 0, 0, 0, 1, 0, 0],
            vec![11, 0x24, 0x06, 1, 1, 0, 1, 0, 0, 0, 0],
            frame(0x07, 1, 1280, 720, 1_843_200, &[333_333], false),
            format_raw(2, 1, &GUID_YUY2, 16),
            frame(0x05, 1, 4, 2, 16, &[333_333], false),
            vec![7, 5, 0x82, 0x02, 0x00, 0x02, 0],
            vec![6, 0x30, 15, 0, 0, 0],
        ]);
        config(&v)
    }

    const YUY2: StreamRequest = StreamRequest { format: PixelFormat::Yuy2, width: 4, height: 2, interval: 0 };

    #[test]
    fn uvc_1_1_and_1_5_desc_probe_commit_isoch_and_bulk_alt_selection() {
        use makepad_os_core::driver::{parse_driver_manifest, DriverCap, HardwareMatch, LoadStage, USB_ANY_CLASS};
        let m = parse_driver_manifest(include_str!("../driver.toml"), "/drivers/usb_video").expect("driver.toml parses");
        assert_eq!((m.name.as_str(), m.load_stage, m.allow_unsafe, m.has_cap(DriverCap::Usb)), ("usb_video", LoadStage::Hotplug, false, true));
        for subclass in [1, 2] {
            assert!(m.matches.contains(&HardwareMatch::UsbClass { class: 0x0E, subclass, protocol: USB_ANY_CLASS }));
        }

        // UVC 1.1 descriptors.
        let f = desc::parse_video_function(&uvc11_config()).unwrap();
        assert_eq!((f.uvc_bcd, f.clock_hz, f.vc_interface, f.vs_interface, f.stream_ep), (0x0110, 48_000_000, 0, 1, 0x81));
        assert_eq!((f.camera.map(|c| (c.id, c.controls)), f.processing.map(|p| (p.id, p.source_id, p.controls))), (Some((1, 0x0A)), Some((2, 1, 0x5B))));
        let kinds: Vec<(PixelFormat, u8, u8, u16, u16)> = f.frames.iter().map(|x| (x.format, x.format_index, x.frame_index, x.width, x.height)).collect();
        assert_eq!(kinds, vec![
            (PixelFormat::Yuy2, 1, 1, 640, 480),
            (PixelFormat::Yuy2, 1, 2, 4, 2),
            (PixelFormat::Nv12, 2, 1, 640, 480),
            (PixelFormat::Mjpeg, 3, 1, 1280, 720),
        ], "I420 skipped");
        assert!(f.frames[0].intervals.supports(666_666) && !f.frames[0].intervals.supports(500_000));
        assert!(f.frames[1].intervals.supports(666_666) && !f.frames[1].intervals.supports(666_667), "continuous interval steps");
        let alts: Vec<(u8, u32)> = f.isoch_alts.iter().map(|a| (a.alt, a.bytes_per_interval)).collect();
        assert_eq!((alts, f.bulk), (vec![(1, 128), (2, 512), (3, 3072)], None));

        // Alt selection: smallest that carries the payload; none fits -> NoBandwidth; 0 -> largest.
        for (payload, alt) in [(128, Some(1)), (129, Some(2)), (600, Some(3)), (3072, Some(3)), (3073, None), (0, Some(3))] {
            assert_eq!(select_isoch_alt(&f.isoch_alts, payload).map(|a| a.alt), alt, "payload {payload}");
        }

        // Probe/commit (34 bytes on 1.1) and the isochronous start.
        let mut cam = UsbVideo::probe(Mock::new(uvc11_config())).unwrap();
        cam.cap_mut().probe_answer(34, 614_400, 600);
        let info = cam.start(StreamRequest { format: PixelFormat::Yuy2, width: 640, height: 480, interval: 666_666 }).unwrap();
        assert_eq!((info.alt, info.frame_bytes, info.max_payload), (Some(3), 614_400, 600));
        assert_eq!(cam.cap().ctl(), vec![(0x21, 0x01, 0x0100, 1, 34), (0xA1, 0x81, 0x0100, 1, 34), (0x21, 0x01, 0x0200, 1, 34)], "SET_CUR(PROBE), GET_CUR(PROBE), SET_CUR(COMMIT)");
        let Ev::Ctl(_, sent) = &cam.cap().log[0] else { panic!() };
        let sent = UvcProbeCommit::decode(sent).unwrap();
        assert_eq!((sent.hint, sent.format_index, sent.frame_index, sent.frame_interval), (1, 1, 1, 666_666));
        let Ev::Ctl(_, commit) = &cam.cap().log[2] else { panic!() };
        assert_eq!(UvcProbeCommit::decode(commit).unwrap().max_payload_transfer_size, 600, "commit carries the device's answer");
        assert_eq!(cam.cap().log[3], Ev::SetIf(1, 3));
        assert!(matches!(cam.cap().log[4], Ev::Open(0x81, c) if c.dir_in && c.max_packet == 1024 && c.max_burst == 2 && c.mult == 0 && c.ring_packets == ISOCH_RING_PACKETS));
        assert_eq!(cam.start(YUY2).unwrap_err(), VideoError::AlreadyStreaming);
        cam.cap_mut().log.clear();
        cam.stop().unwrap();
        assert_eq!(cam.cap().log, vec![Ev::Close(7), Ev::SetIf(1, 0)], "zero-bandwidth alt 0 on stop");
        for (payload, alt) in [(500, 2), (100, 1)] {
            cam.cap_mut().probe_answer(34, 0, payload);
            assert_eq!(cam.start(StreamRequest { format: PixelFormat::Nv12, width: 640, height: 480, interval: 0 }).unwrap().alt, Some(alt));
            assert_eq!(cam.stream_info().unwrap().frame_bytes, 460_800, "NV12 = 1.5 bytes per pixel");
            cam.stop().unwrap();
        }
        cam.cap_mut().probe_answer(34, 0, 4000);
        assert_eq!(cam.start(YUY2).unwrap_err(), VideoError::Probe(ProbeError::NoBandwidth(4000)));
        cam.cap_mut().answers.insert((0xA1, 0x81, 0x0100, 1), vec![0; 20]);
        assert_eq!(cam.start(YUY2).unwrap_err(), VideoError::Probe(ProbeError::Short(20)));
        assert_eq!(cam.start(StreamRequest { format: PixelFormat::Mjpeg, width: 640, height: 480, interval: 0 }).unwrap_err(), VideoError::NoMatchingFormat);

        // MJPEG: dwMaxVideoFrameSize sizes the ring, clamped to 4 MiB.
        cam.cap_mut().probe_answer(34, 0x1000_0000, 3000);
        assert_eq!(cam.start(StreamRequest { format: PixelFormat::Mjpeg, width: 1280, height: 720, interval: 0 }).unwrap().frame_bytes, MAX_UVC_FRAME_BYTES);
        cam.stop().unwrap();

        // UVC 1.5 bulk webcam: 48-byte probe, bulk IN bound on alt 0, no SET_INTERFACE.
        let f = desc::parse_video_function(&uvc15_config()).unwrap();
        assert_eq!((f.uvc_bcd, f.stream_ep, f.isoch_alts.len()), (0x0150, 0x82, 0));
        let (ep, ss) = f.bulk.unwrap();
        assert_eq!((ep.address, ep.max_packet_size(), ss.map(|c| c.max_burst)), (0x82, 512, Some(15)));
        let mut cam = UsbVideo::probe(Mock::new(uvc15_config())).unwrap();
        cam.cap_mut().probe_answer(48, 1_000_000, 0x8000);
        let info = cam.start(StreamRequest { format: PixelFormat::Mjpeg, width: 1280, height: 720, interval: 333_333 }).unwrap();
        assert_eq!((info.alt, info.frame_bytes, info.max_payload, info.interval), (None, 1_000_000, 0x8000, 333_333));
        assert_eq!(cam.cap().ctl(), vec![(0x21, 0x01, 0x0100, 1, 48), (0xA1, 0x81, 0x0100, 1, 48), (0x21, 0x01, 0x0200, 1, 48)]);
        assert_eq!(cam.cap().log[3], Ev::Configure(vec![0x82]));
        assert!(!cam.cap().log.iter().any(|e| matches!(e, Ev::SetIf(..))));
        cam.stop().unwrap();
        assert_eq!(cam.cap().log.last(), Some(&Ev::Reset(0x82)), "bulk stop clears the endpoint halt");
        assert_eq!(probe_len(0x0100), 26);

        // Hostile descriptors: every truncation and byte flip parses or errors, never panics.
        for cfg in [uvc11_config(), uvc15_config()] {
            for cut in 0..cfg.len() {
                let _ = desc::parse_video_function(&cfg[..cut]);
                let mut z = cfg.clone();
                z[cut] ^= 0xFF;
                let _ = desc::parse_video_function(&z);
            }
        }
    }

    fn pkt(info: u8, extra: &[u8], data: &[u8]) -> Vec<u8> {
        [&[(2 + extra.len()) as u8, info | HDR_EOH][..], extra, data].concat()
    }

    #[test]
    fn uvc_payload_reassembly_fid_eof_err_corrupt_and_yuy2_conversion() {
        // Header bounds.
        assert_eq!(parse_header(&[2]), Err(PayloadError::TooShort));
        assert_eq!(parse_header(&[0, 0x80, 1, 2]), Err(PayloadError::BadHeaderLength(0)));
        assert_eq!(parse_header(&[20, 0x80, 1, 2, 3]), Err(PayloadError::BadHeaderLength(20)));
        assert_eq!(parse_header(&[2, HDR_PTS | HDR_EOH]), Err(PayloadError::MissingTimestamp));
        let h = parse_header(&pkt(HDR_FID | HDR_PTS | HDR_SCR, &[1, 0, 0, 0, 2, 0, 0, 0, 3, 0], &[9])).unwrap();
        assert_eq!((h.len, h.fid, h.eof, h.err, h.pts, h.scr), (12, true, false, false, Some(1), Some((2, 3))));

        // YUY2 4x2 (16 bytes) across frames A..F.
        let mut asm = FrameAssembler::new(PixelFormat::Yuy2, 16);
        let a: Vec<u8> = (0..16).collect();
        assert_eq!(asm.push(&pkt(HDR_PTS | HDR_SCR, &[0x44, 0x33, 0x22, 0x11, 0, 0, 0, 0, 0, 0], &a[..8])), 0);
        assert_eq!(asm.push(&[]), 0, "empty isoch packet ignored");
        assert_eq!(asm.push(&pkt(HDR_EOF, &[], &a[8..])), 1, "A published on EOF");
        let f = asm.ring().take_latest().unwrap();
        assert_eq!((f.data, f.seq, f.pts), (&a[..], 1, Some(0x1122_3344)));
        assert!(asm.ring().take_latest().is_none(), "a frame is returned once");
        asm.push(&pkt(HDR_FID, &[], &[1; 8]));
        assert_eq!(asm.push(&pkt(HDR_FID | HDR_ERR | HDR_EOF, &[], &[1; 8])), 0, "B dropped on ERR");
        asm.push(&pkt(0, &[], &[2; 8]));
        asm.push(&pkt(0, &[], &[2; 8]));
        assert_eq!(asm.push(&pkt(HDR_FID, &[], &[3; 8])), 1, "C published by the FID toggle");
        assert_eq!(asm.push(&[0, 0x81, 3, 3]) + asm.push(&[20, 0x81, 3, 3, 3]), 0, "hostile header lengths");
        assert_eq!(asm.push(&pkt(HDR_FID | HDR_EOF, &[], &[3; 8])), 0, "D dropped: data lost to bad headers");
        asm.push(&pkt(0, &[], &[4; 8]));
        asm.push(&pkt(0, &[], &[4; 8]));
        assert_eq!(asm.push(&pkt(HDR_EOF, &[], &[4; 8])), 0, "E dropped: 24 bytes overflow a 16-byte frame");
        asm.push(&pkt(HDR_FID, &[], &[5; 6]));
        assert_eq!(asm.push(&pkt(HDR_FID | HDR_EOF, &[], &[5; 6])), 0, "F dropped: short frame");
        assert_eq!(asm.push(&pkt(HDR_EOF, &[], &[6; 16])), 1, "G published whole in one payload");
        let f = asm.ring().take_latest().unwrap();
        assert_eq!((f.data, f.seq), (&[6u8; 16][..], 3));
        assert_eq!(asm.stats, AssemblerStats { packets: 16, published: 3, dropped_corrupt: 3, dropped_overflow: 1, bad_headers: 2 });

        // MJPEG: a frame needs a JPEG SOI.
        let mut mj = FrameAssembler::new(PixelFormat::Mjpeg, 64);
        assert_eq!(mj.push(&pkt(HDR_EOF, &[], &[0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 0xFF, 0xD9])), 1);
        assert_eq!(mj.ring().take_latest().unwrap().data.len(), 8);
        assert_eq!(mj.push(&pkt(HDR_FID | HDR_EOF, &[], &[0x00, 0xD8, 1])), 0, "no SOI");
        assert_eq!(mj.push(&pkt(HDR_EOF, &[], &[0xFF; 65])), 0, "MJPEG past its buffer");
        assert_eq!((mj.stats.published, mj.stats.dropped_corrupt, mj.stats.dropped_overflow), (1, 1, 1));

        // Through the driver: isochronous (lost packet drops its frame) and bulk.
        let mut cam = UsbVideo::probe(Mock::new(uvc11_config())).unwrap();
        cam.cap_mut().probe_answer(34, 16, 128);
        assert_eq!(cam.start(YUY2).unwrap().alt, Some(1));
        let q = &mut cam.cap_mut().isoch;
        q.extend([(pkt(0, &[], &a[..8]), IsochStatus::Ok), (pkt(HDR_EOF, &[], &a[8..]), IsochStatus::Ok)]);
        q.extend([(pkt(HDR_FID, &[], &a[..8]), IsochStatus::Ok), (Vec::new(), IsochStatus::MissedService), (pkt(HDR_FID | HDR_EOF, &[], &a[8..]), IsochStatus::Ok)]);
        assert_eq!(cam.pump().unwrap(), 1);
        assert_eq!(cam.latest_frame().unwrap().data, &a[..]);
        assert_eq!(cam.stats().unwrap().dropped_corrupt, 1, "missed service drops the frame it hit");
        cam.cap_mut().connected = false;
        assert_eq!(cam.pump().unwrap_err(), VideoError::Disconnected);
        assert!(cam.stream_info().is_none() && cam.latest_frame().is_none(), "unplug frees the ring");

        let mut cam = UsbVideo::probe(Mock::new(uvc15_config())).unwrap();
        cam.cap_mut().probe_answer(48, 16, 0);
        cam.start(YUY2).unwrap();
        cam.cap_mut().bulk.extend([pkt(HDR_EOF, &[], &a), pkt(HDR_FID | HDR_EOF, &[], &[7; 16]), pkt(HDR_EOF, &[], &[8; 16])]);
        assert_eq!(cam.pump().unwrap(), 3);
        let f = cam.latest_frame().unwrap();
        assert_eq!((f.data, f.seq), (&[8u8; 16][..], 3), "the reader gets the newest frame");

        // Integer BT.601: black, white, red, red / green, green, blue, blue.
        let yuy2 = [16, 128, 235, 128, 81, 90, 81, 240, 145, 54, 145, 34, 41, 240, 41, 110];
        let mut rgba = [0u8; 32];
        yuy2_to_rgba(&yuy2, 4, 2, &mut rgba).unwrap();
        let px: Vec<[u8; 4]> = rgba.chunks(4).map(|c| [c[0], c[1], c[2], c[3]]).collect();
        assert_eq!(px, vec![[0, 0, 0, 255], [255, 255, 255, 255], [255, 0, 0, 255], [255, 0, 0, 255], [0, 255, 1, 255], [0, 255, 1, 255], [0, 0, 255, 255], [0, 0, 255, 255]]);
        let mut nv12 = [0u8; 12];
        yuy2_to_nv12(&yuy2, 4, 2, &mut nv12).unwrap();
        assert_eq!(nv12, [16, 235, 81, 81, 145, 145, 41, 41, 91, 81, 165, 175], "Y plane, then row-averaged UV");
        assert_eq!(yuy2_to_rgba(&yuy2, 3, 2, &mut rgba), Err(ConvError::BadDimensions));
        assert_eq!(yuy2_to_rgba(&yuy2[..15], 4, 2, &mut rgba), Err(ConvError::ShortSource));
        assert_eq!(yuy2_to_rgba(&yuy2, 4, 2, &mut rgba[..31]), Err(ConvError::ShortDest));
        assert_eq!(yuy2_to_nv12(&yuy2, 8, 1, &mut nv12), Err(ConvError::BadDimensions));
        assert_eq!(yuy2_to_rgba(&yuy2, usize::MAX - 1, 2, &mut rgba), Err(ConvError::BadDimensions));
    }
}
