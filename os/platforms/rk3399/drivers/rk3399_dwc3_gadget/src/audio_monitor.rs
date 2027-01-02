//! Listening to a tapped stream: the samples for the generator's output and for a USB sound card,
//! and the records an app steers both with.
//!
//! The host symbol `mkp_usb_audio_call(op, arg, data, len)` serves the `HUB_*` operations and
//! answers a byte count, or a negative errno; [`MonitorLink`] is the app's side of it.
//!
//! A feed reads its stream at its own cursor and never waits, locks or allocates, so a realtime
//! thread can run it. It starts once enough is buffered, fades out when the stream runs dry, and
//! says how much faster or slower to play so that the two clocks stay together.
use crate::audio_tap::*;
use alloc::sync::Arc;

/// Answers [`HUB_VERSION_1`].
pub const HUB_VERSION: u32 = 0;
pub const HUB_VERSION_1: i64 = 1;
/// Copy a [`StreamInfo`] for each stream: the rear port's and those of `HUB_CAPTURE` and the monitor.
pub const HUB_STREAMS: u32 = 1;
/// Copy frames of the stream numbered by the argument. `data` begins with the cursor (`u64`); a
/// [`ReadHeader`] replaces it, and interleaved `f32` samples follow.
pub const HUB_READ: u32 = 2;
/// Copy an [`AudioDevice`] for each sound card on the front port.
pub const HUB_DEVICES: u32 = 3;
/// Record from the front device numbered by the argument; `data` is the rate (`u32`, 0 for 48 kHz or
/// else the highest). Answers the new stream's id.
pub const HUB_CAPTURE: u32 = 4;
pub const HUB_CAPTURE_STOP: u32 = 5;
/// Play a stream; `data` is a [`MonitorRequest`]. Takes the generator from the app's own waveform.
pub const HUB_MONITOR: u32 = 6;
pub const HUB_MONITOR_STOP: u32 = 7;
/// Fill a [`MonitorStatus`].
pub const HUB_STATUS: u32 = 8;
/// Play the test tone from the generator for three seconds; the argument is its level in mVpp.
pub const HUB_PROBE: u32 = 9;
/// Judge a capture of the test tone: the argument is its sample rate, `data` its `u16` samples.
/// Answers a `Probe*` number of [`MonitorStatus::probe`].
pub const HUB_PROBE_JUDGE: u32 = 10;

/// One signal out of a stream's channels. Sum and difference are halved, so they never clip.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Mix {
    #[default]
    Left = 0,
    Right = 1,
    Sum = 2,
    Difference = 3,
}
impl Mix {
    fn from_wire(b: u8) -> Option<Self> {
        [Self::Left, Self::Right, Self::Sum, Self::Difference].get(usize::from(b)).copied()
    }
    fn of(self, [left, right]: [i32; 2]) -> i32 {
        let (l, r) = (i64::from(left), i64::from(right));
        match self {
            Self::Left => left,
            Self::Right => right,
            Self::Sum => ((l + r) / 2) as i32,
            Self::Difference => ((l - r) / 2) as i32,
        }
    }
}

/// `10^(db/20)` in 16.16 for a level of at most 0 dB, in 1/256 dB. Within 0.03 dB.
fn gain_q16(db_q8: i32) -> i64 {
    if db_q8 <= -96 * 256 {
        return 0;
    }
    // Halvings, 6.0206 dB each, in 16.16.
    let halvings = i64::from(-db_q8.min(0)) * 65536 * 100_000 / (256 * 602_060);
    let f = halvings & 0xffff;
    // 2^-f, a parabola through 0, 1/2 and 1.
    let part = 65536 - 43_966 * f / 65536 + 11_198 * f / 65536 * f / 65536;
    part >> (halvings >> 16)
}

