//! The shared app's stereo program audio: grouped Opus packets.

use super::audio::{port, Control, Port};
use crate::wire::{MAX_PLAINTEXT, VOICE_HEADER};
use makepad_opus::{packet, Bandwidth, Channels, Decoder, Encoder, EncoderConfig, FrameSize, LOOKAHEAD};
use makepad_teamtalk::{
    jitter::{Insert, JitterRing, Playout, PlayoutConfig},
    resample::Resampler,
};
use std::collections::VecDeque;
use std::sync::{atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering}, Arc};

/// The track carries two 20 ms stereo Opus packets per datagram.
pub const RATE: u32 = 48_000;
pub const FRAME: usize = 480;
pub const PER_DATAGRAM: usize = 2;
/// Drift beyond this many nanoseconds starts a new sample clock.
pub const REANCHOR_NS: u64 = 20_000_000;

pub const OPUS_V1: u8 = 2;
pub const PACKET: usize = FrameSize::Ms20 as usize;
pub const GROUP_SLOTS: u32 = (PER_DATAGRAM * PACKET / FRAME) as u32;
pub const RUNGS: usize = 4;
pub const RUNG_BPS: [u64; RUNGS] = [48_000, 64_000, 96_000, 128_000];
/// Upper bound on header and lacing cost at 25 Opus datagrams per second.
pub const OVERHEAD_BPS: u64 = 9_600;
pub const fn rung_wire_bps(rung: usize) -> u64 {
    RUNG_BPS[rung] + OVERHEAD_BPS
}
/// A four-slot burst plus two slots of slack on either side of the 32-slot ring.
pub const TARGET_MIN: u32 = 6;
pub const TARGET_MAX: u32 = 26;
pub const PACKET_CAP: usize = 575;
/// The decoder's pitch concealment spans 100 ms.
pub const CONCEAL_SLOTS: u32 = 10;
const _: () = assert!(PER_DATAGRAM * (PACKET_CAP + 1 + PACKET_CAP / 255) <= MAX_PLAINTEXT - VOICE_HEADER - 2);

/// Write the length table before the packets. The caller can reuse the output allocation.
pub fn write_payload(packets: &[&[u8]], out: &mut Vec<u8>) {
    assert!((1..=8).contains(&packets.len()));
    out.clear();
    out.extend_from_slice(&[OPUS_V1, packets.len() as u8]);
    for packet in packets {
        out.resize(out.len() + packet.len() / 255, 255);
        out.push((packet.len() % 255) as u8);
    }
    for packet in packets {
        out.extend_from_slice(packet);
    }
}

/// Borrow the packets only after checking the entire length table and body.
pub fn read_payload(payload: &[u8]) -> Option<impl Iterator<Item = &[u8]>> {
    let (&[OPUS_V1, count @ 1..=8], mut body) = payload.split_first_chunk::<2>()? else {
        return None;
    };
    let mut lengths = [0usize; 8];
    let mut total = 0usize;
    for len in &mut lengths[..usize::from(count)] {
        loop {
            let (&byte, rest) = body.split_first()?;
            body = rest;
            *len = len.checked_add(usize::from(byte))?;
            if byte < 255 {
                break;
            }
        }
        total = total.checked_add(*len)?;
    }
    if total != body.len() {
        return None;
    }
    Some(lengths.into_iter().take(usize::from(count)).map(move |len| {
        let (packet, rest) = body.split_at(len);
        body = rest;
        packet
    }))
}

/// One listening interval for a sharer's sound. The speaker reads the stereo ring.
#[derive(Default)]
pub struct ShareSound {
    pub ring: Arc<JitterRing>,
    frames: AtomicU64,
    restarts: AtomicU64,
    bad: AtomicU64,
    late: AtomicU64,
    pub(super) dropped: AtomicU64,
    concealed: AtomicU64,
    last_capture_us: AtomicU64,
    // One plus the latest arrival second. Zero means there has been no valid packet.
    arrival_epoch: AtomicU64,
    current_min_us: AtomicI64,
    arrival_base_us: AtomicI64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShareSoundCounts {
    pub frames: u64,
    pub restarts: u64,
    pub bad: u64,
    pub late: u64,
    /// Valid datagrams dropped at the hand-off to the sound worker.
    pub dropped: u64,
    /// Missing slots synthesized by the decoder, including slots playout already passed.
    pub concealed: u64,
    pub last_capture_us: u64,
}

impl ShareSound {
    /// Least arrival minus capture time in the latest arrival second and its predecessor.
    pub fn arrival_base_us(&self) -> Option<i64> {
        (self.arrival_epoch.load(Ordering::Acquire) != 0)
            .then(|| self.arrival_base_us.load(Ordering::Relaxed))
    }

    fn record_arrival(&self, now_us: u64, capture_us: u64) {
        let delay = (i128::from(now_us) - i128::from(capture_us))
            .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
        let epoch = now_us / 1_000_000 + 1;
        let last = self.arrival_epoch.load(Ordering::Relaxed);
        let last_min = self.current_min_us.load(Ordering::Relaxed);
        // Only the network worker writes. On rotation only the previous second's own
        // minimum survives. Publish the combined minimum in one word for the UI.
        let (current, base) = if epoch == last {
            (delay.min(last_min), delay.min(self.arrival_base_us.load(Ordering::Relaxed)))
        } else if last != 0 && epoch == last + 1 {
            (delay, delay.min(last_min))
        } else {
            (delay, delay)
        };
        self.current_min_us.store(current, Ordering::Relaxed);
        self.arrival_base_us.store(base, Ordering::Relaxed);
        self.arrival_epoch.store(epoch, Ordering::Release);
    }

    pub fn counts(&self) -> ShareSoundCounts {
        ShareSoundCounts {
            frames: self.frames.load(Ordering::Acquire),
            restarts: self.restarts.load(Ordering::Acquire),
            bad: self.bad.load(Ordering::Relaxed),
            late: self.late.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            concealed: self.concealed.load(Ordering::Relaxed),
            last_capture_us: self.last_capture_us.load(Ordering::Relaxed),
        }
    }

