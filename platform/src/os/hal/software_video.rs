//! Video the HAL's native player does not play: the app's media plug-in decodes it (playback
//! sessions, `MAKEPAD_FORCE_SOFTWARE_VIDEO`, a container AVFoundation refuses, a player that
//! produces no picture). The decoder is the app's, so it runs here, in the app: its YUV planes
//! go to textures like any image, and the Video widget gets the same events as from a native
//! player.
//!
//! Moved from the software half of os/apple/apple_video_player.rs (`AppleUnifiedVideoPlayer`);
//! the planes are uploaded through the frame builder's vec textures instead of Metal calls.

use crate::{
    cx::Cx,
    event::{video_playback::*, Event},
    makepad_live_id::LiveId,
    texture::{CxTexturePool, Texture, TextureFormat, TextureId, TextureUpdated},
    video_decode::software_video::PlaybackSessionHandle,
    video_decode::yuv::{YuvLayout, YuvPlaneData},
};
use makepad_hal::media;
use std::time::{Duration, Instant};

/// How long a prepared native player has to show its first picture while asked to play.
const NATIVE_NO_FRAME: Duration = Duration::from_secs(1);

/// A video the software decoder plays.
pub(crate) struct SoftwareVideo {
    handle: PlaybackSessionHandle,
    planes: Option<[Texture; 3]>,
    reported_invalid_nv12: bool,
}

impl SoftwareVideo {
    fn upload_frame(&mut self, textures: &mut CxTexturePool, planes: &YuvPlaneData) -> Option<VideoTextureUpdatedEvent> {
        let video_id = self.handle.video_id;
        let (w, h) = (planes.width as usize, planes.height as usize);
        let stride = planes.y_bytes_per_row() as usize;
        let biplanar = planes.layout == YuvLayout::Nv12;
        let (y, u) = if biplanar {
            let Some(rows) = nv12_rows(&planes.y, w, h, stride) else {
                if !self.reported_invalid_nv12 {
                    self.reported_invalid_nv12 = true;
                    crate::log!("VIDEO: skipping invalid NV12 frame for {:?}: {}x{}, stride {}, {} bytes",
                        video_id, w, h, stride, planes.y.len());
                }
                return None;
            };
            rows
        } else {
            (planes.y.as_slice(), planes.u.as_slice())
        };
        let [tex_y, tex_u, tex_v] = self.planes.as_ref()?;
        let (cw, ch) = planes.layout.chroma_size(planes.width, planes.height);
        let (cw, ch) = (cw as usize, ch as usize);
        textures[tex_y.texture_id()].format = vec_plane(w, h, tight(y, w, h, stride));
        if biplanar {
            textures[tex_u.texture_id()].format = TextureFormat::VecRGu8 {
                width: cw, height: ch, data: Some(tight(u, 2 * cw, ch, stride)),
                unpack_row_length: None, updated: TextureUpdated::Full,
            };
            textures[tex_v.texture_id()].format = vec_plane(1, 1, vec![0]);
        } else {
            textures[tex_u.texture_id()].format = vec_plane(cw, ch, tight(u, cw, ch, planes.u_bytes_per_row() as usize));
            textures[tex_v.texture_id()].format = vec_plane(cw, ch, tight(&planes.v, cw, ch, planes.v_bytes_per_row() as usize));
        }
        Some(VideoTextureUpdatedEvent {
            video_id,
            current_position_ms: self.handle.current_position_ms(),
            yuv: VideoYuvMetadata {
                enabled: true,
                matrix: planes.matrix.as_f32(),
                biplanar,
                full_range: planes.full_range,
                ..Default::default()
            },
            rgba_gl_2d: false,
        })
    }

    pub(crate) fn cleanup(&mut self) {
        self.handle.cleanup();
    }
}

/// A video the HAL's native player plays, with what the fallback needs.
pub(crate) struct NativeVideo {
    pub(crate) texture: Option<TextureId>,
    pub(crate) source: VideoSource,
    pub(crate) autoplay: bool,
    pub(crate) looping: bool,
    /// The app asked it to play and has not paused it since.
    pub(crate) playing: bool,
    /// It prepared with a picture size and still owes its first picture.
    pub(crate) owes_picture: bool,
    /// When it first both owed a picture and was asked to play.
    pub(crate) waiting_since: Option<Instant>,
    /// its release was asked for to make room for the software decoder: the answer is not news
    pub(crate) swallow_release: bool,
}

