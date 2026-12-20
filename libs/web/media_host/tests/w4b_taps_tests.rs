#![forbid(unsafe_code)]

use makepad_platform::audio::{AudioBuffer, AudioDeviceId, AudioInfo};
use makepad_web_media_host::ai_taps::{AiMediaSource, AiTapGate, AiVideoTapSink};
use makepad_web_media_host::audio_mixer::BrowserAudioMixer;
use makepad_web_types::ai::TapLeaseStamp;
use makepad_web_types::media::{AudioRenderSource, VideoFrameBacking, VideoFrameSurface, VideoPixelLayout};
use std::sync::Arc;

fn source(gen: u64) -> AiMediaSource {
    AiMediaSource {
        context_id: 1, tab_id: 2, frame_id: 3, doc_incarnation: 4, source_gen: gen,
        private_sign_in: false, protected_eme: false, cors_tainted: false, origin: "https://music.test".into(),
    }
}

fn grant(gen: u64) -> TapLeaseStamp {
    TapLeaseStamp {
        capability_id: 1, context_id: 1, tab_id: 2, frame_id: 3, doc_incarnation: 4, source_gen: gen,
        origin: "https://music.test".into(), grant_expiry_ms: u64::MAX,
    }
}

#[test]
fn active_tee_is_non_destructive_and_overflow_never_blocks_playback() {
    let mixer = Arc::new(BrowserAudioMixer::new());
    let owner = mixer.allocate_voice().unwrap();
    let other = mixer.allocate_voice().unwrap();
    let generation = owner.voice().generation();
    let gate = AiTapGate::new(grant(generation));
    let mut rx = owner.attach_ai_tee(gate.clone(), &source(generation)).unwrap();
    for (handle, level) in [(&owner, 0.125), (&other, 0.5)] {
        let v = handle.voice();
        let data = vec![level; 512 * 90];
        assert_eq!(v.push_interleaved_48k_stereo(v.generation(), 0, &data), 256 * 90);
        v.set_playback_state(true, 1.0, false, 1.0);
    }
    let mut output = AudioBuffer::new_with_size(128, 2);
    for _ in 0..180 {
        let info = AudioInfo { device_id: AudioDeviceId::default(), time: None, sample_rate: 48_000.0 };
        mixer.render_audio_buffer(info, &mut output);
        assert!(output.data.iter().all(|&s| s == 0.625));
    }
    assert_eq!(gate.dropped_blocks(), 26);
    assert!(!owner.voice().is_tapped());
    assert!(rx.try_recv().unwrap().samples.iter().all(|&s| s == 0.125));
    owner.voice().flush(generation + 1, 0);
    assert!(!gate.is_live());
    assert!(rx.try_recv().is_none());
    assert!(owner.attach_ai_tee(AiTapGate::new(grant(generation)), &source(generation)).is_none());
}

#[test]
fn protected_mismatched_and_expired_grants_refuse_both_sinks() {
    let mixer = Arc::new(BrowserAudioMixer::new());
    let owner = mixer.allocate_voice().unwrap();
    let generation = owner.voice().generation();
    let s = source(generation);
    for denied in [
        AiMediaSource { protected_eme: true, ..s.clone() },
        AiMediaSource { cors_tainted: true, ..s.clone() },
        AiMediaSource { private_sign_in: true, ..s.clone() },
        AiMediaSource { context_id: 10, ..s.clone() },
        AiMediaSource { tab_id: 20, ..s.clone() },
        AiMediaSource { frame_id: 30, ..s.clone() },
        AiMediaSource { origin: "https://other.test".into(), ..s.clone() },
        AiMediaSource { doc_incarnation: 40, ..s.clone() },
        AiMediaSource { source_gen: generation + 1, ..s.clone() },
    ] {
        let gate = AiTapGate::new(grant(generation));
        assert!(owner.attach_ai_tee(gate.clone(), &denied).is_none());
        assert!(AiVideoTapSink::channel(gate, &denied, 0).is_none());
    }
    let expired = AiTapGate::from_broker(TapLeaseStamp { grant_expiry_ms: 100_000, ..grant(generation) }, || 100_000);
    assert!(!expired.is_live_rt());
    assert!(owner.attach_ai_tee(expired.clone(), &s).is_none());
    assert!(AiVideoTapSink::channel(expired, &s, 0).is_none());
}

