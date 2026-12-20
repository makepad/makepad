#![forbid(unsafe_code)]

use makepad_web_ai_host::speech::HostSpeechBackend;
use makepad_web_ai_host::vlm_tap::{GpuFrame, GpuVision, Prepared, VlmTap};
use makepad_web_ai_host::whisper_tap::WhisperTap;
use makepad_web_media_host::ai_taps::{AiMediaSource, AiTapGate, AiVideoTapSink};
use makepad_web_media_host::audio_mixer::BrowserAudioMixer;
use makepad_web_media_host::{make_native_gpu_surface, NativeHwFrameLease, NativeSurfaceKind};
use makepad_web_types::ai::{SpeechError, TapLeaseStamp};
use makepad_web_types::media::{FrameLease, VideoFrameBacking, VideoFrameSurface, VideoPixelLayout};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

fn source(generation: u64) -> AiMediaSource {
    AiMediaSource {
        context_id: 1, tab_id: 2, frame_id: 3, doc_incarnation: 4, source_gen: generation,
        origin: "https://video.test".into(), private_sign_in: false, protected_eme: false, cors_tainted: false,
    }
}

fn grant(src: &AiMediaSource) -> Arc<AiTapGate> {
    AiTapGate::new(TapLeaseStamp {
        capability_id: 1, context_id: src.context_id, tab_id: src.tab_id, frame_id: src.frame_id,
        doc_incarnation: src.doc_incarnation, source_gen: src.source_gen,
        origin: src.origin.clone(), grant_expiry_ms: u64::MAX,
    })
}

#[derive(Default)]
struct Queue {
    pinned: Arc<AtomicUsize>,
    completed: Arc<AtomicU64>,
    revoke_on_submit: Option<Arc<AiTapGate>>,
}

impl Queue {
    fn frame(&self, id: u64) -> VideoFrameSurface {
        let pinned = self.pinned.clone();
        let completed = self.completed.clone();
        pinned.fetch_add(1, Ordering::SeqCst);
        let lease = NativeHwFrameLease::new(id, move |slot, fence| {
            if fence != 0 {
                assert_eq!(fence, slot);
                assert!(completed.load(Ordering::SeqCst) >= fence);
            }
            pinned.fetch_sub(1, Ordering::SeqCst);
        });
        make_native_gpu_surface(id, id as i64 * 32_000_000, 32_000_000, 64, 32,
            Default::default(), NativeSurfaceKind::MakepadOsNvdecBlockLinear { ten_bit: true },
            id, false, FrameLease::new(Arc::new(lease)))
    }
}

impl GpuVision for Queue {
    type Output = u64;
    fn submit(&mut self, frame: GpuFrame) -> Option<(u64, u64)> {
        assert_eq!(frame.layout, VideoPixelLayout::GpuBiplanarP010);
        assert!(self.pinned.load(Ordering::SeqCst) > 0);
        if let Some(gate) = &self.revoke_on_submit { gate.revoke(); }
        Some((frame.handle, frame.handle))
    }
    fn wait_complete(&mut self, fence: u64) -> bool {
        assert!(self.pinned.load(Ordering::SeqCst) > 0);
        self.completed.store(fence, Ordering::SeqCst);
        true
    }
}

