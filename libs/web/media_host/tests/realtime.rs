//! The audio callback neither allocates nor frees, whatever the voices are doing.

use makepad_platform::audio::{AudioBuffer, AudioDeviceId, AudioInfo};
use makepad_web_media_host::audio_mixer::{AecRenderTap, BrowserAudioMixer, VoiceHandle, MAX_WEBAUDIO_SLOTS};
use makepad_web_types::media::{AudioRenderSource, MediaAudioTap};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

thread_local! {
    /// Heap calls of this thread.
    static HEAP_CALLS: Cell<usize> = const { Cell::new(0) };
}

struct CountingAlloc;

fn count() {
    let _ = HEAP_CALLS.try_with(|calls| calls.set(calls.get() + 1));
}

// SAFETY: every call goes unchanged to the system allocator.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count();
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count();
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

#[derive(Default)]
struct Frames(AtomicUsize);

impl MediaAudioTap for Frames {
    fn push_48k_stereo(&self, left: &[f32], _right: &[f32]) {
        self.0.fetch_add(left.len(), Ordering::Relaxed);
    }
}

impl AecRenderTap for Frames {
    fn push_render_stereo(&self, _sample_rate: f64, left: &[f32], _right: &[f32]) {
        self.0.fetch_add(left.len(), Ordering::Relaxed);
    }
}

/// Plays a few blocks, then says that its context closed.
struct Closing(usize);

impl AudioRenderSource for Closing {
    fn render_add(&mut self, _rate: u32, _time: u64, left: &mut [f32], _right: &mut [f32]) -> bool {
        left.iter_mut().for_each(|s| *s += 0.1);
        self.0 = self.0.saturating_sub(1);
        self.0 > 0
    }
}

#[test]
fn the_audio_callback_never_touches_the_heap() {
    let mixer = Arc::new(BrowserAudioMixer::new());
    let voices: Vec<_> = (0..4).map(|_| mixer.allocate_voice().expect("voice")).collect();
    let (element_tap, echo_tap) = (Arc::new(Frames::default()), Arc::new(Frames::default()));
    voices[2].voice().set_tap(Some(element_tap.clone()));
    mixer.set_aec_render_tap(Some(echo_tap.clone()));
    let _context = mixer.attach_webaudio(Box::new(Closing(5))).expect("slot");
    let samples = vec![0.2f32; 4096 * 2];
    let fill = |generation: u64| {
        for (handle, rate) in voices.iter().zip([1.0, 1.5, 1.0, 0.0]) {
            let voice = handle.voice();
            voice.push_interleaved_48k_stereo(generation, 0, &samples);
            voice.mark_eos(generation);
            voice.set_playback_state(true, 0.5, false, rate);
        }
    };
    let generation = voices[0].voice().generation();
    fill(generation);

    let mut buffers = [1, 2, 6].map(|channels| AudioBuffer::new_with_size(441, channels));
    let mut heard = false;
    for block in 0..60 {
        if block == 20 {
            // A seek leaves old frames in the rings for the callback to drop.
            voices.iter().for_each(|v| v.voice().flush(generation + 1, 5_000_000_000));
            fill(generation + 1);
        }
        for (buffer, sample_rate) in buffers.iter_mut().zip([48_000.0, 44_100.0, 96_000.0]) {
            let info = AudioInfo { device_id: AudioDeviceId::default(), time: None, sample_rate };
            let before = HEAP_CALLS.get();
            mixer.render_audio_buffer(info, buffer);
            assert_eq!(HEAP_CALLS.get() - before, 0, "block {block}, {} channels", buffer.channel_count());
            heard |= buffer.data.iter().any(|&s| s > 0.05);
        }
    }
    assert!(heard);
    assert!(voices[0].voice().clock_snapshot().drained_eos, "played to the end");
    assert_eq!(mixer.active_webaudio_slots(), 0, "the closed context no longer renders");
    assert!(element_tap.0.load(Ordering::Relaxed) > 0 && echo_tap.0.load(Ordering::Relaxed) > 0);
}

