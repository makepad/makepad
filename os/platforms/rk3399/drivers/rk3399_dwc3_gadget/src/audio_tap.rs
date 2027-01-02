//! The PCM of the USB audio streams that pass this port, for any number of readers.
//!
//! One producer, the thread that runs the controller, writes a stream; each reader keeps a
//! cursor of its own, so readers never slow the producer or each other. `usb_audio::pcm::AudioRing`
//! hands every frame to one consumer and cannot serve that. Samples stay integers at S32 full
//! scale: the kernel has no FPU state here.
//!
//! The ring holds the newest [`RING_FRAMES`] frames. A producer claims the slots it is about to
//! reuse before it writes them; a reader checks the claim after its copy and gives up the frames
//! that may have changed under it.
//!
//! [`UacSniffer`] follows the control requests of an audio device and tells each streaming
//! endpoint's format. The descriptors are read by `usb_audio::desc`.
use crate::{gadget::IsoStatus, usb2::SetupPacket};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::{fence, AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use usb_audio::{
    clock::{CS_SAM_FREQ, FU_MUTE, FU_VOLUME, UAC1_GET_CUR, UAC_SET_CUR},
    desc::{parse_audio_function, AudioFunction, RateSet, StreamAlt, UacVersion},
    pcm::{decode_i32, SampleFormat},
};

/// 170 ms at 48 kHz, 42 ms at 192 kHz.
pub const RING_FRAMES: usize = 8192;
/// Streams one port or hub lists at a time.
pub const STREAMS: usize = 16;
/// A packet this far from its time is a gap in the stream, not jitter.
const RESYNC_NS: u64 = 20_000_000;

/// Where a stream's samples come from. The numbers cross the kernel boundary: append only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamSource {
    /// The host plays to this instrument, which is its sound card.
    #[default]
    GadgetPlayback = 0,
    /// The host plays to the forwarded front device.
    PassthroughOut = 1,
    /// The forwarded front device records for the host.
    PassthroughIn = 2,
    /// This system records from a front device.
    FrontCapture = 3,
    /// This system plays to a front device.
    FrontPlayback = 4,
}
/// As USB names it: from the host's side of the bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamDir {
    Out,
    In,
}
impl StreamSource {
    fn from_wire(b: u8) -> Option<Self> {
        [Self::GadgetPlayback, Self::PassthroughOut, Self::PassthroughIn, Self::FrontCapture, Self::FrontPlayback]
            .get(usize::from(b)).copied()
    }
    pub fn dir(self) -> StreamDir {
        if matches!(self, Self::PassthroughIn | Self::FrontCapture) { StreamDir::In } else { StreamDir::Out }
    }
}

/// What a stream carries, as far as its descriptors and requests tell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamFormat {
    /// 1 or 2; 0 when no descriptor was seen.
    pub uac: u8,
    pub endpoint: u8,
    pub channels: u8,
    /// Significant bits of a sample, and the bytes it takes in a packet.
    pub bit_depth: u8,
    pub subslot: u8,
    pub sample_rate: u32,
    /// A request named the rate. Otherwise it is the first one the descriptors offer.
    pub rate_known: bool,
    pub muted: bool,
    /// The stream's volume control in 1/256 dB, when a request named it.
    pub volume_q8: Option<i16>,
}

