//! A2DP source: AVDTP stream setup, RTP media packets and an integer SBC encoder (A2DP spec
//! Appendix B), so 48 kHz stereo PCM plays on Bluetooth speakers and headphones.
//!
//! SBC, all in fixed point (no floating point anywhere):
//! - Analysis: the 8-subband polyphase filterbank of B.12.5 with the 80-tap prototype in Q22
//!   and the `cos((i + 1/2)(k - 4) pi / 8)` matrix in Q15, accumulated in `i64`; subband samples
//!   come out in PCM units with 12 fractional bits.
//! - Scale factors, joint-stereo decision per subband (mid/side when their scale factors sum
//!   lower), loudness bit allocation (B.12.6), quantization, CRC-8 (polynomial 0x1D, initial
//!   0x0F) over the header and the scale-factor bits.
//!
//! Cost per frame (128 stereo samples): 2 x 16 analyses of 80 + 128 multiply-adds, one bit
//! allocation over 16 subbands, and `frame_bytes` (119 at bitpool 53) bytes of bit packing.
//!
//! AVDTP, as the initiator: DISCOVER, GET_CAPABILITIES of the first free audio sink, SET
//! CONFIGURATION (SBC, 48 kHz or 44.1 kHz, joint stereo, 16 blocks, 8 subbands, loudness,
//! bitpool 53 within the sink's range), OPEN, the media channel, START. Commands a sink sends us
//! are refused as not supported, except DELAY REPORT, which is accepted.
#![forbid(unsafe_code)]

use super::BtError;
use alloc::boxed::Box;
use alloc::vec::Vec;

pub const SBC_SYNCWORD: u8 = 0x9C;
const SB: usize = 8;
const BLOCKS: usize = 16;
/// Fractional bits of subband samples.
const SB_FRAC: u32 = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SbcConfig {
    pub sample_rate_hz: u32, // 44_100 or 48_000
    pub blocks: u8,          // 16
    pub subbands: u8,        // 8
    pub joint_stereo: bool,
    pub bitpool: u8, // e.g. 53 (high quality ~328 kbps @ 48 kHz)
}

impl SbcConfig {
    pub const HIGH_QUALITY_48K: SbcConfig = SbcConfig { sample_rate_hz: 48_000, blocks: 16, subbands: 8, joint_stereo: true, bitpool: 53 };

    fn freq_index(&self) -> Option<usize> {
        [16_000, 32_000, 44_100, 48_000].iter().position(|&f| f == self.sample_rate_hz)
    }
}

/// Bytes of one stereo or joint-stereo frame.
pub const fn sbc_frame_len(subbands: usize, blocks: usize, bitpool: usize, joint: bool) -> usize {
    4 + (4 * subbands * 2) / 8 + (if joint { subbands } else { 0 } + blocks * bitpool).div_ceil(8)
}

/// The A2DP prototype filter for 8 subbands (Table 12.24), times 2^22.
#[rustfmt::skip]
const PROTO_8_Q22: [i32; 80] = [
    0, 657, 1440, 2326, 3456, 4781, 6192, 7481,
    8438, 8824, 8366, 6780, 3784, -750, -6919, -14668,
    23738, 33678, 43866, 53466, 61457, 66709, 68035, 64250,
    54262, 37151, 12264, -20618, -61406, -109513, -163893, -223084,
    285208, 348063, 409261, 466393, 517009, 558951, 590363, 609809,
    616374, 609809, 590363, 558951, 517009, 466393, 409261, 348063,
    -285208, -223084, -163893, -109513, -61406, -20618, 12264, 37151,
    54262, 64250, 68035, 66709, 61457, 53466, 43866, 33678,
    -23738, -14668, -6919, -750, 3784, 6780, 8366, 8824,
    8438, 7481, 6192, 4781, 3456, 2326, 1440, 657,
];