#[test]
fn a_thousand_full_callbacks_neither_allocate_nor_free() {
    let mixer = Arc::new(BrowserAudioMixer::new());
    let voices = [0, 1, 2].map(|_| mixer.allocate_voice().unwrap());
    let samples = vec![0.125; 2 * 24_000];
    for voice in voices.iter().map(|h| h.voice()) {
        assert_eq!(voice.push_interleaved_48k_stereo(voice.generation(), 0, &samples), 24_000);
        voice.set_playback_state(true, 1.0, false, 1.0);
    }
    let element = Arc::new(Frames::default());
    let echo = Arc::new(Frames::default());
    voices[0].voice().set_tap(Some(element.clone()));
    mixer.set_aec_render_tap(Some(echo.clone()));
    let _contexts = [0, 1].map(|_| mixer.attach_webaudio(Box::new(Closing(1001))).unwrap());
    let mut buffer = AudioBuffer::new_with_size(24, 2);
    let before = HEAP_CALLS.get();
    for _ in 0..1000 {
        let info = AudioInfo { device_id: AudioDeviceId::default(), time: None, sample_rate: 48_000.0 };
        mixer.render_audio_buffer(info, &mut buffer);
        assert!(buffer.data[..24].iter().all(|&s| (s - 0.45).abs() < 1e-6));
        assert!(buffer.data[24..].iter().all(|&s| s == 0.25));
    }
    assert_eq!(HEAP_CALLS.get(), before);
    assert_eq!(element.0.load(Ordering::Relaxed), 24_000);
    assert_eq!(echo.0.load(Ordering::Relaxed), 24_000);
    assert!(voices.iter().all(|h| h.voice().buffered_frames() == 0));
    assert_eq!(mixer.active_webaudio_slots(), 2);
}

struct Tone(f32);

impl AudioRenderSource for Tone {
    fn render_add(&mut self, _rate: u32, _time: u64, left: &mut [f32], right: &mut [f32]) -> bool {
        left.iter_mut().chain(right).for_each(|s| *s += self.0);
        true
    }
}

#[test]
fn every_slot_is_heard_from_its_claim_to_its_release() {
    let mixer = Arc::new(BrowserAudioMixer::new());
    let heard = || {
        let mut block = ([0.0], [0.0]);
        mixer.render(48_000.0, 0, &mut block.0, &mut block.1);
        block.0[0]
    };
    // Each source has a bit of the sum of its own.
    let tone = |slot: usize| 0.5f32.powi(slot as i32 + 1);
    let mut contexts: Vec<_> =
        (0..MAX_WEBAUDIO_SLOTS).map(|slot| mixer.attach_webaudio(Box::new(Tone(tone(slot))))).collect();
    assert!(mixer.attach_webaudio(Box::new(Tone(1.0))).is_none());
    let mut sum: f32 = (0..MAX_WEBAUDIO_SLOTS).map(tone).sum();
    assert_eq!(heard(), sum);
    for slot in [0, 7, MAX_WEBAUDIO_SLOTS - 1] {
        contexts[slot] = None;
        sum -= tone(slot);
        assert_eq!(heard(), sum, "without slot {slot}");
    }
    contexts[0] = mixer.attach_webaudio(Box::new(Tone(tone(7))));
    assert_eq!(heard(), sum + tone(7));
    contexts.clear();

    let claim = |slot: usize| {
        let voice = mixer.allocate_voice().unwrap();
        voice.voice().push_interleaved_48k_stereo(voice.voice().generation(), 0, &[tone(slot); 32]);
        voice.voice().set_playback_state(true, 1.0, false, 1.0);
        voice
    };
    let voices = [0, 1, 2].map(claim);
    assert_eq!(heard(), 0.875);
    let [first, middle, last] = voices;
    middle.release();
    assert_eq!(heard(), 0.625);
    let middle = claim(1);
    assert_eq!(heard(), 0.875);
    for voice in [first, middle, last] {
        voice.release();
    }
    assert_eq!(heard(), 0.0);
}