/// One live PCM stream.
pub struct AudioMonitorStream {
    /// Never used twice by the same port.
    pub id: u32,
    /// The front device, or 0 for this instrument as the host's sound card.
    pub device_id: u32,
    pub source: StreamSource,
    pub uac: u8,
    pub endpoint: u8,
    pub channels: u8,
    pub bit_depth: u8,
    pub subslot: u8,
    /// Between two packets.
    pub interval_ns: u32,
    sample_rate: AtomicU32,
    rate_known: AtomicBool,
    muted: AtomicBool,
    /// 1/256 dB, or `i32::MIN` while unknown.
    volume: AtomicI32,
    closed: AtomicBool,
    samples: Box<[AtomicI32]>,
    /// Frames written, and frames whose slots the producer may be writing.
    tail: AtomicU64,
    claimed: AtomicU64,
    /// Odd while the anchor changes: frame `anchor_frame` was due at `anchor_ns`.
    anchor_seq: AtomicU32,
    anchor_frame: AtomicU64,
    anchor_ns: AtomicU64,
    packets: AtomicU32,
    missed: AtomicU32,
    errors: AtomicU32,
    dropped: AtomicU32,
    underruns: AtomicU32,
    jitter_ns: AtomicU32,
    jitter_max_ns: AtomicU32,
    /// Samples a frame of the device's explicit feedback, 16.16; 0 without any.
    feedback: AtomicU32,
}
fn bump(counter: &AtomicU32, n: u32) {
    // One producer: no other thread writes the counters.
    counter.store(counter.load(Ordering::Relaxed).wrapping_add(n), Ordering::Relaxed);
}
impl AudioMonitorStream {
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Relaxed)
    }
    /// The stream ended; what it holds stays readable.
    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
    /// Frames written since the stream began.
    pub fn tail(&self) -> u64 {
        self.tail.load(Ordering::Acquire)
    }
    fn anchor(&self) -> (u64, u64) {
        loop {
            let seq = self.anchor_seq.load(Ordering::Acquire);
            let anchor = (self.anchor_frame.load(Ordering::Relaxed), self.anchor_ns.load(Ordering::Relaxed));
            fence(Ordering::Acquire);
            if seq & 1 == 0 && seq == self.anchor_seq.load(Ordering::Relaxed) {
                return anchor;
            }
            core::hint::spin_loop();
        }
    }
    /// When `frame` was on the bus, on the clock of the bus events and the captures.
    pub fn time_of(&self, frame: u64) -> u64 {
        let (at, ns) = self.anchor();
        let rate = u64::from(self.sample_rate().max(1));
        // Readers ask for frames of the ring, so neither product overflows.
        if frame <= at {
            ns.saturating_sub((at - frame).saturating_mul(1_000_000_000) / rate)
        } else {
            ns.saturating_add((frame - at).saturating_mul(1_000_000_000) / rate)
        }
    }
    /// Copy frames from `cursor` on, whole ones, interleaved, and move the cursor behind them.
    /// Frames the ring no longer has are skipped and counted.
    pub fn read(&self, cursor: &mut u64, out: &mut [i32]) -> TapRead {
        let channels = usize::from(self.channels);
        let room = (out.len() / channels) as u64;
        let tail = self.tail();
        let wanted = (*cursor).min(tail);
        let start = wanted.max(tail.saturating_sub(RING_FRAMES as u64));
        let n = (tail - start).min(room);
        for i in 0..n {
            let slot = ((start + i) as usize % RING_FRAMES) * channels;
            let at = i as usize * channels;
            for (o, s) in out[at..at + channels].iter_mut().zip(&self.samples[slot..slot + channels]) {
                *o = s.load(Ordering::Relaxed);
            }
        }
        fence(Ordering::Acquire);
        let oldest = self.claimed.load(Ordering::Relaxed).saturating_sub(RING_FRAMES as u64);
        // Slots the producer took back during the copy are at its start.
        let torn = oldest.saturating_sub(start).min(n);
        if torn != 0 {
            out.copy_within(torn as usize * channels..n as usize * channels, 0);
        }
        *cursor = start + n;
        TapRead { start: start + torn, frames: (n - torn) as usize, skipped: start + torn - wanted }
    }
    pub fn info(&self) -> StreamInfo {
        let tail = self.tail();
        let load = |v: &AtomicU32| v.load(Ordering::Relaxed);
        StreamInfo {
            id: self.id,
            device_id: self.device_id,
            source: self.source,
            format: StreamFormat {
                uac: self.uac,
                endpoint: self.endpoint,
                channels: self.channels,
                bit_depth: self.bit_depth,
                subslot: self.subslot,
                sample_rate: self.sample_rate(),
                rate_known: self.rate_known.load(Ordering::Relaxed),
                muted: self.muted.load(Ordering::Relaxed),
                volume_q8: i16::try_from(self.volume.load(Ordering::Relaxed)).ok(),
            },
            closed: self.closed(),
            tail,
            t_ns: self.time_of(tail),
            interval_ns: self.interval_ns,
            packets: load(&self.packets),
            missed: load(&self.missed),
            errors: load(&self.errors),
            dropped: load(&self.dropped),
            underruns: load(&self.underruns),
            jitter_ns: load(&self.jitter_ns),
            jitter_max_ns: load(&self.jitter_max_ns),
            feedback_q16: load(&self.feedback),
        }
    }
}
/// What [`AudioMonitorStream::read`] copied: `frames` from number `start` on, after `skipped`
/// that were gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TapRead {
    pub start: u64,
    pub frames: usize,
    pub skipped: u64,
}