#[test]
fn w4b_vlm_and_whisper_tap_zero_leak_on_revoke_and_rt_audio_clean() {
    let mixer = Arc::new(BrowserAudioMixer::new());
    let owner = mixer.allocate_voice().unwrap();
    let v = owner.voice();
    let src = source(v.generation());
    let gate = grant(&src);
    let audio = owner.attach_ai_tee(gate.clone(), &src).unwrap();
    let (mut video, receiver) = AiVideoTapSink::channel(gate.clone(), &src, 1_000_000).unwrap();
    let speech = Arc::new(HostSpeechBackend::with_stub());
    let mut whisper = WhisperTap::new(audio, speech.clone(), "en".into()).unwrap();
    let mut vlm = VlmTap::new(receiver);
    let mut queue = Queue::default();
    let mut captions = Vec::new();
    let mut frames = Vec::new();
    v.set_playback_state(true, 1.0, false, 1.0);
    let mut speaker_power = 0.0;
    for id in 1..=6 {
        let block = if id == 5 { [0.0; 3072] } else { [0.25; 3072] };
        assert_eq!(v.push_interleaved_48k_stereo(v.generation(), id as i64 * 32_000_000, &block), 1536);
        let (mut l, mut r) = ([0.0; 1536], [0.0; 1536]);
        mixer.render(48_000.0, 0, &mut l, &mut r);
        assert_eq!(l, r);
        speaker_power += l.iter().map(|x| x * x).sum::<f32>();
        assert!(video.publish(&queue.frame(id), &src));
        if id == 6 { break; } // Leave one picture and six audio blocks queued.
        whisper.drain_captions(|cue| captions.push(cue)).unwrap();
        let frame = vlm.process(&mut queue, |_, _, _| None::<()>).unwrap();
        assert_eq!(frame.frame_id, id);
        frames.push(frame);
        assert_eq!(queue.pinned.load(Ordering::SeqCst), 0);
    }
    assert!((speaker_power / (6.0 * 1536.0)).sqrt() > 0.01);
    assert_eq!(vlm.stats().gpu_zero_copy_frames, 5);
    assert_eq!(vlm.stats().cpu_copy_bytes, 0);
    assert_eq!(captions.len(), 5);
    assert_eq!(captions[0].cue().unwrap().start_ms, 32);
    let cue = captions.last().unwrap().cue().unwrap();
    assert!(cue.is_final && cue.text.split_whitespace().count() > 0);
    assert_eq!((cue.tab_id, cue.origin.as_str()), (src.tab_id, src.origin.as_str()));
    assert_eq!(queue.pinned.load(Ordering::SeqCst), 1);
    gate.revoke();
    assert_eq!(queue.pinned.load(Ordering::SeqCst), 0);
    assert!(frames.into_iter().all(|f| f.into_live().is_none()));
    assert!(captions.iter().all(|c| c.cue().is_none()));
    assert!(!video.publish(&queue.frame(7), &src));
    assert!(vlm.process(&mut queue, |_, _, _| None::<()>).is_none());
    assert_eq!(whisper.drain(|_| panic!("revoked caption")), Err(SpeechError::Aborted));
    assert_eq!(speech.live_sessions(), 0);

    for (protected_eme, cors_tainted) in [(true, false), (false, true)] {
        let forbidden = AiMediaSource { protected_eme, cors_tainted, ..src.clone() };
        assert!(owner.attach_ai_tee(grant(&src), &forbidden).is_none());
        assert!(AiVideoTapSink::channel(grant(&src), &forbidden, 0).is_none());
        let (mut sink, mut rx) = AiVideoTapSink::channel(grant(&src), &src, 0).unwrap();
        assert!(!sink.publish(&queue.frame(8), &forbidden));
        assert!(rx.try_recv().is_none());
    }

    let pending = grant(&src);
    let (mut sink, rx) = AiVideoTapSink::channel(pending.clone(), &src, 0).unwrap();
    assert!(sink.publish(&queue.frame(9), &src));
    queue.revoke_on_submit = Some(pending);
    assert!(VlmTap::new(rx).process(&mut queue, |_, _, _| None::<()>).is_none());
    assert_eq!(queue.completed.load(Ordering::SeqCst), 9);
    assert_eq!(queue.pinned.load(Ordering::SeqCst), 0);
}

#[test]
fn cpu_handoff_keeps_the_original_allocation_until_rgb_conversion() {
    let src = source(1);
    let (mut sink, rx) = AiVideoTapSink::channel(grant(&src), &src, 0).unwrap();
    let mut vlm = VlmTap::new(rx);
    let pixels = Arc::new(vec![10, 20, 30, 255, 40, 50, 60, 255]);
    assert!(sink.publish(&VideoFrameSurface {
        frame_id: 1, pts_ns: 0, duration_ns: 0, width: 2, height: 1,
        orientation: Default::default(), layout: VideoPixelLayout::CpuRgba8, color: Default::default(),
        backing: VideoFrameBacking::CpuBytes(pixels.clone()), lease: None,
    }, &src));
    assert_eq!(Arc::strong_count(&pixels), 2);
    let output = vlm.process(&mut Queue::default(), |rgb, w, h| {
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgb, &[10, 20, 30, 40, 50, 60]);
        Some(rgb.len())
    }).unwrap();
    assert!(matches!(output.into_live(), Some(Prepared::Cpu(6))));
    assert_eq!(Arc::strong_count(&pixels), 1);
    assert_eq!(vlm.stats().cpu_copy_bytes, 6);
}