#[derive(Default)]
struct Trace {
    step: AtomicUsize,
    dropped: AtomicUsize,
    next_frame: AtomicUsize,
}

impl Trace {
    // Force an in-flight close at each of the three callback boundaries. A broken
    // implementation that waits for DSP must fail the test instead of hanging it.
    fn wait_for(&self, step: usize) {
        let start = std::time::Instant::now();
        while self.step.load(Ordering::Acquire) < step {
            assert!(start.elapsed().as_secs() < 5, "stuck waiting for step {step}");
            std::thread::yield_now();
        }
    }

    fn check(&self, left: &[f32], right: &[f32]) {
        let first = self.next_frame.fetch_add(left.len(), Ordering::Relaxed);
        for (i, (&l, &r)) in left.iter().zip(right).enumerate() {
            let sample = (first + i + 1) as f32 / 32768.0;
            assert_eq!((l, r), (sample, -sample));
        }
    }
}

struct Probe {
    owner: std::thread::ThreadId,
    trace: Arc<Trace>,
    step: usize,
}

impl Probe {
    fn enter(&self) {
        if self.step != 0 {
            self.trace.step.store(self.step, Ordering::Release);
            self.trace.wait_for(self.step + 1);
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        assert_eq!(std::thread::current().id(), self.owner, "retired outside control");
        self.trace.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

impl MediaAudioTap for Probe {
    fn push_48k_stereo(&self, left: &[f32], right: &[f32]) {
        self.enter();
        self.trace.check(left, right);
    }
}

impl AudioRenderSource for Probe {
    fn render_add(&mut self, _: u32, _: u64, _: &mut [f32], _: &mut [f32]) -> bool {
        self.enter();
        // Completion of the old source must leave its replacement active.
        self.step == 0
    }
}

impl AecRenderTap for Probe {
    fn push_render_stereo(&self, _: f64, _: &[f32], _: &[f32]) {
        self.enter();
    }
}

#[test]
fn replacements_preserve_every_sample_and_retire_on_control() {
    const BLOCKS: usize = 1024;
    const N: usize = 32;
    let mixer = Arc::new(BrowserAudioMixer::new());
    let handle = mixer.allocate_voice().unwrap();
    let voice = handle.voice();
    let samples: Vec<_> = (1..=BLOCKS * N).flat_map(|i| {
        let sample = i as f32 / 32768.0;
        [sample, -sample]
    }).collect();
    assert_eq!(voice.push_interleaved_48k_stereo(voice.generation(), 0, &samples), BLOCKS * N);
    voice.set_playback_state(true, 1.0, false, 1.0);
    let trace = Arc::new(Trace::default());
    let owner = std::thread::current().id();
    let probe = |step| Probe { owner, trace: trace.clone(), step };
    voice.set_tap(Some(Arc::new(probe(1))));
    let mut source = mixer.attach_webaudio(Box::new(probe(3))).unwrap();
    mixer.set_aec_render_tap(Some(Arc::new(probe(5))));

    std::thread::scope(|scope| {
        let audio = scope.spawn(|| {
            let (mut l, mut r) = ([0.0; N], [0.0; N]);
            for i in 0..BLOCKS {
                let before = HEAP_CALLS.get();
                mixer.render(48_000.0, i as u64, &mut l, &mut r);
                assert_eq!(HEAP_CALLS.get(), before, "heap traffic in block {i}");
                if trace.next_frame.load(Ordering::Relaxed) == i * N {
                    trace.check(&l, &r);
                } else {
                    assert_eq!((l, r), ([0.0; N], [0.0; N]));
                }
                assert_eq!(trace.next_frame.load(Ordering::Relaxed), (i + 1) * N);
            }
        });
        trace.wait_for(1);
        assert_eq!(voice.free_frames(), 0, "frames released before the tap copied them");
        voice.set_tap(None);
        trace.step.store(2, Ordering::Release);
        trace.wait_for(3);
        source.close();
        let replacement = mixer.attach_webaudio(Box::new(probe(0))).unwrap();
        trace.step.store(4, Ordering::Release);
        trace.wait_for(5);
        // Even a parameter change on another destination reclaims the old tap and DSP.
        voice.set_playback_state(true, 1.0, false, 1.0);
        assert_eq!(trace.dropped.load(Ordering::Relaxed), 2);
        assert_eq!(mixer.active_webaudio_slots(), 1);
        mixer.set_aec_render_tap(None);
        trace.step.store(6, Ordering::Release);
        drop(replacement);

        for i in 0..BLOCKS {
            let other = mixer.allocate_voice().unwrap();
            let slot = mixer.attach_webaudio(Box::new(probe(0))).unwrap();
            voice.set_tap(Some(Arc::new(probe(0))));
            mixer.set_aec_render_tap(Some(Arc::new(probe(0))));
            slot.set_muted(i % 2 == 0);
            if i % 3 == 0 {
                voice.set_tap(None);
                mixer.set_aec_render_tap(None);
            }
            drop((slot, other));
        }
        audio.join().unwrap();
    });
    voice.set_tap(None);
    mixer.set_aec_render_tap(None);
    assert_eq!(voice.buffered_frames(), 0);
    assert_eq!(mixer.active_webaudio_slots(), 0);
    assert_eq!(trace.dropped.load(Ordering::Relaxed), 4 + 3 * BLOCKS);
}

fn tapped_voice(mixer: &Arc<BrowserAudioMixer>, trace: &Arc<Trace>) -> VoiceHandle {
    let handle = mixer.allocate_voice().unwrap();
    let voice = handle.voice();
    voice.set_tap(Some(Arc::new(Probe {
        owner: std::thread::current().id(), trace: trace.clone(), step: 1,
    })));
    let samples = [1.0 / 32768.0, -1.0 / 32768.0, 0.25, 0.25];
    assert_eq!(voice.push_interleaved_48k_stereo(voice.generation(), 0, &samples), 2);
    voice.set_playback_state(true, 1.0, false, 1.0);
    handle
}

#[test]
fn a_voice_cannot_be_reclaimed_mid_block() {
    let mixer = Arc::new(BrowserAudioMixer::new());
    let trace = Arc::new(Trace::default());
    let first = tapped_voice(&mixer, &trace);
    let voice = first.voice().clone();
    std::thread::scope(|scope| {
        let audio = scope.spawn(|| mixer.render(48_000.0, 0, &mut [0.0], &mut [0.0]));
        trace.wait_for(1);
        first.release();
        let other = mixer.allocate_voice().unwrap();
        assert!(!Arc::ptr_eq(other.voice(), &voice));
        trace.step.store(2, Ordering::Release);
        audio.join().unwrap();
        let next = mixer.allocate_voice().unwrap();
        assert!(Arc::ptr_eq(next.voice(), &voice));
        assert_eq!(next.voice().buffered_frames(), 0);
        assert_eq!(trace.dropped.load(Ordering::Relaxed), 1);
    });
}

#[test]
fn mixer_shutdown_reclaims_a_returned_tap_even_if_a_clock_survives() {
    let mixer = Arc::new(BrowserAudioMixer::new());
    let trace = Arc::new(Trace::default());
    let handle = tapped_voice(&mixer, &trace);
    let clock = handle.voice().clone();
    std::thread::scope(|scope| {
        scope.spawn(|| mixer.render(48_000.0, 0, &mut [0.0], &mut [0.0]));
        trace.wait_for(1);
        handle.release();
        trace.step.store(2, Ordering::Release);
    });
    assert_eq!(trace.dropped.load(Ordering::Relaxed), 0);
    drop(mixer);
    assert_eq!(trace.dropped.load(Ordering::Relaxed), 1);
    assert_eq!(clock.buffered_frames(), 1);
}