    /// Check the entire wire envelope before publishing a network arrival.
    pub fn arrive(&self, now_us: u64, capture_us: u64, payload: &[u8]) -> bool {
        if read_payload(payload).is_none() {
            self.bad.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        self.record_arrival(now_us, capture_us);
        self.last_capture_us.store(capture_us, Ordering::Relaxed);
        true
    }
}

/// One received ring and its playout, allocated and reclaimed by the UI.
struct Playing {
    ring: Arc<JitterRing>,
    playout: Playout,
    applied: u32,
}

struct SpeakerShared {
    target: AtomicU32,
    level: AtomicU32,
    peak: AtomicU32,
    concealed: AtomicU32,
    resets: AtomicU32,
}

const SCRATCH: usize = 2048; // Interleaved samples, 1024 stereo frames per pass.

/// The device callback's share speaker.
pub struct ShareSpeaker {
    port: Port<Playing>,
    shared: Arc<SpeakerShared>,
    scratch: Box<[f32; SCRATCH]>,
}

/// The UI's controls and meters for one share speaker.
pub struct ShareSpeakerControl {
    control: Control<Playing>,
    shared: Arc<SpeakerShared>,
}

pub fn share_speaker() -> (ShareSpeaker, ShareSpeakerControl) {
    let (port, control) = port();
    let shared = Arc::new(SpeakerShared {
        target: AtomicU32::new(TARGET_MIN), level: AtomicU32::new(0), peak: AtomicU32::new(0),
        concealed: AtomicU32::new(0), resets: AtomicU32::new(0),
    });
    (ShareSpeaker { port, shared: shared.clone(), scratch: Box::new([0.0; SCRATCH]) },
        ShareSpeakerControl { control, shared })
}

impl ShareSpeaker {
    /// Add the share to the first two planar channels, or downmix to a mono device.
    pub fn add_planar(&mut self, rate: f64, frames: usize, channels: usize, data: &mut [f32]) {
        let mut level = 0.0f32;
        self.port.with(|p| {
            let target = self.shared.target.load(Ordering::Relaxed);
            if target != p.applied {
                if target > p.applied + 5 {
                    p.playout.reset();
                    self.shared.resets.fetch_add(1, Ordering::Relaxed);
                }
                p.playout.set_min_target(target);
                p.applied = target;
            }

            if frames > 0 && channels > 0 && frames <= data.len() / channels
                && rate.is_finite() && rate > 0.0 && p.playout.wants_render(&p.ring) {
                let mut power = 0.0f64;
                for start in (0..frames).step_by(SCRATCH / 2) {
                    let count = (frames - start).min(SCRATCH / 2);
                    let pass = &mut self.scratch[..2 * count];
                    p.playout.render_interleaved(&p.ring, rate, pass);
                    for (i, lr) in pass.chunks_exact(2).enumerate() {
                        let (l, r) = (lr[0], lr[1]);
                        let at = start + i;
                        let first = if channels == 1 { (l + r) * 0.5 } else {
                            data[frames + at] = (data[frames + at] + r).clamp(-1.0, 1.0);
                            l
                        };
                        data[at] = (data[at] + first).clamp(-1.0, 1.0);
                        power += f64::from(l) * f64::from(l) + f64::from(r) * f64::from(r);
                    }
                }
                level = (power / (2.0 * frames as f64)).sqrt() as f32;
            }
            self.shared.concealed.store(p.playout.stats.concealed, Ordering::Relaxed);
        });
        self.shared.level.store(level.to_bits(), Ordering::Relaxed);
        // Finite, non-negative RMS values sort by their bits, so the atomic max needs no lock or allocation.
        self.shared.peak.fetch_max(level.to_bits(), Ordering::Relaxed);
    }
}

impl ShareSpeakerControl {
    /// Start fresh playout of the ring at the current delay target.
    pub fn play(&mut self, ring: Arc<JitterRing>) {
        let target = self.shared.target.load(Ordering::Relaxed);
        let mut playout = Playout::new(PlayoutConfig {
            channels: 2, default_frame: 2 * FRAME, start_target: target, min_target: TARGET_MIN, max_target: TARGET_MAX,
        });
        playout.set_min_target(target);
        self.control.set(Some(Playing { ring, playout, applied: target }));
    }

    pub fn stop(&mut self) {
        self.control.set(None);
    }

    /// Desired delay in 10 ms frames, clamped to the ring's usable range.
    pub fn set_target(&self, frames: u32) {
        self.shared.target.store(frames.clamp(TARGET_MIN, TARGET_MAX), Ordering::Relaxed);
    }

    /// RMS of the share alone over the last device block, across both source channels.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.shared.level.load(Ordering::Relaxed))
    }

    /// Highest share block RMS since the previous read, or zero if no block sounded.
    pub fn take_peak_level(&self) -> f32 {
        f32::from_bits(self.shared.peak.swap(0, Ordering::Relaxed))
    }

    pub fn concealed(&self) -> u32 {
        self.shared.concealed.load(Ordering::Relaxed)
    }

    pub fn resets(&self) -> u32 {
        self.shared.resets.load(Ordering::Relaxed)
    }