/// `cos((i + 0.5)(k - 4) pi / 8)`, times 2^15.
#[rustfmt::skip]
const COS_8_Q15: [[i32; 16]; 8] = [
    [23170, 27246, 30274, 32138, 32768, 32138, 30274, 27246, 23170, 18205, 12540, 6393, 0, -6393, -12540, -18205],
    [-23170, -6393, 12540, 27246, 32768, 27246, 12540, -6393, -23170, -32138, -30274, -18205, 0, 18205, 30274, 32138],
    [-23170, -32138, -12540, 18205, 32768, 18205, -12540, -32138, -23170, 6393, 30274, 27246, 0, -27246, -30274, -6393],
    [23170, -18205, -30274, 6393, 32768, 6393, -30274, -18205, 23170, 27246, -12540, -32138, 0, 32138, 12540, -27246],
    [23170, 18205, -30274, -6393, 32768, -6393, -30274, 18205, 23170, -27246, -12540, 32138, 0, -32138, 12540, 27246],
    [-23170, 32138, -12540, -18205, 32768, -18205, -12540, 32138, -23170, -6393, 30274, -27246, 0, 27246, -30274, 6393],
    [-23170, 6393, 12540, -27246, 32768, -27246, 12540, 6393, -23170, 32138, -30274, 18205, 0, -18205, 30274, -32138],
    [23170, -27246, 30274, -32138, 32768, -32138, 30274, -27246, 23170, -18205, 12540, -6393, 0, 6393, -12540, 18205],
];

/// Loudness offsets for 8 subbands by sampling frequency (16, 32, 44.1, 48 kHz).
const OFFSET8: [[i32; 8]; 4] = [[-2, 0, 0, 0, 0, 0, 0, 1], [-3, 0, 0, 0, 0, 0, 1, 2], [-4, 0, 0, 0, 0, 0, 1, 2], [-4, 0, 0, 0, 0, 0, 1, 2]];

/// SBC's CRC-8 over the first `nbits` bits of `data`, most significant bit first.
pub fn sbc_crc8(data: &[u8], nbits: usize) -> u8 {
    let mut crc = 0x0Fu8;
    for i in 0..nbits {
        let bit = data[i / 8] >> (7 - i % 8) & 1;
        let top = crc >> 7 ^ bit;
        crc <<= 1;
        if top != 0 {
            crc ^= 0x1D;
        }
    }
    crc
}

/// The smallest `s` (0..=15) with `|sample| < 2^(s + 1)`, from the largest magnitude.
fn scale_factor(max_abs: u32) -> u8 {
    let mut s = 0;
    while s < 15 && max_abs >= 1 << (s + 1 + SB_FRAC) {
        s += 1;
    }
    s as u8
}

/// Bits per subband for a stereo or joint-stereo frame (B.12.6, both channels together).
pub fn bit_allocation(sf: &[[u8; SB]; 2], freq: usize, bitpool: u8, snr: bool) -> [[u8; SB]; 2] {
    let mut need = [[0i32; SB]; 2];
    let mut max_need = 0;
    for ch in 0..2 {
        for sb in 0..SB {
            let s = i32::from(sf[ch][sb]);
            need[ch][sb] = match () {
                _ if snr => s,
                _ if s == 0 => -5,
                _ => {
                    let loudness = s - OFFSET8[freq][sb];
                    if loudness > 0 { loudness / 2 } else { loudness }
                }
            };
            max_need = max_need.max(need[ch][sb]);
        }
    }
    let bitpool = i32::from(bitpool);
    let (mut bitcount, mut slicecount, mut bitslice) = (0, 0, max_need + 1);
    loop {
        bitslice -= 1;
        bitcount += slicecount;
        slicecount = 0;
        for &n in need.iter().flatten() {
            if n > bitslice + 1 && n < bitslice + 16 {
                slicecount += 1;
            } else if n == bitslice + 1 {
                slicecount += 2;
            }
        }
        if bitcount + slicecount >= bitpool {
            break;
        }
    }
    if bitcount + slicecount == bitpool {
        bitcount += slicecount;
        bitslice -= 1;
    }
    let mut bits = [[0u8; SB]; 2];
    for ch in 0..2 {
        for sb in 0..SB {
            let n = need[ch][sb];
            bits[ch][sb] = if n < bitslice + 2 { 0 } else { (n - bitslice).min(16) as u8 };
        }
    }
    let (mut ch, mut sb) = (0, 0);
    while bitcount < bitpool && sb < SB {
        if bits[ch][sb] >= 2 && bits[ch][sb] < 16 {
            bits[ch][sb] += 1;
            bitcount += 1;
        } else if need[ch][sb] == bitslice + 1 && bitpool > bitcount + 1 {
            bits[ch][sb] = 2;
            bitcount += 2;
        }
        (ch, sb) = if ch == 1 { (0, sb + 1) } else { (1, sb) };
    }
    let (mut ch, mut sb) = (0, 0);
    while bitcount < bitpool && sb < SB {
        if bits[ch][sb] < 16 {
            bits[ch][sb] += 1;
            bitcount += 1;
        }
        (ch, sb) = if ch == 1 { (0, sb + 1) } else { (1, sb) };
    }
    bits
}

