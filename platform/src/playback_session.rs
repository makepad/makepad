use crate::media_plugin::MediaPlaybackSession;
use crate::{AudioBuffer, AudioInfo};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, OnceLock,
};

/// Opaque handle for a registered custom playback session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MediaPlaybackSessionId(pub u64);

type SendPlaybackSession = Box<dyn MediaPlaybackSession + Send>;
type SharedPlaybackSession = Arc<Mutex<SendPlaybackSession>>;

static MEDIA_PLAYBACK_SESSION_IDS: AtomicU64 = AtomicU64::new(1);
static MEDIA_PLAYBACK_SESSIONS: OnceLock<
    Mutex<HashMap<MediaPlaybackSessionId, SendPlaybackSession>>,
> = OnceLock::new();
static ACTIVE_MEDIA_AUDIO: OnceLock<Mutex<HashMap<MediaPlaybackSessionId, SharedPlaybackSession>>> =
    OnceLock::new();

fn media_playback_sessions() -> &'static Mutex<HashMap<MediaPlaybackSessionId, SendPlaybackSession>>
{
    MEDIA_PLAYBACK_SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn active_media_audio() -> &'static Mutex<HashMap<MediaPlaybackSessionId, SharedPlaybackSession>> {
    ACTIVE_MEDIA_AUDIO.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register a custom playback session for later handoff into Makepad playback.
pub fn register_media_playback_session(session: SendPlaybackSession) -> MediaPlaybackSessionId {
    let id = MediaPlaybackSessionId(MEDIA_PLAYBACK_SESSION_IDS.fetch_add(1, Ordering::Relaxed));
    media_playback_sessions()
        .lock()
        .unwrap()
        .insert(id, session);
    id
}

/// Remove a registered playback session that has not yet been consumed.
pub fn unregister_media_playback_session(
    id: MediaPlaybackSessionId,
) -> Option<SendPlaybackSession> {
    media_playback_sessions().lock().unwrap().remove(&id)
}

/// Take ownership of a registered playback session.
#[doc(hidden)]
pub fn take_registered_media_playback_session(
    id: MediaPlaybackSessionId,
) -> Option<SendPlaybackSession> {
    unregister_media_playback_session(id)
}

/// Register an active custom session for Makepad audio output mixing.
pub fn register_active_media_audio(id: MediaPlaybackSessionId, session: SharedPlaybackSession) {
    active_media_audio().lock().unwrap().insert(id, session);
}

/// Remove an active custom session from Makepad audio output mixing.
pub fn unregister_active_media_audio(id: MediaPlaybackSessionId) {
    active_media_audio().lock().unwrap().remove(&id);
}

/// Mix active custom-session audio into one output buffer.
pub fn mix_active_media_audio(info: AudioInfo, output: &mut AudioBuffer) {
    output.zero();
    let sessions: Vec<SharedPlaybackSession> = active_media_audio()
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect();
    for session in sessions {
        if let Ok(mut session) = session.lock() {
            session.fill_audio_output(info, output);
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::event::{CameraPreviewMode, Event, VideoSource};
    use crate::media_plugin::{media_plugin, PlaybackPrepared};
    use crate::texture::{TextureFormat, TextureId};
    use crate::video_decode::yuv::{YuvColorMatrix, YuvLayout, YuvPlaneData};
    use crate::{Cx, LiveId};
    use makepad_hal::media::video_op;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicBool;

    #[derive(Default)]
    struct StubSession {
        audio_calls: usize,
        frames: VecDeque<YuvPlaneData>,
        recycled: Arc<Mutex<Vec<YuvPlaneData>>>,
        playing: bool,
        position_ms: u64,
        cleaned: Arc<AtomicBool>,
    }

    impl MediaPlaybackSession for StubSession {
        fn check_prepared(&mut self) -> Option<Result<PlaybackPrepared, String>> {
            Some(Ok(PlaybackPrepared::new(1, 1, 0, false, vec![], vec![])))
        }

        fn poll_frame(&mut self) -> bool {
            self.playing && !self.frames.is_empty()
        }
        fn take_yuv_frame(&mut self) -> Option<YuvPlaneData> {
            self.frames.pop_front()
        }
        fn recycle_yuv_frame(&mut self, planes: YuvPlaneData) {
            self.recycled.lock().unwrap().push(planes);
        }
        fn check_eos(&mut self) -> bool {
            false
        }
        fn play(&mut self) {
            self.playing = true;
        }
        fn pause(&mut self) {}
        fn resume(&mut self) {}
        fn is_playing(&self) -> bool {
            self.playing
        }
        fn seek_to(&mut self, position_ms: u64) {
            self.position_ms = position_ms;
        }
        fn set_volume(&self, _volume: f64) {}
        fn current_position_ms(&self) -> u128 {
            self.position_ms.into()
        }
        fn mute(&self) {}
        fn unmute(&self) {}
        fn set_playback_rate(&self, _rate: f64) {}
        fn seekable_ranges(&self) -> Vec<(f64, f64)> {
            Vec::new()
        }
        fn buffered_ranges(&self) -> Vec<(f64, f64)> {
            Vec::new()
        }
        fn fill_audio_output(&mut self, _info: AudioInfo, output: &mut AudioBuffer) {
            self.audio_calls += 1;
            if let Some(sample) = output.data.first_mut() {
                *sample += 0.5;
            }
        }
        fn is_active(&self) -> bool {
            true
        }
        fn cleanup(&mut self) {
            self.cleaned.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn registry_roundtrip() {
        assert!(media_plugin().is_none());
        let i420 = YuvPlaneData {
            width: 1, height: 1, layout: YuvLayout::I420, matrix: YuvColorMatrix::BT709,
            full_range: false, y: vec![16], u: vec![128], v: vec![128],
            y_stride: 0, u_stride: 0, v_stride: 0,
        };
        let nv12 = YuvPlaneData {
            width: 4, height: 2, layout: YuvLayout::Nv12, matrix: YuvColorMatrix::BT709,
            full_range: true, y_stride: 6, u_stride: 0, v_stride: 0,
            y: vec![1, 2, 3, 4, 99, 99, 5, 6, 7, 8, 99, 99, 90, 170, 91, 171, 99, 99],
            u: vec![], v: vec![],
        };
        let limited = YuvPlaneData { full_range: false, ..nv12.clone() };
        let odd = YuvPlaneData { width: 5, ..nv12.clone() };
        let short = YuvPlaneData { y_stride: 0, y: vec![0; 11], ..nv12.clone() };
        Cx::init_log();
        let mut cx = Cx::new(Box::new(|cx, event| {
            let observed = match event {
                Event::VideoPlaybackPrepared(p) => {
                    assert_eq!((p.video_width, p.video_height), (1, 1));
                    "prepared"
                }
                Event::VideoYuvTexturesReady(t) => {
                    *cx.global::<[TextureId; 3]>() = [t.tex_y.texture_id(), t.tex_u.texture_id(), t.tex_v.texture_id()];
                    return;
                }
                Event::VideoTextureUpdated(frame) => {
                    assert!(frame.yuv.enabled);
                    cx.global::<Vec<(bool, bool)>>().push((frame.yuv.biplanar, frame.yuv.full_range));
                    assert_eq!(frame.current_position_ms, 37, "seek must reach the session");
                    "frame"
                }
                Event::VideoPlaybackResourcesReleased(_) => "released",
                Event::VideoDecodingError(e) => {
                    assert_eq!(
                        e.error,
                        "playback session unavailable: not registered, or already taken"
                    );
                    "error"
                }
                _ => return,
            };
            cx.global::<Vec<&'static str>>().push(observed);
        }));
        let texture = Some(cx.null_texture().texture_id());
        for (frame, valid) in [(i420, true), (nv12, true), (limited, true), (odd, false), (short, false)] {
            let video = LiveId::unique();
            let cleaned = Arc::new(AtomicBool::new(false));
            let recycled = Arc::new(Mutex::new(Vec::new()));
            let layout = frame.layout;
            let full_range = frame.full_range;
            let mut frames = VecDeque::new();
            if !valid {
                frames.push_back(frame.clone()); // repeat the bad frame to check the single warning
            }
            frames.push_back(frame);
            let allocations: Vec<_> = frames.iter().map(|p| (p.y.as_ptr(), p.y.capacity())).collect();
            let id = register_media_playback_session(Box::new(StubSession {
                frames, cleaned: cleaned.clone(), recycled: recycled.clone(), ..Default::default()
            }));
            let open = |cx: &mut Cx| {
                cx.hal_prepare_video(
                    video, VideoSource::PlaybackSession(id), texture, false, false, CameraPreviewMode::Texture,
                );
            };
            open(&mut cx);
            assert!(take_registered_media_playback_session(id).is_none());
            cx.hal_video_control(video, video_op::SEEK, 37);
            cx.hal_video_control(video, video_op::PLAY, 0);
            let targets = *cx.global::<[TextureId; 3]>();
            for target in targets {
                cx.textures[target].take_updated(); // discard the initial placeholder update
            }
            for _ in &allocations {
                cx.hal_poll_software_videos();
                for target in targets {
                    assert_eq!(!cx.textures[target].take_updated().is_empty(), valid, "plane update");
                }
            }
            let returned_allocations: Vec<_> = recycled.lock().unwrap().iter().map(|p| (p.y.as_ptr(), p.y.capacity())).collect();
            assert_eq!(returned_allocations, allocations, "return each original allocation exactly once");

            let flags = std::mem::take(cx.global::<Vec<(bool, bool)>>());
            if valid {
                let nv12 = layout == YuvLayout::Nv12;
                assert_eq!(flags, [(nv12, full_range)], "biplanar and full-range frame flags");
                let r8 = |target: TextureId, w, h, bytes: &[u8]| {
                    let TextureFormat::VecRu8 { width, height, data, .. } = &cx.textures[target].format
                        else { panic!("expected an R8 plane") };
                    assert_eq!((*width, *height, data.as_deref()), (w, h, Some(bytes)), "R8 dimensions and bytes");
                };
                let [y, u, v] = targets;
                if nv12 {
                    r8(y, 4, 2, &[1, 2, 3, 4, 5, 6, 7, 8]);
                    let TextureFormat::VecRGu8 { width, height, data, .. } = &cx.textures[u].format
                        else { panic!("expected RG8 chroma") };
                    assert_eq!((*width, *height), (2, 1), "NV12 chroma dimensions in texels");
                    assert_eq!(data.as_deref(), Some([90, 170, 91, 171].as_slice()), "interleaved CbCr");
                    r8(v, 1, 1, &[0]);
                } else {
                    r8(y, 1, 1, &[16]);
                    r8(u, 1, 1, &[128]);
                    r8(v, 1, 1, &[128]);
                }
            } else {
                assert!(flags.is_empty(), "a rejected picture must not announce a frame");
                crate::log::flush_sink();
                let message = format!("skipping invalid NV12 frame for {video:?}:");
                let log = crate::log_ring::read_since(0, crate::log_ring::CAP);
                assert_eq!(log.lines.iter().filter(|l| l.text.contains(&message)).count(), 1,
                    "report repeated invalid frames once for this session");
            }
            cx.hal_video_control(video, video_op::CLEANUP, 0);
            assert!(cleaned.load(Ordering::Relaxed), "closing must clean up the session");
            open(&mut cx);
            cx.hal_poll_software_videos();
            cx.hal_video_control(video, video_op::CLEANUP, 0);
            let events = std::mem::take(cx.global::<Vec<&'static str>>());
            if valid {
                assert_eq!(events, ["prepared", "frame", "released", "error", "released"]);
            } else {
                assert_eq!(events, ["prepared", "prepared", "released", "error", "released"]);
            }
        }
        let writer = &cx.hal.frames.w;
        let native_prepare = writer.cmds().iter().any(|cmd| {
            matches!(cmd.decode(writer.arena()), Some(makepad_hal::HalCmd::VideoPrepare { .. }))
        });
        assert!(!native_prepare, "neither open may prepare a native player");
    }

    #[test]
    fn active_audio_mix_calls_registered_sessions() {
        let id = MediaPlaybackSessionId(999_001);
        let session: SharedPlaybackSession =
            Arc::new(Mutex::new(Box::new(StubSession::default())));
        register_active_media_audio(id, session.clone());

        let mut output = AudioBuffer::new_with_size(16, 2);
        mix_active_media_audio(
            AudioInfo {
                device_id: Default::default(),
                time: None,
                sample_rate: 48_000.0,
            },
            &mut output,
        );

        assert!(output.data[0] > 0.0);
        unregister_active_media_audio(id);
    }
}