    /// Retry handoffs and release retired rings on the UI thread each frame.
    pub fn tick(&mut self) {
        self.control.tick();
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncoderStats {
    pub packets: u64,
    pub silent: u64,
    pub re_anchors: u64,
}

// Nanoseconds on either sample clock. Widen before multiplying for long-running tracks.
fn sample_time_ns(anchor_ns: u64, frames: u64, rate: u32) -> u128 {
    u128::from(anchor_ns) + u128::from(frames) * 1_000_000_000 / u128::from(rate)
}

/// One record of interleaved stereo on the app's capture clock.
pub struct SoundRecord {
    pub rate: u32,
    pub gen: u32,
    pub t_ns: u64,
    pub pcm: Vec<i16>,
}

pub trait ShareSoundSource: Send {
    fn pop(&mut self) -> Option<SoundRecord>;
    fn set_wake(&mut self, wake: Arc<dyn Fn() + Send + Sync>);
}

/// One group starting at slot `seq`. Unselected rungs have empty payloads.
pub struct StreamPacket {
    pub seq: u32,
    pub capture_us: u64,
    pub restart: bool,
    pub payloads: [Vec<u8>; RUNGS],
}

struct StreamStage {
    encoders: [Option<Box<Encoder>>; RUNGS],
    // Keep a quiet first packet until we know whether the group will be sent.
    samples: [[f32; 2 * PACKET]; PER_DATAGRAM],
    filled: usize,
    held: [[Vec<u8>; RUNGS]; PER_DATAGRAM],
    phase: usize,
    mask: u8,
    loss_percent: u8,
    sounding: bool,
    restart: bool,
    seq: u32,
    frames_since_anchor: u64,
    stats: EncoderStats,
}

impl StreamStage {
    fn reset_encoders(&mut self) {
        for encoder in self.encoders.iter_mut().flatten() {
            encoder.reset();
        }
    }

    fn reset(&mut self) {
        self.reset_encoders();
        self.phase = 0;
        self.filled = 0;
        self.restart = true;
        self.frames_since_anchor = 0;
    }

    fn start_group(&mut self, mask: u8, loss_percent: u8) {
        for (rung, encoder) in self.encoders.iter_mut().enumerate() {
            let bit = 1 << rung;
            if mask & bit == 0 {
                continue;
            }
            let entering = self.mask & bit == 0;
            let encoder = encoder.get_or_insert_with(|| Box::new(Encoder::new(EncoderConfig {
                channels: Channels::Stereo, bandwidth: Bandwidth::Full,
                frame: FrameSize::Ms20, bitrate: RUNG_BPS[rung] as u32,
            })));
            if entering || self.loss_percent != loss_percent {
                encoder.set_loss_percent(loss_percent);
            }
            if entering && !self.restart {
                // Only phase zero has been filled. The last packet still belongs to the previous group.
                let previous = &self.samples[PER_DATAGRAM - 1];
                encoder.restart_from(&previous[previous.len() - 2 * LOOKAHEAD..]);
            }
        }
        self.mask = mask;
        self.loss_percent = loss_percent;
        self.sounding = false;
    }

    fn encode_packet(&mut self, phase: usize) {
        for (rung, bytes) in self.held[phase].iter_mut().enumerate() {
            if self.mask & (1 << rung) != 0 {
                bytes.resize(PACKET_CAP, 0);
                let n = self.encoders[rung].as_mut().unwrap().encode(&self.samples[phase], bytes);
                bytes.truncate(n);
            }
        }
    }

    fn push(&mut self, left: f32, right: f32, mask: u8, loss_percent: u8,
        anchor_ns: u64, out: &mut VecDeque<StreamPacket>) {
        self.samples[self.phase][2 * self.filled] = left;
        self.samples[self.phase][2 * self.filled + 1] = right;
        self.filled += 1;
        if self.filled < PACKET {
            return;
        }
        self.filled = 0;
        if self.phase == 0 {
            self.start_group(mask, loss_percent);
        }
        if !self.sounding && self.samples[self.phase].iter().any(|s| s.abs() >= 0.5 / 32768.0) {
            self.sounding = true;
            for earlier in 0..self.phase {
                self.encode_packet(earlier);
            }
        }
        if self.sounding {
            self.encode_packet(self.phase);
        }
        self.seq = self.seq.wrapping_add((PACKET / FRAME) as u32);
        self.frames_since_anchor += PACKET as u64;
        self.phase += 1;
        if self.phase == PER_DATAGRAM {
            self.finish_group(anchor_ns, out);
            self.phase = 0;
        }
    }

    fn finish_group(&mut self, anchor_ns: u64, out: &mut VecDeque<StreamPacket>) {
        if !self.sounding {
            self.stats.silent += 1;
            if !self.restart {
                self.reset_encoders();
                self.restart = true;
            }
            return;
        }
        let payloads = std::array::from_fn(|r| {
            if self.mask & (1 << r) == 0 {
                return Vec::new();
            }
            let packets = self.held.each_ref().map(|packet| packet[r].as_slice());
            let size = 2 + packets.iter().map(|p| p.len() + 1 + p.len() / 255).sum::<usize>();
            let mut payload = Vec::with_capacity(size);
            write_payload(&packets, &mut payload);
            payload
        });
        let first = self.frames_since_anchor - (PER_DATAGRAM * PACKET) as u64;
        let frames = i128::from(first) - LOOKAHEAD as i128;
        let capture_ns = i128::from(anchor_ns) + (frames * 1_000_000_000).div_euclid(i128::from(RATE));
        out.push_back(StreamPacket {
            seq: self.seq.wrapping_sub(GROUP_SLOTS),
            capture_us: (capture_ns.max(0) / 1000) as u64,
            restart: self.restart,
            payloads,
        });
        self.stats.packets += 1;
        self.restart = false;
    }
}

pub struct ShareStreamEncoder {
    left: Resampler,
    right: Resampler,
    left_output: Vec<f32>,
    rate: u32,
    gen: u32,
    anchor_ns: u64,
    input_frames: u64,
    stage: StreamStage,
}

impl ShareStreamEncoder {
    pub fn new() -> Self {
        Self {
            left: Resampler::new(), right: Resampler::new(), left_output: Vec::new(),
            rate: 0, gen: 0, anchor_ns: 0, input_frames: 0,
            stage: StreamStage {
                encoders: std::array::from_fn(|_| None),
                samples: [[0.0; 2 * PACKET]; PER_DATAGRAM], filled: 0,
                held: std::array::from_fn(|_| std::array::from_fn(|_| Vec::new())),
                phase: 0, mask: 0, loss_percent: 0, sounding: false, restart: true,
                seq: 0, frames_since_anchor: 0, stats: EncoderStats::default(),
            },
        }
    }

    /// Resample one interleaved stereo record, keeping both sample clocks across records.
    pub fn push(&mut self, rate: u32, gen: u32, t_ns: u64, pcm: &[i16], mask: u8,
        loss_percent: u8, out: &mut VecDeque<StreamPacket>) {
        if rate == 0 {
            return;
        }
        let same_clock = rate == self.rate && gen == self.gen;
        let drift = same_clock && sample_time_ns(self.anchor_ns, self.input_frames, rate)
            .abs_diff(u128::from(t_ns)) > u128::from(REANCHOR_NS);
        if !same_clock || drift {
            self.stage.stats.re_anchors += u64::from(drift);
            self.rate = rate;
            self.gen = gen;
            self.anchor_ns = t_ns;
            self.input_frames = 0;
            for sampler in [&mut self.left, &mut self.right] {
                sampler.reset();
                sampler.set_ratio(f64::from(rate), f64::from(RATE), 0.0);
            }
            self.left_output.clear();
            self.left_output.reserve(RATE.div_ceil(rate) as usize);
            self.stage.reset();
        }
        for pair in pcm.chunks_exact(2) {
            self.left_output.clear();
            self.left.push(f32::from(pair[0]) / 32768.0, |x| self.left_output.push(x));
            let mut left = self.left_output.iter();
            self.right.push(f32::from(pair[1]) / 32768.0, |right| {
                self.stage.push(*left.next().unwrap(), right, mask, loss_percent, self.anchor_ns, out);
            });
        }
        self.input_frames += (pcm.len() / 2) as u64;
    }

    pub fn stats(&self) -> EncoderStats {
        self.stage.stats
    }
}

pub struct ShareSoundDecoder {
    decoder: Decoder,
    next_seq: Option<u32>,
    pcm: Box<[f32; 2 * PACKET]>,
    slot: [i16; 2 * FRAME],
}

impl ShareSoundDecoder {
    pub fn new() -> Self {
        Self {
            decoder: Decoder::new(Channels::Stereo),
            next_seq: None,
            pcm: Box::new([0.0; 2 * PACKET]),
            slot: [0; 2 * FRAME],
        }
    }

    fn insert_slots(&mut self, seq: u32, frames: usize, ring: &JitterRing) -> u64 {
        let mut accepted = 0;
        for (i, samples) in self.pcm[..2 * frames].chunks_exact(2 * FRAME).enumerate() {
            for (dst, &sample) in self.slot.iter_mut().zip(samples) {
                *dst = (sample * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
            }
            accepted += u64::from(ring.insert(seq.wrapping_add(i as u32), &self.slot, false) == Insert::Accepted);
        }
        accepted
    }

    pub fn receive(&mut self, seq: u32, restart: bool, payload: &[u8], sound: &ShareSound) {
        let Some(packets) = read_payload(payload) else {
            sound.bad.fetch_add(1, Ordering::Relaxed);
            return;
        };
        // Validate all durations before a restart, concealment or decode changes state.
        let mut entries = [(&[][..], 0u32); 8];
        let mut count = 0;
        for packet in packets {
            let slots = match packet::duration(packet) {
                Ok(480) => 1,
                Ok(960) => 2,
                _ => {
                    sound.bad.fetch_add(1, Ordering::Relaxed);
                    return;
                }
            };
            entries[count] = (packet, slots);
            count += 1;
        }

        let next = self.next_seq.unwrap_or(seq);
        let distance = seq.wrapping_sub(next) as i32;
        if distance < 0 {
            sound.late.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if restart {
            sound.ring.reset();
            self.decoder.reset();
        } else if distance as u32 > CONCEAL_SLOTS {
            self.decoder.reset();
        } else if distance > 0 {
            let mut missing = next;
            while missing != seq {
                let slots = seq.wrapping_sub(missing).min(2);
                let frames = slots as usize * FRAME;
                self.decoder.conceal(frames, &mut self.pcm[..]);
                self.insert_slots(missing, frames, &sound.ring);
                missing = missing.wrapping_add(slots);
            }
            sound.concealed.fetch_add(distance as u64, Ordering::Relaxed);
        }

        let mut accepted = 0;
        let mut at = seq;
        for &(packet, slots) in &entries[..count] {
            match self.decoder.decode(packet, &mut self.pcm[..]) {
                Ok(frames) => accepted += self.insert_slots(at, frames, &sound.ring),
                Err(_) => {
                    sound.bad.fetch_add(1, Ordering::Relaxed);
                    self.decoder.reset();
                }
            }
            at = at.wrapping_add(slots);
        }
        self.next_seq = Some(at);
        sound.frames.fetch_add(accepted, Ordering::Release);
        if restart {
            sound.restarts.fetch_add(1, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;
    use makepad_teamtalk::wire::MAX_FRAME;

    const T0: u64 = 5_000_000_000;
    const TEN_MS: u64 = 10_000_000;

    #[test]
    fn a_payload_round_trips_and_a_bad_one_is_refused() {
        let started = std::time::Instant::now();
        let mut out = Vec::with_capacity(MAX_PLAINTEXT - VOICE_HEADER);
        for (lengths, table, fills_datagram) in [
            (&[254, 255, 256, 0][..], &[254, 255, 0, 255, 1, 0][..], false),
            (&[600], &[255, 255, 90], false),
            (&[PACKET_CAP / 2; 2 * PER_DATAGRAM], &[255, 32, 255, 32, 255, 32, 255, 32], true),
            (&[PACKET_CAP; PER_DATAGRAM], &[255, 255, 65, 255, 255, 65], true),
            (&[PER_DATAGRAM * PACKET_CAP], &[255, 255, 255, 255, 130], false),
            (&[0; 8], &[0; 8], false),
        ] {
            let packets: Vec<_> = lengths.iter().enumerate().map(|(i, &len)| vec![i as u8; len]).collect();
            let packets: Vec<_> = packets.iter().map(Vec::as_slice).collect();
            write_payload(&packets, &mut out);
            assert_eq!(&out[..2], &[2, packets.len() as u8]);
            assert_eq!(&out[2..2 + table.len()], table, "length table for {lengths:?}");
            assert!(read_payload(&out).unwrap().eq(packets), "packet boundaries for {lengths:?}");
            assert!(out.len() + VOICE_HEADER <= MAX_PLAINTEXT);
            assert_eq!(out.len() + VOICE_HEADER == MAX_PLAINTEXT, fills_datagram);
        }
        for bad in [
            &[][..], &[2], &[1, 1, 0], &[2, 0], &[2, 9], &[2, 2, 0],
            &[2, 1, 0, 99], &[2, 1, 2, 99], &[2, 1, 255, 255], &[2, 1, 255, 0, 99],
        ] {
            assert!(read_payload(bad).is_none(), "refuse {bad:?}");
        }
        eprintln!("6 lacing tables round-tripped, 10 malformed payloads refused, full plaintext {} B in {:?}",
            MAX_PLAINTEXT, started.elapsed());
    }

    fn tone(rate: u32, frames: usize) -> Vec<i16> {
        let mut pcm = Vec::with_capacity(2 * frames);
        for i in 0..frames {
            for hz in [440.0, 660.0] {
                let phase = TAU * hz * i as f64 / f64::from(rate);
                pcm.push((phase.sin() * 0.2512 * 32768.0) as i16);
            }
        }
        pcm
    }

    #[test]
    fn capture_time_is_the_first_sample_completed() {
        let started = std::time::Instant::now();
        let mut encoder = ShareStreamEncoder::new();
        let mut out = VecDeque::new();
        let group = PER_DATAGRAM * PACKET;
        let anchor = 1_000_000_000;
        let mut pcm = tone(RATE, 2 * group);
        // Leave the unity-rate resampler's two delayed input samples silent.
        pcm[4 * group - 4..].fill(0);
        encoder.push(RATE, 0, anchor, &pcm, 1, 0, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].seq, out[0].capture_us, out[0].restart), (0, 997_500, true));
        assert_eq!((out[1].seq, out[1].capture_us, out[1].restart), (4, 1_037_500, false));
        assert!(out[1].payloads[1..].iter().all(Vec::is_empty), "only the selected rung owns a payload");

        encoder.push(RATE, 0, anchor + 8 * TEN_MS, &vec![0; 4 * group], 1, 0, &mut out);
        assert_eq!(out.len(), 2, "both fully silent groups are suppressed");
        assert_eq!(encoder.stats().silent, 2);
        encoder.push(RATE, 0, anchor + 16 * TEN_MS, &pcm[..2 * group], 1, 0, &mut out);
        assert_eq!((out[2].seq, out[2].capture_us, out[2].restart), (16, 1_157_500, true));
        encoder.push(RATE, 1, 0, &pcm[..2 * group], 1, 0, &mut out);
        assert_eq!((out[3].seq, out[3].capture_us, out[3].restart), (20, 0, true));
        encoder.push(RATE, 1, 4 * TEN_MS, &pcm[..2 * (PACKET + 1)], 1, 0, &mut out);
        encoder.push(RATE, 2, anchor + 666, &pcm[..2 * group], 1, 0, &mut out);
        assert_eq!((out[4].seq, out[4].capture_us, out[4].restart), (26, 997_500, true),
            "a generation drops the open group and capture time rounds down");
        eprintln!("capture times {:?} us in {:?}", out.iter().map(|p| p.capture_us).collect::<Vec<_>>(), started.elapsed());
    }

    #[test]
    fn every_datagram_fits_across_re_anchors() {
        let started = std::time::Instant::now();
        let mut encoder = ShareStreamEncoder::new();
        let mut out = VecDeque::new();
        let mut pcm = tone(RATE, 8 * PACKET);
        // Independent full-band noise samples in both channels over the 440/660 Hz tone.
        let mut seed = 0x6b8f_e037u32;
        for s in &mut pcm {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *s += ((seed >> 16) as i16) / 2;
        }
        let mut clock = T0;
        for (i, samples) in pcm.chunks_exact(2 * PACKET).enumerate() {
            if i == 1 || i == 4 {
                clock += 2 * REANCHOR_NS;
            }
            let mask = if [1, 4, 6].contains(&i) { (1 << RUNGS) - 1 } else { 0 };
            encoder.push(RATE, 0, clock + i as u64 * 2 * TEN_MS, samples, mask, 0, &mut out);
        }
        assert_eq!(encoder.stats().re_anchors, 2);
        assert_eq!(out.len(), 3, "discard the interrupted groups starting at slots 0 and 6");
        let mut largest = 0;
        for (p, expected) in out.iter().zip([(2, true), (8, true), (12, false)]) {
            assert_eq!((p.seq, p.restart), expected);
            for (rung, payload) in p.payloads.iter().enumerate() {
                let plaintext = payload.len() + VOICE_HEADER;
                largest = largest.max(plaintext);
                assert!(plaintext <= MAX_PLAINTEXT, "{plaintext} bytes at slot {}", p.seq);
                let packets: Vec<_> = read_payload(payload).unwrap().collect();
                assert_eq!(packets.len(), PER_DATAGRAM, "mask stays latched through the group");
                for packet in packets {
                    assert_eq!(packet[0], 0xfc, "20 ms full-band stereo CELT");
                    assert_eq!(packet.len(), [120, 160, 240, 320][rung], "exact rung CBR");
                    assert!(packet.len() <= PACKET_CAP);
                }
            }
        }
        eprintln!("2 re-anchors, 3 groups, packets 120/160/240/320 B, largest plaintext {largest} B in {:?}", started.elapsed());
    }

    fn stream_groups(groups: usize, mask: u8) -> VecDeque<StreamPacket> {
        let mut out = VecDeque::new();
        ShareStreamEncoder::new().push(RATE, 0, T0, &tone(RATE, groups * PER_DATAGRAM * PACKET), mask, 0, &mut out);
        assert_eq!(out.len(), groups, "continuous tone fills every group");
        out
    }

    // Read completed slots promptly so a test stream can exceed one ring's window.
    fn drain_slots(sound: &ShareSound, slots: &mut Vec<Option<Vec<i16>>>, end: usize) {
        use makepad_teamtalk::jitter::Take;
        let mut buf = [0.0; MAX_FRAME];
        for seq in slots.len()..end {
            let pcm = match sound.ring.take(seq as u32, &mut buf) {
                Take::Audio(n) => {
                    assert_eq!(n, 2 * FRAME);
                    Some(buf[..n].iter().map(|&s| (s * 32767.0).round() as i16).collect())
                }
                Take::Missing => None,
                Take::Silence(_) => panic!("stream slots carry decoded stereo PCM"),
            };
            slots.push(pcm);
        }
        sound.ring.publish_read_seq(end as u32);
    }

    fn receive_groups(groups: &VecDeque<StreamPacket>, rung: impl Fn(usize) -> Option<usize>)
        -> (Vec<Option<Vec<i16>>>, ShareSoundCounts) {
        let mut decoder = ShareSoundDecoder::new();
        let sound = ShareSound::default();
        let mut slots = Vec::new();
        for (i, p) in groups.iter().enumerate() {
            if let Some(r) = rung(i) {
                decoder.receive(p.seq, p.restart, &p.payloads[r], &sound);
                drain_slots(&sound, &mut slots, (p.seq + GROUP_SLOTS) as usize);
            }
        }
        (slots, sound.counts())
    }

    #[test]
    fn slots_are_the_decoders_output_cut_at_480() {
        let started = std::time::Instant::now();
        let mut groups = stream_groups(3, 1);
        let (slots, counts) = receive_groups(&groups, |_| Some(0));
        let mut direct = Decoder::new(Channels::Stereo);
        let mut pcm = [0.0; 2 * PACKET];
        let mut seq = 0;
        for group in &groups {
            for packet in read_payload(&group.payloads[0]).unwrap() {
                assert_eq!(direct.decode(packet, &mut pcm).unwrap(), PACKET);
                for frame in pcm.chunks_exact(2 * FRAME) {
                    let expected: Vec<_> = frame.iter().map(|s| (s * 32768.0).round() as i16).collect();
                    assert_eq!(slots[seq].as_ref(), Some(&expected), "PCM in slot {seq}");
                    seq += 1;
                }
            }
        }
        assert_eq!((seq, counts.frames, counts.restarts, counts.bad, counts.late), (12, 12, 1, 0, 0));

        // Code 2 with two 10 ms frames but no size table: duration passes, decode fails.
        let first = read_payload(&groups[0].payloads[0]).unwrap().next().unwrap().to_vec();
        write_payload(&[&first, &[0xf6]], &mut groups[0].payloads[0]);
        let (recovered, errors) = receive_groups(&groups, |_| Some(0));
        let (fresh, _) = receive_groups(&groups, |i| (i >= 1).then_some(0));
        assert_eq!((errors.frames, errors.bad, errors.late), (10, 1, 0));
        assert_eq!(recovered[..2], slots[..2]);
        assert!(recovered[2..4].iter().all(Option::is_none));
        assert_eq!(recovered[4..], fresh[4..], "decoder resets after a corrupt packet");
        eprintln!("{} sample-exact slots, {} accepted and {} bad with corruption in {:?}",
            counts.frames, errors.frames, errors.bad, started.elapsed());
    }

    // Stereo RMS in units of the i16 full scale.
    fn rms(slots: &[Option<Vec<i16>>]) -> f64 {
        let power: f64 = slots.iter().flat_map(|s| s.as_ref().unwrap()).map(|&s| {
            (f64::from(s) / 32768.0).powi(2)
        }).sum();
        (power / (slots.len() * 2 * FRAME) as f64).sqrt()
    }

    #[test]
    fn a_lost_datagram_is_concealed_by_the_decoder() {
        let started = std::time::Instant::now();
        let groups = stream_groups(12, 1);
        let (slots, counts) = receive_groups(&groups, |i| (i != 5).then_some(0));
        assert_eq!(slots.len(), 48);
        assert!(slots.iter().all(Option::is_some), "all 48 slots reached the ring");
        assert_eq!((counts.frames, counts.concealed, counts.restarts, counts.bad, counts.late), (44, 4, 1, 0, 0));
        let levels: Vec<_> = (19..=24).map(|i| rms(&slots[i..=i])).collect();
        let mut worst = 0.0f64;
        for &level in &levels[1..5] {
            for neighbour in [levels[0], levels[5]] {
                let db = 20.0 * (level / neighbour).log10();
                assert!(db.is_finite());
                worst = worst.max(db.abs());
            }
        }
        eprintln!("48 slots, {} concealed, neighbour/PLC/neighbour RMS {levels:.5?}, worst {worst:.3} dB in {:?}",
            counts.concealed, started.elapsed());
        assert!(worst <= 6.0, "each concealed slot is within 6 dB of its neighbours");
    }

    #[test]
    fn a_long_gap_resets_and_leaves_the_ring_empty_there() {
        let started = std::time::Instant::now();
        let groups = stream_groups(12, 1);
        let (slots, counts) = receive_groups(&groups, |i| (!(4..8).contains(&i)).then_some(0));
        let (fresh, _) = receive_groups(&groups, |i| (i >= 8).then_some(0));
        assert!(slots[..16].iter().all(Option::is_some));
        assert!(slots[16..32].iter().all(Option::is_none));
        assert!(slots[32..].iter().all(Option::is_some));
        assert_eq!(slots[32..], fresh[32..], "post-gap PCM matches a reset decoder");
        assert_eq!((counts.frames, counts.concealed, counts.bad, counts.late), (32, 0, 0, 0));
        // Alternate packet durations/groupings can leave an odd number of missing slots.
        let mut boundary = Vec::new();
        for gap in [9, 10, 11] {
            let mut decoder = ShareSoundDecoder::new();
            let sound = ShareSound::default();
            decoder.receive(0, true, &groups[0].payloads[0], &sound);
            decoder.receive(4 + gap, false, &groups[1].payloads[0], &sound);
            let mut slots = Vec::new();
            drain_slots(&sound, &mut slots, (8 + gap) as usize);
            let concealed = sound.counts().concealed;
            assert_eq!(concealed, if gap <= 10 { u64::from(gap) } else { 0 });
            assert!(slots[4..4 + gap as usize].iter().all(|s| s.is_some() == (gap <= 10)));
            boundary.push(concealed);
        }
        eprintln!("16 empty slots, {} concealed, {} real, 16 sample-exact after reset; gaps 9/10/11 concealed {boundary:?} in {:?}",
            counts.concealed, counts.frames, started.elapsed());
    }

    #[test]
    fn an_old_datagram_is_late_and_harmless() {
        let started = std::time::Instant::now();
        let groups = stream_groups(4, 1);
        let (reference, clean) = receive_groups(&groups, |i| (i != 1).then_some(0));
        let sound = ShareSound::default();
        let mut decoder = ShareSoundDecoder::new();
        for i in [0, 2] {
            let p = &groups[i];
            decoder.receive(p.seq, p.restart, &p.payloads[0], &sound);
        }
        let newest = sound.ring.newest_seq();
        let counts = sound.counts();
        // Delayed restarts for concealed slots and for the first real slots.
        for i in [1, 0] {
            decoder.receive(groups[i].seq, true, &groups[i].payloads[0], &sound);
        }
        decoder.receive(groups[3].seq, true, &[2, 2, 0], &sound);
        // Even a valid first packet may not reset the ring if a later duration is bad.
        let first = read_payload(&groups[3].payloads[0]).unwrap().next().unwrap();
        let mut payload = Vec::new();
        for invalid in [&[][..], &[0xe4], &[0xfd]] {
            write_payload(&[first, invalid], &mut payload);
            decoder.receive(groups[3].seq, true, &payload, &sound);
        }
        assert_eq!(sound.ring.newest_seq(), newest);
        assert_eq!(sound.counts(), ShareSoundCounts { late: 2, bad: 4, ..counts });
        decoder.receive(groups[3].seq, false, &groups[3].payloads[0], &sound);
        let mut actual = Vec::new();
        drain_slots(&sound, &mut actual, reference.len());
        assert_eq!(actual, reference, "old and malformed arrivals leave buffered and future PCM sample-exact");
        assert_eq!((sound.counts().frames, sound.counts().concealed), (clean.frames, 4));
        eprintln!("late=2 bad=4 concealed=4, retained {} slots in {:?}", actual.len(), started.elapsed());
    }

    #[test]
    fn a_rung_switch_settles_within_five_frames() {
        let started = std::time::Instant::now();
        let groups = stream_groups(15, 1 | (1 << 3));
        let rung = |i| if (5..10).contains(&i) { 3 } else { 0 };
        let (switched, counts) = receive_groups(&groups, |i| Some(rung(i)));
        let (low, _) = receive_groups(&groups, |_| Some(0));
        let (high, _) = receive_groups(&groups, |_| Some(3));
        assert!(switched.iter().all(Option::is_some));
        assert_eq!((counts.frames, counts.restarts, counts.bad, counts.late), (60, 1, 0, 0));
        let mut peaks = [0.0f64; 3];
        let mut settled = [0.0f64; 3];
        for (packet, slots) in switched.chunks_exact(2).enumerate() {
            let reference = if rung(packet / 2) == 0 { &low } else { &high };
            let db = 20.0 * (rms(slots) / rms(&reference[2 * packet..2 * packet + 2])).log10();
            assert!(db.is_finite());
            let section = packet / 10;
            peaks[section] = peaks[section].max(db);
            if packet % 10 >= 4 {
                settled[section] = settled[section].max(db.abs());
            }
        }
        eprintln!("{} slots, 0/3/0 peak excess {peaks:.3?} dB, worst from packet five {settled:.3?} dB in {:?}",
            counts.frames, started.elapsed());
        assert!(peaks.iter().all(|&db| db <= 6.0), "no packet exceeds its reference by over 6 dB");
        assert!(settled.iter().all(|&db| db <= 1.0), "from each fifth packet RMS is within 1 dB");
    }

    #[test]
    fn a_rung_entering_the_mask_joins_without_a_blast() {
        const HOLD: usize = 4; // Groups per rung, two packets per group.
        let rung = |group| usize::from((HOLD..2 * HOLD).contains(&group));
        let group_frames = PER_DATAGRAM * PACKET;
        let pcm = tone(RATE, 3 * HOLD * group_frames);
        let mut encoder = ShareStreamEncoder::new();
        let mut groups = VecDeque::new();
        for (i, samples) in pcm.chunks_exact(2 * group_frames).enumerate() {
            let t_ns = sample_time_ns(T0, (i * group_frames) as u64, RATE) as u64;
            encoder.push(RATE, 0, t_ns, samples, 1 << rung(i), 0, &mut groups);
        }
        assert_eq!(groups.len(), 3 * HOLD);
        let (switched, counts) = receive_groups(&groups, |i| Some(rung(i)));
        assert_eq!((counts.restarts, counts.bad, counts.concealed), (1, 0, 0));
        let steady = stream_groups(3 * HOLD, 0b11);
        for group in [HOLD, 2 * HOLD] {
            let entered = rung(group);
            let (reference, _) = receive_groups(&steady, |_| Some(entered));
            let first = group * GROUP_SLOTS as usize;
            let overlap_energy = |slots: &[Option<Vec<i16>>]| -> f64 {
                slots[first].as_ref().unwrap()[..2 * LOOKAHEAD].iter()
                    .map(|&s| f64::from(s).powi(2)).sum()
            };
            let overlap_db = 10.0 * (overlap_energy(&switched) / overlap_energy(&reference)).log10();
            assert!(overlap_db.abs() <= 6.0, "rung {entered}, first {LOOKAHEAD} frames: {overlap_db} dB");
            let packet_db: [f64; HOLD * PER_DATAGRAM] = std::array::from_fn(|i| {
                let at = first + i * (PACKET / FRAME);
                let slots = at..at + PACKET / FRAME;
                20.0 * (rms(&switched[slots.clone()]) / rms(&reference[slots])).log10()
            });
            assert!(packet_db.iter().all(|&db| db.is_finite() && db <= 3.0),
                "rung {entered}, packet RMS excess in dB: {packet_db:?}");
            assert!(packet_db[4].abs() <= 1.0, "rung {entered}, fifth packet: {} dB", packet_db[4]);
            eprintln!("enter rung {entered}: overlap {overlap_db:+.3} dB, packets {packet_db:+.3?} dB");
        }
    }

    #[test]
    fn a_late_join_fades_in_and_never_blasts() {
        let started = std::time::Instant::now();
        let join = 10;
        let mut groups = VecDeque::new();
        let frames = 16 * PER_DATAGRAM * PACKET;
        let peak = 10.0f64.powf(-6.0 / 20.0) * 32768.0;
        let pcm: Vec<_> = (0..frames).flat_map(|i| [440.0, 660.0].map(|hz| {
            (peak * (TAU * hz * i as f64 / f64::from(RATE)).sin()) as i16
        })).collect();
        ShareStreamEncoder::new().push(RATE, 0, T0, &pcm, 1 << 1, 0, &mut groups);
        let (full, _) = receive_groups(&groups, |_| Some(1));
        let (joined, counts) = receive_groups(&groups, |i| (i >= join).then_some(1));
        let first = join * GROUP_SLOTS as usize;
        assert_eq!(counts.frames, 24);
        let mut levels = Vec::new();
        for i in first..joined.len() {
            levels.push(20.0 * (rms(&joined[i..=i]) / rms(&full[i..=i])).log10());
        }
        let settled = levels[10..].iter().map(|db| db.abs()).fold(0.0f64, f64::max);
        eprintln!("join at group {join}, {} slots, slot RMS relative to full {levels:.3?} dB, worst from packet six {settled:.3} dB in {:?}",
            counts.frames, started.elapsed());
        assert!(levels.iter().all(|&db| db <= 1.0), "no slot exceeds the full run by more than 1 dB");
        assert!(levels[10..].iter().all(|db| db.abs() <= 1.0), "from packet six each slot is within 1 dB");
    }

    #[test]
    fn any_count_decodes_the_same() {
        let started = std::time::Instant::now();
        let streams = [FrameSize::Ms10, FrameSize::Ms20].map(|frame| {
            let mut encoder = Encoder::new(EncoderConfig {
                channels: Channels::Stereo, bandwidth: Bandwidth::Full, frame, bitrate: 64_000,
            });
            let frames = frame as usize;
            tone(RATE, 8 * frames).chunks_exact(2 * frames).map(|pcm| {
                let pcm: Vec<_> = pcm.iter().map(|&s| f32::from(s) / 32768.0).collect();
                let mut packet = vec![0; PACKET_CAP];
                let n = encoder.encode(&pcm, &mut packet);
                packet.truncate(n);
                packet
            }).collect::<Vec<_>>()
        });
        for (label, sources, expected_slots) in [
            ("10 ms", [0usize; 8], 8), ("20 ms", [1; 8], 16), ("mixed", [0, 1, 0, 1, 0, 1, 0, 1], 12),
        ] {
            let packets: Vec<_> = sources.iter().enumerate().map(|(i, &r)| streams[r][i].as_slice()).collect();
            let mut reference = None;
            for counts in [&[1; 8][..], &[2; 4], &[4; 2], &[4, 1, 2, 1]] {
                let sound = ShareSound::default();
                let mut decoder = ShareSoundDecoder::new();
                let mut payload = Vec::new();
                let mut seq = 0;
                let mut offset = 0;
                for &count in counts {
                    let group = &packets[offset..offset + count];
                    write_payload(group, &mut payload);
                    decoder.receive(seq, seq == 0, &payload, &sound);
                    seq += group.iter().map(|p| packet::duration(p).unwrap() / FRAME as u32).sum::<u32>();
                    offset += count;
                }
                assert_eq!(seq, expected_slots);
                let mut slots = Vec::new();
                drain_slots(&sound, &mut slots, seq as usize);
                assert!(slots.iter().all(Option::is_some));
                let received = sound.counts();
                assert_eq!((received.frames, received.bad, received.restarts), (u64::from(seq), 0, 1));
                if let Some(expected) = &reference {
                    assert_eq!(&slots, expected, "{label} PCM with packet counts {counts:?}");
                } else {
                    reference = Some(slots);
                }
            }
            eprintln!("{label}: counts 1/2/4 and 4+1+2+1 filled {expected_slots} identical slots");
        }
        eprintln!("regrouping in {:?}", started.elapsed());
    }

    #[test]
    fn a_stereo_tone_round_trips_at_every_rung() {
        let started = std::time::Instant::now();
        let groups = stream_groups(4, (1 << RUNGS) - 1);
        let mut results = Vec::new();
        for rung in 0..RUNGS {
            let (slots, counts) = receive_groups(&groups, |_| Some(rung));
            assert_eq!((counts.bad, counts.late), (0, 0));
            // Ten settled slots are 100 ms: exactly 44 and 66 cycles, so the two
            // fitted tones are orthogonal regardless of the resampler's phase delay.
            let mut channels = [Vec::new(), Vec::new()];
            for slot in &slots[5..15] {
                for lr in slot.as_ref().unwrap().chunks_exact(2) {
                    channels[0].push(lr[0]);
                    channels[1].push(lr[1]);
                }
            }
            let energy = channels.map(|samples| [440.0, 660.0].map(|hz| tone_energies(&samples, hz).0));
            let input = (10 * FRAME) as f64 * (0.2512f64 * 32768.0).powi(2) / 2.0;
            let db = |ratio: f64| 10.0 * ratio.log10();
            let level = [db(energy[0][0] / input), db(energy[1][1] / input)];
            let separation = [db(energy[0][0] / energy[1][0]), db(energy[1][1] / energy[0][1])];
            eprintln!("rung {rung}: levels L/R {:+.3}/{:+.3} dB, separation 440/660 {:.2}/{:.2} dB",
                level[0], level[1], separation[0], separation[1]);
            results.push((level, separation));
        }
        for (rung, (level, separation)) in results.iter().enumerate() {
            assert!(level.iter().all(|db| db.abs() <= 1.0), "rung {rung} levels {level:?} dB");
            assert!(separation.iter().all(|&db| db >= 30.0), "rung {rung} separation {separation:?} dB");
        }
        eprintln!("stereo tone at four rungs in {:?}", started.elapsed());
    }

    #[test]
    fn silence_sends_nothing_and_the_next_sound_restarts_both_ends() {
        let started = std::time::Instant::now();
        let mask = (1 << RUNGS) - 1;
        let group = PER_DATAGRAM * PACKET;
        let mut encoder = ShareStreamEncoder::new();
        let mut out = VecDeque::new();
        let mut pcm = tone(RATE, group);
        pcm[2 * group - 4..].fill(0); // Also drain the resampler before the silent second.
        encoder.push(RATE, 0, T0, &pcm, mask, 0, &mut out);
        encoder.push(RATE, 0, T0 + 4 * TEN_MS, &vec![0; 2 * RATE as usize], mask, 12, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(encoder.stats().silent, 25);

        // A mixed group must keep its quiet first packet on a fresh encoder.
        pcm[..2 * PACKET].fill(0);
        encoder.push(RATE, 0, T0 + 104 * TEN_MS, &pcm, mask, 12, &mut out);
        let mut fresh = VecDeque::new();
        ShareStreamEncoder::new().push(RATE, 0, T0, &pcm, mask, 12, &mut fresh);
        assert_eq!(out.len(), 2);
        let resumed = &out[1];
        assert_eq!((resumed.seq, resumed.restart), (104, true));
        assert_eq!(resumed.payloads, fresh[0].payloads, "every rung starts from the fresh encoder's state");

        let sound = ShareSound::default();
        let mut decoder = ShareSoundDecoder::new();
        decoder.receive(0, true, &out[0].payloads[0], &sound);
        decoder.receive(resumed.seq, resumed.restart, &resumed.payloads[0], &sound);
        let (expected, _) = receive_groups(&fresh, |_| Some(0));
        let mut slots = Vec::new();
        drain_slots(&sound, &mut slots, 108);
        assert!(slots[..104].iter().all(Option::is_none), "restart discards pre-silence slots");
        assert_eq!(&slots[104..], &expected, "the restarted decoder matches a fresh one");
        let counts = sound.counts();
        assert_eq!((counts.restarts, counts.frames, counts.concealed, counts.bad), (2, 8, 0, 0));
        eprintln!("25 suppressed groups, restart at {}, 8 identical packets across 4 rungs, {} receiver restarts in {:?}",
            resumed.seq, counts.restarts, started.elapsed());
    }

    fn insert_group(decoder: &mut ShareSoundDecoder, sound: &ShareSound, group: &StreamPacket) {
        let before = sound.counts().frames;
        decoder.receive(group.seq, group.restart, &group.payloads[1], sound);
        assert_eq!(sound.counts().frames - before, u64::from(GROUP_SLOTS), "four slots fit the reader's window");
    }

    #[test]
    fn the_speaker_adds_onto_the_call_and_swaps_off_the_audio_thread() {
        use makepad_teamtalk::jitter::{Playout, PlayoutConfig};

        let rate = f64::from(RATE);
        let (mut speaker, mut control) = share_speaker();
        let mut idle = [0.25; FRAME];
        speaker.add_planar(rate, FRAME, 1, &mut idle);
        assert_eq!(idle, [0.25; FRAME], "an unattached speaker preserves the call");
        assert_eq!(control.level(), 0.0, "an unattached speaker has zero share level");

        let sound = ShareSound::default();
        let reference_sound = ShareSound::default();
        let mut decoder = ShareSoundDecoder::new();
        let mut reference_decoder = ShareSoundDecoder::new();
        for group in stream_groups(8, 1 << 1) {
            insert_group(&mut decoder, &sound, &group);
            insert_group(&mut reference_decoder, &reference_sound, &group);
        }
        let ring = sound.ring;
        let mut reference = Playout::new(PlayoutConfig {
            channels: 2, default_frame: 960, start_target: TARGET_MIN, min_target: TARGET_MIN, max_target: TARGET_MAX,
        });
        control.play(ring.clone());
        let mut expected_peak = 0.0f32;
        // Warm the adaptive rate to its steady nudge before comparing a two-pass block
        // to one uninterrupted reference render. Playout samples its rate on each call.
        for (channels, frames, call) in [(2, 960, 0.25), (1, 960, 0.25), (2, 960, 0.9),
            (2, 960, -0.9), (3, 1500, 0.25)] {
            let mut mix = vec![call; frames * channels];
            let mut stereo = vec![0.0; frames * 2];
            let nudge = reference.nudge();
            reference.render_interleaved(&reference_sound.ring, rate, &mut stereo);
            if frames == 1500 {
                eprintln!("1,500-frame speaker reference nudge {nudge} -> {}", reference.nudge());
                assert_eq!(reference.nudge(), nudge, "the comparison needs a steady rate");
            }
            speaker.add_planar(rate, frames, channels, &mut mix);
            for (i, lr) in stereo.chunks_exact(2).enumerate() {
                let first = if channels == 1 { (lr[0] + lr[1]) * 0.5 } else { lr[0] };
                assert_eq!(mix[i], (call + first).clamp(-1.0, 1.0), "first channel at frame {i} of {frames}");
                if channels > 1 {
                    assert_eq!(mix[frames + i], (call + lr[1]).clamp(-1.0, 1.0), "right channel at frame {i} of {frames}");
                }
            }
            if channels > 2 {
                assert!(mix[2 * frames..].iter().all(|&s| s == call), "extra device channels keep the call alone");
            }
            if call.abs() == 0.9 {
                assert!(mix.contains(&call.signum()), "the loud peaks reach the rail on a {call} call mix");
            }
            let rms = (stereo.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / stereo.len() as f64).sqrt();
            assert!((f64::from(control.level()) - rms).abs() < 1e-6, "meter covers only share audio across all {frames} frames");
            expected_peak = expected_peak.max(control.level());
        }

        // A switch requested during a block waits for the next UI tick.
        let ring_b = Arc::new(JitterRing::new());
        speaker.port.with(|_| control.play(ring_b));
        let mut continuing = idle;
        speaker.add_planar(rate, FRAME, 1, &mut continuing);
        assert!(control.level() > 0.0, "the old ring keeps playing while the switch is pending");
        expected_peak = expected_peak.max(control.level());
        assert_eq!(Arc::strong_count(&ring), 2, "the callback returns the old ring without dropping its reference");
        control.tick();
        assert_eq!(Arc::strong_count(&ring), 1, "the UI tick drops the replaced playing reference");
        speaker.add_planar(rate, FRAME, 1, &mut idle);
        assert_eq!(idle, [0.25; FRAME], "an empty replacement ring adds nothing");
        assert_eq!(control.level(), 0.0, "an empty replacement clears the share level");
        assert_eq!(control.take_peak_level(), expected_peak, "an empty replacement preserves the loudest block");

        control.play(ring.clone());
        speaker.add_planar(rate, FRAME, 1, &mut idle);
        assert!(control.level() > 0.0, "the reattached ring sounds before stop");
        let sounding_rms = control.level();
        control.stop();
        let before = idle;
        speaker.add_planar(rate, FRAME, 1, &mut idle);
        assert_eq!(idle, before, "stop preserves every sample of the call");
        assert_eq!(control.level(), 0.0, "stop clears the sounding level on the next block");
        assert_eq!(control.take_peak_level(), sounding_rms, "stop preserves the sounding block's RMS");
        assert_eq!(control.take_peak_level(), 0.0, "a second read starts with an empty interval");
    }

    #[test]
    fn a_big_target_rise_restarts_and_a_small_one_grows_without_a_gap() {
        let (mut speaker, mut control) = share_speaker();
        let sound = ShareSound::default();
        let mut decoder = ShareSoundDecoder::new();
        let mut packets = stream_groups(6, 1 << 1);
        for packet in packets.drain(..2) { insert_group(&mut decoder, &sound, &packet); }
        control.play(sound.ring.clone());
        let mut block = [0.0; FRAME];
        speaker.add_planar(f64::from(RATE), FRAME, 1, &mut block);
        assert!(control.level() > 0.0, "two four-slot groups meet the six-slot prefill");

        control.set_target(10);
        let mut zeros = 0;
        for packet in packets {
            insert_group(&mut decoder, &sound, &packet);
            for _ in 0..GROUP_SLOTS {
                block.fill(0.0);
                speaker.add_planar(f64::from(RATE), FRAME, 1, &mut block);
                for sample in block {
                    zeros = if sample == 0.0 { zeros + 1 } else { 0 };
                    assert!(zeros <= 48, "a four-frame rise keeps sounding across callback boundaries");
                }
            }
        }
        assert_eq!(control.resets(), 0, "a four-frame rise grows the buffer without a restart");
        speaker.port.with(|p| {
            assert_eq!(p.playout.min_target(), 10, "the small target rise lifts the playout floor");
            assert!(p.playout.nudge() < 0.0, "the rate nudge slows playback to build delay");
        });
        control.set_target(24);
        block.fill(0.0);
        speaker.add_planar(f64::from(RATE), FRAME, 1, &mut block);
        assert_eq!(control.resets(), 1, "the fourteen-frame rise restarts playout once");
        assert!(block.iter().all(|&s| s == 0.0), "the big rise waits for its new prefill");
        control.set_target(100);
        speaker.add_planar(f64::from(RATE), FRAME, 1, &mut block);
        speaker.port.with(|p| assert_eq!(p.playout.min_target(), 26, "the maximum target is twenty-six frames"));
        control.set_target(0);
        speaker.add_planar(f64::from(RATE), FRAME, 1, &mut block);
        assert_eq!(control.resets(), 1, "24 to 26 and lowering the target add no restart");
        speaker.port.with(|p| assert_eq!(p.playout.min_target(), 6, "a fall lowers the floor to six frames"));
    }

    #[test]
    fn lost_sound_datagrams_are_concealed_without_drift() {
        let packets = stream_groups(25, 1 << 1);
        let sound = ShareSound::default();
        let mut decoder = ShareSoundDecoder::new();
        let (mut speaker, mut control) = share_speaker();
        control.play(sound.ring.clone());
        let mut zeros = 0;
        // Buffer two groups ahead so the successor can conceal a missing group before playout.
        for group in packets.iter().take(2) { insert_group(&mut decoder, &sound, group); }
        for i in 0..packets.len() {
            if let Some(next) = packets.get(i + 2) {
                if (i + 2) % 5 != 3 {
                    insert_group(&mut decoder, &sound, next);
                }
            }
            const FRAMES: usize = PER_DATAGRAM * PACKET;
            let mut block = [0.0; 2 * FRAMES];
            speaker.add_planar(f64::from(RATE), FRAMES, 2, &mut block);
            let (left, right) = block.split_at(FRAMES);
            for (&l, &r) in left.iter().zip(right) {
                assert!(l.is_finite() && r.is_finite(), "both channels stay finite through packet loss");
                zeros = if l == 0.0 && r == 0.0 { zeros + 1 } else { 0 };
                assert!(zeros <= 2 * FRAME, "a gap across callbacks stays within twenty milliseconds");
            }
        }
        assert_eq!(sound.counts().concealed, 20, "five lost groups conceal four slots apiece");
        assert_eq!(sound.ring.synced_read_seq(), Some(100), "the reader consumed the final frame of the second");
    }

    #[test]
    fn arrival_base_is_the_least_delay_over_two_seconds() {
        let sound = ShareSound::default();
        let packet = stream_groups(1, 1 << 1).pop_front().unwrap();
        let payload = &packet.payloads[1];
        assert_eq!(sound.arrival_base_us(), None, "an empty window has no clock estimate");
        for (now, delay, expected) in [(100_000, 50_000, 50_000), (200_000, 30_000, 30_000),
            (900_000, 40_000, 30_000), (1_000_000, 60_000, 30_000), (2_000_000, 60_000, 60_000)] {
            assert!(sound.arrive(now, now - delay, payload));
            assert_eq!(sound.arrival_base_us(), Some(expected), "arrival at {now} retains the lesser of both seconds");
        }
        assert!(!sound.arrive(3_000_000, 3_000_000, &payload[..payload.len() - 1]));
        assert_eq!(sound.arrival_base_us(), Some(60_000), "a malformed packet neither rotates nor lowers the estimate");
        assert!(sound.arrive(5_000_000, 4_900_000, payload));
        assert_eq!(sound.arrival_base_us(), Some(100_000), "a multi-second gap expires both buckets");
        assert!(sound.arrive(5_000_001, 5_000_021, payload));
        assert_eq!(sound.arrival_base_us(), Some(-20), "a remote clock ahead yields a signed offset");
    }

    // Solve the two normal equations for a*sin + b*cos over this exact sample window.
    // Its squared norm is its dot product with the data, since the residual is orthogonal.
    fn tone_energies(samples: &[i16], hz: f64) -> (f64, f64) {
        let (mut ss, mut sc, mut cc) = (0.0, 0.0, 0.0);
        let (mut sy, mut cy, mut yy) = (0.0, 0.0, 0.0);
        for (i, &sample) in samples.iter().enumerate() {
            let (s, c) = (TAU * hz * i as f64 / f64::from(RATE)).sin_cos();
            let y = f64::from(sample);
            ss += s * s;
            sc += s * c;
            cc += c * c;
            sy += s * y;
            cy += c * y;
            yy += y * y;
        }
        let det = ss * cc - sc * sc;
        let a = (cc * sy - sc * cy) / det;
        let b = (ss * cy - sc * sy) / det;
        let fitted = a * sy + b * cy;
        (fitted, yy - fitted)
    }

    #[test]
    fn a_refused_payload_leaves_no_arrival() {
        let sound = ShareSound::default();
        for (i, malformed) in [
            &[1, 1, 0][..], &[OPUS_V1, 0], &[OPUS_V1, 9], &[OPUS_V1, 2, 1], &[OPUS_V1, 1, 0, 42],
        ].into_iter().enumerate() {
            assert!(!sound.arrive(100, 42, malformed));
            assert_eq!(sound.counts(), ShareSoundCounts { bad: i as u64 + 1, ..Default::default() });
            assert_eq!(sound.arrival_base_us(), None);
        }
    }

    #[test]
    fn a_new_generation_rate_or_clock_jump_restarts_on_the_records_own_time() {
        let mut encoder = ShareStreamEncoder::new();
        let mut packets = VecDeque::new();
        encoder.push(RATE, 0, T0, &tone(RATE, 12 * FRAME), 1 << 1, 0, &mut packets);
        assert_eq!(packets.len(), 3, "the first 120 ms fill three datagrams");
        packets.clear();

        let changed = T0 + 12 * TEN_MS + 300_000_000;
        encoder.push(44_100, 1, changed, &tone(44_100, 5 * 441), 1 << 1, 0, &mut packets);
        let packet = packets.pop_front().expect("the new generation produces a packet");
        assert!(packet.restart, "a new generation and rate restart playout");
        assert!(packet.capture_us.abs_diff(changed / 1000 - 2_500) <= 1000, "the new generation uses its own time");
        assert_eq!(encoder.stats().re_anchors, 0, "the generation change is distinct from clock drift");

        let jumped = changed + 5 * TEN_MS + 50_000_000;
        let record = tone(44_100, 441);
        for k in 0..8 {
            let time = jumped + k * TEN_MS;
            let time = match k {
                0 => time,
                _ if k % 2 == 1 => time + 5_000_000,
                _ => time - 5_000_000,
            };
            encoder.push(44_100, 1, time, &record, 1 << 1, 0, &mut packets);
            if k == 0 {
                assert_eq!(encoder.stats().re_anchors, 1, "50 ms drift counts one re-anchor");
                assert!(packets.is_empty(), "the jump discards the previous partial stage");
            }
        }
        assert_eq!(encoder.stats().re_anchors, 1, "5 ms record jitter adds no re-anchor");
        assert_eq!(packets.len(), 2, "80 ms after the jump fills two fresh datagrams");
        for (k, packet) in packets.iter().enumerate() {
            assert_eq!(packet.restart, k == 0, "only the first packet after the jump restarts");
            assert!(packet.capture_us.abs_diff(jumped / 1000 - 2_500 + k as u64 * 40_000) <= 1000,
                "packet {k} follows the new record clock through jitter");
            if k > 0 {
                assert!(packet.capture_us.abs_diff(packets[k - 1].capture_us + 40_000) <= 1000,
                    "consecutive packets stay 40 ms apart through jitter");
            }
        }
    }
}
