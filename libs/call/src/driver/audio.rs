//! Device callbacks stay installed while the UI changes calls or rings the speaker.

use super::handoff::Handoff;
use super::voice::{ReferenceTap, VoiceIn, VoiceOut};
use super::EchoCancelMode;
use crate::aec::RenderRefRing;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

// Each block borrows one half. Parking it again at the end lets the UI reclaim it even if
// the device stops at that very block.
struct Exchange<T> {
    parked: Handoff<T>,
}

pub(super) struct Port<T> {
    exchange: Arc<Exchange<T>>,
}

pub(super) struct Control<T> {
    exchange: Arc<Exchange<T>>,
    installed: *const T,
    pending: Option<Option<Box<T>>>,
}

// SAFETY: installed is only an identity for the CAS. It is never dereferenced, and
// changing it or moving a box requires exclusive access to Control.
unsafe impl<T: Send> Send for Control<T> {}
unsafe impl<T: Send + Sync> Sync for Control<T> {}

pub(super) fn port<T>() -> (Port<T>, Control<T>) {
    let exchange = Arc::new(Exchange { parked: Handoff::new() });
    (Port { exchange: exchange.clone() }, Control { exchange, installed: ptr::null(), pending: None })
}

impl<T> Port<T> {
    pub(super) fn with(&mut self, f: impl FnOnce(&mut T)) {
        if let Some(mut half) = self.exchange.parked.swap(None) {
            f(&mut half);
            let previous = self.exchange.parked.swap(Some(half));
            debug_assert!(previous.is_none(), "a running half owns its parking place");
        }
    }
}

impl<T> Control<T> {
    pub(super) fn set(&mut self, next: Option<T>) {
        self.pending = Some(next.map(Box::new));
        self.tick();
    }

    pub(super) fn tick(&mut self) {
        let Some(next) = self.pending.take() else { return };
        let ptr = next.as_deref().map_or(ptr::null(), ptr::from_ref);
        // Only the UI changes which half is installed. A running callback leaves the
        // slot empty and puts the same half back. Its non-null identity therefore fails
        // the CAS while it runs, and CallController::poll retries on the next UI tick.
        // A null installed identity means the port has no half. Its previous address can
        // be reused only after this CAS removes the box and the UI frees it.
        match self.exchange.parked.replace(self.installed, next) {
            Ok(old) => {
                self.installed = ptr;
                drop(old);
            }
            Err(next) => self.pending = Some(next),
        }
    }
}

/// The permanent input callback. Device formats can change between blocks.
pub struct InputPort(Port<VoiceIn>);

impl InputPort {
    pub fn push_mono(&mut self, rate: f64, samples: &[f32]) {
        self.0.with(|input| input.push_mono(rate, samples));
    }

    pub fn push_planar(&mut self, rate: f64, frames: usize, channels: usize, data: &[f32]) {
        self.0.with(|input| input.push_planar(rate, frames, channels, data));
    }

    pub fn push_interleaved(&mut self, rate: f64, channels: usize, data: &[f32]) {
        self.0.with(|input| input.push_interleaved(rate, channels, data));
    }
}

/// The permanent speaker callback. Fills each block with the call mix and the incoming ring.
pub struct OutputPort {
    port: Port<VoiceOut>,
    tap: ReferenceTap,
    // UI and output use the same monotonic origin. Zero means the ring is off.
    clock: Instant,
    ring_start: Arc<AtomicU64>,
    last_start: u64,
    next_sample: f64,
}

impl OutputPort {
    /// The newest frame received from that source, for diagnostics.
    pub fn received_seq(&mut self, peer: super::PeerId, stream: u8) -> Option<u32> {
        let mut seq = None;
        self.port.with(|out| seq = out.received_seq(peer, stream));
        seq
    }

    fn ring_block(&mut self, rate: f64, frames: usize, mut add: impl FnMut(usize, f32)) {
        let start = self.ring_start.load(Ordering::Relaxed);
        if start == 0 || !rate.is_finite() || rate <= 0.0 { return }
        let now = self.clock.elapsed().as_micros() as u64;
        let elapsed = now.saturating_sub(start - 1) as f64 / 1e6;
        if self.last_start != start {
            self.last_start = start;
            self.next_sample = elapsed;
        }
        // One phase clock for both tones. Follow the device's samples across contiguous
        // blocks, and catch up to the ring cadence if the device stopped or opened late.
        let begin = self.next_sample.max(elapsed);
        let dt = 1.0 / rate;
        self.next_sample = begin + frames as f64 * dt;
        let mut phase = begin % 6.0;
        if phase >= 2.0 && phase + frames as f64 * dt < 6.0 { return }
        for i in 0..frames {
            if phase < 2.0 {
                let angle = std::f64::consts::TAU * phase;
                add(i, (0.12 * ((440.0 * angle).sin() + (480.0 * angle).sin())) as f32);
            }
            phase += dt;
            if phase >= 6.0 { phase -= 6.0; }
        }
    }