/// The one producer of a stream. Dropping it closes the stream.
pub struct TapWriter {
    stream: Arc<AudioMonitorStream>,
    sample: SampleFormat,
}
impl Drop for TapWriter {
    fn drop(&mut self) {
        self.stream.closed.store(true, Ordering::Release);
    }
}
impl TapWriter {
    /// `None` without memory for the ring or for a sample size PCM does not have.
    pub fn new(id: u32, device_id: u32, source: StreamSource, format: &StreamFormat, interval_ns: u32) -> Option<Self> {
        let sample = SampleFormat::from_subslot(format.subslot)?;
        if format.channels == 0 {
            return None;
        }
        let len = RING_FRAMES * usize::from(format.channels);
        let mut samples = Vec::new();
        samples.try_reserve_exact(len).ok()?;
        samples.resize_with(len, || AtomicI32::new(0));
        let writer = Self {
            sample,
            stream: Arc::new(AudioMonitorStream {
                id,
                device_id,
                source,
                uac: format.uac,
                endpoint: format.endpoint,
                channels: format.channels,
                bit_depth: format.bit_depth,
                subslot: format.subslot,
                interval_ns,
                sample_rate: AtomicU32::new(0),
                rate_known: AtomicBool::new(false),
                muted: AtomicBool::new(false),
                volume: AtomicI32::new(i32::MIN),
                closed: AtomicBool::new(false),
                samples: samples.into_boxed_slice(),
                tail: AtomicU64::new(0),
                claimed: AtomicU64::new(0),
                anchor_seq: AtomicU32::new(0),
                anchor_frame: AtomicU64::new(0),
                anchor_ns: AtomicU64::new(0),
                packets: AtomicU32::new(0),
                missed: AtomicU32::new(0),
                errors: AtomicU32::new(0),
                dropped: AtomicU32::new(0),
                underruns: AtomicU32::new(0),
                jitter_ns: AtomicU32::new(0),
                jitter_max_ns: AtomicU32::new(0),
                feedback: AtomicU32::new(0),
            }),
        };
        writer.describe(format);
        Some(writer)
    }
    pub fn stream(&self) -> &Arc<AudioMonitorStream> {
        &self.stream
    }
    /// Take over the rate, mute and volume a request set.
    pub fn describe(&self, format: &StreamFormat) {
        let s = &self.stream;
        s.sample_rate.store(format.sample_rate, Ordering::Relaxed);
        s.rate_known.store(format.rate_known, Ordering::Relaxed);
        s.muted.store(format.muted, Ordering::Relaxed);
        s.volume.store(format.volume_q8.map_or(i32::MIN, i32::from), Ordering::Relaxed);
    }
    /// One packet's payload, on the bus at `t_ns`.
    pub fn packet(&self, status: IsoStatus, payload: &[u8], t_ns: u64) {
        let s = &self.stream;
        match status {
            IsoStatus::Ok => bump(&s.packets, 1),
            IsoStatus::Missed => return bump(&s.missed, 1),
            IsoStatus::Error => return bump(&s.errors, 1),
        }
        let frame = usize::from(s.channels) * self.sample.bytes();
        if payload.len() % frame != 0 {
            bump(&s.errors, 1);
        }
        self.push(payload.len() / frame, t_ns, |at, block| {
            let from = at * self.sample.bytes();
            decode_i32(self.sample, &payload[from..], block);
        });
    }
    /// Whole interleaved frames at S32 full scale, the last one heard at `t_ns`.
    pub fn samples(&self, samples: &[i32], t_ns: u64) {
        bump(&self.stream.packets, 1);
        self.push(samples.len() / usize::from(self.stream.channels), t_ns, |at, block| {
            block.copy_from_slice(&samples[at..at + block.len()]);
        });
    }
    /// Write `frames` frames; `fill` decodes samples from the given one on.
    fn push(&self, frames: usize, t_ns: u64, fill: impl Fn(usize, &mut [i32])) {
        let s = &self.stream;
        let channels = usize::from(s.channels);
        let tail = s.tail.load(Ordering::Relaxed);
        self.keep_time(tail, frames as u64, t_ns);
        let end = tail + frames as u64;
        s.claimed.store(end, Ordering::Relaxed);
        fence(Ordering::Release);
        let mut block = [0; 64];
        let (first, total) = (tail as usize % RING_FRAMES * channels, frames * channels);
        for at in (0..total).step_by(block.len()) {
            let part = &mut block[..(total - at).min(64)];
            fill(at, part);
            for (i, &v) in part.iter().enumerate() {
                s.samples[(first + at + i) % s.samples.len()].store(v, Ordering::Relaxed);
            }
        }
        s.tail.store(end, Ordering::Release);
    }
    /// Packets are taken in bursts, so their times are noisy; the sample count is not. The
    /// anchor follows the count and leans a little towards what the clock says.
    fn keep_time(&self, tail: u64, frames: u64, t_ns: u64) {
        let s = &self.stream;
        let (_, last) = s.anchor();
        let due = last + frames * 1_000_000_000 / u64::from(s.sample_rate().max(1));
        let late = t_ns.abs_diff(due);
        let resync = last == 0 || late > RESYNC_NS;
        let ns = match (resync, t_ns > due) {
            (true, _) => t_ns,
            (false, true) => due + late / 16,
            (false, false) => due - late / 16,
        };
        if !resync {
            let late = late as u32;
            let smooth = s.jitter_ns.load(Ordering::Relaxed);
            s.jitter_ns.store(smooth - smooth / 16 + late / 16, Ordering::Relaxed);
            s.jitter_max_ns.store(s.jitter_max_ns.load(Ordering::Relaxed).max(late), Ordering::Relaxed);
        }
        let seq = s.anchor_seq.load(Ordering::Relaxed);
        s.anchor_seq.store(seq.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        s.anchor_frame.store(tail + frames, Ordering::Relaxed);
        s.anchor_ns.store(ns, Ordering::Relaxed);
        s.anchor_seq.store(seq.wrapping_add(2), Ordering::Release);
    }
    /// Packets the other side of a forwarded stream had no room for.
    pub fn dropped(&self, packets: u32) {
        bump(&self.stream.dropped, packets);
    }
    /// Intervals that passed without a packet to send.
    pub fn underrun(&self, intervals: u32) {
        bump(&self.stream.underruns, intervals);
    }
    pub fn feedback(&self, q16: u32) {
        self.stream.feedback.store(q16, Ordering::Relaxed);
    }
}

/// The streams of one port, by slot. Changes only when one opens or closes.
#[derive(Clone, Default)]
pub struct AudioTaps {
    slots: [Option<Arc<AudioMonitorStream>>; STREAMS],
    /// The front device whose streams open now.
    pub device_id: u32,
    opened: u32,
    changed: bool,
}
impl AudioTaps {
    /// A listed stream, or `None` without room or memory: the audio flows on unseen.
    pub fn open(&mut self, source: StreamSource, format: &StreamFormat, interval_ns: u32) -> Option<TapWriter> {
        let slot = self.slots.iter_mut().find(|s| s.as_ref().is_none_or(|s| s.closed()))?;
        let writer = TapWriter::new(self.opened.wrapping_add(1), self.device_id, source, format, interval_ns)?;
        self.opened = self.opened.wrapping_add(1);
        *slot = Some(writer.stream.clone());
        self.changed = true;
        Some(writer)
    }
    /// Forget the streams that ended. True when the list differs from the last time.
    pub fn sweep(&mut self) -> bool {
        for slot in &mut self.slots {
            if slot.as_ref().is_some_and(|s| s.closed()) {
                *slot = None;
                self.changed = true;
            }
        }
        core::mem::take(&mut self.changed)
    }
    pub fn iter(&self) -> impl Iterator<Item = &Arc<AudioMonitorStream>> {
        self.slots.iter().flatten()
    }
    pub fn get(&self, id: u32) -> Option<&Arc<AudioMonitorStream>> {
        self.iter().find(|s| s.id == id)
    }
}

/// A stream's state as it crosses the kernel boundary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamInfo {
    pub id: u32,
    pub device_id: u32,
    pub source: StreamSource,
    pub format: StreamFormat,
    pub closed: bool,
    /// Frames written so far, and when the last of them was on the bus.
    pub tail: u64,
    pub t_ns: u64,
    pub interval_ns: u32,
    pub packets: u32,
    /// Intervals the host or device left empty.
    pub missed: u32,
    /// Damaged packets.
    pub errors: u32,
    /// Packets the other side of a forwarded stream had no room for.
    pub dropped: u32,
    /// Intervals that had no packet to send.
    pub underruns: u32,
    /// Smoothed and largest distance of a packet from its time.
    pub jitter_ns: u32,
    pub jitter_max_ns: u32,
    /// Samples a frame (full speed) or microframe the device asked for, 16.16; 0 without feedback.
    pub feedback_q16: u32,
}
impl StreamInfo {
    pub const BYTES: usize = 80;
    pub fn bytes(&self) -> [u8; Self::BYTES] {
        let mut b = [0; Self::BYTES];
        let f = &self.format;
        b[..4].copy_from_slice(&self.id.to_le_bytes());
        b[4..8].copy_from_slice(&self.device_id.to_le_bytes());
        b[8..16].copy_from_slice(&[
            self.source as u8, f.uac, f.endpoint, f.channels, f.bit_depth, f.subslot,
            u8::from(f.rate_known) | u8::from(f.muted) << 1 | u8::from(f.volume_q8.is_some()) << 2 | u8::from(self.closed) << 3,
            0,
        ]);
        b[16..24].copy_from_slice(&self.tail.to_le_bytes());
        b[24..32].copy_from_slice(&self.t_ns.to_le_bytes());
        let words = [
            f.sample_rate, self.interval_ns, self.packets, self.missed, self.errors, self.dropped, self.underruns,
            self.jitter_ns, self.jitter_max_ns, self.feedback_q16, u32::from(f.volume_q8.unwrap_or(0) as u16),
        ];
        for (at, word) in b[32..].chunks_exact_mut(4).zip(words) {
            at.copy_from_slice(&word.to_le_bytes());
        }
        b
    }
    pub fn parse(b: &[u8; Self::BYTES]) -> Option<Self> {
        let word = |at: usize| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        let long = |at: usize| u64::from(word(at)) | u64::from(word(at + 4)) << 32;
        Some(Self {
            id: word(0),
            device_id: word(4),
            source: StreamSource::from_wire(b[8])?,
            format: StreamFormat {
                uac: b[9],
                endpoint: b[10],
                channels: b[11],
                bit_depth: b[12],
                subslot: b[13],
                sample_rate: word(32),
                rate_known: b[14] & 1 != 0,
                muted: b[14] & 2 != 0,
                volume_q8: (b[14] & 4 != 0).then_some(word(72) as i16),
            },
            closed: b[14] & 8 != 0,
            tail: long(16),
            t_ns: long(24),
            interval_ns: word(36),
            packets: word(40),
            missed: word(44),
            errors: word(48),
            dropped: word(52),
            underruns: word(56),
            jitter_ns: word(60),
            jitter_max_ns: word(64),
            feedback_q16: word(68),
        })
    }
}

