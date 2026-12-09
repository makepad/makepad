//! MakepadOS class-compliant USB Audio driver: UAC 1.0 and UAC 2.0 playback and capture over a
//! [`UsbDeviceCap`], with no vendor code.
//!
//! - [`desc`]: AudioControl topology (terminals, Feature Units, clocks) and the PCM formats of
//!   every streaming alternate setting.
//! - [`clock`]: sample-rate negotiation, mute and volume, and the fixed-point packetizer that
//!   follows explicit feedback.
//! - [`pcm`]: integer sample conversion (`f32` behind `float-pcm`) and the lock-free audio ring.
//!
//! [`UsbAudio::open`] picks an alternate setting, sets the rate, switches the interface to it
//! (`SET_INTERFACE(as_if, alt)`), unmutes the stream's Feature Unit and opens the isochronous
//! streams; [`UsbAudio::pump`] moves packets between the rings and the device;
//! [`UsbAudio::close`] tears down and returns the interface to its zero-bandwidth setting 0.
//!
//! Pure safe Rust, zero external dependencies, integer-only outside `float-pcm`.
//!
//! Cost per pump: at most `ISOCH_RING_PACKETS` packets per stream, each `O(frames * channels)`;
//! no allocation after `open`.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod clock;
pub mod desc;
pub mod pcm;

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use clock::{AsyncRateTracker, RateRange, MAX_RATE_RANGES};
use desc::{AudioFunction, DescError, StreamAlt, UacVersion};
use makepad_os_core::safe_hw::{IsochStatus, IsochStreamConfig, IsochStreamId, UsbDeviceCap, UsbError};
use makepad_os_core::usb::{EndpointDesc, SsEpCompanionDesc};
use pcm::{AudioRing, SampleFormat};

/// Packets in each isochronous DMA ring (a power of two in `8..=64`).
pub const ISOCH_RING_PACKETS: u8 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Playback,
    Capture,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioError {
    Desc(DescError),
    Usb(UsbError),
    Disconnected,
    /// No alternate setting has the direction, channel count, sample size and rate asked for.
    NoMatchingFormat,
    AlreadyOpen,
    NotOpen,
    /// The stream has no Feature Unit with the control asked for.
    NoControl,
}

impl From<UsbError> for AudioError {
    fn from(e: UsbError) -> Self {
        match e {
            UsbError::Disconnected => AudioError::Disconnected,
            e => AudioError::Usb(e),
        }
    }
}

impl From<DescError> for AudioError {
    fn from(e: DescError) -> Self {
        AudioError::Desc(e)
    }
}

/// What a client asks [`UsbAudio::open`] for. `channels == 0` or `bits == 0` take the device's
/// widest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenRequest {
    pub dir: Direction,
    pub rate: u32,
    pub channels: u8,
    pub bits: u8,
}

/// The stream [`UsbAudio::open`] set up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamInfo {
    pub interface: u8,
    pub alt: u8,
    pub rate: u32,
    pub channels: u8,
    pub bits: u8,
    pub format: SampleFormat,
    pub max_esit: u32,
    pub feedback: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioStats {
    pub packets_out: u32,
    pub packets_in: u32,
    pub feedback_packets: u32,
    pub silence_frames: u32,
    /// Isochronous packets that completed with an error status (missed service, overrun, ...).
    pub isoch_errors: u32,
}

struct Stream {
    info: StreamInfo,
    alt: StreamAlt,
    data: IsochStreamId,
    feedback: Option<IsochStreamId>,
    tracker: Option<AsyncRateTracker>,
    ring: Arc<AudioRing>,
    packet: Vec<u8>,
    samples: Vec<i32>,
    /// A built packet the device ring had no room for: sent first on the next pump.
    pending: Option<usize>,
}

/// A bound UAC1 or UAC2 device.
pub struct UsbAudio<C: UsbDeviceCap> {
    cap: C,
    func: AudioFunction,
    playback: Option<Stream>,
    capture: Option<Stream>,
    pub stats: AudioStats,
}

fn stream_config(ep: &EndpointDesc, ss: Option<SsEpCompanionDesc>) -> IsochStreamConfig {
    IsochStreamConfig {
        max_packet: ep.max_packet_size(),
        max_burst: ss.map_or(ep.hs_additional_tx(), |c| c.max_burst),
        mult: ss.map_or(0, |c| c.attributes & 3),
        bytes_per_interval: ss.map_or(0, |c| c.bytes_per_interval),
        interval: ep.interval,
        ring_packets: ISOCH_RING_PACKETS,
        dir_in: ep.is_in(),
    }
}

/// The channels a Feature Unit control is set on: the master channel when it has the control,
/// else every logical channel that has it.
fn fu_channels(fu: &desc::FeatureUnit, mask: u32) -> Vec<u8> {
    if mask & 1 != 0 {
        return vec![0];
    }
    (1..=fu.channels).filter(|&c| c < 32 && mask & (1 << c) != 0).collect()
}

impl<C: UsbDeviceCap> UsbAudio<C> {
    /// Parses the device's configuration; touches nothing on the device.
    pub fn probe(cap: C) -> Result<Self, AudioError> {
        let func = desc::parse_audio_function(cap.config_desc())?;
        Ok(UsbAudio { cap, func, playback: None, capture: None, stats: AudioStats::default() })
    }

    pub fn function(&self) -> &AudioFunction {
        &self.func
    }

    pub fn cap(&self) -> &C {
        &self.cap
    }

    pub fn cap_mut(&mut self) -> &mut C {
        &mut self.cap
    }

    pub fn stream_info(&self, dir: Direction) -> Option<StreamInfo> {
        self.slot(dir).as_ref().map(|s| s.info)
    }

    fn slot(&self, dir: Direction) -> &Option<Stream> {
        match dir {
            Direction::Playback => &self.playback,
            Direction::Capture => &self.capture,
        }
    }

