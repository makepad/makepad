//! Zero-latency 2-stage partitioned FFT overlap-add `ConvolverNode` (`ConvolverIr` + `ConvolverNodeState`).
//!
//! - Head stage: up to 8 partitions of `B1 = 128` (`N1 = 256` FFT), zero latency.
//! - Tail stage: partitions of `B2 = 1024` (`N2 = 2048` FFT), amortized across the 8 quanta
//!   of each super-block, seamlessly aligned at frame `1024`.
//! - Supports 1-, 2-, and 4-channel (true-stereo) IR routing per W3C §1.13.3, with W3C equal-power
//!   RMS normalization when `normalize = true`.
//! - All IR spectra and working buffers are pre-computed off the audio thread (`ConvolverIr::from_buffer`),
//!   guaranteeing zero allocations during render.

use crate::buffer::{AudioBufferData, AudioBus};
use crate::fft::FftPlan;
use crate::{AudioError, RENDER_QUANTUM_FRAMES};

const HEAD_BLOCK: usize = RENDER_QUANTUM_FRAMES; // 128
const HEAD_FFT: usize = HEAD_BLOCK * 2; // 256
const HEAD_PARTITIONS: usize = 8; // covers IR samples 0..1024
const TAIL_BLOCK: usize = HEAD_BLOCK * HEAD_PARTITIONS; // 1024
const TAIL_FFT: usize = TAIL_BLOCK * 2; // 2048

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

        let fft_head = FftPlan::new(HEAD_FFT).expect("256 is power of two");
        let fft_tail = FftPlan::new(TAIL_FFT).expect("2048 is power of two");

        let mut ir_channels = Vec::with_capacity(ch);
        for c in 0..ch {
            let data = buf.channel_data(c)?;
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
            if len > TAIL_BLOCK {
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
            ir_channels.push(PartitionedChannelIr { head, tail });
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

/// W3C `ConvolverNode` DSP state.
#[derive(Clone, Debug)]
pub struct ConvolverNodeState {
    ir: Option<Box<ConvolverIr>>,
    fft_head: FftPlan,
    fft_tail: FftPlan,
}

impl Default for ConvolverNodeState {
    fn default() -> Self {
        Self::new()
    }
}

impl ConvolverNodeState {
    pub fn new() -> Self {
        Self {
            ir: None,
            fft_head: FftPlan::new(HEAD_FFT).expect("256 is power of two"),
            fft_tail: FftPlan::new(TAIL_FFT).expect("2048 is power of two"),
        }
    }

    /// Replace the active pre-computed IR, returning the old IR so the caller can retire it
    /// off the audio thread without deallocating here.
    pub fn set_ir(&mut self, ir: Option<Box<ConvolverIr>>) -> Option<Box<ConvolverIr>> {
        std::mem::replace(&mut self.ir, ir)
    }

    pub fn process(&mut self, input: &AudioBus, out: &mut AudioBus) {
        let Some(ir) = self.ir.as_mut() else {
            out.silence(1);
            return;
        };

        let in_ch = input.channels();
        match ir.channels {
            1 => {
                if in_ch == 1 {
                    out.silence(1);
                    ir.engines[0].process_block(
                        input.channel(0),
                        &ir.ir_channels[0],
                        &self.fft_head,
                        &self.fft_tail,
                        out.channel_mut(0),
                        false,
                    );
                } else {
                    out.silence(2);
                    ir.engines[0].process_block(
                        input.channel(0),
                        &ir.ir_channels[0],
                        &self.fft_head,
                        &self.fft_tail,
                        out.channel_mut(0),
                        false,
                    );
                    ir.engines[1].process_block(
                        input.channel(1),
                        &ir.ir_channels[0],
                        &self.fft_head,
                        &self.fft_tail,
                        out.channel_mut(1),
                        false,
                    );
                }
            }
            2 => {
                out.silence(2);
                let in_l = input.channel(0);
                let in_r = if in_ch >= 2 { input.channel(1) } else { in_l };
                ir.engines[0].process_block(
                    in_l,
                    &ir.ir_channels[0],
                    &self.fft_head,
                    &self.fft_tail,
                    out.channel_mut(0),
                    false,
                );
                ir.engines[1].process_block(
                    in_r,
                    &ir.ir_channels[1],
                    &self.fft_head,
                    &self.fft_tail,
                    out.channel_mut(1),
                    false,
                );
            }
            4 => {
                // W3C §1.13.3 true-stereo matrix:
                // outL = inL * ir0 + inR * ir2, outR = inL * ir1 + inR * ir3.
                out.silence(2);
                let in_l = input.channel(0);
                let in_r = if in_ch >= 2 { input.channel(1) } else { in_l };
                ir.engines[0].process_block(
                    in_l,
                    &ir.ir_channels[0],
                    &self.fft_head,
                    &self.fft_tail,
                    out.channel_mut(0),
                    false,
                );
                ir.engines[2].process_block(
                    in_r,
                    &ir.ir_channels[2],
                    &self.fft_head,
                    &self.fft_tail,
                    out.channel_mut(0),
                    true,
                );
                ir.engines[1].process_block(
                    in_l,
                    &ir.ir_channels[1],
                    &self.fft_head,
                    &self.fft_tail,
                    out.channel_mut(1),
                    false,
                );
                ir.engines[3].process_block(
                    in_r,
                    &ir.ir_channels[3],
                    &self.fft_head,
                    &self.fft_tail,
                    out.channel_mut(1),
                    true,
                );
            }
            _ => out.silence(1),
        }
    }
}