impl NativeVideo {
    pub(super) fn new(texture: Option<TextureId>, source: VideoSource, autoplay: bool, looping: bool) -> Self {
        Self { texture, source, autoplay, looping, playing: autoplay, owes_picture: false, waiting_since: None, swallow_release: false }
    }

    pub(super) fn settle(&mut self, now: Instant) {
        if self.playing && self.owes_picture {
            self.waiting_since.get_or_insert(now);
        } else {
            self.waiting_since = None;
        }
    }

    fn late(&self, now: Instant) -> bool {
        self.waiting_since.is_some_and(|since| now.duration_since(since) >= NATIVE_NO_FRAME)
    }
}

fn vec_plane(width: usize, height: usize, data: Vec<u8>) -> TextureFormat {
    TextureFormat::VecRu8 {
        width: width.max(1), height: height.max(1), data: Some(if data.is_empty() { vec![0] } else { data }),
        unpack_row_length: None, updated: TextureUpdated::Full,
    }
}

fn nv12_rows(src: &[u8], w: usize, h: usize, stride: usize) -> Option<(&[u8], &[u8])> {
    if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 || stride < w {
        return None;
    }
    let uv_start = stride.checked_mul(h)?;
    let end = uv_start.checked_add(stride.checked_mul(h / 2)?)?;
    Some((src.get(..uv_start)?, src.get(uv_start..end)?))
}

/// `rows` rows of `width` bytes taken out of `src` whose rows are `stride` apart.
fn tight(src: &[u8], width: usize, rows: usize, stride: usize) -> Vec<u8> {
    let stride = stride.max(width);
    if stride == width && src.len() >= width * rows {
        return src[..width * rows].to_vec();
    }
    let mut out = Vec::with_capacity(width * rows);
    for row in 0..rows {
        let start = row * stride;
        match src.get(start..start + width) {
            Some(r) => out.extend_from_slice(r),
            None => out.resize(out.len() + width, 0),
        }
    }
    out
}

impl Cx {
    /// Plays `source` with the app's decoder. `texture` is the video's own texture (unused by the
    /// YUV path).
    pub(crate) fn hal_start_software_video(&mut self, video_id: LiveId, texture: Option<TextureId>, source: VideoSource, autoplay: bool, looping: bool) {
        let handle = PlaybackSessionHandle::new(video_id, texture.unwrap_or_default(), source, autoplay, looping);
        let planes = texture.map(|_| {
            let planes = [(); 3].map(|_| Texture::new_with_format(self, vec_plane(1, 1, vec![0])));
            self.call_event_handler(&Event::VideoYuvTexturesReady(VideoYuvTexturesReady::planes(video_id, planes[0].clone(), planes[1].clone(), planes[2].clone())));
            planes
        });
        self.hal.software_videos.insert(video_id, SoftwareVideo { handle, planes, reported_invalid_nv12: false });
    }

    /// The native player of `video_id` is given up: the software decoder takes over.
    pub(crate) fn hal_switch_to_software(&mut self, video_id: LiveId, reason: &str) {
        let Some(native) = self.hal.native_videos.get_mut(&video_id) else { return };
        crate::log!("VIDEO: native playback failed, falling back to the software video decoder: {}", reason);
        native.swallow_release = true;
        native.owes_picture = false;
        native.settle(Instant::now());
        let (texture, source, autoplay, looping) = (native.texture, native.source.clone(), native.autoplay, native.looping);
        self.hal.frames.w.video_control(video_id.0, media::video_op::CLEANUP, 0);
        self.hal_start_software_video(video_id, texture, source, autoplay, looping);
    }

    /// A control op for a video the software decoder plays. False when it is not one.
    pub(crate) fn hal_software_video_control(&mut self, video_id: LiveId, op: u32, arg: u64) -> bool {
        if op == media::video_op::CLEANUP {
            if let Some(mut video) = self.hal.software_videos.remove(&video_id) {
                video.handle.cleanup();
                self.call_event_handler(&Event::VideoPlaybackResourcesReleased(VideoPlaybackResourcesReleasedEvent { video_id }));
                return true;
            }
            return false;
        }
        let Some(video) = self.hal.software_videos.get_mut(&video_id) else { return false };
        let h = &mut video.handle;
        match op {
            media::video_op::PLAY => h.play(),
            media::video_op::PAUSE => h.pause(),
            media::video_op::RESUME => h.resume(),
            media::video_op::MUTE => h.mute(),
            media::video_op::UNMUTE => h.unmute(),
            media::video_op::SEEK => h.seek_to(arg),
            media::video_op::VOLUME => h.set_volume(f32::from_bits(arg as u32) as f64),
            media::video_op::RATE => h.set_playback_rate(f32::from_bits(arg as u32) as f64),
            _ => {}
        }
        true
    }