    fn slot_mut(&mut self, dir: Direction) -> &mut Option<Stream> {
        match dir {
            Direction::Playback => &mut self.playback,
            Direction::Capture => &mut self.capture,
        }
    }

    /// UAC2: the rate ranges of the clock domain of `alt`; `None` when the device does not answer
    /// `RANGE` (its rate is then only checked by `SET_CUR`).
    fn clock_ranges(&mut self, alt: &StreamAlt, out: &mut [RateRange]) -> Option<usize> {
        let clock = self.func.clock_of(alt)?;
        let (source, _) = self.func.resolve_clock(clock);
        clock::uac2_rate_ranges(&mut self.cap, self.func.ac_interface, source, out).ok()
    }

    fn choose(&mut self, req: &OpenRequest) -> Option<StreamAlt> {
        let mut best: Option<StreamAlt> = None;
        let candidates: Vec<StreamAlt> = self
            .func
            .alts
            .iter()
            .filter(|a| a.is_playback() == (req.dir == Direction::Playback))
            .filter(|a| req.channels == 0 || a.channels == req.channels)
            .filter(|a| req.bits == 0 || a.bit_resolution == req.bits)
            .filter(|a| a.rates.supports(req.rate) && a.frame_bytes() <= a.max_esit())
            .copied()
            .collect();
        let mut ranges = [RateRange::default(); MAX_RATE_RANGES];
        for a in candidates {
            if self.func.version == UacVersion::Uac2 {
                if let Some(n) = self.clock_ranges(&a, &mut ranges) {
                    if !clock::ranges_support(&ranges[..n], req.rate) {
                        continue;
                    }
                }
            }
            let better = match &best {
                None => true,
                Some(b) => (a.channels, a.bit_resolution, a.subslot_bytes) > (b.channels, b.bit_resolution, b.subslot_bytes),
            };
            if better {
                best = Some(a);
            }
        }
        best
    }

    /// Opens a playback or capture stream. Returns its description and the ring the client
    /// writes playback frames to or reads capture frames from (S32-scale `i32`, interleaved).
    pub fn open(&mut self, req: OpenRequest) -> Result<(StreamInfo, Arc<AudioRing>), AudioError> {
        if !self.cap.is_connected() {
            return Err(AudioError::Disconnected);
        }
        if self.slot(req.dir).is_some() {
            return Err(AudioError::AlreadyOpen);
        }
        let alt = self.choose(&req).ok_or(AudioError::NoMatchingFormat)?;
        let format = SampleFormat::from_subslot(alt.subslot_bytes).ok_or(AudioError::NoMatchingFormat)?;
        let ac_if = self.func.ac_interface;
        if self.func.version == UacVersion::Uac2 {
            if let Some(clock) = self.func.clock_of(&alt) {
                let (source, selector) = self.func.resolve_clock(clock);
                if let Some(sel) = selector {
                    clock::uac2_select_clock(&mut self.cap, ac_if, sel, 1)?;
                }
                clock::uac2_set_rate(&mut self.cap, ac_if, source, req.rate)?;
            }
        }
        self.cap.set_interface(alt.interface, alt.alt)?;
        match self.start_stream(&alt, format, req.rate) {
            Ok(stream) => {
                let out = (stream.info, stream.ring.clone());
                *self.slot_mut(req.dir) = Some(stream);
                Ok(out)
            }
            Err(e) => {
                if e != AudioError::Disconnected {
                    let _ = self.cap.set_interface(alt.interface, 0);
                }
                Err(e)
            }
        }
    }

    fn start_stream(&mut self, alt: &StreamAlt, format: SampleFormat, rate: u32) -> Result<Stream, AudioError> {
        if self.func.version == UacVersion::Uac1 && alt.freq_control {
            clock::uac1_set_rate(&mut self.cap, alt.data_ep.address, rate)?;
        }
        if let Some(fu) = self.func.feature_unit_for(alt) {
            // Unmuting is best effort: a device that stalls it still plays.
            for ch in fu_channels(&fu, fu.mute_mask) {
                if let Err(UsbError::Disconnected) = clock::set_mute(&mut self.cap, self.func.ac_interface, fu.id, ch, false) {
                    return Err(AudioError::Disconnected);
                }
            }
        }
        let max_esit = alt.max_esit();
        let data = self.cap.open_isoch_stream(alt.data_ep.address, stream_config(&alt.data_ep, alt.data_ss))?;
        let mut feedback = None;
        if let Some(fb) = alt.feedback_ep {
            match self.cap.open_isoch_stream(fb.address, stream_config(&fb, alt.feedback_ss)) {
                Ok(id) => feedback = Some(id),
                Err(e) => {
                    let _ = self.cap.close_isoch_stream(data);
                    return Err(e.into());
                }
            }
        }
        let tracker = if alt.is_playback() {
            match AsyncRateTracker::new(rate, self.cap.speed(), alt.data_ep.interval, alt.frame_bytes(), max_esit) {
                Some(t) => Some(t),
                None => {
                    let _ = self.cap.close_isoch_stream(data);
                    if let Some(f) = feedback {
                        let _ = self.cap.close_isoch_stream(f);
                    }
                    return Err(AudioError::NoMatchingFormat);
                }
            }
        } else {
            None
        };
        let max_frames = (max_esit / alt.frame_bytes()) as usize;
        let info = StreamInfo {
            interface: alt.interface,
            alt: alt.alt,
            rate,
            channels: alt.channels,
            bits: alt.bit_resolution,
            format,
            max_esit,
            feedback: feedback.is_some(),
        };
        Ok(Stream {
            info,
            alt: *alt,
            data,
            feedback,
            tracker,
            ring: Arc::new(AudioRing::new(alt.channels)),
            packet: vec![0; max_esit as usize],
            samples: vec![0; max_frames * usize::from(alt.channels)],
            pending: None,
        })
    }

