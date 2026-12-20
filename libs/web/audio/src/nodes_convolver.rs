//! Zero-latency 2-stage partitioned FFT overlap-add `ConvolverNode` (`ConvolverIr` + `ConvolverNodeState`).
//!
//! - Head stage: up to 8 partitions of `B1 = 128` (`N1 = 256` FFT), zero latency.
//! - Tail stage: partitions of `B2 = 1024` (`N2 = 2048` FFT), amortized across the 8 quanta
//!   of each super-block, seamlessly aligned at frame `1024`.
//! - Responses of at most `DIRECT_MAX` frames skip the FFTs and convolve in direct form, which
//!   is cheaper at that size and exact for sparse taps (a delta response is a pure delay).
//! - Supports 1-, 2-, and 4-channel (true-stereo) IR routing per W3C §1.13.3, with W3C equal-power
//!   RMS normalization when `normalize = true`.
//! - All IR spectra and working buffers are pre-computed off the audio thread (`ConvolverIr::from_buffer`),
//!   guaranteeing zero allocations during render.

use crate::buffer::{AudioBufferData, AudioBus, ChannelInterpretation};
use crate::fft::FftPlan;
use crate::{AudioError, RENDER_QUANTUM_FRAMES};

const HEAD_BLOCK: usize = RENDER_QUANTUM_FRAMES; // 128
const HEAD_FFT: usize = HEAD_BLOCK * 2; // 256
const HEAD_PARTITIONS: usize = 8; // covers IR samples 0..1024
const TAIL_BLOCK: usize = HEAD_BLOCK * HEAD_PARTITIONS; // 1024
const TAIL_FFT: usize = TAIL_BLOCK * 2; // 2048
/// Longest response convolved in direct form: `128 * 32` MACs per quantum costs about what the
/// head stage's two 256-point FFTs do.
const DIRECT_MAX: usize = 32;
const DIRECT_HIST: usize = DIRECT_MAX - 1;

#[derive(Clone, Debug)]
struct ComplexSpectrum {
    re: Vec<f32>,
    im: Vec<f32>,
}

impl ComplexSpectrum {
    fn new(len: usize) -> Self {
        Self {
            re: vec![0.0; len],
            im: vec![0.0; len],
        }
    }

    fn clear(&mut self) {
        self.re.fill(0.0);
        self.im.fill(0.0);
    }

    #[inline]
    fn mac_into(&self, other: &ComplexSpectrum, acc_re: &mut [f32], acc_im: &mut [f32]) {
        for i in 0..acc_re.len() {
            let ar = self.re[i];
            let ai = self.im[i];
            let br = other.re[i];
            let bi = other.im[i];
            acc_re[i] += ar * br - ai * bi;
            acc_im[i] += ar * bi + ai * br;
        }
    }
}

#[derive(Clone, Debug)]
struct PartitionedChannelIr {
    /// Scaled time-domain taps when the response is at most `DIRECT_MAX` frames (then `head`
    /// and `tail` are empty).
    direct: Vec<f32>,
    head: Vec<ComplexSpectrum>, // len <= 8, each len 256
    tail: Vec<ComplexSpectrum>, // each len 2048
}

/// Pre-computed frequency-domain impulse response built on the JS/worker thread.
#[derive(Clone, Debug)]
pub struct ConvolverIr {
    channels: usize, // 1, 2, or 4
    length: usize,
    ir_channels: Vec<PartitionedChannelIr>,
    /// Pre-allocated tail FDL capacity (num_tail.max(1)) for zero-alloc audio-thread swap.
    engines: Vec<PartitionedChannelEngine>,
}