    /// Channel-major output, as in the platform's audio buffer.
    pub fn fill_planar(&mut self, rate: f64, frames: usize, channels: usize, data: &mut [f32]) {
        data.fill(0.0);
        if channels == 0 || frames > data.len() / channels { return }
        self.port.with(|out| out.mix_into_planar(rate, frames, channels, data));
        self.ring_block(rate, frames, |i, x| {
            for c in 0..channels { data[c * frames + i] += x; }
        });
    }

    pub fn fill_interleaved(&mut self, rate: f64, channels: usize, data: &mut [f32]) {
        data.fill(0.0);
        if channels == 0 { return }
        self.port.with(|out| out.mix_into_interleaved(rate, channels, data));
        self.ring_block(rate, data.len() / channels, |i, x| {
            for s in &mut data[i * channels..(i + 1) * channels] { *s += x; }
        });
    }

    /// Feed the finished channel-major device buffer to the echo canceller.
    /// Call it last. What it does not see, the canceller cannot remove.
    pub fn tap_reference_planar(&mut self, rate: f64, frames: usize, channels: usize, data: &[f32]) {
        self.tap.push_planar(rate, frames, channels, data);
    }

    /// Call after the last addition to an interleaved device buffer.
    pub fn tap_reference_interleaved(&mut self, rate: f64, channels: usize, data: &[f32]) {
        self.tap.push_interleaved(rate, channels, data);
    }
}

/// The UI's controls for the installed input and output callbacks.
pub struct PortControl {
    input: Control<VoiceIn>,
    output: Control<VoiceOut>,
    render_ref: Arc<RenderRefRing>,
    tap_on: Arc<AtomicBool>,
    clock: Instant,
    ring_start: Arc<AtomicU64>,
}

impl PortControl {
    /// The reference for a call using this device's output.
    pub fn render_ref(&self) -> Arc<RenderRefRing> { self.render_ref.clone() }

    pub fn attach(&mut self, input: Option<VoiceIn>, output: VoiceOut, echo: EchoCancelMode) {
        self.tap_on.store(echo == EchoCancelMode::Software, Ordering::Release);
        self.input.set(input);
        self.output.set(Some(output));
    }

    pub fn detach(&mut self) {
        self.tap_on.store(false, Ordering::Release);
        self.input.set(None);
        self.output.set(None);
    }

    /// Start the two-second ring and four-second pause, or silence it.
    pub fn ring(&self, on: bool) {
        if on {
            let start = self.clock.elapsed().as_micros() as u64 + 1;
            let _ = self.ring_start.compare_exchange(0, start, Ordering::Relaxed, Ordering::Relaxed);
        } else {
            self.ring_start.store(0, Ordering::Relaxed);
        }
    }

    /// Retry pending handoffs and free replaced halves on the UI thread.
    pub fn tick(&mut self) {
        self.input.tick();
        self.output.tick();
    }
}