    fn feature_unit(&self, dir: Direction) -> Result<desc::FeatureUnit, AudioError> {
        let s = self.slot(dir).as_ref().ok_or(AudioError::NotOpen)?;
        self.func.feature_unit_for(&s.alt).ok_or(AudioError::NoControl)
    }

    /// Mutes or unmutes an open stream (the master channel, or every channel that has a mute).
    pub fn set_mute(&mut self, dir: Direction, mute: bool) -> Result<(), AudioError> {
        let fu = self.feature_unit(dir)?;
        let chans = fu_channels(&fu, fu.mute_mask);
        if chans.is_empty() {
            return Err(AudioError::NoControl);
        }
        for ch in chans {
            clock::set_mute(&mut self.cap, self.func.ac_interface, fu.id, ch, mute)?;
        }
        Ok(())
    }

    /// Sets the volume of an open stream to `db_q8` (signed 1/256 dB), clamped and rounded to
    /// what the device supports. Returns the value set.
    pub fn set_volume_db_q8(&mut self, dir: Direction, db_q8: i32) -> Result<i16, AudioError> {
        let fu = self.feature_unit(dir)?;
        let chans = fu_channels(&fu, fu.volume_mask);
        let first = *chans.first().ok_or(AudioError::NoControl)?;
        let range = clock::volume_range(&mut self.cap, self.func.version, self.func.ac_interface, fu.id, first)?;
        let v = range.snap(db_q8);
        for ch in chans {
            clock::set_volume(&mut self.cap, self.func.ac_interface, fu.id, ch, v)?;
        }
        Ok(v)
    }

    /// Moves packets: feedback in, playback out (silence on underrun), capture in (oldest
    /// dropped on overrun). A device that went away tears every stream down and answers
    /// `Disconnected`.
    pub fn pump(&mut self) -> Result<(), AudioError> {
        if !self.cap.is_connected() {
            self.on_disconnect();
            return Err(AudioError::Disconnected);
        }
        let r = self.pump_playback().and_then(|_| self.pump_capture());
        if r == Err(AudioError::Disconnected) {
            self.on_disconnect();
        }
        r
    }