struct BitWriter<'a> {
    out: &'a mut [u8],
    bit: usize,
}

impl BitWriter<'_> {
    fn put(&mut self, v: u32, n: u32) {
        for i in (0..n).rev() {
            if v >> i & 1 != 0 {
                self.out[self.bit / 8] |= 0x80 >> (self.bit % 8);
            }
            self.bit += 1;
        }
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl BitReader<'_> {
    fn get(&mut self, n: u32) -> u32 {
        let mut v = 0;
        for _ in 0..n {
            v = v << 1 | u32::from(self.data[self.bit / 8] >> (7 - self.bit % 8) & 1);
            self.bit += 1;
        }
        v
    }
}

pub struct SbcEncoder {
    cfg: SbcConfig,
    freq: usize,
    frame_bytes: usize,
    /// The analysis window of each channel, newest sample first.
    x: [[i32; 80]; 2],
}

impl SbcEncoder {
    /// 8 subbands, 16 blocks and a bitpool of 2..=250 at 16, 32, 44.1 or 48 kHz.
    pub fn new(cfg: SbcConfig) -> Result<Self, BtError> {
        let freq = cfg.freq_index().ok_or(BtError::Unsupported)?;
        if usize::from(cfg.subbands) != SB || usize::from(cfg.blocks) != BLOCKS || !(2..=250).contains(&cfg.bitpool) {
            return Err(BtError::Unsupported);
        }
        let frame_bytes = sbc_frame_len(SB, BLOCKS, usize::from(cfg.bitpool), cfg.joint_stereo);
        Ok(Self { cfg, freq, frame_bytes, x: [[0; 80]; 2] })
    }

    pub const fn frame_bytes(&self) -> usize {
        self.frame_bytes
    }

    pub fn config(&self) -> SbcConfig {
        self.cfg
    }

    /// Eight new samples of channel `ch` (oldest first) in, eight subband samples out.
    fn analyze(&mut self, ch: usize, s: [i32; SB]) -> [i32; SB] {
        let x = &mut self.x[ch];
        x.copy_within(0..72, 8);
        for (j, &v) in s.iter().enumerate() {
            x[7 - j] = v;
        }
        let mut y = [0i64; 16];
        for (k, yk) in y.iter_mut().enumerate() {
            *yk = (0..5).map(|j| i64::from(PROTO_8_Q22[k + 16 * j]) * i64::from(x[k + 16 * j])).sum();
        }
        let mut out = [0; SB];
        for (i, o) in out.iter_mut().enumerate() {
            let acc: i64 = (0..16).map(|k| i64::from(COS_8_Q15[i][k]) * y[k]).sum();
            *o = ((acc + (1 << 24)) >> 25) as i32; // Q37 -> Q12
        }
        out
    }