#[test]
fn overwrite_mailbox_holds_only_two_surface_references_and_drains_on_revoke() {
    let gate = AiTapGate::new(grant(1));
    let (mut sink, mut receiver) = AiVideoTapSink::channel(gate.clone(), &source(1), 2).unwrap();
    let original = Arc::new(vec![128; 6]);
    let frame = |id| VideoFrameSurface {
        frame_id: id, pts_ns: id as i64, duration_ns: 1, width: 2, height: 2,
        orientation: Default::default(), color: Default::default(), layout: VideoPixelLayout::CpuNv12,
        backing: VideoFrameBacking::CpuBytes(original.clone()), lease: None,
    };
    for i in 0..7 {
        assert_eq!(sink.publish(&frame(i), &source(1)), i % 2 == 0);
    }
    assert_eq!(Arc::strong_count(&original), 3);
    let packet = receiver.try_recv().unwrap();
    assert_eq!(packet.frame.frame_id, 4);
    let VideoFrameBacking::CpuBytes(bytes) = packet.frame.backing else { panic!("expected CPU frame") };
    assert!(Arc::ptr_eq(&bytes, &original));
    drop(bytes);
    gate.set_active(5, 1);
    assert_eq!(Arc::strong_count(&original), 1);
    assert!(!sink.publish(&frame(10), &source(1)));
    assert!(receiver.try_recv().is_none());
}

#[test]
fn webaudio_tee_uses_only_the_authorized_render_slot() {
    struct Tone(f32);
    impl AudioRenderSource for Tone {
        fn render_add(&mut self, _: u32, _: u64, l: &mut [f32], r: &mut [f32]) -> bool {
            l.iter_mut().chain(r).for_each(|s| *s += self.0);
            true
        }
    }
    let mixer = Arc::new(BrowserAudioMixer::new());
    let _other = mixer.attach_webaudio(Box::new(Tone(0.5))).unwrap();
    let (output, rx) = mixer.attach_webaudio_tee(Box::new(Tone(0.25)),
        AiTapGate::new(grant(1)), &source(1)).unwrap();
    let mut rx = rx.unwrap();
    let (mut left, mut right) = ([0.0; 512], [0.0; 512]);
    mixer.render(96_000.0, 0, &mut left, &mut right);
    assert_eq!(left, [0.75; 512]);
    assert_eq!(rx.try_recv().unwrap().samples, [0.25; 512]);
    output.set_muted(true);
    mixer.render(96_000.0, 0, &mut left, &mut right);
    assert_eq!(left, [0.5; 512]);
    assert!(rx.try_recv().is_none());
    assert!(!rx.gate().is_live());
    drop(output);
    assert!(!rx.gate().is_live());
}

#[test]
fn closing_the_caption_subscription_revokes_even_an_unread_receiver() {
    let mixer = Arc::new(BrowserAudioMixer::new());
    let owner = mixer.allocate_voice().unwrap();
    let generation = owner.voice().generation();
    let gate = AiTapGate::new(grant(generation));
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let first = tx.clone();
    mixer.set_caption_subscriber(Some(Arc::new(move |receiver| { assert!(first.try_send(receiver).is_ok()); })));
    assert!(owner.attach_live_captions(gate.clone(), &source(generation)));
    assert!(gate.is_live());
    mixer.set_caption_subscriber(Some(Arc::new(move |receiver| { assert!(tx.try_send(receiver).is_ok()); })));
    assert!(!gate.is_live());
    assert!(!rx.try_recv().unwrap().gate().is_live());

    let gate = AiTapGate::new(grant(generation));
    assert!(owner.attach_live_captions(gate.clone(), &source(generation)));
    assert!(gate.is_live());
    mixer.set_caption_subscriber(None);
    assert!(!gate.is_live());
    assert!(!rx.try_recv().unwrap().gate().is_live());
}