impl ConvolverIr {
    /// Build a partitioned IR from an `AudioBufferData` (1, 2, or 4 channels).
    pub fn from_buffer(
        buf: &AudioBufferData,
        normalize: bool,
        max_frames: usize,
    ) -> Result<Self, AudioError> {
        let ch = buf.number_of_channels();
        if !matches!(ch, 1 | 2 | 4) {
            return Err(AudioError::NotSupported(format!(
                "ConvolverNode IR must have 1, 2, or 4 channels (got {ch})"
            )));
        }
        let len = buf.length();
        if len > max_frames {
            return Err(AudioError::QuotaExceeded(format!(
                "ConvolverNode IR length {len} exceeds limit {max_frames}"
            )));
        }

        let scale = if normalize {
            compute_w3c_normalization_scale(buf)
        } else {
            1.0
        };

        let fft_head = (len > DIRECT_MAX).then(|| FftPlan::new(HEAD_FFT).expect("256 is power of two"));
        let fft_tail = (len > TAIL_BLOCK).then(|| FftPlan::new(TAIL_FFT).expect("2048 is power of two"));

        let mut ir_channels = Vec::with_capacity(ch);
        for c in 0..ch {
            let data = buf.channel_data(c)?;
            if len <= DIRECT_MAX {
                let direct = data.iter().map(|&v| v * scale).collect();
                ir_channels.push(PartitionedChannelIr { direct, head: Vec::new(), tail: Vec::new() });
                continue;
            }
            let fft_head = fft_head.as_ref().unwrap();
            let head_end = len.min(TAIL_BLOCK);
            let num_head = head_end.div_ceil(HEAD_BLOCK);
            let mut head = Vec::with_capacity(num_head);
            for p in 0..num_head {
                let mut spec = ComplexSpectrum::new(HEAD_FFT);
                let s = p * HEAD_BLOCK;
                let e = (s + HEAD_BLOCK).min(head_end);
                for (i, &v) in data[s..e].iter().enumerate() {
                    spec.re[i] = v * scale;
                }
                fft_head.forward(&mut spec.re, &mut spec.im);
                head.push(spec);
            }

            let mut tail = Vec::new();
            if let Some(fft_tail) = fft_tail.as_ref() {
                let tail_len = len - TAIL_BLOCK;
                let num_tail = tail_len.div_ceil(TAIL_BLOCK);
                tail.reserve(num_tail);
                for q in 0..num_tail {
                    let mut spec = ComplexSpectrum::new(TAIL_FFT);
                    let s = TAIL_BLOCK + q * TAIL_BLOCK;
                    let e = (s + TAIL_BLOCK).min(len);
                    for (i, &v) in data[s..e].iter().enumerate() {
                        spec.re[i] = v * scale;
                    }
                    fft_tail.forward(&mut spec.re, &mut spec.im);
                    tail.push(spec);
                }
            }
            ir_channels.push(PartitionedChannelIr { direct: Vec::new(), head, tail });
        }

        // Pre-allocate matching audio-thread convolution engines right here on the JS thread!
        // For 1-ch IR we may process stereo input -> 2 engines.
        // For 2-ch IR -> 2 engines. For 4-ch IR -> 4 engines.
        let engine_count = if ch == 4 { 4 } else { 2 };
        let tail_parts = ir_channels[0].tail.len();
        let mut engines = Vec::with_capacity(engine_count);
        for _ in 0..engine_count {
            engines.push(PartitionedChannelEngine::new(tail_parts));
        }

        Ok(Self {
            channels: ch,
            length: len,
            ir_channels,
            engines,
        })
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn length(&self) -> usize {
        self.length
    }

    fn tail_frames(&self) -> u64 {
        (self.length() + 2 * RENDER_QUANTUM_FRAMES) as u64
    }
}

/// W3C §1.13.1 equal-power RMS normalization scale.
fn compute_w3c_normalization_scale(buf: &AudioBufferData) -> f32 {
    const GAIN_CALIBRATION: f64 = 0.00125;
    const GAIN_CALIBRATION_SR: f64 = 44_100.0;
    const MIN_POWER: f64 = 0.000125;

    let ch = buf.number_of_channels();
    let len = buf.length();
    let mut sum_sq = 0.0f64;
    for c in 0..ch {
        if let Ok(data) = buf.channel_data(c) {
            for &s in data {
                let v = s as f64;
                if v.is_finite() {
                    sum_sq += v * v;
                }
            }
        }
    }
    let power = (sum_sq / ((ch * len) as f64)).max(MIN_POWER);
    let mut scale = (1.0 / power.sqrt()) * GAIN_CALIBRATION * (GAIN_CALIBRATION_SR / buf.sample_rate() as f64);
    if ch == 4 {
        scale *= 0.5;
    }
    scale as f32
}

/// Pre-allocated per-channel 2-stage partitioned FFT overlap-add engine (zero alloc on render).
#[derive(Clone, Debug)]
struct PartitionedChannelEngine {
    /// Direct form: the last `DIRECT_HIST` input frames, then the current quantum.
    direct_buf: [f32; DIRECT_HIST + HEAD_BLOCK],
    // Head stage (B1 = 128, N1 = 256)
    head_fdl: Vec<ComplexSpectrum>, // len = HEAD_PARTITIONS (8)
    head_pos: usize,
    head_overlap: [f32; HEAD_BLOCK],
    head_acc_re: [f32; HEAD_FFT],
    head_acc_im: [f32; HEAD_FFT],