/// Frames of a stream as a pair, with the volume the host set when this instrument is its sound card.
struct Source {
    stream: Arc<AudioMonitorStream>,
    cursor: u64,
    block: [i32; 248],
    at: usize,
    len: usize,
    gain: i64,
}
impl Source {
    fn new(stream: Arc<AudioMonitorStream>) -> Self {
        let cursor = stream.tail();
        Self { stream, cursor, block: [0; 248], at: 0, len: 0, gain: 65536 }
    }
    fn channels(&self) -> usize {
        self.stream.channels.into()
    }
    fn backlog(&self) -> u64 {
        self.stream.tail().saturating_sub(self.cursor) + ((self.len - self.at) / self.channels()) as u64
    }
    /// Begin `frames` behind the newest one.
    fn seek(&mut self, frames: u64) {
        (self.at, self.len) = (0, 0);
        self.cursor = self.stream.tail().saturating_sub(frames);
    }
    fn next(&mut self) -> Option<[i32; 2]> {
        let channels = self.channels();
        if self.at == self.len {
            let whole = self.block.len() / channels * channels;
            self.len = self.stream.read(&mut self.cursor, &mut self.block[..whole]).frames * channels;
            self.at = 0;
            let format = self.stream.info().format;
            // The bus carries full-scale samples: a forwarded device applies its own volume.
            self.gain = match self.stream.source {
                StreamSource::GadgetPlayback if format.muted => 0,
                StreamSource::GadgetPlayback => gain_q16(format.volume_q8.unwrap_or(0).into()),
                _ => 65536,
            };
            if self.len == 0 {
                return None;
            }
        }
        let frame = &self.block[self.at..self.at + channels];
        self.at += channels;
        let level = |v: i32| (i64::from(v) * self.gain >> 16) as i32;
        Some([level(frame[0]), level(frame[usize::from(channels > 1)])])
    }
}

/// Frames a feed keeps in reserve, against late packets.
pub const RESERVE: u64 = 1536;
const FADE: u32 = 64;

/// What both kinds of feed share: when to start, when to fade, how fast to play.
struct Pace {
    source: Source,
    reserve: u64,
    primed: bool,
    /// Steps of the fade in or out that are left.
    fade: u32,
    last: [i32; 2],
    underruns: u32,
}
impl Pace {
    fn new(stream: Arc<AudioMonitorStream>, reserve: u64) -> Self {
        Self { source: Source::new(stream), reserve, primed: false, fade: 0, last: [0; 2], underruns: 0 }
    }
    /// Before a block that takes `frames`: whether the stream plays.
    fn begin(&mut self, frames: u64) -> bool {
        if !self.primed && self.source.stream.tail() >= self.reserve + frames && self.source.backlog() >= self.reserve + frames {
            self.source.seek(self.reserve + frames);
            self.primed = true;
            self.fade = FADE;
        }
        self.primed || self.fade != 0
    }
    fn next(&mut self) -> [i32; 2] {
        let scale = |frame: [i32; 2], n: u32| frame.map(|v| (i64::from(v) * i64::from(n) / i64::from(FADE)) as i32);
        if self.primed {
            if let Some(frame) = self.source.next() {
                self.last = frame;
                self.fade = self.fade.saturating_sub(1);
                return scale(frame, FADE - self.fade);
            }
            self.primed = false;
            self.underruns += 1;
            self.fade = FADE;
        }
        self.fade = self.fade.saturating_sub(1);
        scale(self.last, self.fade)
    }
    fn ppm(&self) -> i32 {
        if !self.primed {
            return 0;
        }
        ((self.source.backlog() as i64 - self.reserve as i64) / 2).clamp(-500, 500) as i32
    }
}

/// One mixed channel at the stream's own rate, for the generator.
pub struct MonitorFeed {
    pace: Pace,
    mix: Mix,
}
impl MonitorFeed {
    pub fn new(stream: Arc<AudioMonitorStream>, mix: Mix) -> Self {
        Self { pace: Pace::new(stream, RESERVE), mix }
    }
    /// The next samples; false when all of them are silence for want of a signal.
    pub fn fill(&mut self, out: &mut [i16]) -> bool {
        let playing = self.pace.begin(out.len() as u64);
        for sample in out {
            // Rounding cannot pass full scale: the DAC's range is symmetric.
            let v = i64::from(self.mix.of(self.pace.next())) + 0x8000 >> 16;
            *sample = v.clamp(-32767, 32767) as i16;
        }
        playing
    }
    /// How much faster than nominal to play, in parts per million, to keep the reserve.
    pub fn ppm(&self) -> i32 {
        self.pace.ppm()
    }
    pub fn backlog(&self) -> u32 {
        self.pace.source.backlog() as u32
    }
    pub fn underruns(&self) -> u32 {
        self.pace.underruns
    }
    pub fn stream(&self) -> &Arc<AudioMonitorStream> {
        &self.pace.source.stream
    }
}