/// Create the device ports once, independently of the calls that will use them.
pub fn audio_ports() -> (InputPort, OutputPort, PortControl) {
    let (input, input_control) = port();
    let (output, output_control) = port();
    let clock = Instant::now();
    let ring_start = Arc::new(AtomicU64::new(0));
    let render_ref = RenderRefRing::new();
    let tap_on = Arc::new(AtomicBool::new(false));
    let tap = ReferenceTap::new(render_ref.clone(), tap_on.clone());
    (InputPort(input), OutputPort { port: output, tap, clock, ring_start: ring_start.clone(), last_start: 0, next_sample: 0.0 },
        PortControl { input: input_control, output: output_control, render_ref, tap_on, clock, ring_start })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_switch_never_costs_a_block() {
        fn block(port: &mut Port<Arc<AtomicU64>>, expected: &Arc<AtomicU64>, during: impl FnOnce()) {
            let before = expected.load(Ordering::Relaxed);
            port.with(|half| {
                assert!(Arc::ptr_eq(half, expected), "the block must run the installed half");
                half.fetch_add(1, Ordering::Relaxed);
                during();
            });
            assert_eq!(expected.load(Ordering::Relaxed), before + 1, "each attached block must run once");
        }

        let (mut port, mut ui) = port();
        let halves: [Arc<AtomicU64>; 5] = Default::default();
        let [a, b, c, d, e] = &halves;
        let owners = || halves.each_ref().map(Arc::strong_count);

        ui.set(Some(a.clone()));
        block(&mut port, a, || {});
        assert_eq!(owners(), [2, 1, 1, 1, 1], "A stays parked after its block");

        block(&mut port, a, || ui.set(Some(b.clone())));
        assert_eq!(owners(), [2, 2, 1, 1, 1], "the block returns A and leaves B pending");
        ui.tick();
        assert_eq!(owners(), [1, 2, 1, 1, 1], "the UI frees A");
        block(&mut port, b, || {});
        assert_eq!(owners(), [1, 2, 1, 1, 1], "B stays parked after its block");

        block(&mut port, b, || {
            ui.set(Some(c.clone()));
            assert_eq!(Arc::strong_count(c), 2, "C waits for B's block");
            ui.set(Some(d.clone()));
            assert_eq!(Arc::strong_count(c), 1, "the UI frees C when D supersedes it");
        });
        assert_eq!(owners(), [1, 2, 1, 2, 1], "the block returns B and leaves D pending");
        ui.tick();
        assert_eq!(owners(), [1, 1, 1, 2, 1], "the UI frees B");
        block(&mut port, d, || {});
        assert_eq!(owners(), [1, 1, 1, 2, 1], "D stays parked after its block");

        ui.set(Some(e.clone()));
        assert_eq!(owners(), [1, 1, 1, 1, 2], "the UI switches directly from D to E between blocks");
        block(&mut port, e, || {});
        assert_eq!(owners(), [1, 1, 1, 1, 2], "E stays parked after its block");
        block(&mut port, e, || ui.set(None));
        assert_eq!(owners(), [1, 1, 1, 1, 2], "the last block returns E");
        ui.tick();
        assert_eq!(owners(), [1; 5], "the UI frees E");
        port.with(|_| panic!("a detached block must run no half"));
        assert_eq!(halves.each_ref().map(|half| half.load(Ordering::Relaxed)), [2, 2, 0, 1, 2]);
    }

    #[test]
    fn a_call_switch_does_not_drop_a_reference_block() {
        use crate::driver::voice::{voice_in_with_aec, voice_out};

        let (_, mut out, mut control) = audio_ports();
        let ring = control.render_ref();
        let (input, _frames) = voice_in_with_aec(Instant::now(), Arc::default(), Arc::default(), Some(ring.clone()));
        let (output, _mix) = voice_out();
        control.attach(Some(input), output, EchoCancelMode::Software);

        let block = [0.25; 480];
        out.tap_reference_planar(48_000.0, block.len(), 1, &block);
        assert_eq!(ring.discard(), 160, "the attached tap resamples 10 ms to the voice rate");

        let (output, _next_mix) = voice_out();
        control.attach(None, output, EchoCancelMode::Software);
        out.tap_reference_planar(48_000.0, block.len(), 1, &block);
        let mut reference = [0.0; 160];
        assert_eq!(ring.pop_into(&mut reference), 160, "the played block must reach capture across the call switch");
        assert_eq!(reference, [0.25; 160]);
    }

    #[test]
    fn a_half_detached_during_its_last_block_returns_on_the_ui_tick() {
        let (mut port, mut ui) = port();
        let owner = Arc::new(());
        ui.set(Some(owner.clone()));
        port.with(|_| {
            ui.set(None);
            assert_eq!(Arc::strong_count(&owner), 2, "the running block must keep its half");
        });
        ui.tick();
        assert_eq!(Arc::strong_count(&owner), 1, "the UI must reclaim the half without another device block");
    }

    #[test]
    fn the_ring_follows_the_ui_start_and_repeats_after_six_seconds() {
        let (_, mut out, ui) = audio_ports();
        ui.ring(true);
        // The speaker opened three seconds after the UI started ringing, during the pause.
        // Move the simulated speaker clock forward to exercise that delay without waiting.
        out.clock -= std::time::Duration::from_secs(3);
        let mut block = vec![1.0; 4 * 8000];
        out.fill_interleaved(8000.0, 1, &mut block);
        assert!(block[800..2 * 8000].iter().all(|&x| x == 0.0), "a late speaker must start inside the four-second pause");
        let rms = (block[3 * 8000 + 800..].iter().map(|x| x * x).sum::<f32>() / 7200.0).sqrt();
        assert!((0.11..0.13).contains(&rms), "ring should resume six seconds after the UI start, measured RMS {rms}");
        ui.ring(false);
        out.fill_interleaved(8000.0, 1, &mut block);
        assert!(block.iter().all(|&x| x == 0.0), "ring off must silence the next block");
    }
}