    // Tail stage (B2 = 1024, N2 = 2048)
    tail_fdl: Vec<ComplexSpectrum>,
    tail_pos: usize,
    tail_sub: usize, // 0..8 quantum index within current 1024-sample super-block
    tail_in_buf: [f32; TAIL_BLOCK],
    tail_ready_out: [f32; TAIL_BLOCK],
    tail_overlap: [f32; TAIL_BLOCK],
    tail_acc_re: Vec<f32>, // len = TAIL_FFT (when tail enabled)
    tail_acc_im: Vec<f32>,
    tail_tmp_re: Vec<f32>,
    tail_tmp_im: Vec<f32>,
    tail_next_q: usize, // next amortized tail partition index >= 1
}

impl PartitionedChannelEngine {
    fn new(tail_parts: usize) -> Self {
        let mut head_fdl = Vec::with_capacity(HEAD_PARTITIONS);
        for _ in 0..HEAD_PARTITIONS {
            head_fdl.push(ComplexSpectrum::new(HEAD_FFT));
        }
        let mut tail_fdl = Vec::with_capacity(tail_parts);
        for _ in 0..tail_parts {
            tail_fdl.push(ComplexSpectrum::new(TAIL_FFT));
        }
        let tail_fft_len = if tail_parts > 0 { TAIL_FFT } else { 0 };
        Self {
            direct_buf: [0.0; DIRECT_HIST + HEAD_BLOCK],
            head_fdl,
            head_pos: 0,
            head_overlap: [0.0; HEAD_BLOCK],
            head_acc_re: [0.0; HEAD_FFT],
            head_acc_im: [0.0; HEAD_FFT],
            tail_fdl,
            tail_pos: 0,
            tail_sub: 0,
            tail_in_buf: [0.0; TAIL_BLOCK],
            tail_ready_out: [0.0; TAIL_BLOCK],
            tail_overlap: [0.0; TAIL_BLOCK],
            tail_acc_re: vec![0.0; tail_fft_len],
            tail_acc_im: vec![0.0; tail_fft_len],
            tail_tmp_re: vec![0.0; tail_fft_len],
            tail_tmp_im: vec![0.0; tail_fft_len],
            tail_next_q: 1,
        }
    }