/// Two channels at another device's rate, for a sound card. Four frames shape each new one.
pub struct CardFeed {
    pace: Pace,
    /// `None` plays the stream's own two channels.
    mix: Option<Mix>,
    rate: u32,
    /// Position between the middle frames of `window`, 0.32.
    phase: u64,
    window: [[i32; 2]; 4],
}
impl CardFeed {
    pub fn new(stream: Arc<AudioMonitorStream>, mix: Option<Mix>, rate: u32) -> Self {
        Self { pace: Pace::new(stream, RESERVE), mix, rate: rate.max(1), phase: 0, window: [[0; 2]; 4] }
    }
    /// The next frames, as pairs of S32 samples; false as in [`MonitorFeed::fill`].
    pub fn fill(&mut self, out: &mut [[i32; 2]]) -> bool {
        let from = u64::from(self.pace.source.stream.sample_rate());
        let playing = self.pace.begin(out.len() as u64 * from / u64::from(self.rate));
        let ppm = i64::from(self.pace.ppm());
        let step = ((from << 32) / u64::from(self.rate)) as i64;
        let step = (step + step / 1_000_000 * ppm) as u64;
        for frame in out {
            *frame = [0, 1].map(|ch| between(self.window.map(|f| f[ch]), self.phase as u32));
            self.phase += step;
            while self.phase >> 32 != 0 {
                self.phase -= 1 << 32;
                let pair = self.pace.next();
                self.window.rotate_left(1);
                self.window[3] = self.mix.map_or(pair, |mix| [mix.of(pair); 2]);
            }
        }
        playing
    }
    pub fn ppm(&self) -> i32 {
        self.pace.ppm()
    }
    pub fn backlog(&self) -> u32 {
        self.pace.source.backlog() as u32
    }
    pub fn underruns(&self) -> u32 {
        self.pace.underruns
    }
}
/// The Catmull-Rom curve between the two middle samples, at `phase` / 2^32.
fn between(samples: [i32; 4], phase: u32) -> i32 {
    let [a, b, c, d] = samples.map(i64::from);
    let t = i64::from(phase >> 16);
    let mut v = 3 * (b - c) + d - a;
    v = 2 * a - 5 * b + 4 * c - d + (v * t >> 16);
    v = c - a + (v * t >> 16);
    (b + (v * t >> 17)).clamp(i32::MIN.into(), i32::MAX.into()) as i32
}

/// A sound card on the front port.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioDevice {
    pub dev_id: u32,
    pub vendor: u16,
    pub product: u16,
    /// 1 or 2.
    pub uac: u8,
    /// 0 without that direction.
    pub playback_channels: u8,
    pub playback_bits: u8,
    pub capture_channels: u8,
    pub capture_bits: u8,
    /// `HUB_CAPTURE` records from it.
    pub capturing: bool,
    /// Bit n: the rate `RATES[n]` is supported.
    pub rates: u32,
    /// Text, padded with zeros.
    pub name: [u8; 32],
}
impl AudioDevice {
    pub const BYTES: usize = 52;
    pub const RATES: [u32; 9] = makepad_os_core::abi::USB_AUDIO_RATES;
    pub fn bytes(&self) -> [u8; Self::BYTES] {
        let mut b = [0; Self::BYTES];
        b[..4].copy_from_slice(&self.dev_id.to_le_bytes());
        b[4..6].copy_from_slice(&self.vendor.to_le_bytes());
        b[6..8].copy_from_slice(&self.product.to_le_bytes());
        b[8..14].copy_from_slice(&[
            self.uac, self.playback_channels, self.playback_bits, self.capture_channels, self.capture_bits,
            u8::from(self.capturing),
        ]);
        b[16..20].copy_from_slice(&self.rates.to_le_bytes());
        b[20..].copy_from_slice(&self.name);
        b
    }
    pub fn parse(b: &[u8; Self::BYTES]) -> Self {
        let half = |at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
        let word = |at: usize| u32::from(half(at)) | u32::from(half(at + 2)) << 16;
        let mut name = [0; 32];
        name.copy_from_slice(&b[20..]);
        Self {
            dev_id: word(0),
            vendor: half(4),
            product: half(6),
            uac: b[8],
            playback_channels: b[9],
            playback_bits: b[10],
            capture_channels: b[11],
            capture_bits: b[12],
            capturing: b[13] != 0,
            rates: word(16),
            name,
        }
    }
    pub fn name(&self) -> &str {
        let end = self.name.iter().position(|&b| b == 0).unwrap_or(self.name.len());
        core::str::from_utf8(&self.name[..end]).unwrap_or("")
    }
}