    fn pump_playback(&mut self) -> Result<(), AudioError> {
        let Some(s) = self.playback.as_mut() else { return Ok(()) };
        if let (Some(fb), Some(tracker)) = (s.feedback, s.tracker.as_mut()) {
            let mut buf = [0u8; 8];
            for _ in 0..ISOCH_RING_PACKETS {
                match self.cap.isoch_poll_in(fb, &mut buf) {
                    Ok(meta) if meta.status == IsochStatus::Ok || meta.status == IsochStatus::ShortPacket => {
                        let n = usize::from(meta.len).min(buf.len());
                        if tracker.apply_feedback(&buf[..n]) {
                            self.stats.feedback_packets = self.stats.feedback_packets.wrapping_add(1);
                        }
                    }
                    Ok(_) => self.stats.isoch_errors = self.stats.isoch_errors.wrapping_add(1),
                    Err(UsbError::Timeout) => break,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        let ch = usize::from(s.info.channels);
        let frame_bytes = ch * s.info.format.bytes();
        for _ in 0..ISOCH_RING_PACKETS {
            let len = match s.pending {
                Some(len) => len,
                None => {
                    let Some(tracker) = s.tracker.as_mut() else { return Ok(()) };
                    let frames = (tracker.next_packet_frames() as usize).min(s.samples.len() / ch);
                    let got = s.ring.pop_or_silence(&mut s.samples[..frames * ch]);
                    self.stats.silence_frames = self.stats.silence_frames.wrapping_add((frames - got) as u32);
                    pcm::encode_i32(s.info.format, &s.samples[..frames * ch], &mut s.packet[..frames * frame_bytes]);
                    frames * frame_bytes
                }
            };
            match self.cap.isoch_submit_out(s.data, &s.packet[..len], None) {
                Ok(()) => {
                    s.pending = None;
                    self.stats.packets_out = self.stats.packets_out.wrapping_add(1);
                }
                Err(UsbError::Overflow) => {
                    s.pending = Some(len);
                    break;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn pump_capture(&mut self) -> Result<(), AudioError> {
        let Some(s) = self.capture.as_mut() else { return Ok(()) };
        let ch = usize::from(s.info.channels);
        for _ in 0..ISOCH_RING_PACKETS * 2 {
            match self.cap.isoch_poll_in(s.data, &mut s.packet) {
                Ok(meta) if meta.status == IsochStatus::Ok || meta.status == IsochStatus::ShortPacket => {
                    let len = usize::from(meta.len).min(s.packet.len());
                    let frames = (len / (ch * s.info.format.bytes())).min(s.samples.len() / ch);
                    let n = pcm::decode_i32(s.info.format, &s.packet[..len], &mut s.samples[..frames * ch]);
                    s.ring.push_overwrite(&s.samples[..n]);
                    self.stats.packets_in = self.stats.packets_in.wrapping_add(1);
                }
                Ok(_) => self.stats.isoch_errors = self.stats.isoch_errors.wrapping_add(1),
                Err(UsbError::Timeout) => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Stops a stream: closes its isochronous streams, switches its interface back to the
    /// zero-bandwidth setting 0 and closes its ring. The first error is returned after the whole
    /// teardown ran.
    pub fn close(&mut self, dir: Direction) -> Result<(), AudioError> {
        let s = self.slot_mut(dir).take().ok_or(AudioError::NotOpen)?;
        s.ring.close();
        let mut first: Result<(), AudioError> = Ok(());
        let mut keep = |r: Result<(), UsbError>| {
            if let Err(e) = r {
                if first.is_ok() {
                    first = Err(e.into());
                }
            }
        };
        keep(self.cap.close_isoch_stream(s.data));
        if let Some(fb) = s.feedback {
            keep(self.cap.close_isoch_stream(fb));
        }
        keep(self.cap.set_interface(s.info.interface, 0));
        first
    }

    /// The device went away: drops every stream without touching the bus and closes their rings,
    /// so clients see [`AudioRing::is_closed`].
    pub fn on_disconnect(&mut self) {
        for s in [self.playback.take(), self.capture.take()].into_iter().flatten() {
            s.ring.close();
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::safe_hw::IsochPacketMeta;
    use makepad_os_core::usb::{DeviceDesc, SetupPacket, UsbSpeed};
    use std::collections::{HashMap, VecDeque};

    #[derive(Clone, Debug, PartialEq)]
    enum Ev {
        Ctl(SetupPacket, Vec<u8>),
        SetIf(u8, u8),
        Open(u8, IsochStreamConfig),
        Close(u16),
    }

    /// A UAC device: control IN answers by `(request_type, request, value, index)` (else STALL),
    /// isoch IN queues per stream, isoch OUT with `out_room` free ring slots.
    struct Mock {
        cfg: Vec<u8>,
        speed: UsbSpeed,
        connected: bool,
        log: Vec<Ev>,
        answers: HashMap<(u8, u8, u16, u16), Vec<u8>>,
        streams: Vec<u8>,
        inq: HashMap<u16, VecDeque<Vec<u8>>>,
        out: Vec<Vec<u8>>,
        out_room: usize,
    }

    impl Mock {
        fn new(cfg: Vec<u8>, speed: UsbSpeed) -> Self {
            Mock { cfg, speed, connected: true, log: Vec::new(), answers: HashMap::new(), streams: Vec::new(), inq: HashMap::new(), out: Vec::new(), out_room: 0 }
        }
        fn answer(&mut self, s: SetupPacket, data: &[u8]) {
            self.answers.insert((s.request_type, s.request, s.value, s.index), data.to_vec());
        }
        fn stream_of(&self, ep: u8) -> u16 {
            self.streams.iter().rposition(|&e| e == ep).unwrap() as u16
        }
        fn feed(&mut self, ep: u8, pkt: &[u8]) {
            let id = self.stream_of(ep);
            self.inq.entry(id).or_default().push_back(pkt.to_vec());
        }
        fn ctl_out(&self) -> Vec<(u8, u8, u16, u16, Vec<u8>)> {
            self.log.iter().filter_map(|e| match e {
                Ev::Ctl(s, d) if !s.device_to_host() => Some((s.request_type, s.request, s.value, s.index, d.clone())),
                _ => None,
            }).collect()
        }
    }

    impl UsbDeviceCap for Mock {
        fn device_desc(&self) -> DeviceDesc {
            DeviceDesc { usb_bcd: 0x0200, class: 0, max_packet0: 64, vendor: 0x1209, product: 0x0001, configs: 1 }
        }
        fn speed(&self) -> UsbSpeed {
            self.speed
        }
        fn config_desc(&self) -> &[u8] {
            &self.cfg
        }
        fn control_transfer(&mut self, s: SetupPacket, data: &mut [u8], _t: u32) -> Result<usize, UsbError> {
            assert_eq!(usize::from(s.length), data.len(), "wLength must match the data stage");
            if !self.connected {
                return Err(UsbError::Disconnected);
            }
            if s.device_to_host() {
                self.log.push(Ev::Ctl(s, Vec::new()));
                let a = self.answers.get(&(s.request_type, s.request, s.value, s.index)).ok_or(UsbError::Stall)?;
                let n = a.len().min(data.len());
                data[..n].copy_from_slice(&a[..n]);
                Ok(n)
            } else {
                self.log.push(Ev::Ctl(s, data.to_vec()));
                Ok(data.len())
            }
        }
        fn bulk_in(&mut self, _: u8, _: &mut [u8], _: u32) -> Result<usize, UsbError> {
            Err(UsbError::PermissionDenied)
        }
        fn bulk_out(&mut self, _: u8, _: &[u8], _: u32) -> Result<usize, UsbError> {
            Err(UsbError::PermissionDenied)
        }
        fn interrupt_in(&mut self, _: u8, _: &mut [u8], _: u32) -> Result<usize, UsbError> {
            Err(UsbError::PermissionDenied)
        }
        fn reset_endpoint(&mut self, _: u8) -> Result<(), UsbError> {
            Ok(())
        }
        fn set_interface(&mut self, i: u8, a: u8) -> Result<(), UsbError> {
            self.log.push(Ev::SetIf(i, a));
            Ok(())
        }
        fn open_isoch_stream(&mut self, ep: u8, cfg: IsochStreamConfig) -> Result<IsochStreamId, UsbError> {
            self.log.push(Ev::Open(ep, cfg));
            self.streams.push(ep);
            Ok(IsochStreamId(self.streams.len() as u16 - 1))
        }
        fn close_isoch_stream(&mut self, s: IsochStreamId) -> Result<(), UsbError> {
            self.log.push(Ev::Close(s.0));
            Ok(())
        }
        fn isoch_poll_in(&mut self, s: IsochStreamId, dst: &mut [u8]) -> Result<IsochPacketMeta, UsbError> {
            if !self.connected {
                return Err(UsbError::Disconnected);
            }
            let p = self.inq.get_mut(&s.0).and_then(|q| q.pop_front()).ok_or(UsbError::Timeout)?;
            let n = p.len().min(dst.len());
            dst[..n].copy_from_slice(&p[..n]);
            Ok(IsochPacketMeta { len: n as u16, mfindex: 0, status: IsochStatus::Ok })
        }
        fn isoch_submit_out(&mut self, _: IsochStreamId, src: &[u8], _: Option<u16>) -> Result<(), UsbError> {
            if !self.connected {
                return Err(UsbError::Disconnected);
            }
            if self.out_room == 0 {
                return Err(UsbError::Overflow);
            }
            self.out_room -= 1;
            self.out.push(src.to_vec());
            Ok(())
        }
        fn is_connected(&self) -> bool {
            self.connected
        }
    }

    fn config(body: &[&[u8]]) -> Vec<u8> {
        let total = 9 + body.iter().map(|b| b.len()).sum::<usize>();
        let mut v = vec![9, 2, total as u8, (total >> 8) as u8, 3, 1, 0, 0x80, 50];
        for b in body {
            v.extend_from_slice(b);
        }
        v
    }

    const fn iface(n: u8, alt: u8, sub: u8, proto: u8, eps: u8) -> [u8; 9] {
        [9, 4, n, alt, eps, 0x01, sub, proto, 0]
    }

    const fn ep9(addr: u8, attr: u8, mps: u16, interval: u8, sync: u8) -> [u8; 9] {
        [9, 5, addr, attr, mps as u8, (mps >> 8) as u8, interval, 0, sync]
    }

    const fn ep7(addr: u8, attr: u8, mps: u16, interval: u8) -> [u8; 7] {
        [7, 5, addr, attr, mps as u8, (mps >> 8) as u8, interval]
    }

    /// UAC1 full-speed: stereo playback (16-bit and 24-bit, 44.1/48 kHz, async with a
    /// `bSynchAddress` feedback endpoint) and mono 16-bit capture (8..48 kHz continuous).
    fn uac1_config() -> Vec<u8> {
        config(&[
            &iface(0, 0, 1, 0x00, 0),
            &[10, 0x24, 1, 0x00, 0x01, 64, 0, 2, 1, 2],
            &[12, 0x24, 2, 1, 0x01, 0x01, 0, 2, 0x03, 0, 0, 0],
            &[10, 0x24, 6, 2, 1, 1, 0x03, 0x00, 0x00, 0],
            &[9, 0x24, 3, 3, 0x01, 0x03, 0, 2, 0],
            &[12, 0x24, 2, 4, 0x01, 0x02, 0, 1, 0, 0, 0, 0],
            &[9, 0x24, 6, 5, 4, 1, 0x00, 0x01, 0],
            &[9, 0x24, 3, 6, 0x01, 0x01, 0, 5, 0],
            &iface(1, 0, 2, 0, 0),
            &iface(1, 1, 2, 0, 2),
            &[7, 0x24, 1, 1, 1, 0x01, 0x00],
            &[14, 0x24, 2, 1, 2, 2, 16, 2, 0x44, 0xAC, 0x00, 0x80, 0xBB, 0x00],
            &ep9(0x01, 0x05, 192, 1, 0x81),
            &[7, 0x25, 1, 0x01, 0, 0, 0],
            &ep9(0x81, 0x11, 3, 1, 0),
            &iface(1, 2, 2, 0, 2),
            &[7, 0x24, 1, 1, 1, 0x01, 0x00],
            &[14, 0x24, 2, 1, 2, 3, 24, 2, 0x44, 0xAC, 0x00, 0x80, 0xBB, 0x00],
            &ep9(0x01, 0x05, 288, 1, 0x81),
            &[7, 0x25, 1, 0x01, 0, 0, 0],
            &ep9(0x81, 0x11, 3, 1, 0),
            &iface(2, 0, 2, 0, 0),
            &iface(2, 1, 2, 0, 1),
            &[7, 0x24, 1, 6, 1, 0x01, 0x00],
            &[14, 0x24, 2, 1, 1, 2, 16, 0, 0x40, 0x1F, 0x00, 0x80, 0xBB, 0x00],
            &ep9(0x82, 0x05, 96, 1, 0),
            &[7, 0x25, 1, 0x00, 0, 0, 0],
        ])
    }

    /// UAC2 high-speed (IAD): Clock Source 0x10 behind Clock Selector 0x11, stereo 24-in-32
    /// playback with an async feedback endpoint, Feature Unit 2 with master mute and volume.
    fn uac2_config() -> Vec<u8> {
        config(&[
            &[8, 0x0B, 0, 2, 0x01, 0x00, 0x20, 0],
            &iface(0, 0, 1, 0x20, 0),
            &[9, 0x24, 1, 0x00, 0x02, 0x08, 80, 0, 0],
            &[8, 0x24, 0x0A, 0x10, 0x03, 0x07, 0, 0],
            &[8, 0x24, 0x0B, 0x11, 1, 0x10, 0x03, 0],
            &[17, 0x24, 2, 1, 0x01, 0x01, 0, 0x11, 2, 3, 0, 0, 0, 0, 0, 0, 0],
            &[18, 0x24, 6, 2, 1, 0x0F, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &[12, 0x24, 3, 3, 0x01, 0x03, 0, 2, 0x10, 0, 0, 0],
            &iface(1, 0, 2, 0x20, 0),
            &iface(1, 1, 2, 0x20, 2),
            &[16, 0x24, 1, 1, 0, 1, 1, 0, 0, 0, 2, 3, 0, 0, 0, 0],
            &[6, 0x24, 2, 1, 4, 24],
            &ep7(0x01, 0x05, 64, 1),
            &[8, 0x25, 1, 0, 0, 0, 0, 0],
            &ep7(0x81, 0x11, 4, 4),
        ])
    }

    fn range_answer(subs: &[(u32, u32, u32)]) -> Vec<u8> {
        let mut v = (subs.len() as u16).to_le_bytes().to_vec();
        for (a, b, c) in subs {
            v.extend_from_slice(&a.to_le_bytes());
            v.extend_from_slice(&b.to_le_bytes());
            v.extend_from_slice(&c.to_le_bytes());
        }
        v
    }

    fn uac2_mock() -> Mock {
        let mut m = Mock::new(uac2_config(), UsbSpeed::High);
        m.answer(SetupPacket::class_interface_in(0x02, 0x0100, 0x1000, 194), &range_answer(&[(44100, 44100, 0), (48000, 96000, 48000)]));
        let mut vol = 1u16.to_le_bytes().to_vec();
        for v in [-16384i16, 0, 128] {
            vol.extend_from_slice(&v.to_le_bytes());
        }
        m.answer(SetupPacket::class_interface_in(0x02, 0x0200, 0x0200, 50), &vol);
        m
    }

    #[test]
    fn uac1_and_uac2_topology_clock_rate_and_feature_unit_negotiation() {
        // The manifest is a valid hotplug USB driver for both AudioControl and AudioStreaming.
        use makepad_os_core::driver::{parse_driver_manifest, DriverCap, HardwareMatch, LoadStage, USB_ANY_CLASS};
        let m = parse_driver_manifest(include_str!("../driver.toml"), "/drivers/usb_audio").expect("driver.toml parses");
        assert_eq!((m.name.as_str(), m.load_stage, m.allow_unsafe, m.has_cap(DriverCap::Usb)), ("usb_audio", LoadStage::Hotplug, false, true));
        for subclass in [1, 2] {
            assert!(m.matches.contains(&HardwareMatch::UsbClass { class: 1, subclass, protocol: USB_ANY_CLASS }), "matches 01:{subclass:02x}:*");
        }

        // UAC1 topology.
        let f = desc::parse_audio_function(&uac1_config()).unwrap();
        assert_eq!((f.version, f.ac_interface, f.adc_bcd, f.alts.len()), (UacVersion::Uac1, 0, 0x0100, 3), "UAC1 function");
        let a1 = f.alts[0];
        assert_eq!((a1.interface, a1.alt, a1.channels, a1.subslot_bytes, a1.bit_resolution, a1.freq_control), (1, 1, 2, 2, 16, true));
        assert_eq!(a1.feedback_ep.map(|e| e.address), Some(0x81), "bSynchAddress names the feedback endpoint");
        assert!(a1.rates.supports(44100) && a1.rates.supports(48000) && !a1.rates.supports(96000));
        assert_eq!((f.alts[1].subslot_bytes, f.alts[1].bit_resolution), (3, 24));
        let cap_alt = f.alts[2];
        assert!(!cap_alt.is_playback() && cap_alt.feedback_ep.is_none() && cap_alt.rates.supports(16000) && !cap_alt.rates.supports(96000));
        let fu = f.feature_unit_for(&a1).unwrap();
        assert_eq!((fu.id, fu.mute_mask, fu.volume_mask, fu.channels), (2, 1, 1, 2), "playback Feature Unit downstream of IT 1");
        let fu = f.feature_unit_for(&cap_alt).unwrap();
        assert_eq!((fu.id, fu.mute_mask, fu.volume_mask), (5, 0b10, 0), "capture Feature Unit upstream of OT 6");

        // UAC1 playback at 48 kHz: SET_INTERFACE, endpoint SET_CUR rate, unmute, streams.
        let mut dev = UsbAudio::probe(Mock::new(uac1_config(), UsbSpeed::Full)).unwrap();
        let (info, _ring) = dev.open(OpenRequest { dir: Direction::Playback, rate: 48000, channels: 2, bits: 16 }).unwrap();
        assert_eq!((info.interface, info.alt, info.format, info.max_esit, info.feedback), (1, 1, SampleFormat::S16Le, 192, true));
        let log = &dev.cap().log;
        assert_eq!(log[0], Ev::SetIf(1, 1), "SET_INTERFACE(as_if, alt) on open");
        assert_eq!(dev.cap().ctl_out(), vec![(0x22, 0x01, 0x0100, 0x0001, vec![0x80, 0xBB, 0x00]), (0x21, 0x01, 0x0100, 0x0200, vec![0])]);
        assert!(matches!(log[3], Ev::Open(0x01, c) if c.max_packet == 192 && !c.dir_in && c.ring_packets == ISOCH_RING_PACKETS && c.mult == 0));
        assert!(matches!(log[4], Ev::Open(0x81, c) if c.dir_in && c.max_packet == 3));
        assert_eq!(dev.open(OpenRequest { dir: Direction::Playback, rate: 44100, channels: 2, bits: 0 }).unwrap_err(), AudioError::AlreadyOpen);

        // Volume: GET_MIN/MAX/RES, then SET_CUR snapped to the device's 1 dB steps.
        let (min, max, res) = ((-12800i16).to_le_bytes(), 0i16.to_le_bytes(), 256i16.to_le_bytes());
        for (req, v) in [(0x82, min), (0x83, max), (0x84, res)] {
            dev.cap_mut().answer(SetupPacket::class_interface_in(req, 0x0200, 0x0200, 2), &v);
        }
        for (ask, want) in [(-2600, -2560i16), (-25600, -12800), (1536, 0)] {
            assert_eq!(dev.set_volume_db_q8(Direction::Playback, ask).unwrap(), want, "volume {ask}/256 dB");
            assert_eq!(dev.cap().ctl_out().last().unwrap(), &(0x21, 0x01, 0x0200, 0x0200, want.to_le_bytes().to_vec()));
        }
        assert_eq!(clock::VolumeRange { min: -12800, max: 0, res: 256 }.db_q8_from_permille(500), -6400);

        // Close: streams closed, zero-bandwidth alt 0. Reopen at 44.1 kHz 24-bit picks alt 2.
        dev.cap_mut().log.clear();
        dev.close(Direction::Playback).unwrap();
        assert_eq!(dev.cap().log, vec![Ev::Close(0), Ev::Close(1), Ev::SetIf(1, 0)], "zero-bandwidth SET_INTERFACE(0) on close");
        dev.cap_mut().log.clear();
        let (info, _) = dev.open(OpenRequest { dir: Direction::Playback, rate: 44100, channels: 2, bits: 24 }).unwrap();
        assert_eq!((info.alt, info.format, info.max_esit), (2, SampleFormat::S24_3Le, 288));
        assert_eq!(dev.cap().ctl_out()[0], (0x22, 0x01, 0x0100, 0x0001, vec![0x44, 0xAC, 0x00]));

        // Capture: continuous range, per-channel mute on unit 5, no volume control.
        let (info, ring) = dev.open(OpenRequest { dir: Direction::Capture, rate: 16000, channels: 1, bits: 0 }).unwrap();
        assert_eq!((info.interface, info.alt, info.feedback), (2, 1, false));
        assert!(dev.cap().ctl_out().contains(&(0x21, 0x01, 0x0101, 0x0500, vec![0])), "unmute channel 1 of unit 5");
        assert_eq!(dev.set_volume_db_q8(Direction::Capture, 0).unwrap_err(), AudioError::NoControl);
        dev.cap_mut().feed(0x82, &[0x00, 0x40, 0x00, 0xC0]);
        dev.pump().unwrap();
        let mut got = [0i32; 4];
        assert_eq!(ring.pop(&mut got), 2);
        assert_eq!(got[..2], [0x4000 << 16, -0x4000 << 16], "capture packet decoded into the ring");
        assert_eq!(dev.open(OpenRequest { dir: Direction::Playback, rate: 96000, channels: 2, bits: 0 }).unwrap_err(), AudioError::AlreadyOpen);
        dev.close(Direction::Playback).unwrap();
        assert_eq!(dev.open(OpenRequest { dir: Direction::Playback, rate: 96000, channels: 2, bits: 0 }).unwrap_err(), AudioError::NoMatchingFormat);

        // UAC2 topology: IAD membership, clock selector -> source, feedback by usage type.
        let f = desc::parse_audio_function(&uac2_config()).unwrap();
        assert_eq!((f.version, f.adc_bcd, f.alts.len()), (UacVersion::Uac2, 0x0200, 1));
        let a = f.alts[0];
        assert_eq!((a.channels, a.subslot_bytes, a.bit_resolution, a.rates), (2, 4, 24, desc::RateSet::Clock));
        assert_eq!((f.clock_of(&a), f.resolve_clock(0x11)), (Some(0x11), (0x10, Some(0x11))));
        assert_eq!(a.feedback_ep.map(|e| (e.address, e.isoch_usage_type())), Some((0x81, 1)));
        assert_eq!(f.feature_unit_for(&a).map(|u| (u.id, u.mute_mask, u.volume_mask)), Some((2, 1, 1)));

        // UAC2 rate: RANGE gates the choice; selector then clock SET_CUR before SET_INTERFACE.
        let mut dev = UsbAudio::probe(uac2_mock()).unwrap();
        assert_eq!(dev.open(OpenRequest { dir: Direction::Playback, rate: 88200, channels: 2, bits: 0 }).unwrap_err(), AudioError::NoMatchingFormat);
        assert!(dev.cap().ctl_out().is_empty(), "nothing set for an unsupported rate");
        for (rate, bytes) in [(96000u32, [0x00, 0x77, 0x01, 0x00]), (44100, [0x44, 0xAC, 0x00, 0x00]), (48000, [0x80, 0xBB, 0x00, 0x00])] {
            dev.cap_mut().log.clear();
            let (info, _) = dev.open(OpenRequest { dir: Direction::Playback, rate, channels: 2, bits: 24 }).unwrap();
            assert_eq!((info.format, info.max_esit, info.feedback), (SampleFormat::S32Le, 64, true));
            let outs = dev.cap().ctl_out();
            assert_eq!(outs[..3], [(0x21, 0x01, 0x0100, 0x1100, vec![1]), (0x21, 0x01, 0x0100, 0x1000, bytes.to_vec()), (0x21, 0x01, 0x0100, 0x0200, vec![0])], "{rate} Hz");
            let set_if = dev.cap().log.iter().position(|e| *e == Ev::SetIf(1, 1)).unwrap();
            let rate_at = dev.cap().log.iter().position(|e| matches!(e, Ev::Ctl(s, _) if s.index == 0x1000 && !s.device_to_host())).unwrap();
            assert!(rate_at < set_if, "UAC2 clock set before the interface switches");
            dev.close(Direction::Playback).unwrap();
            assert_eq!(dev.cap().log.last(), Some(&Ev::SetIf(1, 0)));
        }
        dev.open(OpenRequest { dir: Direction::Playback, rate: 48000, channels: 2, bits: 0 }).unwrap();
        assert_eq!(dev.set_volume_db_q8(Direction::Playback, -1000).unwrap(), -1024, "UAC2 RANGE volume snapped to 0.5 dB steps");
        dev.set_mute(Direction::Playback, true).unwrap();
        assert_eq!(dev.cap().ctl_out().last().unwrap(), &(0x21, 0x01, 0x0100, 0x0200, vec![1]));

        // Hostile and foreign descriptors parse to errors, never panics.
        let mut uac3 = uac2_config();
        uac3[9 + 8 + 7] = 0x30;
        assert_eq!(desc::parse_audio_function(&uac3).unwrap_err(), DescError::UnsupportedProtocol(0x30));
        let cfg = uac1_config();
        for cut in 0..cfg.len() {
            let mut c = cfg[..cut].to_vec();
            if c.len() >= 4 {
                c[2] = 0xFF;
                c[3] = 0xFF;
            }
            let _ = desc::parse_audio_function(&c);
            let mut z = cfg.clone();
            z[cut] = if cut % 2 == 0 { 0 } else { 0xFF };
            let _ = desc::parse_audio_function(&z);
        }
    }

    #[test]
    fn uac_async_feedback_10_14_and_16_16_packetizer_and_hostile_clamp() {
        // 44.1 kHz at full speed: 9 x 44 + 1 x 45 = 441 frames every 10 ms, exactly, forever.
        let mut t = AsyncRateTracker::new(44100, UsbSpeed::Full, 1, 4, 192).unwrap();
        let ten: Vec<u32> = (0..10).map(|_| t.next_packet_frames()).collect();
        assert_eq!((ten.iter().filter(|&&n| n == 44).count(), ten.iter().filter(|&&n| n == 45).count(), ten.iter().sum::<u32>()), (9, 1, 441), "{ten:?}");
        assert_eq!((0..99_990).map(|_| t.next_packet_frames()).sum::<u32>(), 4_409_559, "no drift over 100 s");

        // FS 10.14 feedback (3 bytes, << 2 to 16.16).
        let v = (44.1f64 * 16384.0) as u32;
        assert!(t.apply_feedback(&v.to_le_bytes()[..3]));
        assert_eq!(t.current_q16(), u64::from(v) << 2);
        assert!(!t.apply_feedback(&[1, 2]), "2-byte feedback ignored");
        let (lo, hi) = t.bounds_q16();
        assert_eq!((lo, hi), (t.nominal_q16() * 99 / 100, t.nominal_q16() * 101 / 100));
        for (pkt, want) in [(&[0xFF, 0xFF, 0xFF][..], hi), (&[0, 0, 0][..], lo), (&[0xFF; 4][..], hi), (&[0; 4][..], lo)] {
            t.apply_feedback(pkt);
            assert_eq!(t.current_q16(), want, "hostile {pkt:?} clamped to +-1 %");
            for _ in 0..50 {
                assert!(t.next_packet_frames() * 4 <= 192, "packet within Max ESIT");
            }
        }
        assert_eq!((t.accepted, t.clamped, t.ignored), (1, 4, 1));

        // HS 16.16 feedback per microframe, scaled by the data endpoint's bInterval.
        let mut t = AsyncRateTracker::new(48000, UsbSpeed::High, 1, 8, 64).unwrap();
        assert_eq!(t.nominal_q16(), 6 << 16);
        assert!(t.apply_feedback(&0x0006_0A3Du32.to_le_bytes()));
        assert_eq!(t.current_q16(), 0x0006_0A3D);
        let sum: u32 = (0..100).map(|_| t.next_packet_frames()).sum();
        assert!((603..=604).contains(&sum), "6.04 frames per microframe over 100 packets: {sum}");
        let mut t4 = AsyncRateTracker::new(48000, UsbSpeed::High, 4, 8, 512).unwrap();
        t4.apply_feedback(&(6u32 << 16).to_le_bytes());
        assert_eq!((t4.nominal_q16(), t4.current_q16(), t4.next_packet_frames()), (48 << 16, 48 << 16, 48), "bInterval 4 = 8 microframes");

        // An endpoint too small for nominal + 1 %: hostile feedback is held to what fits.
        let mut tight = AsyncRateTracker::new(48000, UsbSpeed::High, 1, 8, 52).unwrap();
        tight.apply_feedback(&[0xFF; 4]);
        assert_eq!((tight.max_frames(), tight.current_q16()), (6, 6 << 16));
        assert!((0..1000).all(|_| tight.next_packet_frames() <= 6));
        assert!(AsyncRateTracker::new(48000, UsbSpeed::High, 1, 8, 4).is_none(), "endpoint smaller than one frame");

        // Through the driver: silence on underrun, feedback followed, hostile feedback within ESIT.
        let mut dev = UsbAudio::probe(uac2_mock()).unwrap();
        let (info, ring) = dev.open(OpenRequest { dir: Direction::Playback, rate: 48000, channels: 2, bits: 24 }).unwrap();
        dev.cap_mut().out_room = 4;
        dev.cap_mut().feed(0x81, &0x0006_0A3Du32.to_le_bytes());
        dev.pump().unwrap();
        assert_eq!((dev.stats.packets_out, dev.stats.feedback_packets), (4, 1));
        let lens: Vec<usize> = dev.cap().out.iter().map(|p| p.len()).collect();
        assert!(lens.iter().all(|&l| l == 48 || l == 56) && dev.cap().out.iter().all(|p| p.iter().all(|&b| b == 0)), "silence packets {lens:?}");
        assert!(dev.stats.silence_frames >= 24 && ring.underrun_frames() == dev.stats.silence_frames);

        // Hostile feedback, ring full of a ramp: every packet within 64 bytes, samples in order.
        dev.cap_mut().feed(0x81, &[0xFF; 4]);
        let ramp: Vec<i32> = (0..64).map(|i| (i << 8) * 0x1_0000).collect();
        assert_eq!(ring.push(&ramp), 32);
        dev.cap_mut().out.clear();
        dev.cap_mut().out_room = 3;
        dev.pump().unwrap();
        let out = dev.cap().out.clone();
        assert!(out.iter().all(|p| p.len() <= info.max_esit as usize && p.len() % 8 == 0));
        assert!(out[0].iter().all(|&b| b == 0), "the silence packet the full device ring held back goes first");
        let mut decoded = vec![0i32; out[1].len() / 4];
        pcm::decode_i32(SampleFormat::S32Le, &out[1], &mut decoded);
        assert_eq!(decoded[..], ramp[..decoded.len()], "next packet carries the first frames");

        // A full device ring keeps the built packet for the next pump.
        let before = dev.stats.packets_out;
        dev.pump().unwrap();
        assert_eq!(dev.stats.packets_out, before);
        dev.cap_mut().out_room = 1;
        let ring_len = ring.len_frames();
        dev.pump().unwrap();
        assert_eq!(dev.stats.packets_out, before + 1, "the held packet is sent");
        assert!(ring_len - ring.len_frames() <= 7, "and only one packet's frames are built ahead");

        // Unplug: pump answers Disconnected, the client's ring is closed.
        dev.cap_mut().connected = false;
        assert_eq!(dev.pump().unwrap_err(), AudioError::Disconnected);
        assert!(ring.is_closed() && dev.stream_info(Direction::Playback).is_none());
    }
}