    /// Whether a software player needs the loop to run.
    pub(crate) fn hal_software_video_active(&self) -> bool {
        !self.hal.software_videos.is_empty() || self.hal.native_videos.values().any(|n| n.waiting_since.is_some())
    }

    /// One poll of the software players (preparation, new pictures), and the native players that
    /// showed nothing for too long.
    pub(crate) fn hal_poll_software_videos(&mut self) {
        let now = Instant::now();
        let late: Vec<LiveId> = self.hal.native_videos.iter().filter(|(_, n)| n.late(now) && !n.source.is_network_stream()).map(|(id, _)| *id).collect();
        for id in late {
            self.hal_switch_to_software(id, "the native player produced no frames");
        }
        let ids: Vec<LiveId> = self.hal.software_videos.keys().copied().collect();
        for video_id in ids {
            let mut events = Vec::new();
            if let Some(video) = self.hal.software_videos.get_mut(&video_id) {
                match video.handle.check_prepared() {
                    Some(Ok(p)) => {
                        events.push(Event::VideoPlaybackPrepared(VideoPlaybackPreparedEvent {
                            video_id,
                            video_width: p.width,
                            video_height: p.height,
                            duration: p.duration_ms,
                            is_seekable: p.is_seekable,
                            video_tracks: p.video_tracks,
                            audio_tracks: p.audio_tracks,
                        }));
                        let seekable = video.handle.seekable_ranges();
                        if !seekable.is_empty() {
                            events.push(Event::VideoSeekableRanges(VideoSeekableRangesEvent { video_id, ranges: seekable }));
                        }
                        let buffered = video.handle.buffered_ranges();
                        if !buffered.is_empty() {
                            events.push(Event::VideoBufferedRanges(VideoBufferedRangesEvent { video_id, ranges: buffered }));
                        }
                    }
                    Some(Err(error)) => events.push(Event::VideoDecodingError(VideoDecodingErrorEvent { video_id, error })),
                    None => {}
                }
            }
            for event in events {
                self.call_event_handler(&event);
            }
            // An event handler may have closed the player. Keep the picture with its
            // originating session from the take through the upload and return.
            let Some(video) = self.hal.software_videos.get_mut(&video_id) else { continue };
            if !video.handle.poll_frame() { continue }
            let Some(planes) = video.handle.take_yuv_frame() else { continue };
            let update = video.upload_frame(&mut self.textures, &planes);
            video.handle.recycle_yuv_frame(planes);
            if let Some(event) = update {
                self.call_event_handler(&Event::VideoTextureUpdated(event));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paused_native_player_is_never_late() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let player = |autoplay| NativeVideo::new(None, VideoSource::Filesystem(String::new()), autoplay, false);

        let mut video = player(false);
        video.owes_picture = true;
        video.settle(start);
        assert!(!video.late(at(10_000)), "a paused prepare can wait indefinitely");
        video.playing = true;
        video.settle(at(10_000));
        assert!(!video.late(at(10_500)), "play gets a full second for the first picture");
        video.settle(at(10_500));
        assert!(video.late(at(11_000)), "repeated play keeps the original deadline");
        video.owes_picture = false;
        video.settle(at(11_000));
        assert!(!video.late(at(20_000)), "the first picture clears the deadline");

        let mut autoplay = player(true);
        autoplay.settle(start);
        assert!(!autoplay.late(at(10_000)), "autoplay waits for preparation");
        autoplay.owes_picture = true;
        autoplay.settle(at(10_000));
        assert!(!autoplay.late(at(10_999)), "the deadline starts at preparation");
        assert!(autoplay.late(at(11_000)), "autoplay is late one second after preparation");

        let mut paused = player(true);
        paused.owes_picture = true;
        paused.settle(start);
        paused.playing = false;
        paused.settle(at(500));
        assert!(!paused.late(at(10_000)), "pause cancels the running deadline");
        paused.playing = true;
        paused.settle(at(10_000));
        assert!(!paused.late(at(10_999)), "resume starts a fresh second");
        assert!(paused.late(at(11_000)), "a resumed player still owes its first picture");
    }
}