/// What to play, and where.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MonitorRequest {
    /// [`StreamInfo::id`]. When that stream ends and its endpoint starts another, that one plays on.
    pub stream: u32,
    /// The generator's level for a full-scale signal, in mVpp into high impedance; 0 leaves the
    /// generator alone.
    pub vpp_mv: u32,
    pub mix: Mix,
    /// Write each sample to the offset DAC instead of streaming through the wave table.
    pub direct: bool,
    /// Let the scheduler place the thread instead of taking a core for it.
    pub shared_core: bool,
    /// The front sound card to play on as well; 0 for none.
    pub card: u32,
    /// Both of the stream's channels to the sound card, not the mix.
    pub card_stereo: bool,
}
impl MonitorRequest {
    pub const BYTES: usize = 16;
    pub fn bytes(&self) -> [u8; Self::BYTES] {
        let mut b = [0; Self::BYTES];
        b[..4].copy_from_slice(&self.stream.to_le_bytes());
        b[4..8].copy_from_slice(&self.vpp_mv.to_le_bytes());
        b[8..12].copy_from_slice(&self.card.to_le_bytes());
        b[12] = self.mix as u8;
        b[13] = u8::from(self.direct) | u8::from(self.shared_core) << 1 | u8::from(self.card_stereo) << 2;
        b
    }
    pub fn parse(b: &[u8; Self::BYTES]) -> Option<Self> {
        let word = |at: usize| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        Some(Self {
            stream: word(0),
            vpp_mv: word(4),
            card: word(8),
            mix: Mix::from_wire(b[12])?,
            direct: b[13] & 1 != 0,
            shared_core: b[13] & 2 != 0,
            card_stereo: b[13] & 4 != 0,
        })
    }
}
/// One output of the monitor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutputStatus {
    /// It plays; otherwise it waits for a signal, muted.
    pub playing: bool,
    /// A negative errno that keeps it from playing: `ENODATA` (-61) for a generator range nobody
    /// has calibrated.
    pub error: i32,
    /// The rate it plays at.
    pub rate: u32,
    pub ppm: i32,
    /// Frames in reserve.
    pub backlog: u32,
    pub underruns: u32,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MonitorStatus {
    /// What was asked for; `stream` is the one that plays now. All zero while the monitor is off.
    pub request: MonitorRequest,
    pub generator: OutputStatus,
    pub card: OutputStatus,
    /// The generator's thread has a core of its own.
    pub pinned: bool,
    /// The test tone plays.
    pub probing: bool,
    /// The last `HUB_PROBE_JUDGE`: 0 none yet, 1 the wave table takes updates while it plays, 2 it
    /// does not, 3 it pauses for them, 4 no tone in the capture. Streaming through the table is
    /// proven only by 1.
    pub probe: u8,
    /// Refills or samples that came too late, and restarts that realigned the two clocks.
    pub late: u32,
    pub anchors: u32,
}
impl MonitorStatus {
    pub const BYTES: usize = 80;
    pub fn bytes(&self) -> [u8; Self::BYTES] {
        let mut b = [0; Self::BYTES];
        b[..16].copy_from_slice(&self.request.bytes());
        b[16..21].copy_from_slice(&[
            u8::from(self.generator.playing), u8::from(self.card.playing), u8::from(self.pinned),
            u8::from(self.probing), self.probe,
        ]);
        let (g, c) = (&self.generator, &self.card);
        let words = [
            self.late, self.anchors, g.error as u32, g.rate, g.ppm as u32, g.backlog, g.underruns,
            c.error as u32, c.rate, c.ppm as u32, c.backlog, c.underruns,
        ];
        for (at, word) in b[24..].chunks_exact_mut(4).zip(words) {
            at.copy_from_slice(&word.to_le_bytes())
        }
        b
    }
    pub fn parse(b: &[u8; Self::BYTES]) -> Option<Self> {
        let word = |i: usize| u32::from_le_bytes([b[24 + i * 4], b[25 + i * 4], b[26 + i * 4], b[27 + i * 4]]);
        let output = |playing: u8, i: usize| OutputStatus {
            playing: playing != 0,
            error: word(i) as i32,
            rate: word(i + 1),
            ppm: word(i + 2) as i32,
            backlog: word(i + 3),
            underruns: word(i + 4),
        };
        Some(Self {
            request: MonitorRequest::parse(b.first_chunk()?)?,
            generator: output(b[16], 2),
            card: output(b[17], 7),
            pinned: b[18] != 0,
            probing: b[19] != 0,
            probe: b[20],
            late: word(0),
            anchors: word(1),
        })
    }
}