    /// Encodes `blocks * subbands` (128) stereo `i16` frames into one valid SBC frame with syncword `0x9C` + CRC-8.
    pub fn encode_frame(&mut self, pcm_stereo_128: &[i16; 256], out: &mut [u8]) -> Result<usize, BtError> {
        let len = self.frame_bytes;
        if out.len() < len {
            return Err(BtError::BufferTooSmall);
        }
        let mut sb = [[[0i32; SB]; 2]; BLOCKS];
        for (blk, b) in sb.iter_mut().enumerate() {
            for (ch, c) in b.iter_mut().enumerate() {
                let s: [i32; SB] = core::array::from_fn(|j| i32::from(pcm_stereo_128[(blk * SB + j) * 2 + ch]));
                *c = self.analyze(ch, s);
            }
        }
        let max_abs = |sb: &[[[i32; SB]; 2]; BLOCKS], ch: usize, s: usize| sb.iter().map(|b| b[ch][s].unsigned_abs()).max().unwrap_or(0);
        let mut sf = [[0u8; SB]; 2];
        for ch in 0..2 {
            for s in 0..SB {
                sf[ch][s] = scale_factor(max_abs(&sb, ch, s));
            }
        }
        let mut join = 0u8;
        if self.cfg.joint_stereo {
            for s in 0..SB - 1 {
                let (mut m, mut d) = (0u32, 0u32);
                for b in &sb {
                    let (l, r) = (b[0][s], b[1][s]);
                    m = m.max(((l >> 1) + (r >> 1)).unsigned_abs());
                    d = d.max(((l >> 1) - (r >> 1)).unsigned_abs());
                }
                let (sf_m, sf_d) = (scale_factor(m), scale_factor(d));
                if sf_m + sf_d < sf[0][s] + sf[1][s] {
                    join |= 1 << s;
                    for b in sb.iter_mut() {
                        let (l, r) = (b[0][s], b[1][s]);
                        b[0][s] = (l >> 1) + (r >> 1);
                        b[1][s] = (l >> 1) - (r >> 1);
                    }
                    sf[0][s] = sf_m;
                    sf[1][s] = sf_d;
                }
            }
        }
        let bits = bit_allocation(&sf, self.freq, self.cfg.bitpool, false);
        let out = &mut out[..len];
        out.fill(0);
        out[0] = SBC_SYNCWORD;
        // frequency, 16 blocks (3), joint stereo (3) or stereo (2), loudness (0), 8 subbands (1)
        out[1] = (self.freq as u8) << 6 | 3 << 4 | (if self.cfg.joint_stereo { 3 } else { 2 }) << 2 | 1;
        out[2] = self.cfg.bitpool;
        let mut w = BitWriter { out, bit: 32 };
        if self.cfg.joint_stereo {
            for s in 0..SB {
                w.put(u32::from(join >> s & 1), 1);
            }
        }
        for ch_sf in &sf {
            for &f in ch_sf {
                w.put(u32::from(f), 4);
            }
        }
        let header_bits = w.bit - 32;
        for b in &sb {
            for ch in 0..2 {
                for s in 0..SB {
                    let nb = u32::from(bits[ch][s]);
                    if nb == 0 {
                        continue;
                    }
                    let levels = (1i64 << nb) - 1;
                    let shift = u32::from(sf[ch][s]) + 1 + SB_FRAC;
                    let q = ((i64::from(b[ch][s]) + (1i64 << shift)) * levels) >> (shift + 1);
                    w.put(q.clamp(0, levels) as u32, nb);
                }
            }
        }
        let mut crc_in = [0u8; 2 + 9];
        crc_in[0] = w.out[1];
        crc_in[1] = w.out[2];
        let n = header_bits.div_ceil(8);
        crc_in[2..2 + n].copy_from_slice(&w.out[4..4 + n]);
        w.out[3] = sbc_crc8(&crc_in, 16 + header_bits);
        Ok(len)
    }
}

/// A parsed SBC frame: its configuration, scale factors and dequantized subband samples (PCM
/// units with 12 fractional bits, joint-stereo subbands turned back into left and right).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SbcFrame {
    pub config: SbcConfig,
    pub join: u8,
    pub scale_factors: [[u8; SB]; 2],
    pub samples: Vec<[[i32; SB]; 2]>,
    pub len: usize,
}