    fn process_block(
        &mut self,
        input: &[f32; HEAD_BLOCK],
        ir: &PartitionedChannelIr,
        fft_head: &FftPlan,
        fft_tail: &FftPlan,
        out: &mut [f32; HEAD_BLOCK],
        add_to_out: bool,
    ) {
        if !ir.direct.is_empty() {
            return self.process_direct(input, &ir.direct, out, add_to_out);
        }
        // --- 1. Head stage (zero latency, B1 = 128, N1 = 256) ---
        let slot = &mut self.head_fdl[self.head_pos];
        slot.clear();
        slot.re[..HEAD_BLOCK].copy_from_slice(input);
        fft_head.forward(&mut slot.re, &mut slot.im);

        self.head_acc_re.fill(0.0);
        self.head_acc_im.fill(0.0);
        let num_head = ir.head.len().min(HEAD_PARTITIONS);
        for p in 0..num_head {
            let fdl_idx = (self.head_pos + HEAD_PARTITIONS - p) % HEAD_PARTITIONS;
            self.head_fdl[fdl_idx].mac_into(&ir.head[p], &mut self.head_acc_re, &mut self.head_acc_im);
        }
        fft_head.inverse(&mut self.head_acc_re, &mut self.head_acc_im);

        if add_to_out {
            for i in 0..HEAD_BLOCK {
                out[i] += self.head_acc_re[i] + self.head_overlap[i];
            }
        } else {
            for i in 0..HEAD_BLOCK {
                out[i] = self.head_acc_re[i] + self.head_overlap[i];
            }
        }
        self.head_overlap
            .copy_from_slice(&self.head_acc_re[HEAD_BLOCK..HEAD_FFT]);
        self.head_pos = (self.head_pos + 1) % HEAD_PARTITIONS;

        // --- 2. Tail stage (B2 = 1024, N2 = 2048, amortized across 8 quanta) ---
        let num_tail = ir.tail.len();
        if num_tail == 0 {
            return;
        }

        let sub = self.tail_sub;
        let sub_off = sub * HEAD_BLOCK;
        // Add already-computed tail output for this quantum BEFORE updating for the next super-block.
        for i in 0..HEAD_BLOCK {
            out[i] += self.tail_ready_out[sub_off + i];
        }
        // Buffer current quantum into the 1024-sample tail input block.
        self.tail_in_buf[sub_off..sub_off + HEAD_BLOCK].copy_from_slice(input);

        // Amortize tail partitions `q = 1..num_tail` across sub-blocks `0..7`.
        // Note: `self.tail_pos` currently points to the slot where the upcoming super-block
        // will be written on `sub == 7`, so the most recent completed super-block sits at
        // `(tail_pos + num_tail - 1) % num_tail` (which corresponds to `q = 1`!).
        if sub == 0 {
            self.tail_acc_re.fill(0.0);
            self.tail_acc_im.fill(0.0);
            self.tail_next_q = 1;
        }
        if sub < HEAD_PARTITIONS - 1 && self.tail_next_q < num_tail {
            let rem_parts = num_tail - self.tail_next_q;
            let rem_quanta = (HEAD_PARTITIONS - 1) - sub;
            let batch = rem_parts.div_ceil(rem_quanta);
            let end_q = (self.tail_next_q + batch).min(num_tail);
            for q in self.tail_next_q..end_q {
                let fdl_idx = (self.tail_pos + num_tail - q) % num_tail;
                self.tail_fdl[fdl_idx].mac_into(&ir.tail[q], &mut self.tail_acc_re, &mut self.tail_acc_im);
            }
            self.tail_next_q = end_q;
        }

        if sub == HEAD_PARTITIONS - 1 {
            // Finish any remaining `q >= 1` partitions, then transform new 1024-sample block & run `q = 0`.
            while self.tail_next_q < num_tail {
                let q = self.tail_next_q;
                let fdl_idx = (self.tail_pos + num_tail - q) % num_tail;
                self.tail_fdl[fdl_idx].mac_into(&ir.tail[q], &mut self.tail_acc_re, &mut self.tail_acc_im);
                self.tail_next_q += 1;
            }
            let tslot = &mut self.tail_fdl[self.tail_pos];
            tslot.clear();
            tslot.re[..TAIL_BLOCK].copy_from_slice(&self.tail_in_buf);
            fft_tail.forward(&mut tslot.re, &mut tslot.im);
            tslot.mac_into(&ir.tail[0], &mut self.tail_acc_re, &mut self.tail_acc_im);

            self.tail_tmp_re.copy_from_slice(&self.tail_acc_re);
            self.tail_tmp_im.copy_from_slice(&self.tail_acc_im);
            fft_tail.inverse(&mut self.tail_tmp_re, &mut self.tail_tmp_im);

            for i in 0..TAIL_BLOCK {
                self.tail_ready_out[i] = self.tail_tmp_re[i] + self.tail_overlap[i];
            }
            self.tail_overlap
                .copy_from_slice(&self.tail_tmp_re[TAIL_BLOCK..TAIL_FFT]);
            self.tail_pos = (self.tail_pos + 1) % num_tail;
            self.tail_sub = 0;
        } else {
            self.tail_sub = sub + 1;
        }
    }
}

impl PartitionedChannelEngine {
    /// `out[i] (+)= sum_k taps[k] * x[i - k]`, with `x` reaching back into the history.
    fn process_direct(&mut self, input: &[f32; HEAD_BLOCK], taps: &[f32], out: &mut [f32; HEAD_BLOCK], add_to_out: bool) {
        self.direct_buf[DIRECT_HIST..].copy_from_slice(input);
        for (i, o) in out.iter_mut().enumerate() {
            let x = &self.direct_buf[DIRECT_HIST + i + 1 - taps.len()..=DIRECT_HIST + i];
            let acc = taps.iter().zip(x.iter().rev()).fold(0.0f32, |acc, (h, v)| acc + h * v);
            *o = if add_to_out { *o + acc } else { acc };
        }
        self.direct_buf.copy_within(HEAD_BLOCK.., 0);
    }
}

/// W3C `ConvolverNode` DSP state.
#[derive(Clone, Debug)]
pub struct ConvolverNodeState {
    convolver: PartitionedConvolver,
    /// Blocks shorter than the partition size (a render quantum that is not a multiple of 128)
    /// collect here and convolve a partition at a time, one partition late.
    fifo: Box<Fifo>,
}

#[derive(Clone, Debug)]
struct PartitionedConvolver {
    ir: Option<Box<ConvolverIr>>,
    fft_head: FftPlan,
    fft_tail: FftPlan,
    /// Frames a mono response's right-channel engine still rings after its last multi-channel
    /// input. Until then mono input is upmixed into it rather than the stereo tail being cut,
    /// which keeps the node linear across channel-count changes.
    stereo_ring: u64,
}

/// One partition of input on its way in and of output on its way out.
#[derive(Clone, Debug)]
struct Fifo {
    input: AudioBus,
    output: AudioBus,
    fill: usize,
}

impl Default for ConvolverNodeState {
    fn default() -> Self {
        Self::new()
    }
}

impl ConvolverNodeState {
    pub fn new() -> Self {
        Self {
            convolver: PartitionedConvolver {
                ir: None,
                fft_head: FftPlan::new(HEAD_FFT).expect("256 is power of two"),
                fft_tail: FftPlan::new(TAIL_FFT).expect("2048 is power of two"),
                stereo_ring: 0,
            },
            fifo: Box::new(Fifo { input: AudioBus::new(2, 1), output: AudioBus::new(2, 1), fill: 0 }),
        }
    }