/// The head of an answer with samples: `frames` interleaved S32 frames follow it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadHeader {
    pub start: u64,
    /// When frame `start` was on the bus.
    pub t_ns: u64,
    pub skipped: u64,
    pub frames: u32,
    pub channels: u32,
}
impl ReadHeader {
    pub const BYTES: usize = 32;
    pub fn bytes(&self) -> [u8; Self::BYTES] {
        let mut b = [0; Self::BYTES];
        b[..8].copy_from_slice(&self.start.to_le_bytes());
        b[8..16].copy_from_slice(&self.t_ns.to_le_bytes());
        b[16..24].copy_from_slice(&self.skipped.to_le_bytes());
        b[24..28].copy_from_slice(&self.frames.to_le_bytes());
        b[28..].copy_from_slice(&self.channels.to_le_bytes());
        b
    }
    pub fn parse(b: &[u8; Self::BYTES]) -> Self {
        let word = |at: usize| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        let long = |at: usize| u64::from(word(at)) | u64::from(word(at + 4)) << 32;
        Self { start: long(0), t_ns: long(8), skipped: long(16), frames: word(24), channels: word(28) }
    }
}

/// Follows one device's configuration and requests.
#[derive(Default)]
pub struct UacSniffer {
    function: Option<AudioFunction>,
    /// The setting of each interface that left 0.
    settings: Vec<(u8, u8)>,
    /// By endpoint (UAC1) or clock entity (UAC2).
    rates: Vec<(u8, u32)>,
    /// By feature unit: mute, and volume once named.
    units: Vec<(u8, bool, Option<i16>)>,
}
fn entry<'a, T>(list: &'a mut Vec<T>, found: impl Fn(&T) -> bool, new: T) -> &'a mut T {
    let at = list.iter().position(found).unwrap_or_else(|| {
        list.push(new);
        list.len() - 1
    });
    &mut list[at]
}
impl UacSniffer {
    /// The device took `configuration`: every interface is at its setting 0. What requests set
    /// before is the old configuration's.
    pub fn new(configuration: &[u8]) -> Self {
        Self { function: parse_audio_function(configuration).ok(), ..Self::default() }
    }
    pub fn function(&self) -> Option<&AudioFunction> {
        self.function.as_ref()
    }
    pub fn set_interface(&mut self, interface: u8, setting: u8) {
        entry(&mut self.settings, |s| s.0 == interface, (interface, 0)).1 = setting;
    }
    /// A request with a data stage the device took (`SET_CUR`) or answered (`GET_CUR`). True
    /// when a stream's format may have changed.
    pub fn control(&mut self, s: SetupPacket, data: &[u8]) -> bool {
        let Some(function) = &self.function else { return false };
        let (control, channel, entity) = ((s.value >> 8) as u8, s.value as u8, (s.index >> 8) as u8);
        let v1 = function.version == UacVersion::Uac1;
        // UAC2 has one CUR request for both directions.
        let current = s.request == UAC_SET_CUR || v1 && s.request == UAC1_GET_CUR;
        if !current {
            return false;
        }
        match (s.request_type & 0x7f, data) {
            (0x22, &[a, b, c, ..]) if v1 && control == CS_SAM_FREQ => {
                let ep = s.index as u8;
                entry(&mut self.rates, |r| r.0 == ep, (ep, 0)).1 = u32::from_le_bytes([a, b, c, 0]);
            }
            (0x21, _) if s.index as u8 != function.ac_interface => return false,
            (0x21, &[a, b, c, d, ..]) if !v1 && control == CS_SAM_FREQ && self.is_clock(entity) => {
                entry(&mut self.rates, |r| r.0 == entity, (entity, 0)).1 = u32::from_le_bytes([a, b, c, d]);
            }
            // Channel 1 speaks for a unit without master controls.
            (0x21, &[mute, ..]) if control == FU_MUTE && channel < 2 && !self.is_clock(entity) => {
                entry(&mut self.units, |u| u.0 == entity, (entity, false, None)).1 = mute != 0;
            }
            (0x21, &[lo, hi, ..]) if control == FU_VOLUME && channel < 2 => {
                entry(&mut self.units, |u| u.0 == entity, (entity, false, None)).2 = Some(i16::from_le_bytes([lo, hi]));
            }
            _ => return false,
        }
        true
    }
    fn is_clock(&self, id: u8) -> bool {
        use usb_audio::desc::Entity::{ClockSelector, ClockSource};
        self.function.as_ref().and_then(|f| f.entity(id)).is_some_and(|e| matches!(e, ClockSource { .. } | ClockSelector { .. }))
    }
    fn active(&self) -> impl Iterator<Item = (&AudioFunction, &StreamAlt)> {
        self.function.iter().flat_map(|f| f.alts.iter().map(move |a| (f, a)))
            .filter(|(_, a)| self.settings.contains(&(a.interface, a.alt)))
    }
    /// The format of the streaming endpoint `address` at its interface's present setting.
    pub fn stream(&self, address: u8) -> Option<StreamFormat> {
        let (f, alt) = self.active().find(|(_, a)| a.data_ep.address == address)?;
        let v1 = f.version == UacVersion::Uac1;
        let control = if v1 { address } else { f.clock_of(alt).map_or(0, |id| f.resolve_clock(id).0) };
        let named = self.rates.iter().find(|r| r.0 == control && r.1 != 0).map(|r| r.1);
        let offered = match alt.rates {
            RateSet::Discrete { rates, .. } => rates[0],
            RateSet::Continuous { max, .. } => max.min(48_000),
            RateSet::Clock => 48_000,
        };
        let unit = f.feature_unit_for(alt).and_then(|u| self.units.iter().find(|v| v.0 == u.id));
        let only = matches!(alt.rates, RateSet::Discrete { count: 1, .. });
        Some(StreamFormat {
            uac: if v1 { 1 } else { 2 },
            endpoint: address,
            channels: alt.channels,
            bit_depth: alt.bit_resolution,
            subslot: alt.subslot_bytes,
            sample_rate: named.unwrap_or(offered),
            rate_known: only || named.is_some(),
            muted: unit.is_some_and(|u| u.1),
            volume_q8: unit.and_then(|u| u.2),
        })
    }
    /// The playback endpoint whose device paces it through the feedback endpoint `address`.
    pub fn paced_by(&self, address: u8) -> Option<u8> {
        self.active().find(|(_, a)| a.feedback_ep.is_some_and(|e| e.address == address)).map(|(_, a)| a.data_ep.address)
    }
}
/// A feedback packet as samples a frame or microframe, 16.16: three bytes are 10.14, four 16.16.
pub fn feedback_q16(packet: &[u8]) -> Option<u32> {
    match *packet {
        [a, b, c] => Some(u32::from_le_bytes([a, b, c, 0]) << 2),
        [a, b, c, d] => Some(u32::from_le_bytes([a, b, c, d])),
        _ => None,
    }
}