/// The app's side of `mkp_usb_audio_call`. Nothing here allocates.
pub trait MonitorLink {
    fn audio_call(&mut self, op: u32, arg: u32, data: &mut [u8]) -> i64;

    /// Fill `out` with the streams that run; answers how many.
    fn streams(&mut self, out: &mut [StreamInfo]) -> usize {
        let mut b = [0; 2 * STREAMS * StreamInfo::BYTES];
        let n = (self.audio_call(HUB_STREAMS, 0, &mut b).max(0) as usize).min(b.len());
        let (records, _) = b[..n].as_chunks::<{ StreamInfo::BYTES }>();
        let mut count = 0;
        for (out, info) in out.iter_mut().zip(records.iter().filter_map(StreamInfo::parse)) {
            *out = info;
            count += 1;
        }
        count
    }
    /// Copy interleaved samples of stream `id` from `*cursor` on, in -1.0..1.0, and move the
    /// cursor behind them. A new reader passes the stream's `tail`. `None` once the stream is gone.
    fn read(&mut self, id: u32, cursor: &mut u64, out: &mut [f32]) -> Option<ReadHeader> {
        let mut b = [0; 4096];
        b[..8].copy_from_slice(&cursor.to_le_bytes());
        let len = (ReadHeader::BYTES + out.len() * 4).min(b.len());
        let n = usize::try_from(self.audio_call(HUB_READ, id, &mut b[..len])).ok()?.min(len);
        let (head, body) = b[..n].split_first_chunk()?;
        let head = ReadHeader::parse(head);
        for (out, v) in out.iter_mut().zip(body.as_chunks().0) {
            *out = f32::from_le_bytes(*v)
        }
        *cursor = head.start + u64::from(head.frames);
        Some(head)
    }
    fn devices(&mut self, out: &mut [AudioDevice]) -> usize {
        let mut b = [0; 32 * AudioDevice::BYTES];
        let n = (self.audio_call(HUB_DEVICES, 0, &mut b).max(0) as usize).min(b.len());
        let records = b[..n].as_chunks::<{ AudioDevice::BYTES }>().0;
        for (out, record) in out.iter_mut().zip(records) {
            *out = AudioDevice::parse(record)
        }
        records.len().min(out.len())
    }
    fn capture(&mut self, dev_id: u32, rate: u32) -> i64 {
        self.audio_call(HUB_CAPTURE, dev_id, &mut rate.to_le_bytes())
    }
    fn stop_capture(&mut self, dev_id: u32) -> i64 {
        self.audio_call(HUB_CAPTURE_STOP, dev_id, &mut [])
    }
    fn monitor(&mut self, request: MonitorRequest) -> i64 {
        self.audio_call(HUB_MONITOR, 0, &mut request.bytes())
    }
    fn stop_monitor(&mut self) -> i64 {
        self.audio_call(HUB_MONITOR_STOP, 0, &mut [])
    }
    fn monitor_status(&mut self) -> Option<MonitorStatus> {
        let mut b = [0; MonitorStatus::BYTES];
        (self.audio_call(HUB_STATUS, 0, &mut b) == b.len() as i64).then(|| MonitorStatus::parse(&b))?
    }
}