    /// Replace the active pre-computed IR, returning the old IR so the caller can retire it
    /// off the audio thread without deallocating here.
    pub fn set_ir(&mut self, ir: Option<Box<ConvolverIr>>) -> Option<Box<ConvolverIr>> {
        self.convolver.stereo_ring = 0;
        std::mem::replace(&mut self.convolver.ir, ir)
    }

    /// Frames the response keeps sounding after the input stops (its length plus block latency).
    pub fn tail_frames(&self) -> u64 {
        self.convolver.ir.as_ref().map_or(0, |ir| ir.tail_frames())
    }

    pub fn process(&mut self, input: &AudioBus, interpretation: ChannelInterpretation, out: &mut AudioBus) {
        let fifo = &mut self.fifo;
        if fifo.fill == 0 && input.frames() == HEAD_BLOCK {
            return self.convolver.convolve(input, interpretation, out);
        }
        if input.channels().min(2) > fifo.input.channels() {
            fifo.input.set_active_channels(2);
        }
        out.silence(fifo.output.channels());
        let mut offset = 0;
        while offset < input.frames() {
            let count = (HEAD_BLOCK - fifo.fill).min(input.frames() - offset);
            let end = fifo.fill + count;
            for c in 0..fifo.input.channels() {
                let src = input.channel(c.min(input.channels() - 1));
                fifo.input.channel_mut(c)[fifo.fill..end].copy_from_slice(&src[offset..offset + count]);
            }
            if fifo.output.channels() > out.channels() {
                out.set_active_channels(fifo.output.channels());
            }
            for c in 0..fifo.output.channels() {
                let src = &fifo.output.channel(c)[fifo.fill..end];
                out.channel_mut(c)[offset..offset + count].copy_from_slice(src);
            }
            offset += count;
            fifo.fill = end;
            if end == HEAD_BLOCK {
                fifo.fill = 0;
                self.convolver.convolve(&fifo.input, interpretation, &mut fifo.output);
            }
        }
    }
}

impl PartitionedConvolver {
    fn convolve(&mut self, input: &AudioBus, interpretation: ChannelInterpretation, out: &mut AudioBus) {
        let Some(ir) = self.ir.as_mut() else {
            out.silence(1);
            return;
        };

        let in_ch = input.channels();
        let channels = ir.channels;
        let tail_frames = ir.tail_frames();
        let mut process = |channel: usize, samples: &[f32; HEAD_BLOCK], output: &mut [f32; HEAD_BLOCK], add: bool| {
            let response = if channels == 1 { 0 } else { channel };
            ir.engines[channel].process_block(
                samples, &ir.ir_channels[response], &self.fft_head, &self.fft_tail, output, add,
            );
        };
        match channels {
            1 => {
                let ringing = self.stereo_ring > 0;
                if in_ch >= 2 {
                    self.stereo_ring = tail_frames;
                } else {
                    self.stereo_ring = self.stereo_ring.saturating_sub(RENDER_QUANTUM_FRAMES as u64);
                }
                out.silence(if in_ch == 1 && !ringing { 1 } else { 2 });
                process(0, block(input, 0), block_mut(out, 0), false);
                if out.channels() == 2 {
                    // The right engine convolves only what the left one does not cover, so its
                    // state stays right across mono stretches: under a speakers upmix mono
                    // feeds both sides alike and it takes R - L (zero while mono) on top of
                    // the left output; under discrete it takes R (zero while mono).
                    let speakers = interpretation == ChannelInterpretation::Speakers;
                    let mut side = [0.0f32; RENDER_QUANTUM_FRAMES];
                    if in_ch >= 2 {
                        let (l, r) = (input.channel(0), input.channel(1));
                        for i in 0..RENDER_QUANTUM_FRAMES {
                            side[i] = if speakers { r[i] - l[i] } else { r[i] };
                        }
                    }
                    if speakers {
                        let left = *block_mut(out, 0);
                        *block_mut(out, 1) = left;
                    }
                    process(1, &side, block_mut(out, 1), speakers);
                }
            }
            2 | 4 => {
                out.silence(2);
                let left = block(input, 0);
                let right = if in_ch >= 2 { block(input, 1) } else { left };
                for channel in 0..2 {
                    let output = block_mut(out, channel);
                    if channels == 2 {
                        let source = if channel == 0 { left } else { right };
                        process(channel, source, output, false);
                    } else {
                        // W3C §1.13.3 true-stereo matrix:
                        // outL = inL * ir0 + inR * ir2, outR = inL * ir1 + inR * ir3.
                        process(channel, left, output, false);
                        process(channel + 2, right, output, true);
                    }
                }
            }
            _ => out.silence(1),
        }
    }
}

/// A full partition of one channel; `convolve` is only given whole partitions.
fn block(bus: &AudioBus, channel: usize) -> &[f32; HEAD_BLOCK] {
    bus.channel(channel).try_into().expect("a whole partition")
}

fn block_mut(bus: &mut AudioBus, channel: usize) -> &mut [f32; HEAD_BLOCK] {
    bus.channel_mut(channel).try_into().expect("a whole partition")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_blocks_cross_partitions_without_losing_true_stereo_samples() {
        let taps = vec![vec![1.0], vec![2.0], vec![3.0], vec![5.0]];
        let ir = AudioBufferData::from_planar(48_000.0, taps).unwrap();
        let mut conv = ConvolverNodeState::new();
        conv.set_ir(Some(Box::new(ConvolverIr::from_buffer(&ir, false, 1).unwrap())));
        let mut input = AudioBus::new(2, 2);
        let mut output = AudioBus::new(2, 2);
        let mut frame = 0;
        for n in [57, 88, 121, 118] {
            input.set_frames(n);
            output.set_frames(n);
            for i in 0..n {
                let sample = (frame + i + 1) as f32;
                input.channel_mut(0)[i] = sample;
                input.channel_mut(1)[i] = -sample;
            }
            conv.process(&input, ChannelInterpretation::Speakers, &mut output);
            for i in 0..n {
                let delayed = (frame + i + 1).saturating_sub(HEAD_BLOCK) as f32;
                assert_eq!(output.channel(0)[i], -2.0 * delayed);
                if frame + i >= HEAD_BLOCK {
                    assert_eq!(output.channel(1)[i], -3.0 * delayed);
                }
            }
            frame += n;
        }
    }

    #[test]
    fn mono_response_stays_linear_across_input_channel_changes() {
        const Q: usize = RENDER_QUANTUM_FRAMES;
        let near = |a: f32, b: f32| (a - b).abs() < 1e-5;
        let mut ir = vec![0.0; 201];
        (ir[0], ir[200]) = (1.0, 1.0);
        let ir = AudioBufferData::from_planar(48_000.0, vec![ir]).unwrap();
        let ir = ConvolverIr::from_buffer(&ir, false, 48_000).unwrap();
        for interpretation in [ChannelInterpretation::Speakers, ChannelInterpretation::Discrete] {
            let speakers = (interpretation == ChannelInterpretation::Speakers) as u8 as f32;
            let mut conv = ConvolverNodeState::new();
            conv.set_ir(Some(Box::new(ir.clone())));
            let (mut input, mut out) = (AudioBus::new_max(2), AudioBus::new_max(2));
            let mut channels = Vec::new();
            for quantum in 0..8 {
                input.silence(if quantum == 0 || quantum == 7 { 2 } else { 1 });
                match quantum {
                    0 => input.channel_mut(1)[0] = 1.0,
                    1 => input.channel_mut(0)[10] = 1.0,
                    6 => input.channel_mut(0)[0] = 1.0,
                    _ => {}
                }
                conv.process(&input, interpretation, &mut out);
                channels.push(out.channels());
                let (l, r) = (out.channel(0), if out.channels() > 1 { out.channel(1) } else { out.channel(0) });
                if quantum == 1 {
                    assert!(near(r[200 - Q], 1.0), "{interpretation:?}: the stereo tail rings on");
                    assert!(near(l[10], 1.0), "{interpretation:?}: mono input on the left");
                    assert!(near(r[10], speakers), "{interpretation:?}: mono upmixed to the right");
                }
                if quantum == 7 {
                    // Mono history reaches the right side when stereo resumes (speakers only).
                    assert!(near(l[200 - Q], 1.0) && near(r[200 - Q], speakers), "{interpretation:?}: history");
                }
            }
            assert_eq!(channels, [2, 2, 2, 2, 2, 1, 1, 2], "{interpretation:?}: stereo while the tail (IR + 2 quanta) rings");
        }
    }

    #[test]
    fn short_responses_convolve_in_direct_form() {
        const Q: usize = RENDER_QUANTUM_FRAMES;
        let signal = |n: usize| ((n * 7919) % 211) as f32 / 105.0 - 1.0;
        let run = |taps: Vec<Vec<f32>>, stereo: bool| {
            let ir = AudioBufferData::from_planar(8192.0, taps).unwrap();
            let mut conv = ConvolverNodeState::new();
            conv.set_ir(Some(Box::new(ConvolverIr::from_buffer(&ir, false, 8192).unwrap())));
            let (mut input, mut out, mut got) = (AudioBus::new_max(2), AudioBus::new_max(2), vec![Vec::new(); 2]);
            for quantum in 0..3 {
                input.silence(if stereo { 2 } else { 1 });
                for i in 0..Q {
                    input.channel_mut(0)[i] = signal(quantum * Q + i);
                    if stereo {
                        input.channel_mut(1)[i] = signal(quantum * Q + i + 50) * 0.5;
                    }
                }
                conv.process(&input, ChannelInterpretation::Speakers, &mut out);
                for (c, got) in got.iter_mut().enumerate() {
                    got.extend_from_slice(out.channel(c.min(out.channels() - 1)));
                }
            }
            got
        };
        // Direct form (20 taps) matches the FFT path (the same taps padded past DIRECT_MAX),
        // across quantum boundaries.
        let taps: Vec<f32> = (0..20).map(|k| ((k * 37) % 11) as f32 / 10.0 - 0.5).collect();
        let mut padded = taps.clone();
        padded.resize(DIRECT_MAX + 8, 0.0);
        let (direct, fft) = (run(vec![taps.clone(), taps], true), run(vec![padded.clone(), padded], true));
        for c in 0..2 {
            for n in 0..3 * Q {
                assert!((direct[c][n] - fft[c][n]).abs() < 1e-5, "channel {c} frame {n}: direct form matches the FFT path");
            }
        }
        // A delta response is an exact delay: mono response on stereo input, and a true-stereo
        // response on mono input (outL = in * delta(1) + in * delta(3)).
        let delta = |at: usize| (0..4).map(|k| (k == at) as u8 as f32).collect::<Vec<f32>>();
        let mono = run(vec![delta(1)], true);
        let quad = run(vec![delta(1), delta(2), delta(3), delta(3)], false);
        for n in 3..3 * Q {
            assert_eq!(mono[0][n], signal(n - 1), "frame {n}: mono response, left is the input delayed");
            let right = signal(n - 1 + 50) * 0.5;
            assert!((mono[1][n] - right).abs() <= f32::EPSILON * 2.0, "frame {n}: mono response, right is the input delayed");
            assert_eq!(quad[0][n], signal(n - 1) + signal(n - 3), "frame {n}: true-stereo response on mono input");
        }
    }
}