/// Parses and checks one stereo or joint-stereo, 8-subband, loudness frame: syncword, length,
/// CRC. Every read is inside `b`.
pub fn sbc_parse_frame(b: &[u8]) -> Result<SbcFrame, BtError> {
    if b.len() < 4 || b[0] != SBC_SYNCWORD {
        return Err(BtError::BadFrame);
    }
    let freq = usize::from(b[1] >> 6);
    let blocks = 4 * (usize::from(b[1] >> 4 & 3) + 1);
    let mode = b[1] >> 2 & 3;
    if b[1] & 3 != 1 || mode < 2 {
        return Err(BtError::Unsupported); // SNR, 4 subbands, mono or dual channel
    }
    let joint = mode == 3;
    let bitpool = b[2];
    let len = sbc_frame_len(SB, blocks, usize::from(bitpool), joint);
    if b.len() < len {
        return Err(BtError::BadFrame);
    }
    let mut r = BitReader { data: &b[..len], bit: 32 };
    let join = if joint { (0..SB).fold(0u8, |j, s| j | (r.get(1) as u8) << s) } else { 0 };
    let mut sf = [[0u8; SB]; 2];
    for ch_sf in sf.iter_mut() {
        for f in ch_sf.iter_mut() {
            *f = r.get(4) as u8;
        }
    }
    let header_bits = r.bit - 32;
    let mut crc_in = [0u8; 2 + 9];
    crc_in[..2].copy_from_slice(&b[1..3]);
    let n = header_bits.div_ceil(8);
    crc_in[2..2 + n].copy_from_slice(&b[4..4 + n]);
    if sbc_crc8(&crc_in, 16 + header_bits) != b[3] {
        return Err(BtError::BadFrame);
    }
    let bits = bit_allocation(&sf, freq, bitpool, false);
    let mut samples = Vec::with_capacity(blocks);
    for _ in 0..blocks {
        let mut blk = [[0i32; SB]; 2];
        for ch in 0..2 {
            for s in 0..SB {
                let nb = u32::from(bits[ch][s]);
                if nb > 0 {
                    let levels = (1i64 << nb) - 1;
                    let q = i64::from(r.get(nb));
                    let scale = 1i64 << (u32::from(sf[ch][s]) + 1 + SB_FRAC);
                    blk[ch][s] = (((2 * q + 1) * scale) / levels - scale) as i32;
                }
            }
        }
        for s in (0..SB).filter(|s| join >> s & 1 != 0) {
            let (m, d) = (blk[0][s], blk[1][s]);
            blk[0][s] = m + d;
            blk[1][s] = m - d;
        }
        samples.push(blk);
    }
    let sample_rate_hz = [16_000, 32_000, 44_100, 48_000][freq];
    Ok(SbcFrame { config: SbcConfig { sample_rate_hz, blocks: blocks as u8, subbands: SB as u8, joint_stereo: joint, bitpool }, join, scale_factors: sf, samples, len })
}

// --- AVDTP ---------------------------------------------------------------------------------------

pub const AVDTP_DISCOVER: u8 = 0x01;
pub const AVDTP_GET_CAPABILITIES: u8 = 0x02;
pub const AVDTP_SET_CONFIGURATION: u8 = 0x03;
pub const AVDTP_OPEN: u8 = 0x06;
pub const AVDTP_START: u8 = 0x07;
pub const AVDTP_DELAYREPORT: u8 = 0x0D;
pub const MSG_COMMAND: u8 = 0;
pub const MSG_GENERAL_REJECT: u8 = 1;
pub const MSG_ACCEPT: u8 = 2;
pub const MSG_REJECT: u8 = 3;
pub const CAT_MEDIA_TRANSPORT: u8 = 0x01;
pub const CAT_MEDIA_CODEC: u8 = 0x07;
pub const MEDIA_AUDIO: u8 = 0x00;
pub const CODEC_SBC: u8 = 0x00;
pub const ERR_NOT_SUPPORTED_COMMAND: u8 = 0x19;
/// Our one stream end point: an SBC audio source.
pub const LOCAL_SEID: u8 = 1;
/// RTP header (12 bytes) and the SBC media payload header (1 byte).
pub const MEDIA_HEADER_LEN: usize = 13;
pub const RTP_PAYLOAD_TYPE: u8 = 96;
pub const RTP_SSRC: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum A2dpState {
    Idle,
    Discovering,
    GettingCapabilities,
    Configuring,
    Opening,
    /// OPEN accepted: the media channel is being connected.
    OpeningMedia,
    Starting,
    Streaming,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum A2dpAction {
    /// A message for the signaling channel.
    Send(Vec<u8>),
    /// Connect a second AVDTP channel for media.
    OpenMediaChannel,
}

/// The SBC configuration this source picks from a sink's capability bytes, and the bytes that
/// say it (`freq | mode`, `blocks | subbands | allocation`, min bitpool, bitpool).
pub fn choose_sbc(caps: [u8; 4]) -> Option<(SbcConfig, [u8; 4])> {
    let (rate, freq_bit) = if caps[0] & 0x10 != 0 { (48_000, 0x10) } else if caps[0] & 0x20 != 0 { (44_100, 0x20) } else { return None };
    let (joint, mode_bit) = if caps[0] & 0x01 != 0 { (true, 0x01) } else if caps[0] & 0x02 != 0 { (false, 0x02) } else { return None };
    if caps[1] & 0x10 == 0 || caps[1] & 0x04 == 0 || caps[1] & 0x01 == 0 {
        return None; // 16 blocks, 8 subbands, loudness
    }
    let (min, max) = (caps[2].max(2), caps[3].min(250));
    if min > max {
        return None;
    }
    let bitpool = SbcConfig::HIGH_QUALITY_48K.bitpool.clamp(min, max);
    let cfg = SbcConfig { sample_rate_hz: rate, blocks: 16, subbands: 8, joint_stereo: joint, bitpool };
    Some((cfg, [freq_bit | mode_bit, 0x10 | 0x04 | 0x01, min, bitpool]))
}

pub struct A2dpSource {
    state: A2dpState,
    label: u8,
    pending: Option<(u8, u8)>,
    candidates: Vec<u8>,
    seid: u8,
    encoder: Option<Box<SbcEncoder>>,
    pub signaling_cid: Option<u16>,
    pub media_cid: Option<u16>,
    media_mtu: u16,
    seq: u16,
    timestamp: u32,
    packet: Vec<u8>,
    frames_in_packet: u8,
    frame: Vec<u8>,
}

impl Default for A2dpSource {
    fn default() -> Self {
        Self::new()
    }
}

impl A2dpSource {
    pub fn new() -> Self {
        Self { state: A2dpState::Idle, label: 0, pending: None, candidates: Vec::new(), seid: 0, encoder: None, signaling_cid: None, media_cid: None, media_mtu: 0, seq: 0, timestamp: 0, packet: Vec::new(), frames_in_packet: 0, frame: Vec::new() }
    }

    pub fn state(&self) -> A2dpState {
        self.state
    }

    pub fn config(&self) -> Option<SbcConfig> {
        self.encoder.as_ref().map(|e| e.config())
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    fn command(&mut self, signal: u8, params: &[u8]) -> Vec<u8> {
        self.label = (self.label + 1) & 0xF;
        self.pending = Some((self.label, signal));
        let mut m = alloc::vec![self.label << 4 | MSG_COMMAND, signal];
        m.extend_from_slice(params);
        m
    }

    /// The signaling channel is open: start with DISCOVER.
    pub fn on_signaling_open(&mut self, cid: u16) -> Vec<u8> {
        self.signaling_cid = Some(cid);
        self.state = A2dpState::Discovering;
        self.command(AVDTP_DISCOVER, &[])
    }

    /// The media channel is open, `mtu` the sink's: START the stream.
    pub fn on_media_open(&mut self, cid: u16, mtu: u16) -> Vec<u8> {
        self.media_cid = Some(cid);
        self.media_mtu = mtu;
        self.state = A2dpState::Starting;
        self.command(AVDTP_START, &[self.seid << 2])
    }

    fn try_next_sink(&mut self) -> Result<Option<A2dpAction>, BtError> {
        if self.candidates.is_empty() {
            self.state = A2dpState::Failed;
            return Err(BtError::NoSink);
        }
        self.seid = self.candidates.remove(0);
        self.state = A2dpState::GettingCapabilities;
        Ok(Some(A2dpAction::Send(self.command(AVDTP_GET_CAPABILITIES, &[self.seid << 2]))))
    }

    /// One message from the signaling channel.
    pub fn on_signal(&mut self, msg: &[u8]) -> Result<Option<A2dpAction>, BtError> {
        let [h, signal_byte, params @ ..] = msg else { return Err(BtError::BadFrame) };
        let (label, kind, signal) = (h >> 4, h & 3, signal_byte & 0x3F);
        if h >> 2 & 3 != 0 {
            return Err(BtError::Unsupported); // fragmented signaling: not needed for these messages
        }
        if kind == MSG_COMMAND {
            let reply = if signal == AVDTP_DELAYREPORT { alloc::vec![label << 4 | MSG_ACCEPT, signal] } else { alloc::vec![label << 4 | MSG_REJECT, signal, ERR_NOT_SUPPORTED_COMMAND] };
            return Ok(Some(A2dpAction::Send(reply)));
        }
        if self.pending != Some((label, signal)) {
            return Ok(None); // an answer to nothing we asked
        }
        self.pending = None;
        if kind != MSG_ACCEPT {
            if matches!(signal, AVDTP_GET_CAPABILITIES | AVDTP_SET_CONFIGURATION) {
                return self.try_next_sink();
            }
            self.state = A2dpState::Failed;
            return Err(BtError::A2dpRejected { signal, error: params.last().copied().unwrap_or(0) });
        }
        match signal {
            AVDTP_DISCOVER => {
                self.candidates = params.chunks_exact(2).filter(|e| e[0] & 0x02 == 0 && e[1] >> 4 == MEDIA_AUDIO && e[1] >> 3 & 1 == 1).map(|e| e[0] >> 2).collect();
                self.try_next_sink()
            }
            AVDTP_GET_CAPABILITIES => {
                let mut caps = params;
                let mut sbc = None;
                while let [cat, losc, rest @ ..] = caps {
                    let Some(data) = rest.get(..usize::from(*losc)) else { break };
                    if *cat == CAT_MEDIA_CODEC && data.len() >= 6 && data[0] >> 4 == MEDIA_AUDIO && data[1] == CODEC_SBC {
                        sbc = choose_sbc([data[2], data[3], data[4], data[5]]);
                    }
                    caps = &rest[data.len()..];
                }
                let Some((cfg, bytes)) = sbc else { return self.try_next_sink() };
                self.encoder = Some(Box::new(SbcEncoder::new(cfg)?));
                self.state = A2dpState::Configuring;
                let mut p = alloc::vec![self.seid << 2, LOCAL_SEID << 2, CAT_MEDIA_TRANSPORT, 0, CAT_MEDIA_CODEC, 6, MEDIA_AUDIO << 4, CODEC_SBC];
                p.extend_from_slice(&bytes);
                Ok(Some(A2dpAction::Send(self.command(AVDTP_SET_CONFIGURATION, &p))))
            }
            AVDTP_SET_CONFIGURATION => {
                self.state = A2dpState::Opening;
                Ok(Some(A2dpAction::Send(self.command(AVDTP_OPEN, &[self.seid << 2]))))
            }
            AVDTP_OPEN => {
                self.state = A2dpState::OpeningMedia;
                Ok(Some(A2dpAction::OpenMediaChannel))
            }
            AVDTP_START => {
                self.state = A2dpState::Streaming;
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// SBC frames per media packet: as many as fit the sink's MTU, at most 15.
    pub fn frames_per_packet(&self) -> usize {
        let fb = self.encoder.as_ref().map_or(1, |e| e.frame_bytes());
        (usize::from(self.media_mtu).saturating_sub(MEDIA_HEADER_LEN) / fb).clamp(1, 15)
    }

    /// Encodes whole 128-frame blocks of interleaved stereo PCM; complete media packets (RTP +
    /// SBC) go to `packets`. Returns the stereo frames consumed (a multiple of 128).
    pub fn encode(&mut self, pcm_interleaved_s16: &[i16], packets: &mut Vec<Vec<u8>>) -> Result<usize, BtError> {
        if self.state != A2dpState::Streaming {
            return Err(BtError::NotStreaming);
        }
        let fpp = self.frames_per_packet();
        let enc = self.encoder.as_mut().ok_or(BtError::NotStreaming)?;
        self.frame.resize(enc.frame_bytes(), 0);
        let mut consumed = 0;
        for chunk in pcm_interleaved_s16.chunks_exact(256) {
            if self.frames_in_packet == 0 {
                self.packet.clear();
                self.packet.extend_from_slice(&[0x80, RTP_PAYLOAD_TYPE]);
                self.packet.extend_from_slice(&self.seq.to_be_bytes());
                self.packet.extend_from_slice(&self.timestamp.to_be_bytes());
                self.packet.extend_from_slice(&RTP_SSRC.to_be_bytes());
                self.packet.push(0);
            }
            let n = enc.encode_frame(chunk.try_into().map_err(|_| BtError::BadFrame)?, &mut self.frame)?;
            self.packet.extend_from_slice(&self.frame[..n]);
            self.frames_in_packet += 1;
            self.timestamp = self.timestamp.wrapping_add(128);
            consumed += 128;
            if usize::from(self.frames_in_packet) == fpp {
                self.packet[12] = self.frames_in_packet;
                packets.push(core::mem::take(&mut self.packet));
                self.seq = self.seq.wrapping_add(1);
                self.frames_in_packet = 0;
            }
        }
        Ok(consumed)
    }
}
